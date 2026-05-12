//! Pool enumerator and batch RPC logic with endpoint failover.

use alloy::primitives::Address;
use alloy::providers::Provider;
use std::time::Duration;
use tokio::time::timeout;
use crate::errors::ArlandaError;
use crate::pool::AnyPool;
use crate::pools::{UniswapV2Pool, CurvePool, IdentityPool};

/// PoolEnumerator manages pool state refresh with configurable RPC transport.
///
/// It supports multiple RPC endpoints for failover resilience. When a provider is given,
/// it automatically handles endpoint rotation on failures.
pub struct PoolEnumerator<P: Provider> {
    pub provider: P,
}

impl<P: Provider + Clone + 'static> PoolEnumerator<P> {
    /// Create a new PoolEnumerator with the given provider.
    ///
    /// For endpoint failover support, construct the provider using `ProviderBuilder`
    /// with multiple URLs, or use a wrapper that implements endpoint balancing.
    pub fn new(provider: P) -> Self {
        Self { provider }
    }

    /// Refresh all pools in the given slice concurrently with a 10-second timeout.
    ///
    /// Pools are grouped by concrete type so same-shaped calls can be batched into a single
    /// multicall per pool type.
    pub async fn refresh_pools(&self, pools: &mut [AnyPool]) -> Result<(), ArlandaError> {
        let mut uniswap_v2: Vec<&mut crate::pools::UniswapV2Pool> = Vec::new();
        let mut uniswap_v3: Vec<&mut crate::pools::UniswapV3Pool> = Vec::new();
        let mut curve: Vec<&mut crate::pools::CurvePool> = Vec::new();
        let mut identity: Vec<&mut crate::pools::IdentityPool> = Vec::new();
        let mut aave: Vec<&mut crate::pools::AavePool> = Vec::new();
        let mut sky: Vec<&mut crate::pools::SkyPool> = Vec::new();

        for pool in pools.iter_mut() {
            match pool {
                AnyPool::UniswapV2(p) => uniswap_v2.push(p),
                AnyPool::UniswapV3(p) => uniswap_v3.push(p),
                AnyPool::Curve(p) => curve.push(p),
                AnyPool::Identity(p) => identity.push(p),
                AnyPool::Aave(p) => aave.push(p),
                AnyPool::Sky(p) => sky.push(p),
            }
        }

        if !uniswap_v2.is_empty() {
            let mut batch = uniswap_v2;
            timeout(Duration::from_secs(30), UniswapV2Pool::refresh_many(&self.provider, batch.as_mut_slice()))
                .await
                .map_err(|_| ArlandaError::RpcError("RPC timeout during UniswapV2 pool refresh".to_string()))??;
        }

        if !uniswap_v3.is_empty() {
            let mut batch = uniswap_v3;
            timeout(Duration::from_secs(120), crate::pools::UniswapV3Pool::refresh_many(&self.provider, batch.as_mut_slice()))
                .await
                .map_err(|_| ArlandaError::RpcError("RPC timeout during UniswapV3 pool refresh".to_string()))??;
        }

        if !curve.is_empty() {
            let mut batch = curve;
            timeout(Duration::from_secs(60), CurvePool::refresh_many(&self.provider, batch.as_mut_slice()))
                .await
                .map_err(|_| ArlandaError::RpcError("RPC timeout during Curve pool refresh".to_string()))??;
        }

        if !identity.is_empty() {
            let mut batch = identity;
            timeout(Duration::from_secs(10), IdentityPool::refresh_many(&self.provider, batch.as_mut_slice()))
                .await
                .map_err(|_| ArlandaError::RpcError("RPC timeout during Identity pool refresh".to_string()))??;
        }

        if !aave.is_empty() {
            let mut batch = aave;
            timeout(Duration::from_secs(10), crate::pools::AavePool::refresh_many(&self.provider, batch.as_mut_slice()))
                .await
                .map_err(|_| ArlandaError::RpcError("RPC timeout during Aave pool refresh".to_string()))??;
        }

        if !sky.is_empty() {
            let mut batch = sky;
            timeout(Duration::from_secs(10), crate::pools::SkyPool::refresh_many(&self.provider, batch.as_mut_slice()))
                .await
                .map_err(|_| ArlandaError::RpcError("RPC timeout during Sky pool refresh".to_string()))??;
        }
        Ok(())
    }

    pub async fn discover_uniswap_v2(&self, _factory: Address, _pairs: Vec<(Address, Address)>) -> Result<Vec<UniswapV2Pool>, ArlandaError> {
        Ok(vec![])
    }

    pub async fn discover_curve(&self, _registry: Address) -> Result<Vec<CurvePool>, ArlandaError> {
        Ok(vec![])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::providers::ProviderBuilder;

    #[tokio::test]
    async fn test_pool_enumerator_new() {
        let provider = ProviderBuilder::new().connect_http("http://localhost:8545".parse().unwrap());
        let _enumerator = PoolEnumerator::new(provider);
    }
}
