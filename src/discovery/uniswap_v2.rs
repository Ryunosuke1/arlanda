use alloy::primitives::{Address, U256};
use alloy::providers::Provider;
use serde::{Deserialize, Serialize};
use crate::errors::ArlandaError;
use crate::engine::Chain;
use crate::pool::AnyPool;
use crate::pools::UniswapV2Pool;
use super::PoolDiscovery;

pub struct UniswapV2Discovery {
    pub subgraph_url: String,
}

impl UniswapV2Discovery {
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
    pairs: Vec<SubgraphPair>,
}

#[derive(Deserialize)]
struct SubgraphPair {
    id: String,
    token0: SubgraphToken,
    token1: SubgraphToken,
    #[serde(rename = "reserve0")]
    _reserve0: String,
    #[serde(rename = "reserve1")]
    _reserve1: String,
}

#[derive(Deserialize)]
struct SubgraphToken {
    id: String,
    decimals: String,
}

impl PoolDiscovery for UniswapV2Discovery {
    async fn discover<P: Provider + Clone + 'static>(&self, _provider: &P, chain: Chain) -> Result<Vec<AnyPool>, ArlandaError> {
        let client = reqwest::Client::new();
        
        let mut pools: Vec<AnyPool> = Vec::new();
        let mut skip = 0;
        let limit = 1000;

        loop {
            let query = format!(r#"{{
                pairs(first: {}, skip: {}, orderBy: reserveUSD, orderDirection: desc, where: {{ reserveUSD_gt: 1000000 }}) {{
                    id
                    token0 {{ id decimals }}
                    token1 {{ id decimals }}
                    reserve0
                    reserve1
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

            let len = data.data.pairs.len();

            for pair in data.data.pairs {
                let id = pair.id.parse::<Address>().map_err(|_| ArlandaError::Internal("Invalid pool address from subgraph".to_string()))?;
                let token0 = pair.token0.id.parse::<Address>().map_err(|_| ArlandaError::Internal("Invalid token0 address from subgraph".to_string()))?;
                let token1 = pair.token1.id.parse::<Address>().map_err(|_| ArlandaError::Internal("Invalid token1 address from subgraph".to_string()))?;
                let token0_decimals = pair.token0.decimals.parse::<u8>().unwrap_or(18);
                let token1_decimals = pair.token1.decimals.parse::<u8>().unwrap_or(18);

                // Note: Reserves will be updated later by PoolEnumerator::refresh_pools
                pools.push(AnyPool::UniswapV2(UniswapV2Pool::new(
                    chain,
                    id,
                    token0,
                    token1,
                    token0_decimals,
                    token1_decimals,
                    U256::ZERO,
                    U256::ZERO,
                )));
            }

            if len < limit || skip + limit >= 1000 {
                break;
            }
            skip += limit;
        }

        Ok(pools)
    }
}
