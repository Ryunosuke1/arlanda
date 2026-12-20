use alloy::primitives::{Address, U256};
use alloy::sol;
use alloy::providers::Provider;
use crate::engine::Chain;
use crate::pool::{Pool, PoolMetadata, DexType, PoolType, QuoteResponse};
use crate::errors::ArlandaError;

sol! {
    #[sol(rpc)]
    interface IERC20 {
        function balanceOf(address account) external view returns (uint256);
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct IdentityPool {
    pub chain: Chain,
    pub id: Address,
    pub tokens: [Address; 2],
    pub token0_decimals: u8,
    pub token1_decimals: u8,
    pub balance0: U256,
    pub balance1: U256,
    pub stale: bool,
}

impl IdentityPool {
    #[allow(clippy::too_many_arguments)] // pool constructor needs all fields; a builder would add indirection without clarity gain
    pub fn new(chain: Chain, id: Address, token0: Address, token1: Address, token0_decimals: u8, token1_decimals: u8, balance0: U256, balance1: U256) -> Self {
        Self { chain, id, tokens: [token0, token1], token0_decimals, token1_decimals, balance0, balance1, stale: false }
    }

    pub async fn refresh_many<P: Provider>(provider: &P, pools: &mut [&mut Self]) -> Result<(), ArlandaError> {
        if pools.is_empty() {
            return Ok(())
        }

        let multicall = pools.iter().fold(provider.multicall().dynamic(), |multicall, pool| {
            multicall
                .add_dynamic(IERC20::new(pool.tokens[0], provider).balanceOf(pool.id))
                .add_dynamic(IERC20::new(pool.tokens[1], provider).balanceOf(pool.id))
        });

        let balances = multicall.aggregate().await.map_err(|e| ArlandaError::RpcError(e.to_string()))?;

        for (pool, chunk) in pools.iter_mut().zip(balances.chunks_exact(2)) {
            let pool = &mut **pool;
            pool.balance0 = chunk[0];
            pool.balance1 = chunk[1];
            pool.stale = false;
        }

        Ok(())
    }

    pub async fn refresh<P: Provider>(&mut self, provider: &P) -> Result<(), ArlandaError> {
        let (b0, b1) = provider
            .multicall()
            .add(IERC20::new(self.tokens[0], provider).balanceOf(self.id))
            .add(IERC20::new(self.tokens[1], provider).balanceOf(self.id))
            .aggregate()
            .await
            .map_err(|e| ArlandaError::RpcError(e.to_string()))?;
        self.balance0 = b0;
        self.balance1 = b1;
        self.stale = false;
        Ok(())
    }
    pub async fn balance_of<P: Provider>(&self, provider: &P, token: Address) -> Result<U256, ArlandaError> {
        let erc20 = IERC20::new(token, provider);
        let b = erc20.balanceOf(self.id).call().await.map_err(|e| ArlandaError::RpcError(e.to_string()))?;
        Ok(b)
    }
}

impl IdentityPool {
    pub async fn eth_call_quote<P: Provider>(&self, provider: &P, _token_in: Address, _token_out: Address, amount_in: U256) -> Result<QuoteResponse, ArlandaError> {
        let (b0, b1) = provider.multicall()
            .add(IERC20::new(self.tokens[0], provider).balanceOf(self.id))
            .add(IERC20::new(self.tokens[1], provider).balanceOf(self.id))
            .aggregate()
            .await
            .map_err(|e| ArlandaError::RpcError(e.to_string()))?;
        let balance_out = if _token_out == self.tokens[1] { b1 } else { b0 };
        if balance_out < amount_in { return Err(ArlandaError::InsufficientLiquidity); }
        Ok(QuoteResponse { amount_out: amount_in, fee: U256::ZERO, price_impact_bps: 0 })
    }
}

impl Pool for IdentityPool {
    fn tokens(&self) -> Vec<crate::token_id::TokenId> { self.tokens.iter().map(|t| crate::token_id::TokenId::evm(*t)).collect() }
    fn quote_swap(&self, token_in: Address, token_out: Address, amount_in: U256) -> Result<QuoteResponse, ArlandaError> {
        if !self.supports_pair(token_in, token_out) { return Err(ArlandaError::UnsupportedPair(token_in, token_out)); }
        let balance_out = if token_out == self.tokens[1] { self.balance1 } else { self.balance0 };
        if balance_out < amount_in { return Err(ArlandaError::InsufficientLiquidity); }
        Ok(QuoteResponse { amount_out: amount_in, fee: U256::ZERO, price_impact_bps: 0 })
    }
    fn supports_pair(&self, token_in: Address, token_out: Address) -> bool { (token_in == self.tokens[0] && token_out == self.tokens[1]) || (token_in == self.tokens[1] && token_out == self.tokens[0]) }
    fn metadata(&self) -> PoolMetadata { PoolMetadata { id: self.id, dex_type: DexType::Identity, tokens: [self.tokens[0], self.tokens[1]], token0_decimals: self.token0_decimals, token1_decimals: self.token1_decimals, fee_ppm: 0 } }
    fn pool_type(&self) -> PoolType { PoolType::Identity }
    fn is_stale(&self) -> bool { self.stale }
    fn reserves(&self) -> (U256, U256) { (self.balance0, self.balance1) }
    fn compute_delta(&self, p0: f64, p1: f64) -> (f64, f64) {
        let target_rate = 10.0f64.powi(self.token1_decimals as i32 - self.token0_decimals as i32);
        let current_rate = p0 / p1;
        if current_rate < target_rate { (100.0, -100.0) } else if current_rate > target_rate { (-100.0, 100.0) } else { (0.0, 0.0) }
    }
}
