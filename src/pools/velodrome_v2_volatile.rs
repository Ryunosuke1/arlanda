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
pub struct VelodromeV2VolatilePool {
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

impl VelodromeV2VolatilePool {
    #[allow(clippy::too_many_arguments)] // pool constructor needs all fields; a builder would add indirection without clarity gain
    pub fn new(chain: Chain, id: Address, token0: Address, token1: Address, token0_decimals: u8, token1_decimals: u8, reserve0: U256, reserve1: U256, fee_ppm: u32) -> Self {
        Self { chain, id, tokens: [token0, token1], token0_decimals, token1_decimals, reserve0, reserve1, fee_ppm, stale: false, router: None, factory: None, route_with_factory: false }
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

    pub async fn balance_of<P: Provider>(&self, _provider: &P, token: Address) -> Result<U256, ArlandaError> {
        if token == self.tokens[0] { Ok(self.reserve0) }
        else if token == self.tokens[1] { Ok(self.reserve1) }
        else { Err(ArlandaError::UnsupportedPair(token, Address::ZERO)) }
    }

    pub async fn eth_call_quote<P: Provider>(&self, _provider: &P, token_in: Address, token_out: Address, amount_in: U256) -> Result<QuoteResponse, ArlandaError> {
        self.quote_swap(token_in, token_out, amount_in)
    }
}

impl Pool for VelodromeV2VolatilePool {
    fn tokens(&self) -> Vec<crate::token_id::TokenId> { self.tokens.iter().map(|t| crate::token_id::TokenId::evm(*t)).collect() }
    fn quote_swap(&self, token_in: Address, token_out: Address, amount_in: U256) -> Result<QuoteResponse, ArlandaError> {
        if !self.supports_pair(token_in, token_out) { return Err(ArlandaError::UnsupportedPair(token_in, token_out)); }
        if self.stale { return Err(ArlandaError::InvalidState("stale".into())); }
        let (r_in, r_out) = if token_in == self.tokens[0] { (self.reserve0, self.reserve1) } else { (self.reserve1, self.reserve0) };
        if r_in.is_zero() || r_out.is_zero() { return Err(ArlandaError::InsufficientLiquidity); }
        let fee_multiplier = 1_000_000 - self.fee_ppm;
        let amount_in_with_fee = amount_in.checked_mul(U256::from(fee_multiplier)).ok_or(ArlandaError::InsufficientLiquidity)?;
        let numerator = amount_in_with_fee.checked_mul(r_out).ok_or(ArlandaError::InsufficientLiquidity)?;
        let denominator = r_in.checked_mul(U256::from(1_000_000u32)).and_then(|v| v.checked_add(amount_in_with_fee)).ok_or(ArlandaError::InsufficientLiquidity)?;
        let amount_out = numerator / denominator;
        let fee = amount_in.checked_mul(U256::from(self.fee_ppm)).map(|v| v / U256::from(1_000_000u32)).unwrap_or(U256::ZERO);
        Ok(QuoteResponse { amount_out, fee, price_impact_bps: 0 })
    }

    fn supports_pair(&self, token_in: Address, token_out: Address) -> bool { (token_in == self.tokens[0] && token_out == self.tokens[1]) || (token_in == self.tokens[1] && token_out == self.tokens[0]) }
    fn metadata(&self) -> PoolMetadata { PoolMetadata { id: self.id, dex_type: DexType::VelodromeV2Volatile, tokens: [self.tokens[0], self.tokens[1]], token0_decimals: self.token0_decimals, token1_decimals: self.token1_decimals, fee_ppm: self.fee_ppm } }
    fn pool_type(&self) -> PoolType { PoolType::AMM }
    fn is_stale(&self) -> bool { self.stale }
    fn reserves(&self) -> (U256, U256) { (self.reserve0, self.reserve1) }

    fn compute_delta(&self, p0: f64, p1: f64) -> (f64, f64) {
        let r0 = crate::pool::u256_to_f64(self.reserve0);
        let r1 = crate::pool::u256_to_f64(self.reserve1);
        if r0 == 0.0 || r1 == 0.0 || !p0.is_finite() || !p1.is_finite() || p1 <= 0.0 { return (0.0, 0.0); }
        let target = (p0 / p1) * 10.0f64.powi(self.token1_decimals as i32 - self.token0_decimals as i32);
        if !target.is_finite() || target <= 0.0 { return (0.0, 0.0); }
        let current = r1 / r0;
        let gamma = (1_000_000 - self.fee_ppm) as f64 / 1_000_000.0;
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
    use crate::engine::Chain;

    #[test]
    fn test_velodrome_v2_volatile_fee_ppm() {
        use alloy::primitives::Address;
        let pool = VelodromeV2VolatilePool {
            id: Address::ZERO,
            chain: crate::engine::Chain::Ethereum,
            tokens: [Address::ZERO, Address::ZERO],
            token0_decimals: 18,
            token1_decimals: 18,
            fee_ppm: 3000,
            reserve0: U256::ZERO,
            reserve1: U256::ZERO,
            stale: false,
            router: None,
            factory: None,
            route_with_factory: false,
        };
        assert_eq!(pool.metadata().fee_ppm, 3000, "VelodromeV2Volatile with 30bps fee should report 3000 ppm");
    }

    #[test]
    fn test_velodrome_v2_volatile_quote() {
        let t0 = Address::repeat_byte(1);
        let t1 = Address::repeat_byte(2);
        let pool = VelodromeV2VolatilePool::new(
            Chain::Optimism, Address::ZERO, t0, t1, 18, 18,
            U256::from(1000) * U256::from(10u128.pow(18)),
            U256::from(1000) * U256::from(10u128.pow(18)),
            200
        );
        let amount_in = U256::from(10u128.pow(18));
        let res = pool.quote_swap(t0, t1, amount_in).unwrap();
        assert!(res.amount_out < amount_in);
        assert!(res.amount_out > U256::from(990) * U256::from(10u128.pow(15)));
    }
}
