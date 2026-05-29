use alloy::primitives::{Address, B256, U256};
use alloy::providers::Provider;
use alloy::sol;
use crate::engine::Chain;
use crate::pool::{Pool, PoolMetadata, DexType, PoolType, QuoteResponse};
use crate::errors::ArlandaError;

sol! {
    /// Uniswap V4 StateView — read-only helper over PoolManager's transient/extsload
    /// state. `getSlot0` returns the current sqrtPriceX96/tick; `getLiquidity` the
    /// active liquidity. Keyed by the bytes32 PoolId.
    #[sol(rpc)]
    interface IStateView {
        function getSlot0(bytes32 poolId) external view returns (uint160 sqrtPriceX96, int24 tick, uint24 protocolFee, uint24 lpFee);
        function getLiquidity(bytes32 poolId) external view returns (uint128 liquidity);
    }

    /// Uniswap V4 Quoter. Like V3's QuoterV2, it runs the swap and reverts to
    /// return the result; call via `eth_call` to read it without state change.
    #[sol(rpc)]
    interface IV4Quoter {
        struct PoolKey {
            address currency0;
            address currency1;
            uint24 fee;
            int24 tickSpacing;
            address hooks;
        }
        struct QuoteExactSingleParams {
            PoolKey poolKey;
            bool zeroForOne;
            uint128 exactAmount;
            bytes hookData;
        }
        function quoteExactInputSingle(QuoteExactSingleParams memory params)
            external
            returns (uint256 amountOut, uint256 gasEstimate);
    }
}

/// Uniswap V4 concentrated-liquidity pool.
///
/// V4 differs from V3 in identity and execution, NOT in core swap math:
/// - Identified by a `pool_id` (keccak of the PoolKey), not a contract address.
///   We synthesize an `Address` `id` (first 20 bytes of the pool_id) so the
///   pool slots into the codebase's Address-keyed maps; the real V4 identity is
///   the `PoolKey` (currency0/1, fee, tick_spacing, hooks) carried alongside.
/// - Swaps go through the singleton `PoolManager.swap` inside an unlock(),
///   which our ArbitrageRouter already supports (`_execV4Swap`).
///
/// The marginal-price math (`compute_delta`) and the local quote (`quote_swap`)
/// are identical to V3 — concentrated liquidity over a single active range.
#[derive(Debug, Clone)]
pub struct UniswapV4Pool {
    pub chain: Chain,
    /// Synthetic Address derived from `pool_id` (for codebase keying/dedup).
    pub id: Address,
    /// The real V4 PoolId (keccak256 of the PoolKey).
    pub pool_id: B256,
    pub tokens: [Address; 2],
    pub token0_decimals: u8,
    pub token1_decimals: u8,
    pub sqrt_price_x96: U256,
    pub liquidity: u128,
    pub tick: i32,
    pub fee_ppm: u32,
    /// V4 PoolKey component — needed to reconstruct the key for swap/quote.
    pub tick_spacing: i32,
    /// V4 PoolKey component — the hooks contract (address(0) = no hooks).
    pub hooks: Address,
    pub stale: bool,
}

impl UniswapV4Pool {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        chain: Chain,
        pool_id: B256,
        token0: Address,
        token1: Address,
        token0_decimals: u8,
        token1_decimals: u8,
        sqrt_price_x96: U256,
        liquidity: u128,
        tick: i32,
        fee_ppm: u32,
        tick_spacing: i32,
        hooks: Address,
    ) -> Self {
        // Synthesize an Address id from the first 20 bytes of the pool_id.
        let id = Address::from_slice(&pool_id.as_slice()[0..20]);
        Self {
            chain,
            id,
            pool_id,
            tokens: [token0, token1],
            token0_decimals,
            token1_decimals,
            sqrt_price_x96,
            liquidity,
            tick,
            fee_ppm,
            tick_spacing,
            hooks,
            stale: false,
        }
    }

    /// Whether this pool's hook can override the swap delta — in which case the
    /// V3-style concentrated-liquidity math in `quote_swap`/`compute_delta` is
    /// INVALID (the hook may implement an arbitrary curve, e.g. a CSMM).
    ///
    /// V4 encodes hook permissions in the low bits of the hook address:
    ///   BEFORE_SWAP_RETURNS_DELTA = 1<<3, AFTER_SWAP_RETURNS_DELTA = 1<<2.
    /// If either is set, only the on-chain V4 Quoter (which runs the hook) gives
    /// a correct quote; our closed-form math must not be trusted for the solver.
    pub fn has_custom_swap_math(&self) -> bool {
        if self.hooks == Address::ZERO {
            return false;
        }
        let last_byte = self.hooks.as_slice()[19];
        (last_byte & 0x0C) != 0
    }

    /// Refresh sqrtPrice/tick/liquidity via the V4 StateView contract.
    /// Best-effort: if StateView isn't configured for the chain or the call
    /// fails, the cached state is kept (WS Swap events also keep it fresh).
    pub async fn refresh<P: Provider>(&mut self, provider: &P) -> Result<(), ArlandaError> {
        let Some(sv) = crate::constants::uniswap_v4_state_view(self.chain) else {
            return Ok(());
        };
        let view = IStateView::new(sv, provider);
        if let Ok(slot0) = view.getSlot0(self.pool_id).call().await {
            self.sqrt_price_x96 = U256::from(slot0.sqrtPriceX96);
            self.tick = slot0.tick.as_i32();
        }
        if let Ok(liq) = view.getLiquidity(self.pool_id).call().await {
            self.liquidity = liq;
        }
        self.stale = false;
        Ok(())
    }

    /// Token balance held by this pool, derived from concentrated-liquidity
    /// reserves (same as V3 — V4 has no per-pool token balance to query).
    pub async fn balance_of<P: Provider>(&self, _provider: &P, token: Address) -> Result<U256, ArlandaError> {
        let (r0, r1) = self.reserves();
        if token == self.tokens[0] { Ok(r0) }
        else if token == self.tokens[1] { Ok(r1) }
        else { Err(ArlandaError::UnsupportedPair(token, Address::ZERO)) }
    }

    /// Accurate quote via the V4 Quoter contract. Falls back to the in-memory
    /// approximation if the on-chain call fails.
    pub async fn eth_call_quote<P: Provider>(
        &self,
        provider: &P,
        token_in: Address,
        token_out: Address,
        amount_in: U256,
    ) -> Result<QuoteResponse, ArlandaError> {
        let zero_for_one = token_in == self.tokens[0];
        let exact_amount: u128 = if amount_in > U256::from(u128::MAX) {
            u128::MAX
        } else {
            amount_in.try_into().unwrap_or(u128::MAX)
        };
        let params = IV4Quoter::QuoteExactSingleParams {
            poolKey: IV4Quoter::PoolKey {
                currency0: self.tokens[0],
                currency1: self.tokens[1],
                fee: alloy::primitives::Uint::<24, 1>::from(self.fee_ppm),
                tickSpacing: alloy::primitives::Signed::<24, 1>::try_from(self.tick_spacing)
                    .unwrap_or(alloy::primitives::Signed::<24, 1>::ZERO),
                hooks: self.hooks,
            },
            zeroForOne: zero_for_one,
            exactAmount: exact_amount,
            hookData: alloy::primitives::Bytes::new(),
        };

        let quoter_addr = crate::constants::uniswap_v4_quoter(self.chain);
        let quoter = match quoter_addr {
            Some(a) => IV4Quoter::new(a, provider),
            None => return self.quote_swap(token_in, token_out, amount_in),
        };
        match quoter.quoteExactInputSingle(params).call().await {
            Ok(ret) => Ok(QuoteResponse {
                amount_out: ret.amountOut,
                fee: U256::ZERO,
                price_impact_bps: 0,
            }),
            Err(e) => {
                // A Quoter revert is on-chain TRUTH that this swap is non-viable
                // — almost always `NotEnoughLiquidity` (the single active range
                // can't absorb amount_in, or the direction is one-sided). Do NOT
                // fall back to `quote_swap`: its single-range closed form assumes
                // unbounded liquidity and returns an optimistic amount, which then
                // poisons the "trusted on-chain" cycle filter and gets executed,
                // reverting (STF / NotEnoughLiquidity) on real funds. Propagate the
                // error so the cycle is filtered out instead.
                Err(ArlandaError::RpcError(format!(
                    "V4 Quoter reverted for pool {:?} ({:?}→{:?}, amount_in={}): {}",
                    self.pool_id, token_in, token_out, amount_in, e
                )))
            }
        }
    }
}

impl Pool for UniswapV4Pool {
    fn tokens(&self) -> &[Address] { &self.tokens }

    fn quote_swap(&self, token_in: Address, _token_out: Address, amount_in: U256) -> Result<QuoteResponse, ArlandaError> {
        // Identical concentrated-liquidity math to V3 (single active range).
        let sqrt_p = crate::pool::u256_to_f64(self.sqrt_price_x96) / (2.0f64.powi(96));
        let liq = self.liquidity as f64;
        if liq <= 0.0 || sqrt_p <= 0.0 {
            return Ok(QuoteResponse { amount_out: U256::ZERO, fee: U256::ZERO, price_impact_bps: 0 });
        }
        let amount_in_f = crate::pool::u256_to_f64(amount_in);
        let fee_factor = 1.0 - (self.fee_ppm as f64 / 1_000_000.0);
        let amount_in_after_fee = amount_in_f * fee_factor;

        let amount_out_f = if token_in == self.tokens[0] {
            let p = sqrt_p * sqrt_p;
            let denom = liq + sqrt_p * amount_in_after_fee;
            if denom <= 0.0 { 0.0 } else { p * liq * amount_in_after_fee / denom }
        } else {
            let p = sqrt_p * sqrt_p;
            let denom = liq * p - sqrt_p * amount_in_after_fee;
            if denom <= 0.0 { 0.0 } else { liq * amount_in_after_fee / denom }
        };

        let amount_out = if amount_out_f.is_finite() && amount_out_f > 0.0 {
            U256::from(amount_out_f as u128)
        } else {
            U256::ZERO
        };
        Ok(QuoteResponse { amount_out, fee: U256::ZERO, price_impact_bps: 0 })
    }

    fn supports_pair(&self, token_in: Address, token_out: Address) -> bool {
        (token_in == self.tokens[0] && token_out == self.tokens[1])
            || (token_in == self.tokens[1] && token_out == self.tokens[0])
    }

    fn metadata(&self) -> PoolMetadata {
        PoolMetadata {
            id: self.id,
            dex_type: DexType::UniswapV4,
            tokens: [self.tokens[0], self.tokens[1]],
            token0_decimals: self.token0_decimals,
            token1_decimals: self.token1_decimals,
            fee_ppm: self.fee_ppm,
        }
    }

    fn pool_type(&self) -> PoolType { PoolType::AMM }
    fn is_stale(&self) -> bool { self.stale }

    fn reserves(&self) -> (U256, U256) {
        if self.liquidity == 0 || self.sqrt_price_x96 == U256::ZERO {
            return (U256::ZERO, U256::ZERO);
        }
        let liq = U256::from(self.liquidity);
        let two_96 = U256::from(1) << 96;
        let x = liq * two_96 / self.sqrt_price_x96;
        let y = liq * self.sqrt_price_x96 / two_96;
        (x, y)
    }

    fn compute_delta(&self, p0: f64, p1: f64) -> (f64, f64) {
        if !p0.is_finite() || !p1.is_finite() || p1 <= 0.0 { return (0.0, 0.0); }
        let target_price = (p0 / p1) * 10.0f64.powi(self.token1_decimals as i32 - self.token0_decimals as i32);
        if !target_price.is_finite() || target_price <= 0.0 { return (0.0, 0.0); }
        let current_sqrt_p = crate::pool::u256_to_f64(self.sqrt_price_x96) / (2.0f64.powi(96));
        let liq = self.liquidity as f64;
        if liq == 0.0 || current_sqrt_p == 0.0 { return (0.0, 0.0); }

        let target_sqrt_p = target_price.sqrt();
        let delta_x = liq * (1.0 / target_sqrt_p - 1.0 / current_sqrt_p);
        let delta_y = liq * (target_sqrt_p - current_sqrt_p);
        (delta_x, delta_y)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::primitives::address;

    fn mk(hooks: Address) -> UniswapV4Pool {
        UniswapV4Pool::new(
            Chain::Ethereum, B256::ZERO,
            address!("0000000000000000000000000000000000000001"),
            address!("0000000000000000000000000000000000000002"),
            18, 18, U256::ZERO, 0, 0, 3000, 60, hooks,
        )
    }

    #[test]
    fn test_hook_custom_math_detection() {
        // No hooks → pure V3 math, safe.
        assert!(!mk(Address::ZERO).has_custom_swap_math());

        // Hook with BEFORE_SWAP_RETURNS_DELTA (bit 3 = 0x8) → custom math.
        assert!(mk(address!("0000000000000000000000000000000000000008")).has_custom_swap_math());

        // Hook with AFTER_SWAP_RETURNS_DELTA (bit 2 = 0x4) → custom math.
        assert!(mk(address!("0000000000000000000000000000000000000004")).has_custom_swap_math());

        // Hook with both return-delta flags (0xC) → custom math.
        assert!(mk(address!("000000000000000000000000000000000000000c")).has_custom_swap_math());

        // Hook with BEFORE_SWAP only (bit 7 = 0x80, no return-delta) → V3 math
        // still valid (hook observes / sets dynamic fee but can't override delta).
        assert!(!mk(address!("0000000000000000000000000000000000000080")).has_custom_swap_math());

        // Hook with AFTER_SWAP (0x40) but no return-delta → safe.
        assert!(!mk(address!("0000000000000000000000000000000000000040")).has_custom_swap_math());
    }
}
