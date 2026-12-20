//! PancakeSwap Infinity CLAMM pools (BSC + Base).
//!
//! Infinity is PancakeSwap's Uniswap-V4-analogue: a singleton `CLPoolManager`
//! (plus a separate `Vault` for custody) holds every CL pool, identified by a
//! `PoolId = keccak256(abi.encode(PoolKey))` where
//! `PoolKey = (currency0, currency1, hooks, poolManager, fee, parameters)`.
//! Differences from Uniswap V4 that matter here:
//! - `parameters` (bytes32) packs the hook-permission bitmap in the low 16
//!   bits and the tick spacing in the next 24 bits
//!   (`tickSpacing = int24(parameters >> 16)`); hook permissions come from
//!   this bitmap, NOT from the hook address.
//! - `fee = 0x800000` is the dynamic-fee sentinel (hook sets the fee); the
//!   live fee is readable from `CLPoolManager.getSlot0(poolId).lpFee`.
//! - Native currency is `address(0)` (currency0 sorts first).
//!
//! Swap math is the same single-active-range CL closed form as V3/V4 for
//! cycle-finding; the trusted gate is the Infinity `CLQuoter.
//! quoteExactInputSingle` via `eth_call` (runs hooks + dynamic fee).
//! Pools whose hook bitmap enables before/afterSwapReturnDelta can override
//! the swap delta — closed-form math is invalid for them, so discovery skips
//! them unless `INFINITY_INCLUDE_HOOKED` is set (mirrors the V4 rule).
//!
//! `tokens` maps native `address(0)` to the chain's wrapped native so the
//! pool joins the WETH/WBNB graph component; `currencies` keeps the raw
//! PoolKey currencies for quoter calldata. Execution is wired WITHOUT the
//! UniversalRouter/Permit2 path: ArbitrageRouter sentinel 21 locks the
//! Vault directly (`vault.lock(data)` → router `lockAcquired` callback,
//! official `IVault`/`ILockCallback`), calls
//! `CLPoolManager.swap(key, {zeroForOne, -amountIn, sqrtLimit}, "")`
//! (selector `0xcd0cc1ce`), then settles the negative delta
//! (`sync`+transfer+`settle()`, native via `settle{value}` after
//! unwrapping) and `take()`s the positive delta (wrapping native out).
//! The Vault — not the CLPoolManager — custodies tokens and tracks deltas.
//!
//! Addresses (official PancakeSwap Infinity deployment, same on BSC + Base;
//! verified on-chain 2026-12-15): CLPoolManager
//! `0xa0FfB9c1…2114058b` (BSC deploy block 47,214,308 by archive getCode
//! binary search), CLQuoter `0xd0737C97…6Df0926`, Vault
//! `0x238a3588…Ad5e6c4`. Live quote check (BSC BNB/CAKE dynamic-fee pool
//! `0x737a7d97…f5afa`): 0.01 BNB → 3.205451497077201980 CAKE,
//! 1 CAKE → 0.003114661632127003 BNB.

use alloy::primitives::{Address, B256, U256};
use alloy::providers::Provider;
use alloy::sol;
use crate::engine::Chain;
use crate::pool::{Pool, PoolMetadata, DexType, PoolType, QuoteResponse};
use crate::errors::ArlandaError;
use crate::pools::uniswap_v4::DYNAMIC_FEE_FLAG;

sol! {
    /// Infinity CLPoolManager state reads, keyed by PoolId.
    #[sol(rpc)]
    interface ICLPoolManager {
        function getSlot0(bytes32 poolId) external view returns (uint160 sqrtPriceX96, int24 tick, uint24 protocolFee, uint24 lpFee);
        function getLiquidity(bytes32 poolId) external view returns (uint128 liquidity);
    }

    /// Infinity CLQuoter. Like V4's Quoter, it runs the swap and reverts to
    /// return the result; call via `eth_call`.
    #[sol(rpc)]
    interface ICLQuoter {
        struct PoolKey {
            address currency0;
            address currency1;
            address hooks;
            address poolManager;
            uint24 fee;
            bytes32 parameters;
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

/// Hook-permission bitmap offsets inside `PoolKey.parameters` (low 16 bits).
pub const HOOKS_BEFORE_SWAP_RETURNS_DELTA_OFFSET: u32 = 10;
pub const HOOKS_AFTER_SWAP_RETURNS_DELTA_OFFSET: u32 = 11;

/// Tick spacing packed in `parameters` bits [16..40] as int24.
pub fn tick_spacing_from_parameters(parameters: B256) -> i32 {
    let v = U256::from_be_bytes(parameters.0);
    let raw = ((v >> 16usize) & U256::from(0xFFFFFFu64)).as_limbs()[0] as i64;
    if raw >= 0x800000 { (raw - 0x100_0000) as i32 } else { raw as i32 }
}

/// Whether the hook bitmap lets the hook override the swap delta.
pub fn parameters_has_custom_swap_math(parameters: B256) -> bool {
    let bitmap = (U256::from_be_bytes(parameters.0) & U256::from(0xFFFFu64)).as_limbs()[0];
    bitmap & ((1u64 << HOOKS_BEFORE_SWAP_RETURNS_DELTA_OFFSET)
        | (1u64 << HOOKS_AFTER_SWAP_RETURNS_DELTA_OFFSET)) != 0
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct PancakeInfinityPool {
    pub chain: Chain,
    /// Synthetic Address from the first 20 bytes of `pool_id` (codebase keying).
    pub id: Address,
    pub pool_id: B256,
    /// Graph tokens: native `address(0)` mapped to wrapped native.
    pub tokens: [Address; 2],
    /// Raw PoolKey currencies (native stays `address(0)`) for quoter calldata.
    pub currencies: [Address; 2],
    pub token0_decimals: u8,
    pub token1_decimals: u8,
    pub sqrt_price_x96: U256,
    pub liquidity: u128,
    pub tick: i32,
    /// Fee for the in-memory math (ppm). For dynamic-fee pools this starts as
    /// a placeholder and is refreshed from `getSlot0().lpFee`.
    pub fee_ppm: u32,
    /// The actual `PoolKey.fee` (may be the `0x800000` dynamic sentinel).
    pub pool_key_fee: u32,
    pub tick_spacing: i32,
    pub hooks: Address,
    pub parameters: B256,
    pub pool_manager: Address,
    pub quoter: Address,
    pub stale: bool,
}

impl PancakeInfinityPool {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        chain: Chain,
        pool_id: B256,
        tokens: [Address; 2],
        currencies: [Address; 2],
        token0_decimals: u8,
        token1_decimals: u8,
        sqrt_price_x96: U256,
        tick: i32,
        pool_key_fee: u32,
        hooks: Address,
        parameters: B256,
        pool_manager: Address,
        quoter: Address,
    ) -> Self {
        let id = Address::from_slice(&pool_id.as_slice()[0..20]);
        // Dynamic-fee pools: placeholder math fee until the first refresh
        // reads the live lpFee from getSlot0.
        let fee_ppm = if pool_key_fee == DYNAMIC_FEE_FLAG { 3000 } else { pool_key_fee };
        Self {
            chain, id, pool_id, tokens, currencies,
            token0_decimals, token1_decimals,
            sqrt_price_x96, liquidity: 0, tick,
            fee_ppm, pool_key_fee,
            tick_spacing: tick_spacing_from_parameters(parameters),
            hooks, parameters, pool_manager, quoter,
            stale: false,
        }
    }

    pub fn has_custom_swap_math(&self) -> bool {
        self.hooks != Address::ZERO && parameters_has_custom_swap_math(self.parameters)
    }

    pub async fn refresh<P: Provider>(&mut self, provider: &P) -> Result<(), ArlandaError> {
        let pm = ICLPoolManager::new(self.pool_manager, provider);
        let slot0 = pm.getSlot0(self.pool_id).call().await
            .map_err(|e| ArlandaError::RpcError(format!("Infinity getSlot0 {:?}: {e}", self.pool_id)))?;
        let liq = pm.getLiquidity(self.pool_id).call().await
            .map_err(|e| ArlandaError::RpcError(format!("Infinity getLiquidity {:?}: {e}", self.pool_id)))?;
        self.sqrt_price_x96 = U256::from(slot0.sqrtPriceX96);
        self.tick = slot0.tick.as_i32();
        let lp_fee: u32 = slot0.lpFee.to();
        if lp_fee > 0 && lp_fee != DYNAMIC_FEE_FLAG {
            self.fee_ppm = lp_fee;
        }
        self.liquidity = liq;
        self.stale = false;
        Ok(())
    }

    /// Batch refresh via Multicall3: getSlot0 + getLiquidity per pool,
    /// tolerant per-pool (a failed read flags that pool stale).
    pub async fn refresh_many<P: Provider + Clone + 'static>(provider: &P, pools: &mut [&mut Self]) -> Result<(), ArlandaError> {
        if pools.is_empty() { return Ok(()); }
        const BATCH: usize = 64;
        for chunk in pools.chunks_mut(BATCH) {
            let mut mc_slot0 = provider.multicall().dynamic();
            let mut mc_liq = provider.multicall().dynamic();
            for pool in chunk.iter() {
                let pm = ICLPoolManager::new(pool.pool_manager, provider);
                mc_slot0 = mc_slot0.add_dynamic(pm.getSlot0(pool.pool_id));
                mc_liq = mc_liq.add_dynamic(pm.getLiquidity(pool.pool_id));
            }
            let (slot0_res, liq_res) = match futures::join!(
                mc_slot0.try_aggregate(false),
                mc_liq.try_aggregate(false),
            ) {
                (Ok(a), Ok(b)) => (a, b),
                _ => {
                    for pool in chunk.iter_mut() { pool.stale = true; }
                    tracing::warn!("Infinity refresh: batch getSlot0/getLiquidity failed for a chunk");
                    continue;
                }
            };
            for (i, pool) in chunk.iter_mut().enumerate() {
                let slot0 = slot0_res.get(i).and_then(|r| r.as_ref().ok());
                let liq = liq_res.get(i).and_then(|r| r.as_ref().ok()).copied();
                match (slot0, liq) {
                    (Some(s), Some(l)) => {
                        pool.sqrt_price_x96 = U256::from(s.sqrtPriceX96);
                        pool.tick = s.tick.as_i32();
                        let lp_fee: u32 = s.lpFee.to();
                        if lp_fee > 0 && lp_fee != DYNAMIC_FEE_FLAG {
                            pool.fee_ppm = lp_fee;
                        }
                        pool.liquidity = l;
                        pool.stale = false;
                    }
                    _ => pool.stale = true,
                }
            }
        }
        Ok(())
    }

    pub async fn balance_of<P: Provider>(&self, _provider: &P, token: Address) -> Result<U256, ArlandaError> {
        let (r0, r1) = self.reserves();
        if token == self.tokens[0] { Ok(r0) }
        else if token == self.tokens[1] { Ok(r1) }
        else { Err(ArlandaError::UnsupportedPair(token, Address::ZERO)) }
    }

    fn quote_params(&self, token_in: Address, amount_in: U256) -> ICLQuoter::QuoteExactSingleParams {
        ICLQuoter::QuoteExactSingleParams {
            poolKey: ICLQuoter::PoolKey {
                currency0: self.currencies[0],
                currency1: self.currencies[1],
                hooks: self.hooks,
                poolManager: self.pool_manager,
                fee: alloy::primitives::Uint::<24, 1>::from(self.pool_key_fee),
                parameters: self.parameters,
            },
            zeroForOne: token_in == self.tokens[0],
            exactAmount: amount_in.try_into().unwrap_or(u128::MAX),
            hookData: alloy::primitives::Bytes::new(),
        }
    }

    /// Exact quote via CLQuoter (`eth_call`). A revert is on-chain truth the
    /// swap is non-viable — propagate, never fall back to the closed form.
    pub async fn eth_call_quote<P: Provider>(&self, provider: &P, token_in: Address, _token_out: Address, amount_in: U256) -> Result<QuoteResponse, ArlandaError> {
        let quoter = ICLQuoter::new(self.quoter, provider);
        match quoter.quoteExactInputSingle(self.quote_params(token_in, amount_in)).call().await {
            Ok(ret) => Ok(QuoteResponse { amount_out: ret.amountOut, fee: U256::ZERO, price_impact_bps: 0 }),
            Err(e) => Err(ArlandaError::RpcError(format!(
                "Infinity CLQuoter reverted for pool {:?} ({:?} in, amount_in={}): {}",
                self.pool_id, token_in, amount_in, e
            ))),
        }
    }

    pub fn quote_call(&self, token_in: Address, _token_out: Address, amount_in: U256) -> (Address, Vec<u8>) {
        use alloy::sol_types::SolCall;
        (self.quoter, ICLQuoter::quoteExactInputSingleCall {
            params: self.quote_params(token_in, amount_in),
        }.abi_encode())
    }

    pub fn decode_quote_output(bytes: &[u8]) -> Option<U256> {
        use alloy::sol_types::SolCall;
        ICLQuoter::quoteExactInputSingleCall::abi_decode_returns(bytes).ok().map(|r| r.amountOut)
    }
}

impl Pool for PancakeInfinityPool {
    fn tokens(&self) -> Vec<crate::token_id::TokenId> { self.tokens.iter().map(|t| crate::token_id::TokenId::evm(*t)).collect() }

    fn quote_swap(&self, token_in: Address, _token_out: Address, amount_in: U256) -> Result<QuoteResponse, ArlandaError> {
        // Same single-active-range CL math as V3/V4/Slipstream.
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
            dex_type: DexType::PancakeInfinity,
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
    use alloy::primitives::{address, b256};

    #[test]
    fn parameters_decode_live_bnb_cake_pool() {
        // Live BSC BNB/CAKE pool (docs example, verified on-chain
        // 2026-12-15): parameters 0x…0a00c2 → tickSpacing 10, bitmap 0xc2
        // (afterInitialize|beforeSwap|afterSwap), no return-delta bits.
        let params = b256!("00000000000000000000000000000000000000000000000000000000000a00c2");
        assert_eq!(tick_spacing_from_parameters(params), 10);
        assert!(!parameters_has_custom_swap_math(params));
        // beforeSwapReturnDelta (bit 10) → custom math.
        let custom = B256::from(U256::from(10u64 << 16 | 1u64 << 10));
        assert!(parameters_has_custom_swap_math(custom));
        assert_eq!(tick_spacing_from_parameters(custom), 10);
    }

    #[test]
    fn dynamic_fee_placeholder_and_quote() {
        let wbnb = address!("bb4CdB9CBd36B01bD1cBaEBF2De08d9173bc095c");
        let cake = address!("0E09FaBB73Bd3Ade0a17ECC321fD13a19e81cE82");
        let mut p = PancakeInfinityPool::new(
            Chain::Bsc,
            b256!("737a7d974a19bafb34c8d74d898188c9b59689b91f291fa6ade69f71fa0f5afa"),
            [wbnb, cake],
            [Address::ZERO, cake],
            18, 18,
            U256::from(1u64) << 96, 0,
            DYNAMIC_FEE_FLAG,
            address!("32C59D556B16DB81DFc32525eFb3CB257f7e493d"),
            b256!("00000000000000000000000000000000000000000000000000000000000a00c2"),
            address!("a0FfB9c1CE1Fe56963B0321B32E7A0302114058b"),
            address!("d0737C9762912dD34c3271197E362Aa736Df0926"),
        );
        assert_eq!(p.pool_key_fee, DYNAMIC_FEE_FLAG);
        assert_eq!(p.fee_ppm, 3000);
        assert_eq!(p.tick_spacing, 10);
        assert!(!p.has_custom_swap_math());
        p.liquidity = 1000 * 10u128.pow(18);
        let out = p.quote_swap(wbnb, cake, U256::from(10u128.pow(18))).unwrap().amount_out;
        assert!(out > U256::ZERO && out < U256::from(10u128.pow(18)));
    }
}
