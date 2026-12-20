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

    /// PoolManager raw storage reader — batch-read many slots in one call.
    #[sol(rpc)]
    interface IExtsloadV4 {
        function extsload(bytes32[] calldata slots) external view returns (bytes32[] memory);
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
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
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
    /// Fee used for the in-memory swap MATH (a real ppm value, e.g. 3000). For
    /// dynamic-fee pools this is the *current displayed* fee, not the key fee.
    pub fee_ppm: u32,
    /// The actual `PoolKey.fee` — what hashes to `pool_id` and must be sent to
    /// the PoolManager/Quoter. Equals `fee_ppm` for static pools, or the dynamic
    /// sentinel `0x800000` for dynamic-fee pools (whose real fee the hook sets
    /// at swap time). Using `fee_ppm` here produces a wrong poolId for dynamic
    /// pools → PoolNotInitialized.
    pub pool_key_fee: u32,
    /// V4 PoolKey component — needed to reconstruct the key for swap/quote.
    pub tick_spacing: i32,
    /// V4 PoolKey component — the hooks contract (address(0) = no hooks).
    pub hooks: Address,
    pub stale: bool,
}

/// V4 dynamic-fee sentinel (`LPFeeLibrary.DYNAMIC_FEE_FLAG`). A PoolKey with
/// this fee defers the actual fee to the hook at swap time.
pub const DYNAMIC_FEE_FLAG: u32 = 0x800000;

/// Compute a V4 PoolId = keccak256(abi.encode(PoolKey)). PoolKey is the static
/// tuple (currency0, currency1, uint24 fee, int24 tickSpacing, address hooks),
/// each field left-/sign-extended to a 32-byte word.
pub fn compute_pool_id(c0: Address, c1: Address, fee: u32, tick_spacing: i32, hooks: Address) -> B256 {
    let mut buf = [0u8; 160];
    buf[12..32].copy_from_slice(c0.as_slice());
    buf[44..64].copy_from_slice(c1.as_slice());
    // uint24 fee, right-aligned in word [64..96].
    buf[93..96].copy_from_slice(&fee.to_be_bytes()[1..4]);
    // int24 tickSpacing, sign-extended into word [96..128].
    if tick_spacing < 0 {
        for b in buf[96..128].iter_mut() { *b = 0xff; }
    }
    buf[125..128].copy_from_slice(&tick_spacing.to_be_bytes()[1..4]);
    // address hooks, right-aligned in word [128..160].
    buf[140..160].copy_from_slice(hooks.as_slice());
    alloy::primitives::keccak256(buf)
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
        // Determine the real PoolKey.fee. The subgraph's feeTier is the *current
        // displayed* fee; for dynamic-fee pools the key actually carries the
        // 0x800000 sentinel. Recompute the poolId both ways and keep whichever
        // reproduces the authoritative subgraph pool_id.
        let (pool_key_fee, math_fee) = if compute_pool_id(token0, token1, fee_ppm, tick_spacing, hooks) == pool_id {
            (fee_ppm, fee_ppm)
        } else if compute_pool_id(token0, token1, DYNAMIC_FEE_FLAG, tick_spacing, hooks) == pool_id {
            // Dynamic pool: sentinel is the key fee; use the displayed fee for
            // math (or a sane default if the subgraph gave us the sentinel).
            let m = if fee_ppm == DYNAMIC_FEE_FLAG { 3000 } else { fee_ppm };
            (DYNAMIC_FEE_FLAG, m)
        } else {
            // Can't reconcile (e.g. native-ETH currency ordering); fall back to
            // the subgraph fee. A wrong key fee will be filtered by the Quoter.
            (fee_ppm, fee_ppm)
        };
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
            fee_ppm: math_fee,
            pool_key_fee,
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
            // slot0.lpFee is the CURRENT effective fee (for dynamic pools the
            // hook may have set it). Use it for the swap math; the key fee
            // (pool_key_fee) is unaffected and still identifies the pool.
            let lp_fee: u32 = slot0.lpFee.to();
            if lp_fee > 0 && lp_fee != DYNAMIC_FEE_FLAG {
                self.fee_ppm = lp_fee;
            }
        }
        if let Ok(liq) = view.getLiquidity(self.pool_id).call().await {
            self.liquidity = liq;
        }
        self.stale = false;
        Ok(())
    }

    /// Batch-refresh many V4 pools in a few `PoolManager.extsload(bytes32[])` calls
    /// instead of 2 StateView reads per pool — collapses ~2N serial RPCs (slow on
    /// V4-heavy chains, e.g. ~2.5k pools on Optimism) into N/chunk batched calls.
    ///
    /// Reads each pool's slot0 (base) + liquidity (base+3) from the PoolManager,
    /// where `base = keccak256(poolId ++ uint256(6))` (StateLibrary POOLS_SLOT=6),
    /// then unpacks Slot0 = `lpFee[24]|protocolFee[24]|tick[24]|sqrtPriceX96[160]`.
    /// Verified on-chain to reproduce getSlot0/getLiquidity exactly.
    pub async fn refresh_many_extsload<P: Provider>(
        provider: &P,
        pool_manager: Address,
        pools: &mut [&mut UniswapV4Pool],
    ) -> Result<(), ArlandaError> {
        use alloy::primitives::keccak256;
        if pools.is_empty() {
            return Ok(());
        }
        // 2 slots per pool: [slot0, liquidity] interleaved.
        let slot6 = U256::from(6u64).to_be_bytes::<32>();
        let mut slots: Vec<B256> = Vec::with_capacity(pools.len() * 2);
        for p in pools.iter() {
            let mut buf = [0u8; 64];
            buf[..32].copy_from_slice(p.pool_id.as_slice());
            buf[32..].copy_from_slice(&slot6);
            let base = U256::from_be_bytes(keccak256(buf).0);
            slots.push(B256::from(base.to_be_bytes::<32>()));                       // slot0
            slots.push(B256::from((base + U256::from(3u64)).to_be_bytes::<32>()));  // liquidity
        }

        let chunk_slots: usize = std::env::var("V4_EXTSLOAD_CHUNK").ok()
            .and_then(|s| s.parse::<usize>().ok()).filter(|&n| n > 0).unwrap_or(400);
        let ext = IExtsloadV4::new(pool_manager, provider);
        let mut values: Vec<B256> = Vec::with_capacity(slots.len());
        for chunk in slots.chunks(chunk_slots) {
            let got = ext.extsload(chunk.to_vec()).call().await
                .map_err(|e| ArlandaError::RpcError(format!("V4 extsload batch: {e}")))?;
            values.extend(got);
        }
        if values.len() != slots.len() {
            return Err(ArlandaError::RpcError("V4 extsload: short response".into()));
        }

        let mask160 = (U256::from(1u64) << 160usize) - U256::from(1u64);
        for (i, p) in pools.iter_mut().enumerate() {
            let s0 = U256::from_be_bytes(values[i * 2].0);
            let liq = U256::from_be_bytes(values[i * 2 + 1].0);
            p.sqrt_price_x96 = s0 & mask160;
            // Slot0 = lpFee[24] | protocolFee[24] | tick[24] | sqrtPriceX96[160].
            // tick = bits[160..184], int24 sign-extended.
            let tick_raw = (((s0 >> 160usize) & U256::from(0xFFFFFFu64)).as_limbs()[0]) as i64;
            p.tick = if tick_raw >= 0x800000 { (tick_raw - 0x100_0000) as i32 } else { tick_raw as i32 };
            // lpFee = bits[208..232]; keep as the swap-math fee unless dynamic.
            let lp_fee = (((s0 >> 208usize) & U256::from(0xFFFFFFu64)).as_limbs()[0]) as u32;
            if lp_fee > 0 && lp_fee != DYNAMIC_FEE_FLAG {
                p.fee_ppm = lp_fee;
            }
            // liquidity is a uint128 in the low 128 bits.
            let limbs = liq.as_limbs();
            p.liquidity = (limbs[0] as u128) | ((limbs[1] as u128) << 64);
            p.stale = false;
        }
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

    /// ABI calldata for the V4 Quoter's `quoteExactInputSingle` (exact swap of
    /// `amount_in` of `token_in`). Used to run the quote locally via revm — the
    /// only way to get a HOOKED pool's true spot (the sqrtPrice approximation
    /// ignores the hook's effect on the swap).
    pub fn quote_calldata(&self, token_in: Address, amount_in: U256) -> Vec<u8> {
        use alloy::sol_types::SolCall;
        let zero_for_one = token_in == self.tokens[0];
        let exact_amount: u128 = amount_in.try_into().unwrap_or(u128::MAX);
        let params = IV4Quoter::QuoteExactSingleParams {
            poolKey: IV4Quoter::PoolKey {
                currency0: self.tokens[0],
                currency1: self.tokens[1],
                fee: alloy::primitives::Uint::<24, 1>::from(self.pool_key_fee),
                tickSpacing: alloy::primitives::Signed::<24, 1>::try_from(self.tick_spacing)
                    .unwrap_or(alloy::primitives::Signed::<24, 1>::ZERO),
                hooks: self.hooks,
            },
            zeroForOne: zero_for_one,
            exactAmount: exact_amount,
            hookData: alloy::primitives::Bytes::new(),
        };
        IV4Quoter::quoteExactInputSingleCall { params }.abi_encode()
    }

    /// Decode the `amountOut` from a `quoteExactInputSingle` return.
    pub fn decode_quote_output(bytes: &[u8]) -> Option<U256> {
        use alloy::sol_types::SolCall;
        IV4Quoter::quoteExactInputSingleCall::abi_decode_returns(bytes).ok().map(|r| r.amountOut)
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
                fee: alloy::primitives::Uint::<24, 1>::from(self.pool_key_fee),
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
    fn tokens(&self) -> Vec<crate::token_id::TokenId> { self.tokens.iter().map(|t| crate::token_id::TokenId::evm(*t)).collect() }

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

    // Real Sepolia USDC/WETH pools (verified on-chain via StateView.getSlot0).
    const USDC: Address = address!("1c7d4b196cb0c7b01d743fbc6116a902379c7238");
    const WETH: Address = address!("fff9976782d46cc05630d1f6ebab18b2324d6b14");

    #[test]
    fn test_compute_pool_id_matches_onchain() {
        use alloy::primitives::b256;
        // Static fee=3000 pool.
        assert_eq!(
            compute_pool_id(USDC, WETH, 3000, 120, address!("de28c71c1275e8e4a0bf14025e9746cfa0fcd0c0")),
            b256!("1e4b619a38116e30191161fe61a7674468769f475b5cecba691e083d3a855861"),
        );
        // Dynamic-fee pool: key fee is the 0x800000 sentinel, NOT the displayed
        // feeTier (3600). Reconstructing with 3600 gives a different (phantom) id.
        let hook = address!("9e429573b5ba36bbd687867031d99a0f4ac350c0");
        let real = b256!("e03f35dc34de0ed2a50e82e790a8ed1bbb77012cfd3d84ec3ea5b6bfcb1e1d60");
        assert_eq!(compute_pool_id(USDC, WETH, DYNAMIC_FEE_FLAG, 120, hook), real);
        assert_ne!(compute_pool_id(USDC, WETH, 3600, 120, hook), real);
    }

    #[test]
    fn test_new_detects_dynamic_fee_key() {
        use alloy::primitives::b256;
        // Discovery passes the subgraph's displayed feeTier (3600) as fee_ppm.
        // new() must recover the real key fee (0x800000) from the pool_id.
        let dynamic = UniswapV4Pool::new(
            Chain::Sepolia,
            b256!("e03f35dc34de0ed2a50e82e790a8ed1bbb77012cfd3d84ec3ea5b6bfcb1e1d60"),
            USDC, WETH, 6, 18, U256::from(1u64), 0, 0,
            3600, 120, address!("9e429573b5ba36bbd687867031d99a0f4ac350c0"),
        );
        assert_eq!(dynamic.pool_key_fee, DYNAMIC_FEE_FLAG, "key fee must be the sentinel");
        assert_eq!(dynamic.fee_ppm, 3600, "math fee keeps the displayed value");

        // Static pool: key fee == math fee == feeTier.
        let static_pool = UniswapV4Pool::new(
            Chain::Sepolia,
            b256!("1e4b619a38116e30191161fe61a7674468769f475b5cecba691e083d3a855861"),
            USDC, WETH, 6, 18, U256::from(1u64), 0, 0,
            3000, 120, address!("de28c71c1275e8e4a0bf14025e9746cfa0fcd0c0"),
        );
        assert_eq!(static_pool.pool_key_fee, 3000);
        assert_eq!(static_pool.fee_ppm, 3000);
    }
}
