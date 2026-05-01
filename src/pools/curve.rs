use alloy::primitives::{Address, U256};
use alloy::sol;
use alloy::providers::Provider;
use crate::pool::{Pool, PoolMetadata, DexType, PoolType, QuoteResponse};
use crate::errors::ArlandaError;

sol! {
    #[sol(rpc)]
    interface ICurvePool {
        function balances(uint256 i) external view returns (uint256);
    }
}

#[derive(Debug, Clone)]
pub struct CurvePool {
    pub id: Address,
    pub token0: Address,
    pub token1: Address,
    pub reserve0: U256,
    pub reserve1: U256,
    pub amp: u64,
    pub fee_bps: u32,
    pub stale: bool,
}

impl CurvePool {
    pub fn new(id: Address, token0: Address, token1: Address, reserve0: U256, reserve1: U256, amp: u64, fee_bps: u32) -> Self {
        Self { id, token0, token1, reserve0, reserve1, amp, fee_bps, stale: false }
    }
    pub async fn refresh<P: Provider>(&mut self, provider: &P) -> Result<(), ArlandaError> {
        let pool = ICurvePool::new(self.id, provider);
        let r0 = pool.balances(U256::from(0)).call().await.map_err(|e| ArlandaError::RpcError(e.to_string()))?;
        let r1 = pool.balances(U256::from(1)).call().await.map_err(|e| ArlandaError::RpcError(e.to_string()))?;
        self.reserve0 = r0; self.reserve1 = r1; self.stale = false; Ok(())
    }
    pub async fn balance_of<P: Provider>(&self, _provider: &P, token: Address) -> Result<U256, ArlandaError> {
        if token == self.token0 { Ok(self.reserve0) }
        else if token == self.token1 { Ok(self.reserve1) }
        else { Err(ArlandaError::UnsupportedPair(token, Address::ZERO)) }
    }
}

impl Pool for CurvePool {
    fn quote_swap(&self, token_in: Address, token_out: Address, amount_in: U256) -> Result<QuoteResponse, ArlandaError> {
        if !self.supports_pair(token_in, token_out) { return Err(ArlandaError::UnsupportedPair(token_in, token_out)); }
        let (r_in, r_out) = if token_in == self.token0 { (self.reserve0, self.reserve1) } else { (self.reserve1, self.reserve0) };
        let gamma = 1.0 - (self.fee_bps as f64 / 10000.0);
        let amount_in_f = amount_in.to::<u128>() as f64;
        let amount_out_f = (amount_in_f * gamma * r_out.to::<u128>() as f64) / (r_in.to::<u128>() as f64 + amount_in_f * gamma);
        Ok(QuoteResponse { amount_out: U256::from(amount_out_f as u128), fee: U256::ZERO, price_impact_bps: 0 })
    }
    fn supports_pair(&self, token_in: Address, token_out: Address) -> bool { (token_in == self.token0 && token_out == self.token1) || (token_in == self.token1 && token_out == self.token0) }
    fn metadata(&self) -> PoolMetadata { PoolMetadata { id: self.id, dex_type: DexType::Curve, token0: self.token0, token1: self.token1, fee_bps: self.fee_bps } }
    fn pool_type(&self) -> PoolType { PoolType::StableSwap }
    fn is_stale(&self) -> bool { self.stale }
    fn reserves(&self) -> (U256, U256) { (self.reserve0, self.reserve1) }
    fn compute_delta(&self, p0: f64, p1: f64) -> (f64, f64) {
        let r0 = self.reserve0.to::<u128>() as f64;
        let r1 = self.reserve1.to::<u128>() as f64;
        if r0 == 0.0 || r1 == 0.0 { return (0.0, 0.0); }
        let target = p0 / p1;
        let current = r1 / r0;
        let gamma = 1.0 - (self.fee_bps as f64 / 10000.0);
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
