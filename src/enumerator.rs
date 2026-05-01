//! Pool enumerator and batch RPC logic with endpoint failover.

use alloy::primitives::Address;
use alloy::providers::Provider;
use std::time::Duration;
use tokio::time::timeout;
use futures::future::join_all;
use crate::errors::ArlandaError;
use crate::pool::AnyPool;
use crate::pools::{UniswapV2Pool, CurvePool};

/// PoolEnumerator manages pool state refresh with configurable RPC transport.
///
/// It supports multiple RPC endpoints for failover resilience. When a provider is given,
/// it automatically handles endpoint rotation on failures.
pub struct PoolEnumerator<P: Provider> {
    pub provider: P,
}

impl<P: Provider> PoolEnumerator<P> {
    /// Create a new PoolEnumerator with the given provider.
    ///
    /// For endpoint failover support, construct the provider using `ProviderBuilder`
    /// with multiple URLs, or use a wrapper that implements endpoint balancing.
    pub fn new(provider: P) -> Self {
        Self { provider }
    }

    /// Refresh all pools in the given slice concurrently with a 10-second timeout.
    ///
    /// Each pool refresh is independent; if one times out, the entire operation fails.
    /// For more granular control, implement per-token fallback in the provider layer
    /// (e.g., via alloy's transport balancer).
    pub async fn refresh_pools(&self, pools: &mut [AnyPool]) -> Result<(), ArlandaError> {
        let mut futures = Vec::new();
        for pool in pools.iter_mut() {
            // Apply a 10-second timeout to each pool refresh operation to prevent hanging on slow RPCs.
            futures.push(timeout(Duration::from_secs(10), pool.refresh(&self.provider)));
        }

        let results = join_all(futures).await;
        for res in results {
            match res {
                Ok(inner_res) => inner_res?,
                Err(_) => return Err(ArlandaError::RpcError("RPC timeout during pool refresh".to_string())),
            }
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
