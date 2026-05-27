use alloy::primitives::{Address, U256};
use alloy::sol;
use alloy::providers::Provider;
use crate::engine::Chain;
use crate::pool::{Pool, PoolMetadata, DexType, PoolType, QuoteResponse};
use crate::errors::ArlandaError;

sol! {
    #[sol(rpc)]
    interface IVelodromeV2Pair {
        function getReserves() external view returns (uint128 reserve0, uint128 reserve1);
        function token0() external view returns (address);
        function token1() external view returns (address);
        function fee() external view returns (uint24);
    }
}

#[derive(Debug, Clone)]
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
}

impl VelodromeV2VolatilePool {
    pub fn new(chain: Chain, id: Address, token0: Address, token1: Address, token0_decimals: u8, token1_decimals: u8, reserve0: U256, reserve1: U256, fee_ppm: u32) -> Self {
        Self { chain, id, tokens: [token0, token1], token0_decimals, token1_decimals, reserve0, reserve1, fee_ppm, stale: false }
    }

    pub async fn refresh<P: Provider>(&mut self, provider: &P) -> Result<(), ArlandaError> {
        let pool = IVelodromeV2Pair::new(self.id, provider);
        let reserves = pool.getReserves().call().await.map_err(|e| ArlandaError::RpcError(e.to_string()))?;
        let fee = pool.fee().call().await.map_err(|e| ArlandaError::RpcError(e.to_string()))?;
        self.reserve0 = U256::from(reserves.reserve0);
        self.reserve1 = U256::from(reserves.reserve1);
        self.fee_ppm = fee.to::<u32>() * 100;
        self.stale = false;
        Ok(())
    }

    pub async fn refresh_many<P: Provider>(provider: &P, pools: &mut [&mut Self]) -> Result<(), ArlandaError> {
        if pools.is_empty() { return Ok(()); }
        for batch in pools.chunks_mut(32) {
            let mut multicall_res = provider.multicall().dynamic();
            let mut multicall_fee = provider.multicall().dynamic();
            for pool in batch.iter() {
                multicall_res = multicall_res.add_dynamic(IVelodromeV2Pair::new(pool.id, provider).getReserves());
                multicall_fee = multicall_fee.add_dynamic(IVelodromeV2Pair::new(pool.id, provider).fee());
            }
            let res_results = multicall_res.aggregate().await.map_err(|e| ArlandaError::RpcError(e.to_string()))?;
            let fee_results = multicall_fee.aggregate().await.map_err(|e| ArlandaError::RpcError(e.to_string()))?;
            for (i, pool) in batch.iter_mut().enumerate() {
                let pool = &mut **pool;
                pool.reserve0 = U256::from(res_results[i].reserve0);
                pool.reserve1 = U256::from(res_results[i].reserve1);
                pool.fee_ppm = fee_results[i].to::<u32>() * 100;
                pool.stale = false;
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
    fn tokens(&self) -> &[Address] { &self.tokens }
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
