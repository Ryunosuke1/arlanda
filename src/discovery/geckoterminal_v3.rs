//! Uniswap-V3-fork pool discovery via GeckoTerminal pool enumeration +
//! on-chain verification.
//!
//! For chains where neither discovery route works: the venue's subgraph has
//! no indexer allocations (Monad's V3 subgraphs all return "subgraph not
//! found: no allocations") and `eth_getLogs` is capped at 100 blocks/request
//! (Monad public RPC + dRPC free tier, measured 2026-12-14), so a
//! `PoolCreated` scan over a ~100M-block history would take ~1M requests.
//!
//! GeckoTerminal's free API only *enumerates candidate pool addresses* per
//! DEX (`/networks/{network}/dexes/{dex}/pools`, 20/page, ~30 req/min).
//! Nothing from the API is trusted: every candidate is verified on-chain via
//! multicall — `factory()` must equal the entry's expected factory, and
//! token0/token1/fee/decimals are read from the contracts. A lying or stale
//! API can therefore only cause missing pools, never wrong pools.
//!
//! Coverage caveat: GeckoTerminal lists pools it tracks (recent activity),
//! not every pool the factory ever created, and pages are volume-ordered.
//! `GT_MAX_PAGES` (default 10 = up to 200 pools/venue) bounds the fetch.

use alloy::primitives::{Address, U256};
use alloy::providers::Provider;
use alloy::sol;
use serde::Deserialize;
use std::collections::HashMap;

use crate::engine::Chain;
use crate::errors::ArlandaError;
use crate::pool::AnyPool;
use crate::pools::UniswapV3Pool;
use super::PoolDiscovery;

sol! {
    #[sol(rpc)]
    interface IV3PoolMeta {
        function factory() external view returns (address);
        function token0() external view returns (address);
        function token1() external view returns (address);
        function fee() external view returns (uint24);
        function tickSpacing() external view returns (int24);
    }
    #[sol(rpc)]
    interface IERC20DecGt {
        function decimals() external view returns (uint8);
    }
}

const DEFAULT_API_BASE: &str = "https://api.geckoterminal.com/api/v2";
/// GeckoTerminal page size.
const PAGE_SIZE: usize = 20;

pub struct GeckoTerminalV3Discovery {
    /// GeckoTerminal network slug (e.g. "monad").
    pub network: String,
    /// GeckoTerminal DEX slug (e.g. "uniswap-v3-monad").
    pub dex: String,
    /// Expected factory — candidates whose on-chain `factory()` differs are
    /// dropped (the API is an untrusted enumerator).
    pub factory: Address,
    /// The fork's QuoterV2, attached to every discovered pool.
    pub quoter: Address,
    /// Swap router attached to every discovered pool (execution leg).
    /// `None` = chain default; forks (Project X, HyperSwap) set their own
    /// or the leg would hit a sibling venue's router and revert.
    pub router: Option<Address>,
    /// Ramses semantics: quoter keys pools by tickSpacing (not fee) and
    /// the pool fee is dynamic (live `fee()` refreshed into `fee_ppm`).
    pub quote_by_tick_spacing: bool,
    /// Slipstream CLPool shape: 6-word `slot0` (Velodrome/Aerodrome CL).
    pub slipstream_slot0: bool,
}

impl GeckoTerminalV3Discovery {
    pub fn new(network: &str, dex: &str, factory: Address, quoter: Address) -> Self {
        Self { network: network.to_string(), dex: dex.to_string(), factory, quoter, router: None, quote_by_tick_spacing: false, slipstream_slot0: false }
    }
    pub fn with_router(mut self, router: Address) -> Self {
        self.router = Some(router);
        self
    }
    pub fn with_quote_by_tick_spacing(mut self) -> Self {
        self.quote_by_tick_spacing = true;
        self
    }

    /// Mark pools as Slipstream CLPools (6-word `slot0`).
    pub fn with_slipstream_slot0(mut self) -> Self {
        self.slipstream_slot0 = true;
        self
    }
}

#[derive(Deserialize)]
struct GtPage {
    data: Vec<GtPool>,
}

#[derive(Deserialize)]
struct GtPool {
    attributes: GtPoolAttributes,
}

#[derive(Deserialize)]
struct GtPoolAttributes {
    address: String,
}

/// Extract pool addresses from one GeckoTerminal pools page. Split out for
/// unit testing without network.
fn parse_page(json: &str) -> Result<Vec<Address>, ArlandaError> {
    let page: GtPage = serde_json::from_str(json)
        .map_err(|e| ArlandaError::RpcError(format!("geckoterminal: bad page JSON: {}", e)))?;
    let mut out = Vec::with_capacity(page.data.len());
    for p in page.data {
        if let Ok(addr) = p.attributes.address.parse::<Address>() {
            out.push(addr);
        }
    }
    Ok(out)
}

impl GeckoTerminalV3Discovery {
    async fn fetch_candidates(&self) -> Result<Vec<Address>, ArlandaError> {
        fetch_gt_candidates(&self.network, &self.dex).await
    }
}

/// Page through a DEX's GeckoTerminal pool list. Stops on a short/empty
/// page. Retries 429 (free-tier ~30 req/min) with backoff; a hard failure
/// on page 1 is an error, on later pages it truncates (partial discovery).
/// Shared by the V3-fork and Algebra GT discoveries; callers MUST verify
/// candidates on-chain (the API is an untrusted enumerator).
pub(crate) async fn fetch_gt_candidates(network: &str, dex: &str) -> Result<Vec<Address>, ArlandaError> {
        let base = std::env::var("GECKOTERMINAL_API_BASE")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| DEFAULT_API_BASE.to_string());
        let max_pages: usize = std::env::var("GT_MAX_PAGES")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(10);
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(20))
            .user_agent("arlanda/0.1")
            .build()
            .map_err(|e| ArlandaError::RpcError(format!("geckoterminal: client: {}", e)))?;

        let mut candidates: Vec<Address> = Vec::new();
        for page in 1..=max_pages {
            let url = format!(
                "{}/networks/{}/dexes/{}/pools?page={}",
                base.trim_end_matches('/'), network, dex, page
            );
            let mut body: Option<String> = None;
            let mut last_err = String::new();
            for attempt in 0u64..4 {
                match client.get(&url).header("Accept", "application/json").send().await {
                    Ok(resp) if resp.status().is_success() => {
                        match resp.text().await {
                            Ok(t) => { body = Some(t); break; }
                            Err(e) => last_err = e.to_string(),
                        }
                    }
                    Ok(resp) if resp.status().as_u16() == 429 => {
                        last_err = "HTTP 429".to_string();
                        tokio::time::sleep(std::time::Duration::from_secs(5 * (attempt + 1))).await;
                        continue;
                    }
                    Ok(resp) => last_err = format!("HTTP {}", resp.status()),
                    Err(e) => last_err = e.to_string(),
                }
                tokio::time::sleep(std::time::Duration::from_millis(500 * (attempt + 1))).await;
            }
            let Some(body) = body else {
                if page == 1 {
                    return Err(ArlandaError::RpcError(format!(
                        "geckoterminal: {}/{} page 1 failed: {}", network, dex, last_err
                    )));
                }
                tracing::warn!(
                    "geckoterminal: {}/{} page {} failed ({}) — partial discovery ({} candidates)",
                    network, dex, page, last_err, candidates.len()
                );
                break;
            };
            let addrs = parse_page(&body)?;
            let n = addrs.len();
            candidates.extend(addrs);
            if n < PAGE_SIZE {
                break;
            }
            // Stay well under the free-tier ~30 req/min when paging.
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        }
        candidates.sort_unstable();
        candidates.dedup();
        Ok(candidates)
}

impl PoolDiscovery for GeckoTerminalV3Discovery {
    async fn discover<P: Provider + Clone + 'static>(&self, provider: &P, chain: Chain) -> Result<Vec<AnyPool>, ArlandaError> {
        let candidates = self.fetch_candidates().await?;
        if candidates.is_empty() {
            tracing::warn!("geckoterminal: {}/{} enumerated ZERO pools", self.network, self.dex);
            return Ok(vec![]);
        }

        // On-chain verification, chunked multicalls (homogeneous per field).
        // A chunk whose aggregate fails (one bad candidate reverting) falls
        // back to per-pool calls so only the bad candidate is dropped.
        const CHUNK: usize = 50;
        let mut meta: HashMap<Address, (Address, Address, u32, i32)> = HashMap::new();
        let mut wrong_factory = 0usize;
        for chunk in candidates.chunks(CHUNK) {
            let mut mc_fac = provider.multicall().dynamic();
            let mut mc_t0 = provider.multicall().dynamic();
            let mut mc_t1 = provider.multicall().dynamic();
            let mut mc_fee = provider.multicall().dynamic();
            let mut mc_ts = provider.multicall().dynamic();
            for &p in chunk {
                let pool = IV3PoolMeta::new(p, provider);
                mc_fac = mc_fac.add_dynamic(pool.factory());
                mc_t0 = mc_t0.add_dynamic(pool.token0());
                mc_t1 = mc_t1.add_dynamic(pool.token1());
                mc_fee = mc_fee.add_dynamic(pool.fee());
                mc_ts = mc_ts.add_dynamic(pool.tickSpacing());
            }
            let batch = async {
                let facs: Vec<Address> = mc_fac.aggregate().await.ok()?;
                let t0s: Vec<Address> = mc_t0.aggregate().await.ok()?;
                let t1s: Vec<Address> = mc_t1.aggregate().await.ok()?;
                let fees: Vec<alloy::primitives::Uint<24, 1>> = mc_fee.aggregate().await.ok()?;
                let tss: Vec<alloy::primitives::Signed<24, 1>> = mc_ts.aggregate().await.ok()?;
                Some((facs, t0s, t1s, fees, tss))
            }.await;
            match batch {
                Some((facs, t0s, t1s, fees, tss)) => {
                    for (i, &p) in chunk.iter().enumerate() {
                        if facs[i] != self.factory {
                            wrong_factory += 1;
                            continue;
                        }
                        let fee: u32 = fees[i].try_into().unwrap_or(0);
                        meta.insert(p, (t0s[i], t1s[i], fee, tss[i].as_i32()));
                    }
                }
                None => {
                    for &p in chunk {
                        let pool = IV3PoolMeta::new(p, provider);
                        let (Ok(fac), Ok(t0), Ok(t1), Ok(fee), Ok(ts)) = (
                            pool.factory().call().await,
                            pool.token0().call().await,
                            pool.token1().call().await,
                            pool.fee().call().await,
                            pool.tickSpacing().call().await,
                        ) else { continue };
                        // tickSpacing is only load-bearing for
                        // tickSpacing-keyed quoters; standard V3 pools
                        // expose it too, but don't drop a verified pool
                        // over a failed read when it isn't needed.
                        let tick_spacing = match pool.tickSpacing().call().await {
                            Ok(ts) => ts.as_i32(),
                            Err(_) if self.quote_by_tick_spacing => continue,
                            Err(_) => 0,
                        };
                        if fac != self.factory {
                            wrong_factory += 1;
                            continue;
                        }
                        meta.insert(p, (t0, t1, fee.try_into().unwrap_or(0), tick_spacing));
                    }
                }
            }
        }
        if wrong_factory > 0 {
            tracing::warn!(
                "geckoterminal: {}/{} dropped {} candidate(s) whose factory() != {:?}",
                self.network, self.dex, wrong_factory, self.factory
            );
        }
        if meta.is_empty() {
            tracing::warn!(
                "geckoterminal: {}/{} — {} candidates, ZERO passed factory verification",
                self.network, self.dex, candidates.len()
            );
            return Ok(vec![]);
        }

        // Decimals per unique token (same policy as onchain_v3: a token whose
        // decimals() fails drops its pools rather than defaulting to 18).
        let mut unique: Vec<Address> = meta.values().flat_map(|(a, b, _, _)| [*a, *b]).collect();
        unique.sort_unstable();
        unique.dedup();
        let mut decimals: HashMap<Address, Option<u8>> = HashMap::new();
        for chunk in unique.chunks(200) {
            let mut mc = provider.multicall().dynamic();
            for &t in chunk {
                mc = mc.add_dynamic(IERC20DecGt::new(t, provider).decimals());
            }
            match mc.aggregate().await {
                Ok(ds) => {
                    let ds: Vec<u8> = ds;
                    for (t, d) in chunk.iter().zip(ds) {
                        decimals.insert(*t, Some(d));
                    }
                }
                Err(_) => {
                    for &t in chunk {
                        decimals.insert(t, IERC20DecGt::new(t, provider).decimals().call().await.ok());
                    }
                }
            }
        }

        let mut pools = Vec::with_capacity(meta.len());
        let mut dropped = 0usize;
        for (pool, (t0, t1, fee, tick_spacing)) in meta {
            let (Some(d0), Some(d1)) = (
                decimals.get(&t0).copied().flatten(),
                decimals.get(&t1).copied().flatten(),
            ) else {
                dropped += 1;
                continue;
            };
            let mut p = UniswapV3Pool::new(chain, pool, t0, t1, d0, d1, U256::ZERO, 0, 0, fee)
                .with_quoter(self.quoter);
            if let Some(r) = self.router { p = p.with_router(r); }
            if self.quote_by_tick_spacing {
                p = p.with_quote_key(tick_spacing as u32)
                    .with_quote_by_tick_spacing()
                    .with_dynamic_fee();
            }
            if self.slipstream_slot0 {
                p = p.with_slipstream_slot0();
            }
            pools.push(AnyPool::UniswapV3(p));
        }
        if dropped > 0 {
            tracing::warn!("geckoterminal: dropped {} pool(s) whose token decimals() failed", dropped);
        }
        tracing::info!(
            "geckoterminal: {}/{} -> {} pools ({} candidates enumerated)",
            self.network, self.dex, pools.len(), candidates.len()
        );
        Ok(pools)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_page_extracts_pool_addresses() {
        let json = r#"{"data":[
            {"id":"monad_0x659bd0bc4167ba25c62e05656f78043e7ed4a9da","type":"pool",
             "attributes":{"address":"0x659bd0bc4167ba25c62e05656f78043e7ed4a9da","name":"WMON / USDC 0.3%"}},
            {"id":"monad_bad","type":"pool","attributes":{"address":"not-an-address"}}
        ]}"#;
        let addrs = parse_page(json).unwrap();
        assert_eq!(addrs.len(), 1);
        assert_eq!(
            addrs[0],
            "0x659bd0bc4167ba25c62e05656f78043e7ed4a9da".parse::<Address>().unwrap()
        );
    }

    #[test]
    fn parse_page_empty_and_invalid() {
        assert!(parse_page(r#"{"data":[]}"#).unwrap().is_empty());
        assert!(parse_page("not json").is_err());
    }
}
