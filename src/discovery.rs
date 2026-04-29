//! On-chain pool discovery module.
//!
//! Discovers pools from Factory contracts and registries without hardcoded addresses.

use ethers::prelude::*;
use std::sync::Arc;
use futures::future::join_all;
use crate::pool::Pool;
use crate::pools::{UniswapV2Pool, CurvePool, IdentityPool};
use crate::errors::ArlandaError;

/// Ethereum mainnet chain ID
const ETHEREUM_MAINNET_CHAIN_ID: u64 = 1;

/// Uniswap V2 Factory ABI for querying all pairs
abigen!(
    IUniswapV2Factory,
    r#"[
        function allPairs(uint256) external view returns (address)
        function allPairsLength() external view returns (uint256)
    ]"#,
);

/// Curve Registry ABI for querying pool information
abigen!(
    ICurveRegistry,
    r#"[
        function pool_count() external view returns (uint256)
        function pool_list(uint256) external view returns (address)
        function get_coins(address) external view returns (address[8])
        function get_balances(address) external view returns (uint256[8])
        function get_A(address) external view returns (uint256)
        function get_fees(address) external view returns (uint256[2])
    ]"#,
);

/// ERC20 token ABI
abigen!(
    IERC20,
    r#"[
        function symbol() external view returns (string)
        function decimals() external view returns (uint8)
    ]"#,
);

/// Discovery configuration for a specific chain
#[derive(Debug, Clone)]
pub struct ChainConfig {
    pub chain_id: u64,
    pub uniswap_v2_factory: Option<Address>,
    pub curve_registry: Option<Address>,
}

impl ChainConfig {
    /// Returns the configuration for Ethereum mainnet
    pub fn ethereum_mainnet() -> Self {
        Self {
            chain_id: ETHEREUM_MAINNET_CHAIN_ID,
            // Uniswap V2 Factory address
            uniswap_v2_factory: Some("0x5C69bEe701ef814a2B6a3EDD4B1652CB9cc5aA6f".parse().unwrap()),
            // Curve Registry address
            curve_registry: Some("0x90E00ACe148ca3b23Ac1bC8C240C2a7Dd9c2d7f5".parse().unwrap()),
        }
    }

    /// Returns an empty configuration for unsupported chains
    pub fn unsupported() -> Self {
        Self {
            chain_id: 0,
            uniswap_v2_factory: None,
            curve_registry: None,
        }
    }
}

/// Main discovery structure for on-chain pool enumeration
pub struct Discovery {
    provider: Arc<Provider<Http>>,
    config: ChainConfig,
}

impl Discovery {
    /// Create a new Discovery instance with the given provider and chain configuration
    pub fn new(provider: Arc<Provider<Http>>, config: ChainConfig) -> Self {
        Self { provider, config }
    }

    /// Create a Discovery instance for Ethereum mainnet
    pub fn ethereum_mainnet(provider: Arc<Provider<Http>>) -> Self {
        Self::new(provider, ChainConfig::ethereum_mainnet())
    }

    /// Discover all pools across all supported DEX types
    pub async fn discover_all(&self) -> Result<Vec<Box<dyn Pool>>, ArlandaError> {
        let mut pools: Vec<Box<dyn Pool>> = Vec::new();

        // Discover Uniswap V2 pools
        if let Some(factory) = self.config.uniswap_v2_factory {
            match self.discover_uniswap_v2_pools(factory).await {
                Ok(mut uv2_pools) => pools.append(&mut uv2_pools),
                Err(e) => tracing::warn!("Failed to discover Uniswap V2 pools: {}", e),
            }
        }

        // Discover Curve pools
        if let Some(registry) = self.config.curve_registry {
            match self.discover_curve_pools(registry).await {
                Ok(mut curve_pools) => pools.append(&mut curve_pools),
                Err(e) => tracing::warn!("Failed to discover Curve pools: {}", e),
            }
        }

        // Add bridge/identity pools
        pools.extend(self.discover_bridge_pools());

        Ok(pools)
    }

    /// Discover Uniswap V2 pools from the Factory contract
    pub async fn discover_uniswap_v2_pools(&self, factory: Address) -> Result<Vec<Box<dyn Pool>>, ArlandaError> {
        let factory_contract = IUniswapV2Factory::new(factory, self.provider.clone());

        // Get total number of pairs
        let pairs_length: U256 = factory_contract
            .all_pairs_length()
            .call()
            .await
            .map_err(|e| ArlandaError::RpcError(format!("Failed to get pairs length: {}", e)))?;

        let total_pairs = pairs_length.as_u64();
        
        // Limit to 1000 pairs as specified
        let pairs_to_fetch = std::cmp::min(total_pairs, 1000);

        if pairs_to_fetch == 0 {
            return Ok(Vec::new());
        }

        // Fetch pair addresses in parallel batches
        let mut pair_futures = Vec::new();
        for i in 0..pairs_to_fetch {
            let factory_clone = factory_contract.clone();
            pair_futures.push(async move {
                factory_clone.all_pairs(i.into()).call().await
            });
        }

        let pair_results = join_all(pair_futures).await;
        let mut pair_addresses: Vec<Address> = Vec::new();

        for result in pair_results {
            match result {
                Ok(addr) => pair_addresses.push(addr),
                Err(e) => tracing::warn!("Failed to fetch pair address: {}", e),
            }
        }

        // Fetch pool details in parallel
        let mut pool_futures = Vec::new();
        for pair_addr in pair_addresses {
            let provider_clone = self.provider.clone();
            pool_futures.push(async move {
                Self::fetch_uniswap_v2_pool_details(provider_clone, pair_addr).await
            });
        }

        let pool_results = join_all(pool_futures).await;
        let mut pools: Vec<Box<dyn Pool>> = Vec::new();

        for result in pool_results {
            if let Ok(Some(pool)) = result {
                pools.push(Box::new(pool));
            }
        }

        Ok(pools)
    }

    /// Fetch details for a single Uniswap V2 pool
    async fn fetch_uniswap_v2_pool_details(
        provider: Arc<Provider<Http>>,
        pair_address: Address,
    ) -> Result<Option<UniswapV2Pool>, ArlandaError> {
        abigen!(
            IUniswapV2Pair,
            r#"[
                function getReserves() external view returns (uint112 reserve0, uint112 reserve1, uint32 blockTimestampLast)
                function token0() external view returns (address)
                function token1() external view returns (address)
            ]"#,
        );

        let pair_contract = IUniswapV2Pair::new(pair_address, provider.clone());

        // Fetch token addresses
        let (token0, token1) = tokio::try_join!(
            pair_contract.token0().call(),
            pair_contract.token1().call()
        ).map_err(|e| ArlandaError::RpcError(format!("Failed to fetch tokens: {}", e)))?;

        // Fetch reserves
        let (reserve0, reserve1, _) = pair_contract
            .get_reserves()
            .call()
            .await
            .map_err(|e| ArlandaError::RpcError(format!("Failed to fetch reserves: {}", e)))?;

        // Skip pools with zero liquidity
        if reserve0 == 0 || reserve1 == 0 {
            return Ok(None);
        }

        Ok(Some(UniswapV2Pool::new(
            pair_address,
            token0,
            token1,
            U256::from(reserve0),
            U256::from(reserve1),
        )))
    }

    /// Discover Curve pools from the Registry contract
    pub async fn discover_curve_pools(&self, registry: Address) -> Result<Vec<Box<dyn Pool>>, ArlandaError> {
        let registry_contract = ICurveRegistry::new(registry, self.provider.clone());

        // Get total number of pools
        let pool_count: U256 = registry_contract
            .pool_count()
            .call()
            .await
            .map_err(|e| ArlandaError::RpcError(format!("Failed to get pool count: {}", e)))?;

        let total_pools = pool_count.as_u64();
        
        // Limit to 1000 pools
        let pools_to_fetch = std::cmp::min(total_pools, 1000);

        if pools_to_fetch == 0 {
            return Ok(Vec::new());
        }

        // Fetch pool addresses in parallel
        let mut pool_futures = Vec::new();
        for i in 0..pools_to_fetch {
            let registry_clone = registry_contract.clone();
            pool_futures.push(async move {
                registry_clone.pool_list(i.into()).call().await
            });
        }

        let pool_results = join_all(pool_futures).await;
        let mut pool_addresses: Vec<Address> = Vec::new();

        for result in pool_results {
            match result {
                Ok(addr) => pool_addresses.push(addr),
                Err(e) => tracing::warn!("Failed to fetch pool address: {}", e),
            }
        }

        // Fetch pool details in parallel
        let mut curve_pool_futures = Vec::new();
        for pool_addr in pool_addresses {
            let registry_clone = registry_contract.clone();
            let provider_clone = self.provider.clone();
            curve_pool_futures.push(async move {
                Self::fetch_curve_pool_details(provider_clone, registry_clone, pool_addr).await
            });
        }

        let curve_results = join_all(curve_pool_futures).await;
        let mut pools: Vec<Box<dyn Pool>> = Vec::new();

        for result in curve_results {
            if let Ok(Some(pool)) = result {
                pools.push(Box::new(pool));
            }
        }

        Ok(pools)
    }

    /// Fetch details for a single Curve pool
    async fn fetch_curve_pool_details(
        provider: Arc<Provider<Http>>,
        registry: ICurveRegistry<Provider<Http>>,
        pool_address: Address,
    ) -> Result<Option<CurvePool>, ArlandaError> {
        // Fetch coins (tokens)
        let coins: [Address; 8] = registry
            .get_coins(pool_address)
            .call()
            .await
            .map_err(|e| ArlandaError::RpcError(format!("Failed to get coins: {}", e)))?;

        // Only handle 2-token pools for simplicity
        let token0 = coins[0];
        let token1 = coins[1];

        if token0.is_zero() || token1.is_zero() {
            return Ok(None);
        }

        // Fetch balances
        let balances: [U256; 8] = registry
            .get_balances(pool_address)
            .call()
            .await
            .map_err(|e| ArlandaError::RpcError(format!("Failed to get balances: {}", e)))?;

        let reserve0 = balances[0];
        let reserve1 = balances[1];

        // Skip pools with zero liquidity
        if reserve0.is_zero() || reserve1.is_zero() {
            return Ok(None);
        }

        // Fetch amplification parameter
        let amp: U256 = registry
            .get_a(pool_address)
            .call()
            .await
            .map_err(|e| ArlandaError::RpcError(format!("Failed to get A: {}", e)))?;

        // Fetch fees (admin_fee, fee)
        let fees: [U256; 2] = registry
            .get_fees(pool_address)
            .call()
            .await
            .map_err(|e| ArlandaError::RpcError(format!("Failed to get fees: {}", e)))?;

        // Curve fees are typically in basis points * 100 (e.g., 4000000 = 0.04%)
        // Convert to basis points
        let fee_bps = (fees[1].as_u128() / 10000) as u32;

        Ok(Some(CurvePool::new(
            pool_address,
            token0,
            token1,
            reserve0,
            reserve1,
            amp.as_u64(),
            fee_bps,
        )))
    }

    /// Discover bridge/redemption identity pools
    /// These are known virtual pairs that don't have on-chain contracts
    pub fn discover_bridge_pools(&self) -> Vec<Box<dyn Pool>> {
        let mut pools: Vec<Box<dyn Pool>> = Vec::new();

        // Common token addresses on Ethereum mainnet
        let eth_native: Address = "0xEeeeeEeeeEeEeeEeEeEeeEEEeeeeEeeeeeeeEEeE".parse().unwrap();
        let weth: Address = "0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2".parse().unwrap();
        let usdc: Address = "0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48".parse().unwrap();
        let usdc_e: Address = "0xB97EF9Ef8734C71904D8002F8b6Bc66Dd9c48a6E".parse().unwrap(); // Bridged USDC
        let steth: Address = "0xae7ab96520DE3A18E5e111B5EaAb095312D7fE84".parse().unwrap();

        // WETH/ETH identity pool
        pools.push(Box::new(IdentityPool::new(
            weth, // Use WETH address as pool id
            eth_native,
            weth,
            U256::max_value(), // Virtual infinite liquidity
            U256::max_value(),
        )));

        // USDC/USDC.e identity pool (if both exist on chain)
        pools.push(Box::new(IdentityPool::new(
            usdc, // Use USDC address as pool id
            usdc,
            usdc_e,
            U256::max_value(),
            U256::max_value(),
        )));

        // stETH/ETH identity pool
        pools.push(Box::new(IdentityPool::new(
            steth, // Use stETH address as pool id
            eth_native,
            steth,
            U256::max_value(),
            U256::max_value(),
        )));

        pools
    }
}

/// Get chain configuration by chain ID
pub fn get_chain_config(chain_id: u64) -> ChainConfig {
    match chain_id {
        ETHEREUM_MAINNET_CHAIN_ID => ChainConfig::ethereum_mainnet(),
        _ => ChainConfig::unsupported(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_chain_config_ethereum_mainnet() {
        let config = ChainConfig::ethereum_mainnet();
        assert_eq!(config.chain_id, ETHEREUM_MAINNET_CHAIN_ID);
        assert!(config.uniswap_v2_factory.is_some());
        assert!(config.curve_registry.is_some());
    }

    #[test]
    fn test_chain_config_unsupported() {
        let config = ChainConfig::unsupported();
        assert_eq!(config.chain_id, 0);
        assert!(config.uniswap_v2_factory.is_none());
        assert!(config.curve_registry.is_none());
    }

    #[test]
    fn test_get_chain_config() {
        let config = get_chain_config(ETHEREUM_MAINNET_CHAIN_ID);
        assert_eq!(config.chain_id, ETHEREUM_MAINNET_CHAIN_ID);

        let unsupported_config = get_chain_config(999);
        assert!(unsupported_config.uniswap_v2_factory.is_none());
    }
}
