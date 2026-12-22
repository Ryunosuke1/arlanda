use alloy::primitives::{Address, U256};
use alloy::sol;
use alloy::providers::Provider;
use crate::engine::Chain;
use crate::pool::{Pool, PoolMetadata, DexType, PoolType, QuoteResponse};
use crate::errors::ArlandaError;

sol! {
    #[sol(rpc)]
    interface IVelodromeV2Pair {
        function getReserves() external view returns (uint256 reserve0, uint256 reserve1);
        function token0() external view returns (address);
        function token1() external view returns (address);
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct VelodromeV2StablePool {
    pub chain: Chain,
    pub id: Address,
    pub tokens: [Address; 2],
    pub token0_decimals: u8,
    pub token1_decimals: u8,
    pub reserve0: U256,
    pub reserve1: U256,
    pub fee_ppm: u32,
    pub stale: bool,
    /// Execution router for THIS pool's factory (per-pool: a chain can run
    /// several Solidly forks — Sonic Shadow + Equalizer — each with its own
    /// router). `None` = unknown; encoder falls back to the chain-level
    /// Velodrome router or skips the leg (fail closed).
    pub router: Option<Address>,
    /// Factory that created this pool (Velodrome-style Route carries it).
    pub factory: Option<Address>,
    /// Route struct shape: true = Velodrome/Aerodrome `{from,to,stable,
    /// factory}`, false = original Solidly/Ramses `{from,to,stable}`.
    /// The two have different swapExactTokensForTokens selectors.
    pub route_with_factory: bool,
}

impl VelodromeV2StablePool {
    #[allow(clippy::too_many_arguments)] // pool constructor needs all fields; a builder would add indirection without clarity gain
    pub fn new(chain: Chain, id: Address, token0: Address, token1: Address, token0_decimals: u8, token1_decimals: u8, reserve0: U256, reserve1: U256, fee_ppm: u32) -> Self {
        Self { chain, id, tokens: [token0, token1], token0_decimals, token1_decimals, reserve0, reserve1, fee_ppm, stale: false, router: None, factory: None, route_with_factory: false }
    }

    fn f(x: f64, y: f64) -> f64 {
        if x <= 0.0 || y <= 0.0 { return 0.0; }
        x * x * x * y + y * y * y * x
    }

    fn solve_y(x: f64, k: f64) -> f64 {
        if x <= 0.0 || k <= 0.0 { return 0.0; }
        let p = x * x;
        let q = -k / x;
        let half_q = q / 2.0;
        let p_3 = p / 3.0;
        let disc = half_q * half_q + p_3 * p_3 * p_3;
        let sqrt_disc = disc.sqrt();
        let u = (-half_q + sqrt_disc).cbrt();
        let v = (-half_q - sqrt_disc).cbrt();
        u + v
    }

    /// Attach execution routing (router + factory + Route shape) discovered
    /// alongside the pool. See the field docs.
    pub fn with_exec(mut self, router: Option<Address>, factory: Option<Address>, route_with_factory: bool) -> Self {
        self.router = router;
        self.factory = factory;
        self.route_with_factory = route_with_factory;
        self
    }

    pub async fn refresh<P: Provider>(&mut self, provider: &P) -> Result<(), ArlandaError> {
        // Velodrome V2 pools expose no `fee()` getter (the fee lives in the
        // PoolFactory); fee_ppm is set at discovery time. Only reserves refresh.
        let pool = IVelodromeV2Pair::new(self.id, provider);
        let reserves = pool.getReserves().call().await.map_err(|e| ArlandaError::RpcError(e.to_string()))?;
        self.reserve0 = reserves.reserve0;
        self.reserve1 = reserves.reserve1;
        self.stale = false;
        Ok(())
    }

    pub async fn balance_of<P: Provider>(&self, _provider: &P, token: Address) -> Result<U256, ArlandaError> {
        if token == self.tokens[0] { Ok(self.reserve0) }
        else if token == self.tokens[1] { Ok(self.reserve1) }
        else { Err(ArlandaError::UnsupportedPair(token, Address::ZERO)) }
    }

    pub async fn eth_call_quote<P: Provider>(&self, _provider: &P, token_in: Address, token_out: Address, amount_in: U256) -> Result<QuoteResponse, ArlandaError> {
        self.quote_swap(token_in, token_out, amount_in)
    }
}

impl Pool for VelodromeV2StablePool {
    fn tokens(&self) -> Vec<crate::token_id::TokenId> { self.tokens.iter().map(|t| crate::token_id::TokenId::evm(*t)).collect() }
    fn quote_swap(&self, token_in: Address, token_out: Address, amount_in: U256) -> Result<QuoteResponse, ArlandaError> {
        if !self.supports_pair(token_in, token_out) { return Err(ArlandaError::UnsupportedPair(token_in, token_out)); }
        if self.stale { return Err(ArlandaError::InvalidState("stale".into())); }
        let (r_in, r_out) = if token_in == self.tokens[0] {
            (crate::pool::u256_to_f64(self.reserve0), crate::pool::u256_to_f64(self.reserve1))
        } else {
            (crate::pool::u256_to_f64(self.reserve1), crate::pool::u256_to_f64(self.reserve0))
        };
        if r_in <= 0.0 || r_out <= 0.0 { return Err(ArlandaError::InsufficientLiquidity); }
        // Normalize reserves AND the input amount to human units before the
        // invariant: the contract scales each reserve by its own decimals.
        // Raw-reserve math overpays mixed-decimal pairs by ~4x (Base WETH/USDC:
        // 9,571.94 USDC quoted for 2.097 WETH vs 2,238.70 on-chain).
        let (dec_in, dec_out) = if token_in == self.tokens[0] {
            (self.token0_decimals, self.token1_decimals)
        } else {
            (self.token1_decimals, self.token0_decimals)
        };
        let r_in_n = r_in / 10f64.powi(dec_in as i32);
        let r_out_n = r_out / 10f64.powi(dec_out as i32);
        let k = Self::f(r_in_n, r_out_n);
        let amount_in_raw_f = crate::pool::u256_to_f64(amount_in);
        let amount_in_f = amount_in_raw_f / 10f64.powi(dec_in as i32);
        let fee_multiplier = (1_000_000 - self.fee_ppm) as f64 / 1_000_000.0;
        let amount_in_after_fee = amount_in_f * fee_multiplier;
        let next_r_in = r_in_n + amount_in_after_fee;
        let next_r_out = Self::solve_y(next_r_in, k);
        let amount_out_f = (r_out_n - next_r_out) * 10f64.powi(dec_out as i32);
        if amount_out_f <= 0.0 { return Ok(QuoteResponse { amount_out: U256::ZERO, fee: U256::ZERO, price_impact_bps: 0 }); }
        let amount_out = U256::from(amount_out_f as u128);
        let fee = U256::from((amount_in_raw_f * (self.fee_ppm as f64 / 1_000_000.0)) as u128);
        Ok(QuoteResponse { amount_out, fee, price_impact_bps: 0 })
    }

    fn supports_pair(&self, token_in: Address, token_out: Address) -> bool { (token_in == self.tokens[0] && token_out == self.tokens[1]) || (token_in == self.tokens[1] && token_out == self.tokens[0]) }
    fn metadata(&self) -> PoolMetadata { PoolMetadata { id: self.id, dex_type: DexType::VelodromeV2Stable, tokens: [self.tokens[0], self.tokens[1]], token0_decimals: self.token0_decimals, token1_decimals: self.token1_decimals, fee_ppm: self.fee_ppm } }
    fn pool_type(&self) -> PoolType { PoolType::StableSwap }
    fn is_stale(&self) -> bool { self.stale }
    fn reserves(&self) -> (U256, U256) { (self.reserve0, self.reserve1) }

    fn compute_delta(&self, p0: f64, p1: f64) -> (f64, f64) {
        let r0 = crate::pool::u256_to_f64(self.reserve0);
        let r1 = crate::pool::u256_to_f64(self.reserve1);
        if r0 <= 0.0 || r1 <= 0.0 || !p0.is_finite() || !p1.is_finite() || p1 <= 0.0 { return (0.0, 0.0); }
        let target = (p0 / p1) * 10.0f64.powi(self.token1_decimals as i32 - self.token0_decimals as i32);
        if !target.is_finite() || target <= 0.0 { return (0.0, 0.0); }
        let current_p = (3.0 * r0 * r0 * r1 + r1 * r1 * r1) / (r0 * r0 * r0 + 3.0 * r0 * r1 * r1);
        let gamma = (1_000_000 - self.fee_ppm) as f64 / 1_000_000.0;
        let k = Self::f(r0, r1);
        if target < gamma * current_p {
            let p_goal = target / gamma;
            let r_goal = if (p_goal - 1.0).abs() < 1e-12 { 1.0 } else {
                let big_r = ((1.0 + p_goal) / (1.0 - p_goal)).cbrt();
                (big_r - 1.0) / (big_r + 1.0)
            };
            let x_target = (k / (r_goal + r_goal.powi(3))).powf(0.25);
            let d0 = (x_target - r0) / gamma;
            let d1 = Self::solve_y(r0 + gamma * d0, k) - r1;
            (d0, d1)
        } else if target > current_p / gamma {
            let p_goal = target * gamma;
            let r_goal = if (p_goal - 1.0).abs() < 1e-12 { 1.0 } else {
                let big_r = ((1.0 + p_goal) / (1.0 - p_goal)).cbrt();
                (big_r - 1.0) / (big_r + 1.0)
            };
            let x_target = (k / (r_goal + r_goal.powi(3))).powf(0.25);
            let y_target = r_goal * x_target;
            let d1 = (y_target - r1) / gamma;
            let d0 = Self::solve_y(r1 + gamma * d1, k) - r0;
            (d0, d1)
        } else { (0.0, 0.0) }
    }
}

impl VelodromeV2StablePool {
    pub async fn refresh_many<P: Provider + Clone>(provider: &P, pools: &mut [&mut Self]) -> Result<(), ArlandaError> {
        if pools.is_empty() { return Ok(()); }
        // Concurrent 256-pool multicalls (see pools::batched_reserves):
        // sequential 32-pool batches timed out on 20k+-pool Solidly venues
        // (Sonic Shadow+Equalizer). A failed batch marks its pools stale.
        let ids: Vec<Address> = pools.iter().map(|p| p.id).collect();
        let reserves = crate::pools::batched_reserves(provider, &ids, |provider, batch_ids| async move {
            let mut mc = provider.multicall().dynamic();
            for id in &batch_ids {
                mc = mc.add_dynamic(IVelodromeV2Pair::new(*id, &provider).getReserves());
            }
            let res = mc.aggregate().await.map_err(|e| ArlandaError::RpcError(e.to_string()))?;
            Ok(res.into_iter().map(|r| (r.reserve0, r.reserve1)).collect())
        }).await;
        for (pool, r) in pools.iter_mut().zip(reserves) {
            match r {
                Some((r0, r1)) => { pool.reserve0 = r0; pool.reserve1 = r1; pool.stale = false; }
                None => pool.stale = true,
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::Chain;

    #[test]
    fn test_velodrome_v2_stable_quote() {
        let t0 = Address::repeat_byte(1);
        let t1 = Address::repeat_byte(2);
        let pool = VelodromeV2StablePool::new(
            Chain::Optimism, Address::ZERO, t0, t1, 18, 18,
            U256::from(1000) * U256::from(10u128.pow(18)),
            U256::from(1000) * U256::from(10u128.pow(18)),
            200
        );
        let amount_in = U256::from(10u128.pow(18));
        let res = pool.quote_swap(t0, t1, amount_in).unwrap();
        assert!(res.amount_out < amount_in);
        assert!(res.amount_out > U256::from(999) * U256::from(10u128.pow(15)));
    }

    #[test]
    fn test_velodrome_v2_stable_compute_delta() {
        let t0 = Address::repeat_byte(1);
        let t1 = Address::repeat_byte(2);
        let pool = VelodromeV2StablePool::new(
            Chain::Optimism, Address::ZERO, t0, t1, 18, 18,
            U256::from(1000) * U256::from(10u128.pow(18)),
            U256::from(1000) * U256::from(10u128.pow(18)),
            0
        );
        let (d0, d1) = pool.compute_delta(1.1, 1.0);
        assert!(d0 < 0.0);
        assert!(d1 > 0.0);
        let (d0, d1) = pool.compute_delta(0.9, 1.0);
        assert!(d0 > 0.0);
        assert!(d1 < 0.0);
    }
}
