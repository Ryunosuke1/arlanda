use alloy::primitives::{Address, U256};
use alloy::providers::Provider;
use serde::{Deserialize, Serialize};
use crate::errors::ArlandaError;
use crate::engine::Chain;
use crate::pool::AnyPool;
use crate::pools::{
    VelodromeV2VolatilePool, VelodromeV2StablePool,
    VelodromeSlipstreamPool,
};
use super::PoolDiscovery;

pub struct VelodromeSlipstreamDiscovery {
    pub subgraph_url: String,
}

impl VelodromeSlipstreamDiscovery {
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
    data: Option<SubgraphData>,
    errors: Option<Vec<serde_json::Value>>,
}

#[derive(Deserialize)]
struct SubgraphData {
    pools: Vec<SubgraphPool>,
}

#[derive(Deserialize)]
struct SubgraphPool {
    id: String,
    token0: SubgraphToken,
    token1: SubgraphToken,
    #[serde(rename = "feeTier")]
    fee_tier: Option<String>,
}

#[derive(Deserialize)]
struct SubgraphToken {
    id: String,
    #[serde(default)]
    decimals: Option<String>,
}

impl PoolDiscovery for VelodromeSlipstreamDiscovery {
    async fn discover<P: Provider>(&self, _provider: &P, chain: Chain) -> Result<Vec<AnyPool>, ArlandaError> {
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
                    feeTier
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

            if let Some(errors) = &data.errors {
                if !errors.is_empty() {
                    return Err(ArlandaError::RpcError(format!("Subgraph returned errors: {:?}", errors)));
                }
            }

            let subgraph_data = data.data.ok_or_else(|| ArlandaError::RpcError("No data in Subgraph response".to_string()))?;
            let len = subgraph_data.pools.len();

            for pool in subgraph_data.pools {
                let id = pool.id.parse::<Address>()
                    .map_err(|_| ArlandaError::Internal("Invalid pool address from subgraph".to_string()))?;
                let token0 = pool.token0.id.parse::<Address>()
                    .map_err(|_| ArlandaError::Internal("Invalid token0 address from subgraph".to_string()))?;
                let token1 = pool.token1.id.parse::<Address>()
                    .map_err(|_| ArlandaError::Internal("Invalid token1 address from subgraph".to_string()))?;
                
                let token0_decimals = pool.token0.decimals
                    .and_then(|d| d.parse::<u8>().ok())
                    .unwrap_or(18);
                let token1_decimals = pool.token1.decimals
                    .and_then(|d| d.parse::<u8>().ok())
                    .unwrap_or(18);
                
                // Extract fee from feeTier (e.g., "500" => 500 ppm = 0.05%)
                let fee_ppm = pool.fee_tier
                    .and_then(|f| f.parse::<u32>().ok())
                    .unwrap_or(1u32);

                // Velodrome pools are either Stable (concentrated) or Volatile (constant product)
                // For now, treat all as Volatile V2 pools (they handle both)
                let pool = AnyPool::VelodromeSlipstream(VelodromeSlipstreamPool {
                    id,
                    tokens: [token0, token1],
                    sqrt_price_x96: U256::ZERO,
                    liquidity: 0,
                    tick: 0,
                    fee_ppm,
                    token0_decimals,
                    token1_decimals,
                    chain,
                    stale: false,
                });
                
                pools.push(pool);
            }

            if len < limit || skip + limit >= 5000 {
                break;
            }
            skip += limit;
        }

        Ok(pools)
    }
}

