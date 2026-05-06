use alloy::primitives::{Address, U256};
use alloy::providers::Provider;
use serde::{Deserialize, Serialize};
use crate::errors::ArlandaError;
use crate::engine::Chain;
use crate::pool::AnyPool;
use crate::pools::SkyPool;
use super::PoolDiscovery;

const RAY: u128 = 1_000_000_000_000_000_000_000_000_000u128;

const USDS: &str = "0xdc035d45d973E3EC169d22766439399F43e44331";
const USDC: &str = "0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48";
const SUSDS: &str = "0xa3931d71877C0E7a3148CB7Eb4463524FEc27fbD";


pub struct SkyDiscovery {
    pub subgraph_url: String,
    pub usds_address: Option<Address>,
    pub usdc_address: Option<Address>,
    pub susds_address: Option<Address>,
}

impl SkyDiscovery {
    pub fn new(subgraph_url: &str) -> Self {
        Self {
            subgraph_url: subgraph_url.to_string(),
            usds_address: USDS.parse().ok(),
            usdc_address: USDC.parse().ok(),
            susds_address: SUSDS.parse().ok(),
        }
    }

    pub fn with_tokens(subgraph_url: &str, usds: Address, usdc: Address, susds: Address) -> Self {
        Self {
            subgraph_url: subgraph_url.to_string(),
            usds_address: Some(usds),
            usdc_address: Some(usdc),
            susds_address: Some(susds),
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
    ilks: Vec<SubgraphIlk>,
}

#[derive(Deserialize)]
struct SubgraphIlk {
    id: String,
    gem: String,
    #[serde(rename = "rate")]
    rate: String,
}

impl PoolDiscovery for SkyDiscovery {
    async fn discover<P: Provider>(&self, _provider: &P, chain: Chain) -> Result<Vec<AnyPool>, ArlandaError> {
        let client = reqwest::Client::new();
        
        let mut pools: Vec<AnyPool> = Vec::new();

        // Add USDS/USDC 1:1 pair if addresses are known
        if let (Some(usds), Some(usdc)) = (self.usds_address, self.usdc_address) {
            pools.push(AnyPool::Sky(SkyPool::usds_usdc_pair(chain, usds, usdc)));
            pools.push(AnyPool::Sky(SkyPool::usds_usdc_pair(chain, usdc, usds))); // Reverse pair
        }

        // Fetch Sky Protocol ilks data from subgraph
        let mut skip = 0;
        let limit = 1000;

        loop {
            let query = format!(r#"{{
                ilks(first: {}, skip: {}, orderBy: rate, orderDirection: desc) {{
                    id
                    gem
                    rate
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

            let len = data.data.ilks.len();

            // Add sUSDS/USDS pair if sUSDS is known
            if let Some(susds) = self.susds_address {
                for ilk in data.data.ilks.iter() {
                    let gem = ilk.gem.parse::<Address>()
                        .map_err(|_| ArlandaError::Internal("Invalid gem address from subgraph".to_string()))?;
                    
                    // Parse rate as RAY (1 RAY = 1e27)
                    let rate_str = ilk.rate.replace(".", "");
                    let rate = U256::from_str_radix(&rate_str, 10)
                        .unwrap_or(U256::from(RAY));

                    // sUSDS/gem pair with rate
                    if gem != susds {
                        pools.push(AnyPool::Sky(SkyPool::susds_usds_pair(chain, susds, gem, rate)));
                        pools.push(AnyPool::Sky(SkyPool::susds_usds_pair(chain, gem, susds, rate)));
                    }
                }
            }

            // Also create ilk-to-ilk pairs
            for (i, ilk1) in data.data.ilks.iter().enumerate() {
                for ilk2 in data.data.ilks.iter().skip(i + 1) {
                    let pool_id = ilk1.id.parse::<Address>()
                        .map_err(|_| ArlandaError::Internal("Invalid pool address from subgraph".to_string()))?;
                    let token0 = ilk1.gem.parse::<Address>()
                        .map_err(|_| ArlandaError::Internal("Invalid token0 address from subgraph".to_string()))?;
                    let token1 = ilk2.gem.parse::<Address>()
                        .map_err(|_| ArlandaError::Internal("Invalid token1 address from subgraph".to_string()))?;

                    pools.push(AnyPool::Sky(SkyPool::new(
                        chain,
                        pool_id,
                        token0,
                        token1,
                        U256::ZERO,
                        U256::ZERO,
                        0,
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
