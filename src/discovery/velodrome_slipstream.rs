use alloy::primitives::{Address, U256};
use alloy::providers::Provider;
use alloy::sol;
use serde::{Deserialize, Serialize};
use crate::errors::ArlandaError;
use crate::engine::Chain;
use crate::pool::AnyPool;
use crate::pools::VelodromeSlipstreamPool;
use super::PoolDiscovery;

sol! {
    #[sol(rpc)]
    interface ISlipstreamPoolExec {
        function factory() external view returns (address);
        function tickSpacing() external view returns (int24);
    }
}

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
    #[serde(rename = "tickSpacing")]
    tick_spacing: Option<String>,
}

#[derive(Deserialize)]
struct SubgraphToken {
    id: String,
    #[serde(default)]
    decimals: Option<String>,
}

const SLIPSTREAM_MAX_ATTEMPTS: u32 = 4;

/// Whether a GraphQL error string looks like a transient gateway/indexer issue
/// worth retrying, as opposed to a permanent query/schema error.
fn is_transient_subgraph_error(msg: &str) -> bool {
    let m = msg.to_lowercase();
    m.contains("bad indexers")
        || m.contains("unavailable")
        || m.contains("too far behind")
        || m.contains("timeout")
}

/// Fetch one page of the subgraph query, retrying transient gateway/indexer
/// failures with exponential backoff (500ms, 1s, 2s). Permanent errors (e.g.
/// schema mismatches) fail immediately.
async fn fetch_page(
    client: &reqwest::Client,
    url: &str,
    query: String,
) -> Result<SubgraphData, ArlandaError> {
    let mut attempt = 0u32;
    loop {
        attempt += 1;
        let outcome: Result<SubgraphData, (ArlandaError, bool)> = async {
            let response = client
                .post(url)
                .json(&GraphQLQuery { query: query.clone() })
                .send()
                .await
                .map_err(|e| (ArlandaError::RpcError(format!("The Graph request failed: {}", e)), true))?;

            let data: SubgraphResponse = response
                .json()
                .await
                .map_err(|e| (ArlandaError::RpcError(format!("Failed to parse Subgraph response: {}", e)), true))?;

            if let Some(errors) = &data.errors
                && !errors.is_empty() {
                    let msg = format!("{:?}", errors);
                    let transient = is_transient_subgraph_error(&msg);
                    return Err((ArlandaError::RpcError(format!("Subgraph returned errors: {}", msg)), transient));
                }

            data.data.ok_or_else(|| (ArlandaError::RpcError("No data in Subgraph response".to_string()), true))
        }
        .await;

        match outcome {
            Ok(d) => return Ok(d),
            Err((e, transient)) => {
                if transient && attempt < SLIPSTREAM_MAX_ATTEMPTS {
                    let backoff = std::time::Duration::from_millis(500u64 * (1u64 << (attempt - 1)));
                    tracing::warn!(
                        "Velodrome Slipstream subgraph attempt {}/{} failed (transient): {} — retrying in {:?}",
                        attempt, SLIPSTREAM_MAX_ATTEMPTS, e, backoff
                    );
                    tokio::time::sleep(backoff).await;
                    continue;
                }
                return Err(e);
            }
        }
    }
}

impl PoolDiscovery for VelodromeSlipstreamDiscovery {
    async fn discover<P: Provider + Clone + 'static>(&self, provider: &P, chain: Chain) -> Result<Vec<AnyPool>, ArlandaError> {
        let client = reqwest::Client::new();
        
        let mut pools: Vec<AnyPool> = Vec::new();
        let mut skip = 0;
        let limit = 1000;
        // Velodrome's own subgraphs expose `tickSpacing`; some Slipstream-fork
        // subgraphs (e.g. Aerodrome "Base Full") use the plain Uniswap-V3 schema
        // which lacks it. Start optimistic, drop the field on a schema error.
        let mut include_tick_spacing = true;
        // SLIPSTREAM_MIN_TVL (USD) overrides the default $100k discovery floor.
        let min_tvl: u64 = std::env::var("SLIPSTREAM_MIN_TVL").ok().and_then(|s| s.parse().ok()).unwrap_or(100000);

        loop {
            // Velodrome Slipstream subgraphs use Uniswap V3-style schema:
            // entity `Pool`, TVL field `totalValueLockedUSD`, fee tier in ppm via `feeTier`.
            let ts_field = if include_tick_spacing { "tickSpacing" } else { "" };
            let query = format!(r#"{{
                pools(first: {}, skip: {}, orderBy: totalValueLockedUSD, orderDirection: desc, where: {{ totalValueLockedUSD_gt: {min_tvl} }}) {{
                    id
                    token0 {{ id decimals }}
                    token1 {{ id decimals }}
                    feeTier
                    {ts}
                }}
            }}"#, limit, skip, min_tvl = min_tvl, ts = ts_field);

            // The Graph gateway intermittently returns "bad indexers /
            // database unavailable / too far behind" for this subgraph; the
            // gateway routes across indexers, so a retry usually lands on a
            // healthy one. Retry transient failures with backoff.
            let subgraph_data = match fetch_page(&client, &self.subgraph_url, query).await {
                Ok(d) => d,
                // Subgraph has no `tickSpacing` field (Uniswap-V3-schema fork) —
                // retry this same page without it; spacing defaults to 100 below.
                Err(ArlandaError::RpcError(ref msg)) if include_tick_spacing && msg.contains("tickSpacing") => {
                    tracing::info!("velodrome_slipstream: subgraph lacks `tickSpacing` field — retrying without it (spacing will default)");
                    include_tick_spacing = false;
                    continue;
                }
                Err(e) => return Err(e),
            };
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
                // CL tickSpacing (keys the execution swap; default 100 if absent).
                let tick_spacing = pool.tick_spacing
                    .and_then(|t| t.parse::<i32>().ok())
                    .unwrap_or(100);

                let pool = AnyPool::VelodromeSlipstream(VelodromeSlipstreamPool {
                    id,
                    tokens: [token0, token1],
                    sqrt_price_x96: U256::ZERO,
                    liquidity: 0,
                    tick: 0,
                    fee_ppm,
                    tick_spacing,
                    token0_decimals,
                    token1_decimals,
                    chain,
                    router: None,
                    stale: false,
                });
                
                pools.push(pool);
            }

            if len < limit || skip + limit >= 5000 {
                break;
            }
            skip += limit;
        }

        // Per-pool execution resolution. A chain's Slipstream subgraph
        // mixes factory generations (Base: legacy x3 + Aero; OP: legacy
        // x2), each with its own single-factory SwapRouter, and the Base
        // subgraph schema has no tickSpacing (defaulted to 100 above,
        // wrong for most pools). Read each pool's `factory()` +
        // `tickSpacing()` on-chain and resolve the router by factory;
        // unknown factory / failed read => router stays None and the leg
        // is skipped at encode time (fail closed — never route through a
        // sibling factory's router, which would hit a different pool).
        resolve_pool_exec(provider, chain, &mut pools).await;

        Ok(pools)
    }
}

/// Fill `tick_spacing` (on-chain truth) and `router` (by pool factory)
/// for subgraph-discovered Slipstream pools, tolerant multicall batches.
async fn resolve_pool_exec<P: Provider>(provider: &P, chain: Chain, pools: &mut [AnyPool]) {
    let mut resolved = 0usize;
    let mut unknown_factory = 0usize;
    for chunk in pools.chunks_mut(200) {
        let mut mc_factory = provider.multicall().dynamic();
        let mut mc_ts = provider.multicall().dynamic();
        for pool in chunk.iter() {
            if let AnyPool::VelodromeSlipstream(p) = pool {
                let c = ISlipstreamPoolExec::new(p.id, provider);
                mc_factory = mc_factory.add_dynamic(c.factory());
                mc_ts = mc_ts.add_dynamic(c.tickSpacing());
            }
        }
        let (factories, spacings) = match futures::join!(
            mc_factory.try_aggregate(false),
            mc_ts.try_aggregate(false),
        ) {
            (Ok(f), Ok(t)) => (f, t),
            _ => {
                tracing::warn!("velodrome_slipstream: factory/tickSpacing batch failed — chunk pools stay router-less");
                continue;
            }
        };
        let mut idx = 0usize;
        for pool in chunk.iter_mut() {
            if let AnyPool::VelodromeSlipstream(p) = pool {
                if let Some(Ok(ts)) = spacings.get(idx) {
                    p.tick_spacing = ts.as_i32();
                }
                match factories.get(idx).and_then(|r| r.as_ref().ok()).copied() {
                    Some(factory) => {
                        p.router = crate::constants::slipstream_router_for_factory(chain, factory);
                        if p.router.is_some() { resolved += 1; } else { unknown_factory += 1; }
                    }
                    None => unknown_factory += 1,
                }
                idx += 1;
            }
        }
    }
    tracing::info!(
        "velodrome_slipstream: execution router resolved for {resolved} pool(s), {unknown_factory} unknown-factory/router-less");
}

