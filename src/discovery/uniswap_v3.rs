use alloy::primitives::{Address, U256};
use alloy::providers::Provider;
use serde::{Deserialize, Serialize};
use crate::errors::ArlandaError;
use crate::engine::Chain;
use crate::pool::AnyPool;
use crate::pools::UniswapV3Pool;
use super::PoolDiscovery;

pub struct UniswapV3Discovery {
    pub subgraph_url: String,
    /// Override QuoterV2 address for non-mainnet chains / V3 forks. `None`
    /// keeps the pool's default (mainnet Uniswap QuoterV2).
    pub quoter: Option<Address>,
}

impl UniswapV3Discovery {
    pub fn new(subgraph_url: &str) -> Self {
        Self {
            subgraph_url: subgraph_url.to_string(),
            quoter: None,
        }
    }

    /// Set the QuoterV2 address applied to every discovered pool.
    pub fn with_quoter(mut self, quoter: Address) -> Self {
        self.quoter = Some(quoter);
        self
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
    token0: SubgraphToken,
    token1: SubgraphToken,
    // sqrtPrice/liquidity/tick come from the subgraph but are not used: V3 pools
    // are constructed empty and hydrated by the on-chain refresh.
    #[serde(rename = "feeTier")]
    fee_tier: String,
}

#[derive(Deserialize)]
struct SubgraphToken {
    id: String,
    decimals: String,
}

impl PoolDiscovery for UniswapV3Discovery {
    async fn discover<P: Provider + Clone + 'static>(&self, _provider: &P, chain: Chain) -> Result<Vec<AnyPool>, ArlandaError> {
        let client = reqwest::Client::new();
        
        let mut pools: Vec<AnyPool> = Vec::new();
        // The Graph hard-caps `first` at 1000 per request, so "no limit" is
        // realized by id-cursor pagination: page through ALL matching pools 1000
        // at a time, ordered by id, advancing `id_gt` past the last id seen.
        // Unlike `skip` (capped at 5000 by the gateway), id_gt has no ceiling, so
        // every pool above the TVL floor is fetched however many there are.
        let limit = 1000;
        // Min-TVL gate (USD). Chain-aware default ($1M on deep chains, $1 on
        // thin/new chains — see `default_min_tvl_usd`); `V3_MIN_TVL` overrides.
        let min_tvl: u64 = std::env::var("V3_MIN_TVL").ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or_else(|| crate::constants::default_min_tvl_usd(chain));
        // Optional upper-TVL cap (`V3_MAX_TVL`). The giant blue-chip pools are
        // perfectly arbed (zero residual edge), so capping them out and pairing a
        // lower floor concentrates discovery on the mid-tail, where inefficiency
        // actually persists. Unset ⇒ no cap.
        let max_clause = std::env::var("V3_MAX_TVL").ok()
            .and_then(|s| s.parse::<u64>().ok())
            .map(|m| format!(", totalValueLockedUSD_lt: {m}"))
            .unwrap_or_default();

        // Some V3 subgraphs (notably the minimal-schema deployments on newer chains
        // like Monad — PancakeSwap/Swyrl/etc.) expose no USD fields at all. We try
        // the standard TVL-filtered query, and if the schema lacks
        // `totalValueLockedUSD` we fall back to no USD filter — the engine's
        // liquidity filter then trims dust.
        let mut minimal = false;
        // id-cursor; the zero address sorts before every real pool id.
        let mut cursor = String::from("0x0000000000000000000000000000000000000000");
        loop {
            let query = if minimal {
                format!(r#"{{
                    pools(first: {limit}, orderBy: id, orderDirection: asc, where: {{ id_gt: "{cursor}" }}) {{
                        id
                        token0 {{ id decimals }}
                        token1 {{ id decimals }}
                        feeTier
                    }}
                }}"#)
            } else {
                format!(r#"{{
                    pools(first: {limit}, orderBy: id, orderDirection: asc, where: {{ id_gt: "{cursor}", totalValueLockedUSD_gt: {min_tvl}{max_clause} }}) {{
                        id
                        token0 {{ id decimals }}
                        token1 {{ id decimals }}
                        feeTier
                    }}
                }}"#)
            };

            let response = client
                .post(&self.subgraph_url)
                .json(&GraphQLQuery { query: query.to_string() })
                .send()
                .await
                .map_err(|e| ArlandaError::RpcError(format!("The Graph request failed: {}", e)))?;

            let response_text = response
                .text()
                .await
                .map_err(|e| ArlandaError::RpcError(format!("Failed to get Subgraph response text: {}", e)))?;

            // Schema probe: this subgraph has no `totalValueLockedUSD` — retry the
            // same page in minimal mode (id cursor only, no USD filter).
            if !minimal && response_text.contains("totalValueLockedUSD") && response_text.contains("rror") {
                tracing::info!("v3 subgraph {} lacks totalValueLockedUSD — using minimal schema (id cursor, no USD filter)", crate::redact_endpoint(&self.subgraph_url));
                minimal = true;
                continue;
            }

            let data: SubgraphResponse = serde_json::from_str(&response_text)
                .map_err(|e| {
                    tracing::error!("JSON Decode Error: {}. Raw: {}", e, response_text);
                    ArlandaError::RpcError(format!("Failed to parse Subgraph response: {}", e))
                })?;

            let len = data.data.pools.len();
            // Advance the cursor to the last (highest) id in this page before we
            // consume the vec.
            if let Some(last) = data.data.pools.last() {
                cursor = last.id.clone();
            }

            for pool in data.data.pools {
                let id = pool.id.parse::<Address>().map_err(|_| ArlandaError::Internal("Invalid pool address from subgraph".to_string()))?;
                let token0 = pool.token0.id.parse::<Address>().map_err(|_| ArlandaError::Internal("Invalid token0 address from subgraph".to_string()))?;
                let token1 = pool.token1.id.parse::<Address>().map_err(|_| ArlandaError::Internal("Invalid token1 address from subgraph".to_string()))?;
                let token0_decimals = pool.token0.decimals.parse::<u8>().unwrap_or(18);
                let token1_decimals = pool.token1.decimals.parse::<u8>().unwrap_or(18);
                let fee_bps = pool.fee_tier.parse::<u32>().unwrap_or(3000);

                let mut pool = UniswapV3Pool::new(
                    chain,
                    id,
                    token0,
                    token1,
                    token0_decimals,
                    token1_decimals,
                    U256::ZERO, // Will be updated by refresh
                    0,          // Will be updated by refresh
                    0,          // Will be updated by refresh
                    fee_bps,
                );
                if let Some(q) = self.quoter {
                    pool = pool.with_quoter(q);
                }
                pools.push(AnyPool::UniswapV3(pool));
            }

            // A short page is the last page — no id_gt ceiling, so this is the
            // only stop condition.
            if len < limit {
                break;
            }
        }

        Ok(pools)
    }
}
