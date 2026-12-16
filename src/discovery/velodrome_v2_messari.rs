//! Velodrome V2 (Solidly stable/volatile) discovery via the Messari-standardized
//! subgraph schema.
//!
//! The original [`VelodromeDiscovery`](super::velodrome_v2::VelodromeDiscovery)
//! expects a Velodrome-custom `pools { ... isStable }` schema, for which no live
//! Optimism subgraph exists on the decentralized network. The Messari schema
//! (`liquidityPools` with a boolean `_stable` flag) is what is actually indexed,
//! so this discovery parses that instead. It still emits the same
//! `VelodromeV2Stable` / `VelodromeV2Volatile` pool types, classified by `_stable`.

use alloy::primitives::{Address, U256};
use alloy::providers::Provider;
use serde::{Deserialize, Serialize};
use crate::errors::ArlandaError;
use crate::engine::Chain;
use crate::pool::AnyPool;
use crate::pools::{VelodromeV2VolatilePool, VelodromeV2StablePool};
use super::PoolDiscovery;

pub struct VelodromeV2MessariDiscovery {
    pub subgraph_url: String,
}

impl VelodromeV2MessariDiscovery {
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
    #[serde(rename = "liquidityPools")]
    liquidity_pools: Vec<SubgraphPool>,
}

#[derive(Deserialize)]
struct SubgraphPool {
    id: String,
    #[serde(rename = "_stable")]
    stable: bool,
    #[serde(rename = "inputTokens")]
    input_tokens: Vec<SubgraphToken>,
    #[serde(default)]
    fees: Vec<SubgraphFee>,
}

#[derive(Deserialize)]
struct SubgraphToken {
    id: String,
    // Messari `Token.decimals` is an Int (JSON number), unlike Uniswap subgraphs
    // which return it as a string.
    #[serde(default)]
    decimals: Option<u8>,
}

#[derive(Deserialize)]
struct SubgraphFee {
    #[serde(rename = "feePercentage")]
    fee_percentage: Option<String>,
    #[serde(rename = "feeType")]
    fee_type: Option<String>,
}

/// Convert a Messari `feePercentage` (a percent value, e.g. "0.05" == 0.05%)
/// to parts-per-million (0.05% -> 500 ppm). Prefers the trading-fee entry.
fn fee_ppm_from(fees: &[SubgraphFee], is_stable: bool) -> u32 {
    fees.iter()
        .find(|f| f.fee_type.as_deref().map(|t| t.contains("TRADING")).unwrap_or(false))
        .or_else(|| fees.first())
        .and_then(|f| f.fee_percentage.as_deref())
        .and_then(|p| p.parse::<f64>().ok())
        .map(|pct| (pct * 10_000.0).round() as i64)
        .filter(|&v| v > 0)
        .map(|v| v as u32)
        // Fallback to Velodrome V2 defaults if the subgraph omits the fee.
        .unwrap_or(if is_stable { 500 } else { 3000 })
}

impl PoolDiscovery for VelodromeV2MessariDiscovery {
    async fn discover<P: Provider + Clone + 'static>(&self, _provider: &P, chain: Chain) -> Result<Vec<AnyPool>, ArlandaError> {
        let client = reqwest::Client::new();

        let mut pools: Vec<AnyPool> = Vec::new();
        let mut skip = 0;
        let limit = 1000;

        loop {
            let query = format!(r#"{{
                liquidityPools(first: {}, skip: {}, orderBy: totalValueLockedUSD, orderDirection: desc, where: {{ totalValueLockedUSD_gt: 100000 }}) {{
                    id
                    _stable
                    inputTokens {{ id decimals }}
                    fees {{ feePercentage feeType }}
                }}
            }}"#, limit, skip);

            let response = client
                .post(&self.subgraph_url)
                .json(&GraphQLQuery { query })
                .send()
                .await
                .map_err(|e| ArlandaError::RpcError(format!("The Graph request failed: {}", e)))?;

            let data: SubgraphResponse = response
                .json()
                .await
                .map_err(|e| ArlandaError::RpcError(format!("Failed to parse Subgraph response: {}", e)))?;

            if let Some(errors) = &data.errors
                && !errors.is_empty() {
                    return Err(ArlandaError::RpcError(format!("Subgraph returned errors: {:?}", errors)));
                }

            let subgraph_data = data.data.ok_or_else(|| ArlandaError::RpcError("No data in Subgraph response".to_string()))?;
            let len = subgraph_data.liquidity_pools.len();

            for pool in subgraph_data.liquidity_pools {
                // Velodrome pools are 2-token; skip anything malformed.
                if pool.input_tokens.len() != 2 {
                    continue;
                }

                let id = match pool.id.parse::<Address>() {
                    Ok(a) => a,
                    Err(_) => continue,
                };

                // Order tokens by address ascending to match the on-chain
                // token0 < token1 convention (Velodrome sorts at pool creation),
                // so reserves fetched during refresh map correctly.
                let mut toks: Vec<(Address, u8)> = Vec::with_capacity(2);
                let mut malformed = false;
                for t in &pool.input_tokens {
                    match t.id.parse::<Address>() {
                        Ok(addr) => toks.push((addr, t.decimals.unwrap_or(18))),
                        Err(_) => { malformed = true; break; }
                    }
                }
                if malformed {
                    continue;
                }
                toks.sort_by_key(|a| a.0);
                let (token0, token0_decimals) = toks[0];
                let (token1, token1_decimals) = toks[1];

                let fee_ppm = fee_ppm_from(&pool.fees, pool.stable);

                let any = if pool.stable {
                    AnyPool::VelodromeV2Stable(VelodromeV2StablePool {
                        chain,
                        id,
                        tokens: [token0, token1],
                        token0_decimals,
                        token1_decimals,
                        reserve0: U256::ZERO,
                        reserve1: U256::ZERO,
                        fee_ppm,
                        stale: true,
                        router: None,
                        factory: None,
                        route_with_factory: true,
                    })
                } else {
                    AnyPool::VelodromeV2Volatile(VelodromeV2VolatilePool {
                        chain,
                        id,
                        tokens: [token0, token1],
                        token0_decimals,
                        token1_decimals,
                        reserve0: U256::ZERO,
                        reserve1: U256::ZERO,
                        fee_ppm,
                        stale: true,
                        router: None,
                        factory: None,
                        route_with_factory: true,
                    })
                };
                pools.push(any);
            }

            if len < limit || skip + limit >= 5000 {
                break;
            }
            skip += limit;
        }

        Ok(pools)
    }
}
