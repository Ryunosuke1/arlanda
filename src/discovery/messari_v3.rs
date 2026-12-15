//! Uniswap-V3-fork discovery via a Messari-standardized subgraph
//! (`liquidityPools` schema), used for forks that publish a Messari subgraph but
//! not a Uniswap-schema one — e.g. SushiSwap V3 on Ethereum.
//!
//! Messari encodes the V3 fee tier as a `FIXED_TRADING_FEE` percentage (e.g.
//! "0.3"); we convert that to Uniswap fee units (0.3% → 3000) and attach the
//! fork's QuoterV2 so on-chain quotes hit the right contract, exactly like the
//! Uniswap-schema and on-chain V3 discoveries.

use alloy::primitives::{Address, U256};
use alloy::providers::Provider;
use serde::{Deserialize, Serialize};

use crate::engine::Chain;
use crate::errors::ArlandaError;
use crate::pool::AnyPool;
use crate::pools::UniswapV3Pool;
use super::PoolDiscovery;

/// Only fetch pools above this USD TVL (server-side filter).
const MIN_TVL_USD: u64 = 250_000;
/// Stop after this many pools (TVL-desc), a safety bound on huge subgraphs.
const MAX_POOLS: usize = 5000;

pub struct MessariV3Discovery {
    pub subgraph_url: String,
    pub quoter: Option<Address>,
    pub router: Option<Address>,
}

impl MessariV3Discovery {
    pub fn new(subgraph_url: &str) -> Self {
        Self { subgraph_url: subgraph_url.to_string(), quoter: None, router: None }
    }
    pub fn with_quoter(mut self, quoter: Address) -> Self {
        self.quoter = Some(quoter);
        self
    }
    pub fn with_router(mut self, router: Address) -> Self {
        self.router = Some(router);
        self
    }
}

#[derive(Serialize)]
struct GraphQLQuery { query: String }

// Resilient decode: the gateway returns `{"data":null,"errors":[…]}` under load,
// and some meme tokens report `decimals: null` — both would otherwise fail the whole
// `.json::<Resp>()` and drop the venue. Everything optional; bad rows are skipped.
#[derive(Deserialize)]
struct Resp {
    #[serde(default)] data: Option<RespData>,
    #[serde(default)] errors: Option<serde_json::Value>,
}
#[derive(Deserialize, Default)]
struct RespData { #[serde(rename = "liquidityPools", default)] pools: Vec<MessariPool> }
#[derive(Deserialize)]
struct MessariPool {
    id: String,
    #[serde(rename = "inputTokens", default)]
    input_tokens: Vec<MessariToken>,
    #[serde(default)]
    fees: Vec<MessariFee>,
}
#[derive(Deserialize)]
struct MessariToken { id: String, decimals: Option<u8> }
#[derive(Deserialize)]
struct MessariFee {
    #[serde(rename = "feePercentage")]
    fee_percentage: Option<String>,
    #[serde(rename = "feeType")]
    fee_type: String,
}

/// Messari fee percent ("0.3") -> Uniswap fee units (3000). Prefers the pool's
/// trading fee; falls back to the LP fee.
fn fee_units(fees: &[MessariFee]) -> Option<u32> {
    let pick = fees.iter()
        .find(|f| f.fee_type == "FIXED_TRADING_FEE" || f.fee_type == "TIERED_TRADING_FEE")
        .or_else(|| fees.iter().find(|f| f.fee_type == "FIXED_LP_FEE"))?;
    let pct: f64 = pick.fee_percentage.as_deref()?.parse().ok()?;
    Some((pct * 10_000.0).round() as u32)
}

impl PoolDiscovery for MessariV3Discovery {
    async fn discover<P: Provider + Clone + 'static>(&self, _provider: &P, chain: Chain) -> Result<Vec<AnyPool>, ArlandaError> {
        // 60s, not 25s: this subgraph answers a 200-pool page in ~15-20s, close
        // enough to the old 25s ceiling that the body stream was cut mid-read
        // (reqwest surfaces that as "error decoding response body").
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(60))
            .build()
            .map_err(|e| ArlandaError::RpcError(format!("http client: {}", e)))?;
        let mut pools: Vec<AnyPool> = Vec::new();
        let mut skip = 0usize;
        // 200, not 1000: at 1000 the Base Uniswap-V3 subgraph's response (each pool
        // carries inputTokens + a fees[] array) is large enough that the body stream
        // intermittently times out mid-decode ("error decoding response body").
        let page = 200usize;
        // MESSARI_MIN_TVL (USD) overrides the default floor — lower it to pull thin
        // meme pairs into the candidate set.
        let min_tvl: u64 = std::env::var("MESSARI_MIN_TVL").ok().and_then(|s| s.parse().ok()).unwrap_or(MIN_TVL_USD);

        loop {
            let query = format!(r#"{{
                liquidityPools(first: {page}, skip: {skip}, orderBy: totalValueLockedUSD, orderDirection: desc, where: {{ totalValueLockedUSD_gt: "{min_tvl}" }}) {{
                    id
                    inputTokens {{ id decimals }}
                    fees {{ feePercentage feeType }}
                }}
            }}"#, page = page, skip = skip, min_tvl = min_tvl);

            // The Graph gateway occasionally drops a connection under load; one
            // transient error must not drop the whole venue. Retry with backoff.
            let mut data: Option<Resp> = None;
            let mut last_err = String::new();
            for attempt in 0u64..4 {
                match client.post(&self.subgraph_url).json(&GraphQLQuery { query: query.clone() }).send().await {
                    Ok(resp) => match resp.json::<Resp>().await {
                        Ok(d) => { data = Some(d); break; }
                        Err(e) => last_err = format!("decode: {}", e),
                    },
                    Err(e) => last_err = format!("send: {}", e),
                }
                tokio::time::sleep(std::time::Duration::from_millis(200 * (attempt + 1))).await;
            }
            let resp = data.ok_or_else(|| ArlandaError::RpcError(format!("Messari V3 request failed after retries: {}", last_err)))?;
            if let Some(errs) = &resp.errors {
                tracing::warn!("messari_v3: gateway returned errors at skip={}: {} — stopping pagination", skip, errs);
            }
            let page_pools = resp.data.map(|d| d.pools).unwrap_or_default();
            let len = page_pools.len();

            for lp in page_pools {
                if lp.input_tokens.len() != 2 { continue; }
                let (Ok(id), Ok(t0), Ok(t1)) = (
                    lp.id.parse::<Address>(),
                    lp.input_tokens[0].id.parse::<Address>(),
                    lp.input_tokens[1].id.parse::<Address>(),
                ) else { continue };
                let Some(fee) = fee_units(&lp.fees) else { continue };
                let mut pool = UniswapV3Pool::new(
                    chain, id, t0, t1,
                    lp.input_tokens[0].decimals.unwrap_or(18), lp.input_tokens[1].decimals.unwrap_or(18),
                    U256::ZERO, 0, 0, fee,
                );
                if let Some(q) = self.quoter {
                    pool = pool.with_quoter(q);
                }
                if let Some(r) = self.router {
                    pool = pool.with_router(r);
                }
                pools.push(AnyPool::UniswapV3(pool));
            }

            if len < page || pools.len() >= MAX_POOLS { break; }
            skip += page;
        }

        tracing::info!("messari_v3: {} pools from {} ({:?})", pools.len(), crate::redact_endpoint(&self.subgraph_url), chain);
        Ok(pools)
    }
}
