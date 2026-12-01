//! Balancer V2 weighted-pool discovery via the Balancer GraphQL API
//! (`api-v3.balancer.fi`).
//!
//! Balancer has no Uniswap-style per-pool factory and no reliable Graph gateway
//! subgraph, but it serves a first-party GraphQL API that returns every pool with
//! its tokens, weights, balances and swap fee — TVL-filterable, so we fetch only
//! liquid pools in one round trip instead of scanning ~13M blocks of Vault events.
//! Live balances are still re-read on-chain by the enumerator's refresh pass; the
//! API balances are just the initial snapshot.

use alloy::primitives::{Address, B256, U256};
use alloy::providers::Provider;
use serde::{Deserialize, Serialize};

use crate::engine::Chain;
use crate::errors::ArlandaError;
use crate::pool::AnyPool;
use crate::pools::BalancerPool;
use super::PoolDiscovery;

/// Default Balancer GraphQL endpoint (overridable via `BALANCER_API_URL`).
const BALANCER_API_URL: &str = "https://api-v3.balancer.fi/graphql";
/// Only fetch pools above this USD TVL (the API filters server-side).
const MIN_TVL_USD: u64 = 250_000;
const WAD: f64 = 1e18;

pub struct BalancerDiscovery {
    /// Vault singleton — the swap/quote target stored on every emitted pool.
    pub vault: Address,
    pub api_url: String,
}

impl BalancerDiscovery {
    pub fn new(vault: Address) -> Self {
        let api_url = std::env::var("BALANCER_API_URL")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| BALANCER_API_URL.to_string());
        Self { vault, api_url }
    }
}

/// Balancer API `GqlChain` enum value for a chain (None = unsupported here).
fn balancer_chain(chain: Chain) -> Option<&'static str> {
    match chain {
        Chain::Ethereum => Some("MAINNET"),
        Chain::Arbitrum => Some("ARBITRUM"),
        Chain::Optimism => Some("OPTIMISM"),
        Chain::Base => Some("BASE"),
        Chain::Polygon => Some("POLYGON"),
        Chain::Avalanche => Some("AVALANCHE"),
        _ => None,
    }
}

#[derive(Serialize)]
struct GraphQLQuery { query: String }

#[derive(Deserialize)]
struct ApiResponse { data: Option<ApiData>, #[serde(default)] errors: Vec<serde_json::Value> }
#[derive(Deserialize)]
struct ApiData { #[serde(rename = "poolGetPools")] pools: Vec<ApiPool> }
#[derive(Deserialize)]
struct ApiPool {
    id: String,
    address: String,
    #[serde(rename = "dynamicData")]
    dynamic_data: ApiDynamic,
    #[serde(rename = "poolTokens")]
    pool_tokens: Vec<ApiToken>,
}
#[derive(Deserialize)]
struct ApiDynamic { #[serde(rename = "swapFee")] swap_fee: String }
#[derive(Deserialize)]
struct ApiToken { address: String, decimals: u8, weight: Option<String>, balance: String }

/// Parse a decimal-fraction string ("0.2", "0.00292") to 1e18 fixed point.
fn frac_to_wad(s: &str) -> U256 {
    let f: f64 = s.parse().unwrap_or(0.0);
    if f <= 0.0 { return U256::ZERO; }
    U256::from((f * WAD) as u128)
}

/// Parse a human-readable balance ("1037.475") to raw units (× 10^decimals).
fn human_to_raw(s: &str, decimals: u8) -> U256 {
    let f: f64 = s.parse().unwrap_or(0.0);
    if f <= 0.0 { return U256::ZERO; }
    let raw = f * 10f64.powi(decimals as i32);
    if raw >= u128::MAX as f64 { U256::from(u128::MAX) } else { U256::from(raw as u128) }
}

impl PoolDiscovery for BalancerDiscovery {
    async fn discover<P: Provider + Clone + 'static>(&self, _provider: &P, chain: Chain) -> Result<Vec<AnyPool>, ArlandaError> {
        let Some(gql_chain) = balancer_chain(chain) else {
            tracing::info!("balancer: chain {:?} not served by the Balancer API — skipped", chain);
            return Ok(vec![]);
        };
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(25))
            .build()
            .map_err(|e| ArlandaError::RpcError(format!("http client: {}", e)))?;
        let mut pools: Vec<AnyPool> = Vec::new();
        let mut skip = 0usize;
        let page = 1000usize;

        loop {
            // WEIGHTED pools only (the math family we support); TVL-filtered.
            let query = format!(r#"{{
                poolGetPools(first: {page}, skip: {skip}, where: {{ chainIn: [{gql_chain}], poolTypeIn: [WEIGHTED], minTvl: {min_tvl} }}, orderBy: totalLiquidity, orderDirection: desc) {{
                    id
                    address
                    dynamicData {{ swapFee }}
                    poolTokens {{ address decimals weight balance }}
                }}
            }}"#, page = page, skip = skip, gql_chain = gql_chain, min_tvl = MIN_TVL_USD);

            // Retry transient transport/decode errors before giving up the venue.
            let mut body: Option<ApiResponse> = None;
            let mut last_err = String::new();
            for attempt in 0u64..4 {
                match client.post(&self.api_url).json(&GraphQLQuery { query: query.clone() }).send().await {
                    Ok(resp) => match resp.json::<ApiResponse>().await {
                        Ok(b) => { body = Some(b); break; }
                        Err(e) => last_err = format!("decode: {}", e),
                    },
                    Err(e) => last_err = format!("send: {}", e),
                }
                tokio::time::sleep(std::time::Duration::from_millis(200 * (attempt + 1))).await;
            }
            let body = body.ok_or_else(|| ArlandaError::RpcError(format!("Balancer API request failed after retries: {}", last_err)))?;
            if !body.errors.is_empty() {
                return Err(ArlandaError::RpcError(format!("Balancer API errors: {:?}", body.errors)));
            }
            let Some(data) = body.data else { break };
            let batch = data.pools;
            let len = batch.len();

            for p in batch {
                let Ok(pool_id) = p.id.parse::<B256>() else { continue };
                let Ok(addr) = p.address.parse::<Address>() else { continue };
                let swap_fee = frac_to_wad(&p.dynamic_data.swap_fee);
                // Resolve each token's address/decimals/weight/raw-balance once.
                let toks: Vec<(Address, u8, U256, U256)> = p.pool_tokens.iter().filter_map(|t| {
                    let a = t.address.parse::<Address>().ok()?;
                    let w = frac_to_wad(t.weight.as_deref().unwrap_or("0"));
                    if w.is_zero() { return None; } // skip phantom BPT / non-weighted legs
                    let bal = human_to_raw(&t.balance, t.decimals);
                    Some((a, t.decimals, w, bal))
                }).collect();
                // Emit one BalancerPool per tradeable token pair.
                for i in 0..toks.len() {
                    for j in (i + 1)..toks.len() {
                        let (ti, di, wi, bi) = toks[i];
                        let (tj, dj, wj, bj) = toks[j];
                        pools.push(AnyPool::Balancer(BalancerPool::new(
                            chain, self.vault, pool_id, addr,
                            ti, tj, di, dj, bi, bj, wi, wj, swap_fee,
                        )));
                    }
                }
            }

            if len < page { break; }
            skip += page;
        }
        let v2_pairs = pools.len();

        // Balancer V3 STABLE pools — Balancer's stable liquidity migrated to V3.
        // V3 has no bytes32 poolId (the pool address is the id) and quotes through
        // the V3 Router, not the V2 Vault. Stable pools have null weights, so we
        // assign 0.5/0.5 for the in-memory constant-product proxy; the Router
        // quote is the exact gate, and balances stay at the API snapshot.
        let v3_query = format!(r#"{{
            poolGetPools(first: 200, where: {{ chainIn: [{gql_chain}], protocolVersionIn: [3], poolTypeIn: [STABLE], minTvl: {min_tvl} }}, orderBy: totalLiquidity, orderDirection: desc) {{
                id address dynamicData {{ swapFee }} poolTokens {{ address decimals weight balance }}
            }}
        }}"#, gql_chain = gql_chain, min_tvl = MIN_TVL_USD);
        match fetch_api(&client, &self.api_url, v3_query).await {
            Ok(data) => {
                let half = U256::from(500_000_000_000_000_000u128); // 0.5e18
                for p in data.pools {
                    let Ok(addr) = p.address.parse::<Address>() else { continue };
                    let swap_fee = frac_to_wad(&p.dynamic_data.swap_fee);
                    let toks: Vec<(Address, u8, U256)> = p.pool_tokens.iter().filter_map(|t| {
                        let a = t.address.parse::<Address>().ok()?;
                        Some((a, t.decimals, human_to_raw(&t.balance, t.decimals)))
                    }).collect();
                    for i in 0..toks.len() {
                        for j in (i + 1)..toks.len() {
                            let (ti, di, bi) = toks[i];
                            let (tj, dj, bj) = toks[j];
                            pools.push(AnyPool::Balancer(
                                BalancerPool::new(chain, crate::constants::BALANCER_V3_VAULT, B256::ZERO, addr, ti, tj, di, dj, bi, bj, half, half, swap_fee)
                                    .with_v3_router(crate::constants::BALANCER_V3_ROUTER),
                            ));
                        }
                    }
                }
            }
            Err(e) => tracing::warn!("balancer: V3 STABLE fetch failed ({}) — V2 weighted only", e),
        }

        tracing::info!("balancer: {} V2-weighted + {} V3-stable pool-pairs ({:?})", v2_pairs, pools.len() - v2_pairs, chain);
        Ok(pools)
    }
}

/// One retrying Balancer API request (transient transport/decode errors).
async fn fetch_api(client: &reqwest::Client, url: &str, query: String) -> Result<ApiData, ArlandaError> {
    let mut body: Option<ApiResponse> = None;
    let mut last = String::new();
    for attempt in 0u64..4 {
        match client.post(url).json(&GraphQLQuery { query: query.clone() }).send().await {
            Ok(resp) => match resp.json::<ApiResponse>().await {
                Ok(b) => { body = Some(b); break; }
                Err(e) => last = format!("decode: {}", e),
            },
            Err(e) => last = format!("send: {}", e),
        }
        tokio::time::sleep(std::time::Duration::from_millis(200 * (attempt + 1))).await;
    }
    let body = body.ok_or_else(|| ArlandaError::RpcError(format!("Balancer API failed: {}", last)))?;
    if !body.errors.is_empty() {
        return Err(ArlandaError::RpcError(format!("Balancer API errors: {:?}", body.errors)));
    }
    body.data.ok_or_else(|| ArlandaError::RpcError("Balancer API: no data".into()))
}
