//! iZiSwap (iZUMi) — a Discretized-Liquidity AMM (DL-AMM) on ZKsync Era.
//!
//! iZiSwap concentrates liquidity at discrete *points* (its analogue of V3 ticks)
//! and tracks a `sqrtPrice_96` + `liquidity` exactly like Uniswap V3 around the
//! current price. So for the loop-solver's **linearized** edge weight we reuse the
//! V3 virtual-reserve / `compute_delta` math verbatim (same encoding: price =
//! tokenY/tokenX, `sqrtPrice_96 = sqrt(price)·2^96`). The **exact** amount-out for
//! on-chain validation comes from iZiSwap's own Quoter via `eth_call` — its
//! `swapX2Y` / `swapY2X` run the swap internally and return the result (declared
//! non-`view`, but `eth_call` reads the return without mutating state), so we never
//! reimplement the point-crossing math (which would risk false signals).
//!
//! Token orientation: `tokens[0]` is **tokenX** (the lower address) and `tokens[1]`
//! is **tokenY** — iZiSwap requires `tokenX < tokenY`. The discovery sorts them.

use alloy::primitives::{Address, U256};
use alloy::sol;
use alloy::providers::Provider;
use crate::engine::Chain;
use crate::pool::{Pool, PoolMetadata, DexType, PoolType, QuoteResponse};
use crate::errors::ArlandaError;

sol! {
    #[sol(rpc)]
    interface IIziSwapPool {
        function state() external view returns (
            uint160 sqrtPrice_96,
            int24 currentPoint,
            uint16 observationCurrentIndex,
            uint16 observationQueueLen,
            uint16 observationNextQueueLen,
            bool locked,
            uint128 liquidity,
            uint128 liquidityX
        );
    }

    /// iZiSwap periphery Quoter. `swapX2Y`/`swapY2X` are NOT view (they run the
    /// swap internally and revert, with the Quoter catching the revert to return
    /// the amount), but `eth_call` returns the values without state mutation —
    /// exactly like Uniswap's QuoterV2. `lowPt`/`highPt` bound the price points
    /// crossed; we pass the extreme valid points (≈ no limit).
    #[sol(rpc)]
    interface IIziSwapQuoter {
        function swapX2Y(address tokenX, address tokenY, uint24 fee, uint128 amount, int24 lowPt)
            external returns (uint256 amountY, int24 finalPoint);
        function swapY2X(address tokenX, address tokenY, uint24 fee, uint128 amount, int24 highPt)
            external returns (uint256 amountX, int24 finalPoint);
    }
}

/// iZiSwap valid point range is roughly [-800000, 800000]; use one inside the
/// bound as an effective "no price limit" stop for the quoter swap.
const IZI_LOW_PT: i32 = -799_999;
const IZI_HIGH_PT: i32 = 799_999;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct IziSwapPool {
    pub chain: Chain,
    pub id: Address,
    /// `tokens[0]` = tokenX (lower address), `tokens[1]` = tokenY.
    pub tokens: [Address; 2],
    pub token0_decimals: u8,
    pub token1_decimals: u8,
    pub sqrt_price_x96: U256,
    pub liquidity: u128,
    pub tick: i32,
    /// Fee in 1e6 units (iZiSwap uses the same scale as V3: 400/2000/3000/10000).
    pub fee_ppm: u32,
    pub stale: bool,
    /// iZiSwap Quoter address (no-limit variant) for on-chain exact quotes.
    pub quoter: Address,
}

impl IziSwapPool {
    #[allow(clippy::too_many_arguments)] // pool constructor needs all fields; a builder would add indirection without clarity gain
    pub fn new(
        chain: Chain,
        id: Address,
        token_x: Address,
        token_y: Address,
        token_x_decimals: u8,
        token_y_decimals: u8,
        sqrt_price_x96: U256,
        liquidity: u128,
        tick: i32,
        fee_ppm: u32,
        quoter: Address,
    ) -> Self {
        Self {
            chain,
            id,
            tokens: [token_x, token_y],
            token0_decimals: token_x_decimals,
            token1_decimals: token_y_decimals,
            sqrt_price_x96,
            liquidity,
            tick,
            fee_ppm,
            stale: false,
            quoter,
        }
    }

    pub async fn refresh_many<P: Provider + Clone + 'static>(provider: &P, pools: &mut [&mut Self]) -> Result<(), ArlandaError> {
        if pools.is_empty() {
            return Ok(());
        }
        const BATCH_SIZE: usize = 100;
        for chunk in pools.chunks_mut(BATCH_SIZE) {
            // Tolerant aggregate: one bad pool must not poison the batch (and a
            // hard error must not propagate up through the enumerator `??`).
            let mut mc = provider.multicall().dynamic();
            for pool in chunk.iter() {
                mc = mc.add_dynamic(IIziSwapPool::new(pool.id, provider).state());
            }
            match mc.try_aggregate(false).await {
                Ok(results) => {
                    for (i, pool) in chunk.iter_mut().enumerate() {
                        match &results[i] {
                            Ok(st) => {
                                pool.sqrt_price_x96 = U256::from(st.sqrtPrice_96);
                                pool.tick = st.currentPoint.as_i32();
                                pool.liquidity = st.liquidity;
                                pool.stale = false;
                            }
                            Err(_) => pool.stale = true,
                        }
                    }
                }
                Err(e) => {
                    for pool in chunk.iter_mut() {
                        pool.stale = true;
                    }
                    tracing::warn!("iZiSwap refresh: batch state() failed: {}", e);
                }
            }
        }
        Ok(())
    }

    pub async fn refresh<P: Provider>(&mut self, provider: &P) -> Result<(), ArlandaError> {
        let pool = IIziSwapPool::new(self.id, provider);
        let st = pool.state().call().await.map_err(|e| ArlandaError::RpcError(e.to_string()))?;
        self.sqrt_price_x96 = U256::from(st.sqrtPrice_96);
        self.tick = st.currentPoint.as_i32();
        self.liquidity = st.liquidity;
        self.stale = false;
        Ok(())
    }

    pub async fn balance_of<P: Provider>(&self, _provider: &P, token: Address) -> Result<U256, ArlandaError> {
        let (r0, r1) = self.reserves();
        if token == self.tokens[0] { Ok(r0) }
        else if token == self.tokens[1] { Ok(r1) }
        else { Err(ArlandaError::UnsupportedPair(token, Address::ZERO)) }
    }

    /// Exact amount-out via the iZiSwap Quoter (`eth_call`). Direction:
    /// in==tokenX → `swapX2Y` (price falls, bound by `lowPt`); in==tokenY →
    /// `swapY2X` (price rises, bound by `highPt`). A revert is on-chain truth that
    /// the swap is non-viable — propagate it (do NOT fall back to the optimistic
    /// in-memory quote, which would poison the trusted cycle filter).
    pub async fn eth_call_quote<P: Provider>(&self, provider: &P, token_in: Address, _token_out: Address, amount_in: U256) -> Result<QuoteResponse, ArlandaError> {
        let amount = u128::try_from(amount_in).unwrap_or(u128::MAX);
        let fee = alloy::primitives::Uint::<24, 1>::from(self.fee_ppm);
        let token_x = self.tokens[0];
        let token_y = self.tokens[1];
        let quoter = IIziSwapQuoter::new(self.quoter, provider);

        let amount_out = if token_in == token_x {
            let low = alloy::primitives::Signed::<24, 1>::try_from(IZI_LOW_PT).unwrap_or_default();
            quoter.swapX2Y(token_x, token_y, fee, amount, low).call().await
                .map(|r| r.amountY)
                .map_err(|e| ArlandaError::RpcError(format!("iZiSwap swapX2Y reverted for pool {:?} (amount_in={}): {}", self.id, amount_in, e)))?
        } else {
            let high = alloy::primitives::Signed::<24, 1>::try_from(IZI_HIGH_PT).unwrap_or_default();
            quoter.swapY2X(token_x, token_y, fee, amount, high).call().await
                .map(|r| r.amountX)
                .map_err(|e| ArlandaError::RpcError(format!("iZiSwap swapY2X reverted for pool {:?} (amount_in={}): {}", self.id, amount_in, e)))?
        };
        Ok(QuoteResponse { amount_out, fee: U256::ZERO, price_impact_bps: 0 })
    }

    /// (Quoter target, calldata) for Multicall3-batched cycle simulation. Both
    /// `swapX2Y`/`swapY2X` return `(uint256 amount, int24 finalPoint)`, so the
    /// first 32-byte word is always `amount_out` — see [`decode_quote_output`].
    pub fn quote_call(&self, token_in: Address, _token_out: Address, amount_in: U256) -> (Address, Vec<u8>) {
        use alloy::sol_types::SolCall;
        let amount = u128::try_from(amount_in).unwrap_or(u128::MAX);
        let fee = alloy::primitives::Uint::<24, 1>::from(self.fee_ppm);
        let token_x = self.tokens[0];
        let token_y = self.tokens[1];
        if token_in == token_x {
            let low = alloy::primitives::Signed::<24, 1>::try_from(IZI_LOW_PT).unwrap_or_default();
            (self.quoter, IIziSwapQuoter::swapX2YCall { tokenX: token_x, tokenY: token_y, fee, amount, lowPt: low }.abi_encode())
        } else {
            let high = alloy::primitives::Signed::<24, 1>::try_from(IZI_HIGH_PT).unwrap_or_default();
            (self.quoter, IIziSwapQuoter::swapY2XCall { tokenX: token_x, tokenY: token_y, fee, amount, highPt: high }.abi_encode())
        }
    }

    /// `amount_out` is the first ABI word of `(uint256 amount, int24 finalPoint)`.
    pub fn decode_quote_output(bytes: &[u8]) -> Option<U256> {
        if bytes.len() >= 32 {
            Some(U256::from_be_slice(&bytes[..32]))
        } else {
            None
        }
    }
}

impl Pool for IziSwapPool {
    fn tokens(&self) -> Vec<crate::token_id::TokenId> { self.tokens.iter().map(|t| crate::token_id::TokenId::evm(*t)).collect() }

    // In-memory V3-equivalent approximation (single active range). Used only for
    // the fast cycle search; the trusted profit gate re-quotes via `eth_call_quote`.
    fn quote_swap(&self, token_in: Address, _token_out: Address, amount_in: U256) -> Result<QuoteResponse, ArlandaError> {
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
        (token_in == self.tokens[0] && token_out == self.tokens[1]) || (token_in == self.tokens[1] && token_out == self.tokens[0])
    }

    fn metadata(&self) -> PoolMetadata {
        PoolMetadata { id: self.id, dex_type: DexType::IziSwap, tokens: [self.tokens[0], self.tokens[1]], token0_decimals: self.token0_decimals, token1_decimals: self.token1_decimals, fee_ppm: self.fee_ppm }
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

    fn sample_pool(fee_ppm: u32) -> IziSwapPool {
        let tx = crate::constants::WETH_ADDRESS;
        let ty = crate::constants::USDC_ADDRESS;
        IziSwapPool::new(
            Chain::Zksync, Address::ZERO, tx, ty, 18, 18,
            U256::from(1) << 96, 1000 * 10u128.pow(18), 0, fee_ppm,
            crate::constants::WETH_ADDRESS, // dummy quoter for the in-memory tests
        )
    }

    #[test]
    fn quote_swap_both_directions_positive() {
        let p = sample_pool(2000);
        let amt = U256::from(10u128.pow(18));
        let a = p.quote_swap(p.tokens[0], p.tokens[1], amt).unwrap();
        let b = p.quote_swap(p.tokens[1], p.tokens[0], amt).unwrap();
        assert!(a.amount_out > U256::ZERO);
        assert!(b.amount_out > U256::ZERO);
        assert!(b.amount_out < amt);
    }

    #[test]
    fn compute_delta_signs() {
        let p = sample_pool(2000);
        let (d0, d1) = p.compute_delta(1.1, 1.0);
        assert!(d0 < 0.0);
        assert!(d1 > 0.0);
    }

    #[test]
    fn supports_pair_both_orderings() {
        let p = sample_pool(400);
        assert!(p.supports_pair(p.tokens[0], p.tokens[1]));
        assert!(p.supports_pair(p.tokens[1], p.tokens[0]));
        assert!(!p.supports_pair(p.tokens[0], Address::ZERO));
    }

    #[test]
    fn decode_quote_reads_first_word() {
        let mut bytes = vec![0u8; 64];
        bytes[31] = 0x2a; // amount = 42 in the first word
        assert_eq!(IziSwapPool::decode_quote_output(&bytes), Some(U256::from(42)));
        assert_eq!(IziSwapPool::decode_quote_output(&[0u8; 16]), None);
    }
}
