use alloy::primitives::{Address, U256};
use alloy::sol;
use alloy::providers::Provider;
use crate::pool::{Pool, PoolMetadata, DexType, PoolType, QuoteResponse};
use crate::errors::ArlandaError;

sol! {
    #[sol(rpc)]
    interface IERC20 {
        function balanceOf(address account) external view returns (uint256);
    }
}

#[derive(Debug, Clone)]
pub struct IdentityPool {
    pub id: Address,
    pub token0: Address,
    pub token1: Address,
    pub balance0: U256,
    pub balance1: U256,
    pub stale: bool,
}

impl IdentityPool {
    pub fn new(id: Address, token0: Address, token1: Address, balance0: U256, balance1: U256) -> Self {
        Self { id, token0, token1, balance0, balance1, stale: false }
    }
    pub async fn refresh<P: Provider>(&mut self, provider: &P) -> Result<(), ArlandaError> {
        let erc20_0 = IERC20::new(self.token0, provider);
        let erc20_1 = IERC20::new(self.token1, provider);
        let b0 = erc20_0.balanceOf(self.id).call().await.map_err(|e| ArlandaError::RpcError(e.to_string()))?;
        let b1 = erc20_1.balanceOf(self.id).call().await.map_err(|e| ArlandaError::RpcError(e.to_string()))?;
        self.balance0 = b0; self.balance1 = b1; self.stale = false; Ok(())
    }
    pub async fn balance_of<P: Provider>(&self, provider: &P, token: Address) -> Result<U256, ArlandaError> {
        let erc20 = IERC20::new(token, provider);
        let b = erc20.balanceOf(self.id).call().await.map_err(|e| ArlandaError::RpcError(e.to_string()))?;
        Ok(b)
    }
}

impl Pool for IdentityPool {
    fn quote_swap(&self, token_in: Address, token_out: Address, amount_in: U256) -> Result<QuoteResponse, ArlandaError> {
        if !self.supports_pair(token_in, token_out) { return Err(ArlandaError::UnsupportedPair(token_in, token_out)); }
        let balance_out = if token_out == self.token1 { self.balance1 } else { self.balance0 };
        if balance_out < amount_in { return Err(ArlandaError::InsufficientLiquidity); }
        Ok(QuoteResponse { amount_out: amount_in, fee: U256::ZERO, price_impact_bps: 0 })
    }
    fn supports_pair(&self, token_in: Address, token_out: Address) -> bool { (token_in == self.token0 && token_out == self.token1) || (token_in == self.token1 && token_out == self.token0) }
    fn metadata(&self) -> PoolMetadata { PoolMetadata { id: self.id, dex_type: DexType::Identity, token0: self.token0, token1: self.token1, fee_bps: 0 } }
    fn pool_type(&self) -> PoolType { PoolType::Identity }
    fn is_stale(&self) -> bool { self.stale }
    fn reserves(&self) -> (U256, U256) { (self.balance0, self.balance1) }
    fn compute_delta(&self, p0: f64, p1: f64) -> (f64, f64) {
        let target = p0 / p1;
        if target < 1.0 { (100.0, -100.0) } else if target > 1.0 { (-100.0, 100.0) } else { (0.0, 0.0) }
    }
}
