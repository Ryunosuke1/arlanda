//! Pool enumerator and batch RPC logic.

use ethers::prelude::*;
use std::sync::Arc;
use futures::future::join_all;
use crate::errors::ArlandaError;
use crate::pool::Pool;
use crate::pools::{UniswapV2Pool, CurvePool};

pub struct PoolEnumerator {
    pub provider: Arc<Provider<Http>>,
}

impl PoolEnumerator {
    pub fn new(provider: Arc<Provider<Http>>) -> Self {
        Self { provider }
    }

    /// Refresh all pools in the given slice concurrently.
    pub async fn refresh_pools(&self, pools: &mut [Box<dyn Pool>]) -> Result<(), ArlandaError> {
        let mut futures = Vec::new();
        for pool in pools.iter_mut() {
            futures.push(pool.refresh(self.provider.clone()));
        }

        let results = join_all(futures).await;
        for res in results {
            res?;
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

    #[tokio::test]
    async fn test_pool_enumerator_new() {
        let provider = Provider::<Http>::try_from("http://localhost:8545").unwrap();
        let _enumerator = PoolEnumerator::new(Arc::new(provider));
    }
}
