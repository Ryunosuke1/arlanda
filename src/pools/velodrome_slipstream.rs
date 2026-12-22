use alloy::primitives::{Address, U256};
use alloy::sol;
use alloy::providers::Provider;
use crate::engine::Chain;
use crate::pool::{Pool, PoolMetadata, DexType, PoolType, QuoteResponse};
use crate::errors::ArlandaError;

sol! {
    #[sol(rpc)]
    interface IVelodromeSlipstreamPool {
        function slot0() external view returns (uint160 sqrtPriceX96, int24 tick, uint16 observationIndex, uint16 observationCardinality, uint16 observationCardinalityNext, bool unlocked);
        function liquidity() external view returns (uint128);
        function token0() external view returns (address);
        function token1() external view returns (address);
        function fee() external view returns (uint24);
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct VelodromeSlipstreamPool {
    pub chain: Chain,
    pub id: Address,
    pub tokens: [Address; 2],
    pub token0_decimals: u8,
    pub token1_decimals: u8,
    pub sqrt_price_x96: U256,
    pub liquidity: u128,
    pub tick: i32,
    pub fee_ppm: u32,
    /// CL tick spacing — Velodrome's CL SwapRouter keys swaps by `tickSpacing`
    /// (not `fee` like Uniswap V3). Needed for the execution leg.
    pub tick_spacing: i32,
    /// Execution-leg SwapRouter for THIS pool's CLFactory. Slipstream runs
    /// several factory generations per chain (Base legacy x3 + Aero, OP
    /// legacy x2), each with its own single-factory SwapRouter, so the
    /// router must be resolved per pool (by factory), never per chain —
    /// a chain-level router silently routes a pool through a sibling
    /// factory's same-pair/tickSpacing pool. `None` = unknown factory /
    /// unverified router: the leg is skipped at encode time (fail closed).
    pub router: Option<Address>,
    pub stale: bool,
}

impl VelodromeSlipstreamPool {
    #[allow(clippy::too_many_arguments)] // pool constructor needs all fields; a builder would add indirection without clarity gain
    pub fn new(chain: Chain, id: Address, token0: Address, token1: Address, token0_decimals: u8, token1_decimals: u8, sqrt_price_x96: U256, liquidity: u128, tick: i32, fee_ppm: u32, tick_spacing: i32) -> Self {
        Self { chain, id, tokens: [token0, token1], token0_decimals, token1_decimals, sqrt_price_x96, liquidity, tick, fee_ppm, tick_spacing, router: None, stale: false }
    }

    /// Attach the execution-leg SwapRouter resolved for this pool's factory.
    pub fn with_router(mut self, router: Option<Address>) -> Self {
        self.router = router;
        self
    }

    pub async fn refresh<P: Provider>(&mut self, provider: &P) -> Result<(), ArlandaError> {
        let pool = IVelodromeSlipstreamPool::new(self.id, provider);
        let slot0 = pool.slot0().call().await.map_err(|e| ArlandaError::RpcError(e.to_string()))?;
        let liq = pool.liquidity().call().await.map_err(|e| ArlandaError::RpcError(e.to_string()))?;
        let fee = pool.fee().call().await.map_err(|e| ArlandaError::RpcError(e.to_string()))?;
        self.sqrt_price_x96 = U256::from(slot0.sqrtPriceX96);
        self.tick = slot0.tick.as_i32();
        self.liquidity = liq;
        self.fee_ppm = fee.to::<u32>();
        self.stale = false;
        Ok(())
    }

    pub async fn refresh_many<P: Provider + Clone>(provider: &P, pools: &mut [&mut Self]) -> Result<(), ArlandaError> {
        if pools.is_empty() { return Ok(()); }
        // Concurrent chunks (see pools::batched_reserves for the Sonic
        // timeout this fixes); a failed chunk marks its pools stale
        // instead of aborting the family refresh.
        use futures::stream::{self, StreamExt};
        const BATCH_SIZE: usize = 64;
        const CONCURRENCY: usize = 8;
        let ids: Vec<Address> = pools.iter().map(|p| p.id).collect();
        let chunks: Vec<(usize, Vec<Address>)> = ids.chunks(BATCH_SIZE)
            .enumerate().map(|(i, c)| (i * BATCH_SIZE, c.to_vec())).collect();
        let results = stream::iter(chunks)
            .map(|(start, chunk)| {
                let provider = provider.clone();
                async move {
                    let res: Result<Vec<(U256, i32, u128, u32)>, ArlandaError> = async {
                        let mut multicall_slot0 = provider.multicall().dynamic();
                        let mut multicall_liq = provider.multicall().dynamic();
                        let mut multicall_fee = provider.multicall().dynamic();
                        for id in &chunk {
                            multicall_slot0 = multicall_slot0.add_dynamic(IVelodromeSlipstreamPool::new(*id, &provider).slot0());
                            multicall_liq = multicall_liq.add_dynamic(IVelodromeSlipstreamPool::new(*id, &provider).liquidity());
                            multicall_fee = multicall_fee.add_dynamic(IVelodromeSlipstreamPool::new(*id, &provider).fee());
                        }
                        let slot0_results = multicall_slot0.aggregate().await.map_err(|e| ArlandaError::RpcError(e.to_string()))?;
                        let liq_results = multicall_liq.aggregate().await.map_err(|e| ArlandaError::RpcError(e.to_string()))?;
                        let fee_results = multicall_fee.aggregate().await.map_err(|e| ArlandaError::RpcError(e.to_string()))?;
                        Ok((0..chunk.len()).map(|i| (
                            U256::from(slot0_results[i].sqrtPriceX96),
                            slot0_results[i].tick.as_i32(),
                            liq_results[i],
                            fee_results[i].to::<u32>(),
                        )).collect())
                    }.await;
                    (start, chunk.len(), res)
                }
            })
            .buffer_unordered(CONCURRENCY)
            .collect::<Vec<_>>()
            .await;
        let mut failed = 0usize;
        for (start, n, res) in results {
            match res {
                Ok(rows) => {
                    for (k, (sqrt_price, tick, liquidity, fee)) in rows.into_iter().enumerate() {
                        let pool = &mut *pools[start + k];
                        pool.sqrt_price_x96 = sqrt_price;
                        pool.tick = tick;
                        pool.liquidity = liquidity;
                        pool.fee_ppm = fee;
                        pool.stale = false;
                    }
                }
                Err(_) => {
                    failed += n;
                    for k in 0..n { pools[start + k].stale = true; }
                }
            }
        }
        if failed > 0 {
            tracing::warn!("Slipstream refresh: {failed} pool(s) marked stale after batch RPC failure");
        }
        Ok(())
    }

    pub async fn balance_of<P: Provider>(&self, _provider: &P, token: Address) -> Result<U256, ArlandaError> {
        let (r0, r1) = self.reserves();
        if token == self.tokens[0] { Ok(r0) }
        else if token == self.tokens[1] { Ok(r1) }
        else { Err(ArlandaError::UnsupportedPair(token, Address::ZERO)) }
    }

    pub async fn eth_call_quote<P: Provider>(&self, _provider: &P, token_in: Address, token_out: Address, amount_in: U256) -> Result<QuoteResponse, ArlandaError> {
        self.quote_swap(token_in, token_out, amount_in)
    }
}

impl Pool for VelodromeSlipstreamPool {
    fn tokens(&self) -> Vec<crate::token_id::TokenId> { self.tokens.iter().map(|t| crate::token_id::TokenId::evm(*t)).collect() }
    fn quote_swap(&self, token_in: Address, _token_out: Address, amount_in: U256) -> Result<QuoteResponse, ArlandaError> {
        let sqrt_p = crate::pool::u256_to_f64(self.sqrt_price_x96) / (2.0f64.powi(96));
        let liq = self.liquidity as f64;
        if liq <= 0.0 || sqrt_p <= 0.0 { return Ok(QuoteResponse { amount_out: U256::ZERO, fee: U256::ZERO, price_impact_bps: 0 }); }
        let amount_in_f = crate::pool::u256_to_f64(amount_in);
        let fee_factor = 1.0 - (self.fee_ppm as f64 / 1000000.0);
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
        let amount_out = if amount_out_f.is_finite() && amount_out_f > 0.0 { U256::from(amount_out_f as u128) } else { U256::ZERO };
        Ok(QuoteResponse { amount_out, fee: U256::ZERO, price_impact_bps: 0 })
    }
    fn supports_pair(&self, token_in: Address, token_out: Address) -> bool { (token_in == self.tokens[0] && token_out == self.tokens[1]) || (token_in == self.tokens[1] && token_out == self.tokens[0]) }
    fn metadata(&self) -> PoolMetadata { PoolMetadata { id: self.id, dex_type: DexType::VelodromeSlipstream, tokens: [self.tokens[0], self.tokens[1]], token0_decimals: self.token0_decimals, token1_decimals: self.token1_decimals, fee_ppm: self.fee_ppm } }
    fn pool_type(&self) -> PoolType { PoolType::AMM }
    fn is_stale(&self) -> bool { self.stale }
    fn reserves(&self) -> (U256, U256) {
        if self.liquidity == 0 || self.sqrt_price_x96 == U256::ZERO { return (U256::ZERO, U256::ZERO); }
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

        // Dead zone: no trade if price difference smaller than fee
        let gamma = (1_000_000 - self.fee_ppm) as f64 / 1_000_000.0;
        let current_price = current_sqrt_p * current_sqrt_p;
        if target_price > gamma * current_price && target_price < current_price / gamma {
            return (0.0, 0.0);
        }

        let target_sqrt_p = target_price.sqrt();
        let delta_x = liq * (1.0 / target_sqrt_p - 1.0 / current_sqrt_p);
        let delta_y = liq * (target_sqrt_p - current_sqrt_p);
        (delta_x, delta_y)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::primitives::{Address, U256};

    fn make_slipstream_pool(fee_ppm: u32, sqrt_price_x96: U256, liquidity: u128) -> VelodromeSlipstreamPool {
        VelodromeSlipstreamPool {
            id: Address::ZERO,
            tokens: [Address::ZERO, Address::ZERO],
            sqrt_price_x96,
            liquidity,
            tick: 0,
            fee_ppm,
            tick_spacing: 100,
            router: None,
            token0_decimals: 18,
            token1_decimals: 18,
            chain: crate::engine::Chain::Ethereum,
            stale: false,
        }
    }

    #[test]
    fn test_compute_delta_dead_zone_below_fee() {
        // 500 ppm fee (0.05%), current price ≈ 1.0
        // sqrt_price_x96 for price=1.0: sqrt(1.0) * 2^96
        let sqrt_p = (2.0f64.powi(96)) as u128;
        let pool = make_slipstream_pool(500, U256::from(sqrt_p), 1_000_000_000_000_000_000u128);
        // Perturb by 0.04% — inside fee band → expect (0.0, 0.0)
        let p0 = 1.0004_f64;
        let p1 = 1.0_f64;
        let (dx, dy) = pool.compute_delta(p0, p1);
        assert_eq!((dx, dy), (0.0, 0.0), "sub-fee perturbation should return zero delta");
    }

    #[test]
    fn test_compute_delta_dead_zone_above_fee() {
        let sqrt_p = (2.0f64.powi(96)) as u128;
        let pool = make_slipstream_pool(500, U256::from(sqrt_p), 1_000_000_000_000_000_000u128);
        // Perturb by 0.06% — outside fee band → expect non-zero delta
        let p0 = 1.0006_f64;
        let p1 = 1.0_f64;
        let (dx, dy) = pool.compute_delta(p0, p1);
        assert!(dx.abs() > 0.0 || dy.abs() > 0.0, "super-fee perturbation should return non-zero delta");
    }

    #[test]
    fn test_velodrome_slipstream_quote() {
        let t0 = Address::repeat_byte(1);
        let t1 = Address::repeat_byte(2);
        let sqrt_p_96 = U256::from(1) << 96;
        let pool = VelodromeSlipstreamPool::new(crate::engine::Chain::Optimism, Address::ZERO, t0, t1, 18, 18, sqrt_p_96, 1000 * 10u128.pow(18), 0, 3000, 60);
        let amount_in = U256::from(10u128.pow(18));
        let res = pool.quote_swap(t0, t1, amount_in).unwrap();
        assert!(res.amount_out > U256::ZERO);
        assert!(res.amount_out < amount_in);
    }
}
