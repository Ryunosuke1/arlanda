use alloy::primitives::{Address, U256};
use alloy::sol;
use alloy::providers::Provider;
use crate::engine::Chain;
use crate::pool::{Pool, PoolMetadata, DexType, PoolType, QuoteResponse};
use crate::errors::ArlandaError;

sol! {
    #[sol(rpc)]
    interface IUniswapV2Pair {
        function getReserves() external view returns (uint112 reserve0, uint112 reserve1, uint32 blockTimestampLast);
        function token0() external view returns (address);
        function token1() external view returns (address);
    }
}

#[derive(Debug, Clone)]
pub struct UniswapV2Pool {
    pub chain: Chain,
    pub id: Address,
    pub token0: Address,
    pub token1: Address,
    pub token0_decimals: u8,
    pub token1_decimals: u8,
    pub reserve0: U256,
    pub reserve1: U256,
    pub stale: bool,
}

const MULTICALL_BATCH_SIZE: usize = 128;

impl UniswapV2Pool {
    pub fn new(chain: Chain, id: Address, token0: Address, token1: Address, token0_decimals: u8, token1_decimals: u8, reserve0: U256, reserve1: U256) -> Self {
        Self { chain, id, token0, token1, token0_decimals, token1_decimals, reserve0, reserve1, stale: false }
    }

    pub async fn refresh_many<P: Provider>(provider: &P, pools: &mut [&mut Self]) -> Result<(), ArlandaError> {
        if pools.is_empty() {
            return Ok(());
        }

        for batch in pools.chunks_mut(MULTICALL_BATCH_SIZE) {
            let multicall = batch.iter().fold(provider.multicall().dynamic(), |multicall, pool| {
                multicall.add_dynamic(IUniswapV2Pair::new(pool.id, provider).getReserves())
            });

            let reserves = multicall.aggregate().await.map_err(|e| ArlandaError::RpcError(e.to_string()))?;

            for (pool, res) in batch.iter_mut().zip(reserves) {
                let pool = &mut **pool;
                pool.reserve0 = U256::from(res.reserve0);
                pool.reserve1 = U256::from(res.reserve1);
                pool.stale = false;
            }
        }

        Ok(())
    }

    pub async fn refresh<P: Provider>(&mut self, provider: &P) -> Result<(), ArlandaError> {
        let (res,) = provider
            .multicall()
            .add(IUniswapV2Pair::new(self.id, provider).getReserves())
            .aggregate()
            .await
            .map_err(|e| ArlandaError::RpcError(e.to_string()))?;
        self.reserve0 = U256::from(res.reserve0);
        self.reserve1 = U256::from(res.reserve1);
        self.stale = false;
        Ok(())
    }
    pub async fn balance_of<P: Provider>(&self, _provider: &P, token: Address) -> Result<U256, ArlandaError> {
        if token == self.token0 { Ok(self.reserve0) }
        else if token == self.token1 { Ok(self.reserve1) }
        else { Err(ArlandaError::UnsupportedPair(token, Address::ZERO)) }
    }
}

impl Pool for UniswapV2Pool {
    fn quote_swap(&self, token_in: Address, token_out: Address, amount_in: U256) -> Result<QuoteResponse, ArlandaError> {
        if !self.supports_pair(token_in, token_out) { return Err(ArlandaError::UnsupportedPair(token_in, token_out)); }
        if self.stale { return Err(ArlandaError::InvalidState("stale".into())); }
        let (r_in, r_out) = if token_in == self.token0 { (self.reserve0, self.reserve1) } else { (self.reserve1, self.reserve0) };
        if r_in.is_zero() || r_out.is_zero() { return Err(ArlandaError::InsufficientLiquidity); }
        let amount_in_with_fee = amount_in.checked_mul(U256::from(997u32)).ok_or(ArlandaError::InsufficientLiquidity)?;
        let numerator = amount_in_with_fee.checked_mul(r_out).ok_or(ArlandaError::InsufficientLiquidity)?;
        let denominator = r_in.checked_mul(U256::from(1000u32)).and_then(|v| v.checked_add(amount_in_with_fee)).ok_or(ArlandaError::InsufficientLiquidity)?;
        let amount_out = numerator / denominator;
        let fee = amount_in.checked_mul(U256::from(3u32)).map(|v| v / U256::from(1000u32)).unwrap_or(U256::ZERO);
        Ok(QuoteResponse { amount_out, fee, price_impact_bps: 0 })
    }
    fn supports_pair(&self, token_in: Address, token_out: Address) -> bool { (token_in == self.token0 && token_out == self.token1) || (token_in == self.token1 && token_out == self.token0) }
    fn metadata(&self) -> PoolMetadata { PoolMetadata { id: self.id, dex_type: DexType::UniswapV2, token0: self.token0, token1: self.token1, token0_decimals: self.token0_decimals, token1_decimals: self.token1_decimals, fee_bps: 30 } }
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
        let gamma = 0.997;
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
