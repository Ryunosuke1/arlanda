use alloy::primitives::{Address, U256};
use alloy::providers::Provider;
use serde::{Deserialize, Serialize};
use crate::errors::ArlandaError;
use crate::engine::Chain;
use crate::pool::AnyPool;
use crate::pools::CurvePool;
use super::PoolDiscovery;

pub struct CurveDiscovery {
    pub subgraph_url: String,
}

impl CurveDiscovery {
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
    pools: Vec<SubgraphPool>,
}

#[derive(Deserialize)]
struct SubgraphPool {
    id: String,
    coins: Vec<SubgraphToken>,
    #[serde(rename = "balances")]
    _balances: Vec<String>,
    #[serde(rename = "A")]
    amp: u64,
    #[serde(rename = "fee")]
    _fee: String,
}

#[derive(Deserialize)]
struct SubgraphToken {
    id: String,
    decimals: String,
}

impl PoolDiscovery for CurveDiscovery {
    async fn discover<P: Provider + Clone + 'static>(&self, _provider: &P, chain: Chain) -> Result<Vec<AnyPool>, ArlandaError> {
        let client = reqwest::Client::new();
        
        let mut pools: Vec<AnyPool> = Vec::new();
        let mut skip = 0;
        let limit = 1000;

        loop {
            let query = format!(r#"{{
                pools(first: {}, skip: {}, orderBy: tvl, orderDirection: desc) {{
                    id
                    coins {{ id decimals }}
                    balances
                    A
                    fee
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

            let len = data.data.pools.len();

            for pool in data.data.pools {
                // Only process pools with exactly 2 coins for now
                if pool.coins.len() < 2 {
                    continue;
                }

                let id = pool.id.parse::<Address>().map_err(|_| ArlandaError::Internal("Invalid pool address from subgraph".to_string()))?;
                let token0 = pool.coins[0].id.parse::<Address>().map_err(|_| ArlandaError::Internal("Invalid token0 address from subgraph".to_string()))?;
                let token1 = pool.coins[1].id.parse::<Address>().map_err(|_| ArlandaError::Internal("Invalid token1 address from subgraph".to_string()))?;
                let token0_decimals = pool.coins[0].decimals.parse::<u8>().unwrap_or(18);
                let token1_decimals = pool.coins[1].decimals.parse::<u8>().unwrap_or(18);

                let fee_ppm = 400; // Curve typically charges 0.04% fee (400 ppm)

                // Note: Reserves will be updated later by PoolEnumerator::refresh_pools
                pools.push(AnyPool::Curve(CurvePool::new(
                    chain,
                    id,
                    token0,
                    token1,
                    token0_decimals,
                    token1_decimals,
                    U256::ZERO,
                    U256::ZERO,
                    pool.amp,
                    fee_ppm,
                )));
            }

            if len < limit || skip + limit >= 5000 {
                break;
            }

            skip += limit;
        }

        Ok(pools)
    }
}
