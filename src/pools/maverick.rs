//! Maverick V2 — a bin-based AMM on ZKsync Era.
//!
//! Maverick concentrates liquidity in discrete *bins*; its exact swap math (bin
//! traversal, movement modes) is non-trivial, so we never reimplement it. Instead:
//!
//! - **Cycle-finding (linearized edge weight):** approximate the pool as constant
//!   product over its *total* token balances (`tokenA.balanceOf(pool)`,
//!   `tokenB.balanceOf(pool)`) with the pool's fee. This over-states usable depth
//!   (bins away from the active price aren't swappable), but it's only a heuristic
//!   to surface candidate cycles.
//! - **Trusted profit gate (exact amount-out):** call the MaverickV2Quoter's
//!   `calculateSwap` via `eth_call` (it runs the real bin traversal and returns the
//!   exact out; declared non-`view` but `eth_call` reads the return without
//!   mutating state). A revert / zero → the cycle is dropped (fail-safe: no false
//!   positives; a mis-signed `tickLimit` only ever *under*-reports).
//!
//! Orientation: `tokens[0]` = tokenA, `tokens[1]` = tokenB.

use alloy::primitives::{Address, U256};
use alloy::sol;
use alloy::providers::Provider;
use crate::engine::Chain;
use crate::pool::{Pool, PoolMetadata, DexType, PoolType, QuoteResponse};
use crate::errors::ArlandaError;

sol! {
    #[sol(rpc)]
    interface IERC20Bal {
        function balanceOf(address account) external view returns (uint256);
    }

    /// MaverickV2Quoter. `calculateSwap` runs the real swap internally and returns
    /// `(amountIn, amountOut, gasEstimate)` — declared non-`view` but read via
    /// `eth_call` without state mutation. `tokenAIn` picks direction; `exactOutput
    /// = false` for exact-input; `tickLimit` bounds the bins crossed (we pass a
    /// wide bound ≈ no limit).
    #[sol(rpc)]
    interface IMaverickV2Quoter {
        function calculateSwap(
            address pool,
            uint128 amount,
            bool tokenAIn,
            bool exactOutput,
            int32 tickLimit
        ) external returns (uint256 amountIn, uint256 amountOut, uint256 gasEstimate);
    }
}

/// Wide tick bound ≈ "no price limit" for the quoter (Maverick V2 active ticks are
/// far inside int32 range). Direction follows `tokenAIn`.
const MAV_TICK_LIMIT: i32 = 2_000_000;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct MaverickPool {
    pub chain: Chain,
    pub id: Address,
    /// `tokens[0]` = tokenA, `tokens[1]` = tokenB.
    pub tokens: [Address; 2],
    pub token0_decimals: u8,
    pub token1_decimals: u8,
    /// Total pool balances (CP approximation source), refreshed via `balanceOf`.
    pub reserve_a: U256,
    pub reserve_b: U256,
    /// Fee in 1e6 units (Maverick fees are asymmetric per-direction; we store one
    /// representative value for the CP heuristic — the exact quoter is the gate).
    pub fee_ppm: u32,
    pub stale: bool,
    /// MaverickV2Quoter address for on-chain exact quotes.
    pub quoter: Address,
}

impl MaverickPool {
    #[allow(clippy::too_many_arguments)] // pool constructor needs all fields; a builder would add indirection without clarity gain
    pub fn new(
        chain: Chain,
        id: Address,
        token_a: Address,
        token_b: Address,
        token_a_decimals: u8,
        token_b_decimals: u8,
        reserve_a: U256,
        reserve_b: U256,
        fee_ppm: u32,
        quoter: Address,
    ) -> Self {
        Self {
            chain,
            id,
            tokens: [token_a, token_b],
            token0_decimals: token_a_decimals,
            token1_decimals: token_b_decimals,
            reserve_a,
            reserve_b,
            fee_ppm,
            stale: false,
            quoter,
        }
    }

    pub async fn refresh_many<P: Provider + Clone + 'static>(provider: &P, pools: &mut [&mut Self]) -> Result<(), ArlandaError> {
        if pools.is_empty() {
            return Ok(());
        }
        const BATCH_SIZE: usize = 64;
        for chunk in pools.chunks_mut(BATCH_SIZE) {
            // Interleave balanceOf(tokenA, pool) and balanceOf(tokenB, pool).
            let mut mc = provider.multicall().dynamic();
            for pool in chunk.iter() {
                mc = mc.add_dynamic(IERC20Bal::new(pool.tokens[0], provider).balanceOf(pool.id));
                mc = mc.add_dynamic(IERC20Bal::new(pool.tokens[1], provider).balanceOf(pool.id));
            }
            match mc.try_aggregate(false).await {
                Ok(results) => {
                    for (i, pool) in chunk.iter_mut().enumerate() {
                        let ra = results.get(2 * i).and_then(|r| r.as_ref().ok()).copied();
                        let rb = results.get(2 * i + 1).and_then(|r| r.as_ref().ok()).copied();
                        match (ra, rb) {
                            (Some(a), Some(b)) => {
                                pool.reserve_a = a;
                                pool.reserve_b = b;
                                pool.stale = false;
                            }
                            _ => pool.stale = true,
                        }
                    }
                }
                Err(e) => {
                    for pool in chunk.iter_mut() {
                        pool.stale = true;
                    }
                    tracing::warn!("Maverick refresh: batch balanceOf failed: {}", e);
                }
            }
        }
        Ok(())
    }

    pub async fn refresh<P: Provider>(&mut self, provider: &P) -> Result<(), ArlandaError> {
        let a = IERC20Bal::new(self.tokens[0], provider).balanceOf(self.id).call().await
            .map_err(|e| ArlandaError::RpcError(e.to_string()))?;
        let b = IERC20Bal::new(self.tokens[1], provider).balanceOf(self.id).call().await
            .map_err(|e| ArlandaError::RpcError(e.to_string()))?;
        self.reserve_a = a;
        self.reserve_b = b;
        self.stale = false;
        Ok(())
    }

    pub async fn balance_of<P: Provider>(&self, _provider: &P, token: Address) -> Result<U256, ArlandaError> {
        if token == self.tokens[0] { Ok(self.reserve_a) }
        else if token == self.tokens[1] { Ok(self.reserve_b) }
        else { Err(ArlandaError::UnsupportedPair(token, Address::ZERO)) }
    }

    /// Exact amount-out via MaverickV2Quoter.calculateSwap (`eth_call`). A revert
    /// or zero out → propagate as non-viable (do NOT fall back to the CP heuristic).
    pub async fn eth_call_quote<P: Provider>(&self, provider: &P, token_in: Address, _token_out: Address, amount_in: U256) -> Result<QuoteResponse, ArlandaError> {
        let amount = u128::try_from(amount_in).unwrap_or(u128::MAX);
        let token_a_in = token_in == self.tokens[0];
        let tick_limit: i32 = if token_a_in { MAV_TICK_LIMIT } else { -MAV_TICK_LIMIT };
        let quoter = IMaverickV2Quoter::new(self.quoter, provider);
        match quoter.calculateSwap(self.id, amount, token_a_in, false, tick_limit).call().await {
            Ok(r) => Ok(QuoteResponse { amount_out: r.amountOut, fee: U256::ZERO, price_impact_bps: 0 }),
            Err(e) => Err(ArlandaError::RpcError(format!(
                "Maverick calculateSwap reverted for pool {:?} ({:?} in, amount_in={}): {}",
                self.id, token_in, amount_in, e
            ))),
        }
    }

    /// (Quoter target, calldata) for Multicall3-batched simulation. `calculateSwap`
    /// returns `(amountIn, amountOut, gasEstimate)` → `amountOut` is the 2nd word.
    pub fn quote_call(&self, token_in: Address, _token_out: Address, amount_in: U256) -> (Address, Vec<u8>) {
        use alloy::sol_types::SolCall;
        let amount = u128::try_from(amount_in).unwrap_or(u128::MAX);
        let token_a_in = token_in == self.tokens[0];
        let tick_limit: i32 = if token_a_in { MAV_TICK_LIMIT } else { -MAV_TICK_LIMIT };
        (self.quoter, IMaverickV2Quoter::calculateSwapCall {
            pool: self.id,
            amount,
            tokenAIn: token_a_in,
            exactOutput: false,
            tickLimit: tick_limit,
        }.abi_encode())
    }

    /// `amountOut` is the 2nd ABI word of `(amountIn, amountOut, gasEstimate)`.
    pub fn decode_quote_output(bytes: &[u8]) -> Option<U256> {
        if bytes.len() >= 64 {
            Some(U256::from_be_slice(&bytes[32..64]))
        } else {
            None
        }
    }

    /// Constant-product amount-out at fee `fee_ppm` (CP heuristic; the real gate is
    /// `eth_call_quote`).
    fn cp_quote(&self, token_in: Address, amount_in: U256) -> U256 {
        let (r_in, r_out) = if token_in == self.tokens[0] { (self.reserve_a, self.reserve_b) } else { (self.reserve_b, self.reserve_a) };
        if r_in.is_zero() || r_out.is_zero() { return U256::ZERO; }
        let fee_num = U256::from(1_000_000u32.saturating_sub(self.fee_ppm));
        let amount_in_with_fee = match amount_in.checked_mul(fee_num) { Some(v) => v, None => return U256::ZERO };
        let numerator = match amount_in_with_fee.checked_mul(r_out) { Some(v) => v, None => return U256::ZERO };
        let denominator = match r_in.checked_mul(U256::from(1_000_000u32)).and_then(|v| v.checked_add(amount_in_with_fee)) { Some(v) => v, None => return U256::ZERO };
        if denominator.is_zero() { return U256::ZERO; }
        numerator / denominator
    }
}

impl Pool for MaverickPool {
    fn tokens(&self) -> Vec<crate::token_id::TokenId> { self.tokens.iter().map(|t| crate::token_id::TokenId::evm(*t)).collect() }

    fn quote_swap(&self, token_in: Address, token_out: Address, amount_in: U256) -> Result<QuoteResponse, ArlandaError> {
        if !self.supports_pair(token_in, token_out) { return Err(ArlandaError::UnsupportedPair(token_in, token_out)); }
        if self.stale { return Err(ArlandaError::InvalidState("stale".into())); }
        let amount_out = self.cp_quote(token_in, amount_in);
        Ok(QuoteResponse { amount_out, fee: U256::ZERO, price_impact_bps: 0 })
    }

    fn supports_pair(&self, token_in: Address, token_out: Address) -> bool {
        (token_in == self.tokens[0] && token_out == self.tokens[1]) || (token_in == self.tokens[1] && token_out == self.tokens[0])
    }

    fn metadata(&self) -> PoolMetadata {
        PoolMetadata { id: self.id, dex_type: DexType::Maverick, tokens: [self.tokens[0], self.tokens[1]], token0_decimals: self.token0_decimals, token1_decimals: self.token1_decimals, fee_ppm: self.fee_ppm }
    }

    fn pool_type(&self) -> PoolType { PoolType::AMM }
    fn is_stale(&self) -> bool { self.stale }
    fn reserves(&self) -> (U256, U256) { (self.reserve_a, self.reserve_b) }

    fn compute_delta(&self, p0: f64, p1: f64) -> (f64, f64) {
        let r0 = crate::pool::u256_to_f64(self.reserve_a);
        let r1 = crate::pool::u256_to_f64(self.reserve_b);
        if r0 == 0.0 || r1 == 0.0 || !p0.is_finite() || !p1.is_finite() || p1 <= 0.0 { return (0.0, 0.0); }
        let target = (p0 / p1) * 10.0f64.powi(self.token1_decimals as i32 - self.token0_decimals as i32);
        if !target.is_finite() || target <= 0.0 { return (0.0, 0.0); }
        let current = r1 / r0;
        let gamma = 1.0 - (self.fee_ppm as f64 / 1_000_000.0);
        if gamma <= 0.0 { return (0.0, 0.0); }
        if target < gamma * current {
            let next_r0 = (gamma * r0 * r1 / target).sqrt();
            let d0 = (next_r0 - r0) / gamma;
            let d1 = (r0 * r1 / (r0 + gamma * d0)) - r1;
            (d0, d1)
        } else if target > current / gamma {
            let next_r1 = (target * gamma * r0 * r1).sqrt();
            let d1 = (next_r1 - r1) / gamma;
            let d0 = (r0 * r1 / (r1 + gamma * d1)) - r0;
            (d0, d1)
        } else { (0.0, 0.0) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_pool(fee_ppm: u32) -> MaverickPool {
        let a = crate::constants::WETH_ADDRESS;
        let b = crate::constants::USDC_ADDRESS;
        MaverickPool::new(
            Chain::Zksync, Address::ZERO, a, b, 18, 18,
            U256::from(1000) * U256::from(10u128.pow(18)),
            U256::from(1000) * U256::from(10u128.pow(18)),
            fee_ppm,
            crate::constants::WETH_ADDRESS, // dummy quoter for in-memory tests
        )
    }

    #[test]
    fn cp_quote_positive_and_lossy() {
        let p = sample_pool(3000); // 0.3%
        let amt = U256::from(10u128.pow(18));
        let r = p.quote_swap(p.tokens[0], p.tokens[1], amt).unwrap();
        assert!(r.amount_out > U256::ZERO);
        assert!(r.amount_out < amt);
    }

    #[test]
    fn compute_delta_signs() {
        let p = sample_pool(3000);
        let (d0, d1) = p.compute_delta(1.1, 1.0);
        assert!(d0 < 0.0);
        assert!(d1 > 0.0);
    }

    #[test]
    fn decode_quote_reads_second_word() {
        let mut bytes = vec![0u8; 96]; // (amountIn, amountOut, gasEstimate)
        bytes[63] = 0x2a; // amountOut = 42 in the 2nd word
        assert_eq!(MaverickPool::decode_quote_output(&bytes), Some(U256::from(42)));
        assert_eq!(MaverickPool::decode_quote_output(&[0u8; 40]), None);
    }

    #[test]
    fn higher_fee_lowers_output() {
        let lo = sample_pool(1000).quote_swap(crate::constants::WETH_ADDRESS, crate::constants::USDC_ADDRESS, U256::from(10u128.pow(18))).unwrap().amount_out;
        let hi = sample_pool(50_000).quote_swap(crate::constants::WETH_ADDRESS, crate::constants::USDC_ADDRESS, U256::from(10u128.pow(18))).unwrap().amount_out;
        assert!(lo > hi);
    }
}
