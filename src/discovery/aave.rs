use alloy::primitives::{Address, U256};
use alloy::providers::Provider;
use serde::{Deserialize, Serialize};
use crate::errors::ArlandaError;
use crate::engine::Chain;
use crate::pool::AnyPool;
use crate::pools::AavePool;
use super::PoolDiscovery;

pub struct AaveDiscovery {
    pub subgraph_url: String,
}

impl AaveDiscovery {
    pub fn new(subgraph_url: &str) -> Self {
        Self {
            subgraph_url: subgraph_url.to_string(),
        }
    }
}

#[derive(Serialize)]
struct GraphQLQuery {
    query: String,
}

#[derive(Deserialize)]
struct SubgraphResponse {
    data: SubgraphData,
}

#[derive(Deserialize)]
struct SubgraphData {
    reserves: Vec<SubgraphReserve>,
}

#[derive(Deserialize)]
struct SubgraphReserve {
    #[allow(dead_code)]
    id: String,
    #[serde(rename = "underlyingAsset")]
    underlying_asset: String,
    decimals: i32,
    #[serde(rename = "pool")]
    pool_id: String,
}

impl PoolDiscovery for AaveDiscovery {
    async fn discover<P: Provider + Clone + 'static>(&self, _provider: &P, chain: Chain) -> Result<Vec<AnyPool>, ArlandaError> {
        let client = reqwest::Client::new();
        
        let mut pools: Vec<AnyPool> = Vec::new();
        let mut skip = 0;
        let limit = 1000;

        loop {
            let query = format!(r#"{{
                reserves(first: {}, skip: {}, orderBy: liquidityIndex, orderDirection: desc) {{
                    id
                    underlyingAsset
                    decimals
                    pool {{ id }}
                }}
            }}"#, limit, skip);

            let response = client
                .post(&self.subgraph_url)
                .json(&GraphQLQuery { query: query.to_string() })
                .send()
                .await
                .map_err(|e| ArlandaError::RpcError(format!("The Graph request failed: {}", e)))?;

            let data: SubgraphResponse = response
                .json()
                .await
                .map_err(|e| ArlandaError::RpcError(format!("Failed to parse Subgraph response: {}", e)))?;

            let len = data.data.reserves.len();

            // For Aave, we create synthetic trading pairs between the pool address and the underlying asset
            for (i, reserve1) in data.data.reserves.iter().enumerate() {
                for reserve2 in data.data.reserves.iter().skip(i + 1) {
                    let pool_id = reserve1.pool_id.parse::<Address>().map_err(|_| ArlandaError::Internal("Invalid pool address from subgraph".to_string()))?;
                    let token0 = reserve1.underlying_asset.parse::<Address>().map_err(|_| ArlandaError::Internal("Invalid token0 address from subgraph".to_string()))?;
                    let token1 = reserve2.underlying_asset.parse::<Address>().map_err(|_| ArlandaError::Internal("Invalid token1 address from subgraph".to_string()))?;
                    let token0_decimals = reserve1.decimals as u8;
                    let token1_decimals = reserve2.decimals as u8;

                    let fee_ppm = 2500; // 2500 ppm = 0.25% fee

                    pools.push(AnyPool::Aave(AavePool::new(
                        chain,
                        pool_id,
                        token0,
                        token1,
                        token0_decimals,
                        token1_decimals,
                        U256::ZERO,
                        U256::ZERO,
                        fee_ppm,
                    )));
                }
            }

            if len < limit || skip + limit >= 5000 {
                break;
            }

            skip += limit;
        }

        Ok(pools)
    }
}
