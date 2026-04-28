use ethers::providers::{Provider, Http};
use ethers_core::types::{Address, U256};
use std::sync::Arc;
use crate::pool::Pool;
use crate::errors::ArlandaError;
use ethers::prelude::abigen;

abigen!(
    IUniswapV2Factory,
    r#"[
        function allPairsLength() external view returns (uint256)
        function allPairs(uint256) external view returns (address)
    ]"#,
);

abigen!(
    IUniswapV2Pair,
    r#"[
        function token0() external view returns (address)
        function token1() external view returns (address)
    ]"#,
);

pub struct Enumerator {
    pub provider: Arc<Provider<Http>>,
}

impl Enumerator {
    pub fn new(provider: Arc<Provider<Http>>) -> Self {
        Self { provider }
    }

    pub async fn discover_uniswap_v2_pools(
        &self,
        factory: Address,
        start_index: usize,
        count: usize,
    ) -> Result<Vec<crate::pools::UniswapV2Pool>, ArlandaError> {
        let factory_contract = IUniswapV2Factory::new(factory, self.provider.clone());
        let total_pairs: U256 = factory_contract.all_pairs_length().call().await
            .map_err(|e| ArlandaError::Rpc(e.to_string()))?;
        let total_pairs = total_pairs.as_usize();

        let end_index = std::cmp::min(start_index + count, total_pairs);
        let mut pools = Vec::new();

        for i in start_index..end_index {
            let pair_address = factory_contract.all_pairs(U256::from(i)).call().await
                .map_err(|e| ArlandaError::Rpc(e.to_string()))?;

            let pair_contract = IUniswapV2Pair::new(pair_address, self.provider.clone());
            let token0 = pair_contract.token_0().call().await
                .map_err(|e| ArlandaError::Rpc(e.to_string()))?;
            let token1 = pair_contract.token_1().call().await
                .map_err(|e| ArlandaError::Rpc(e.to_string()))?;

            pools.push(crate::pools::UniswapV2Pool::new(
                pair_address,
                token0,
                token1,
                U256::zero(),
                U256::zero(),
            ));
        }

        Ok(pools)
    }

    pub async fn fetch_reserves_batch(
        &self,
        pools: &mut [Box<dyn Pool>],
    ) -> Result<(), ArlandaError> {
        // Phase 1b: Sequential refresh for now.
        // In full implementation, we'd use Multicall to batch these.
        for pool in pools {
            pool.refresh(self.provider.clone()).await
                .map_err(ArlandaError::Pool)?;
        }
        Ok(())
    }

    pub fn filter_stale_pools(&self, pools: Vec<Box<dyn Pool>>) -> Vec<Box<dyn Pool>> {
        pools.into_iter().filter(|p| !p.is_stale()).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pools::UniswapV2Pool;

    #[tokio::test]
    async fn test_filter_stale_pools() {
        let provider = Arc::new(Provider::<Http>::try_from("http://localhost:8545").unwrap());
        let enumerator = Enumerator::new(provider);

        let p1 = UniswapV2Pool::new(Address::random(), Address::random(), Address::random(), U256::from(100), U256::from(100));
        let mut p2 = UniswapV2Pool::new(Address::random(), Address::random(), Address::random(), U256::from(100), U256::from(100));
        p2.stale = true;

        let pools: Vec<Box<dyn Pool>> = vec![Box::new(p1), Box::new(p2)];
        let filtered = enumerator.filter_stale_pools(pools);

        assert_eq!(filtered.len(), 1);
    }

    #[tokio::test]
    async fn test_enumerator_new() {
        let provider = Arc::new(Provider::<Http>::try_from("http://localhost:8545").unwrap());
        let enumerator = Enumerator::new(provider.clone());
        // Simple pointer check if possible, or just ensure it doesn't panic
        assert!(Arc::ptr_eq(&enumerator.provider, &provider));
    }

    #[tokio::test]
    async fn test_discover_uniswap_v2_pools_mock_error() {
        let provider = Arc::new(Provider::<Http>::try_from("http://localhost:8545").unwrap());
        let enumerator = Enumerator::new(provider);

        // This will fail because localhost:8545 is not a real RPC
        let res = enumerator.discover_uniswap_v2_pools(Address::random(), 0, 5).await;
        assert!(res.is_err());
    }

    #[tokio::test]
    async fn test_fetch_reserves_batch_empty() {
        let provider = Arc::new(Provider::<Http>::try_from("http://localhost:8545").unwrap());
        let enumerator = Enumerator::new(provider);
        let mut pools: Vec<Box<dyn Pool>> = vec![];
        let res = enumerator.fetch_reserves_batch(&mut pools).await;
        assert!(res.is_ok());
    }
}
