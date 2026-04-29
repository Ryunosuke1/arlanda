//! Identity pool — trivial 1:1 conversion with zero fee.

use async_trait::async_trait;
use ethers::prelude::*;
use std::sync::Arc;

use crate::pool::{DexType, Pool, PoolMetadata, PoolType, QuoteResponse};
use crate::errors::ArlandaError;

abigen!(
    IERC20,
    r#"[
        function balanceOf(address account) external view returns (uint256)
    ]"#,
);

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
    pub fn new(
        id: Address,
        token0: Address,
        token1: Address,
        balance0: U256,
        balance1: U256,
    ) -> Self {
        Self {
            id,
            token0,
            token1,
            balance0,
            balance1,
            stale: false,
        }
    }
}

#[async_trait]
impl Pool for IdentityPool {
    fn quote_swap(
        &self,
        token_in: Address,
        token_out: Address,
        amount_in: U256,
    ) -> Result<QuoteResponse, ArlandaError> {
        if !self.supports_pair(token_in, token_out) {
            return Err(ArlandaError::UnsupportedPair(token_in, token_out));
        }
        if self.stale {
            return Err(ArlandaError::InvalidState("pool state is stale".to_string()));
        }

        let balance_out = if token_out == self.token1 {
            self.balance1
        } else {
            self.balance0
        };

        if balance_out < amount_in {
            return Err(ArlandaError::InsufficientLiquidity);
        }

        Ok(QuoteResponse {
            amount_out: amount_in,
            fee: U256::zero(),
            price_impact_bps: 0,
        })
    }

    async fn balance_of(&self, provider: Arc<Provider<Http>>, token: Address) -> Result<U256, ArlandaError> {
        let erc20 = IERC20::new(token, provider);
        erc20.balance_of(self.id).call().await.map_err(|e| ArlandaError::RpcError(e.to_string()))
    }

    fn supports_pair(&self, token_in: Address, token_out: Address) -> bool {
        (token_in == self.token0 && token_out == self.token1)
            || (token_in == self.token1 && token_out == self.token0)
    }

    fn metadata(&self) -> PoolMetadata {
        PoolMetadata {
            id: self.id,
            dex_type: DexType::Identity,
            token0: self.token0,
            token1: self.token1,
            fee_bps: 0,
        }
    }

    fn pool_type(&self) -> PoolType {
        PoolType::Identity
    }

    fn is_stale(&self) -> bool {
        self.stale
    }

    async fn refresh(&mut self, provider: Arc<Provider<Http>>) -> Result<(), ArlandaError> {
        let erc20_0 = IERC20::new(self.token0, provider.clone());
        let erc20_1 = IERC20::new(self.token1, provider);
        self.balance0 = erc20_0.balance_of(self.id).call().await.map_err(|e| ArlandaError::RpcError(e.to_string()))?;
        self.balance1 = erc20_1.balance_of(self.id).call().await.map_err(|e| ArlandaError::RpcError(e.to_string()))?;
        self.stale = false;
        Ok(())
    }

    fn reserves(&self) -> (U256, U256) {
        (self.balance0, self.balance1)
    }

    fn compute_delta(&self, p0: f64, p1: f64) -> (f64, f64) {
        if !p0.is_finite() || !p1.is_finite() || p1 <= 0.0 || p0 <= 0.0 {
            return (0.0, 0.0);
        }
        let target_p = p0 / p1;
        if target_p < 1.0 {
            (100.0, -100.0)
        } else if target_p > 1.0 {
            (-100.0, 100.0)
        } else {
            (0.0, 0.0)
        }
    }
}
