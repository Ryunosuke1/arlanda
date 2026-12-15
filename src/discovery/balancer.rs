//! Balancer V2 weighted-pool discovery — **on-chain first**, GraphQL API as
//! fallback.
//!
//! On-chain path (default): scan the Vault singleton's
//! `PoolRegistered(poolId, poolAddress, specialization)` logs from the
//! Vault's first-registration/deployment block (`DexEntry::from_block`,
//! measured per chain — see `constants.rs`), paged at `block_page` blocks
//! per `eth_getLogs` request (default 10_000, mirroring
//! [`super::onchain_v4`]; a window refused for a range/result cap is split
//! in half down to a 1_000-block floor, so a chain entry may use a wide
//! page where one endpoint accepts it and still complete through endpoints
//! with a narrower cap — archive-gated/rate-limited windows are skipped
//! whole instead of multiplying doomed requests). Each registered pool is then classified with a
//! revert-tolerant Multicall3 `aggregate3` batch:
//! `Vault.getPoolTokens(poolId)` (tokens + live balances),
//! `pool.getNormalizedWeights()` and `pool.getSwapFeePercentage()`.
//! A pool whose `getNormalizedWeights()` reverts (stable / linear /
//! composable-stable / …) is not a weighted pool and is skipped — that call
//! is the weighted-pool test. Surviving pools emit one
//! [`BalancerPool`] per token pair with both balances non-zero, exactly as
//! the API path did. Live balances are re-read by the enumerator's refresh
//! pass; discovery balances are the initial snapshot.
//!
//! API path (fallback): the Balancer GraphQL API (`api-v3.balancer.fi`)
//! returns TVL-filtered WEIGHTED pools plus V3 STABLE pools in one round
//! trip, but it is unreachable from some networks (observed from the
//! operator VM: every chain returned 0 pools), so it must never be the
//! only path nor sink the venue: any API failure is logged and discovery
//! returns whatever the on-chain scan produced (possibly empty).
//!
//! Known limitation: gradual-weight pools (LiquidityBootstrapping /
//! Managed) also answer `getNormalizedWeights()`, so they are admitted
//! with discovery-time weights; their weights drift over time and the
//! enumerator refresh does not re-read them, so the in-memory price can
//! go stale — the exact `queryBatchSwap` gate still protects execution.
//!
//! Operator knobs (env):
//! - `BALANCER_DISCOVERY=onchain|api|both` (default `onchain`: on-chain,
//!   API only if the scan errors or finds nothing; `both` merges and
//!   dedupes, which is also how V3 STABLE pools are included when the API
//!   is reachable; `api` skips the scan).
//! - `BALANCER_FROM_BLOCK` / `BALANCER_TO_BLOCK`: bound the log scan
//!   (mirrors `V4_FROM_BLOCK`; `TO` enables a bounded validation scan).
//! - `BALANCER_BLOCK_PAGE`: `eth_getLogs` window size override.
//! - `BALANCER_SCAN_CONCURRENCY`: parallel scan windows (default 6).
//! - `BALANCER_MAX_POOLS`: cap on registered pools enriched (scan order).
//! - `BALANCER_API_FALLBACK=0`: never call the API in `onchain` mode.
//! - `BALANCER_API_URL`: GraphQL endpoint override.

use alloy::primitives::{address, Address, B256, Bytes, TxKind, U256};
use alloy::providers::Provider;
use alloy::rpc::types::{Filter, TransactionInput, TransactionRequest};
use alloy::sol;
use alloy::sol_types::{SolCall, SolEvent};
use futures::future::join_all;
use futures::stream::{self, StreamExt};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;

use crate::engine::Chain;
use crate::errors::ArlandaError;
use crate::pool::AnyPool;
use crate::pools::BalancerPool;
use super::PoolDiscovery;

sol! {
    /// Balancer V2 Vault event emitted once per pool registration.
    /// `specialization` is the `PoolSpecialization` enum (GENERAL=0,
    /// MINIMAL_SWAP_INFO=1, TWO_TOKEN=2); declared as `uint8` because that
    /// is its canonical ABI encoding (same signature hash). We do not
    /// filter on it — weighted-ness is decided by `getNormalizedWeights()`.
    event PoolRegistered(
        bytes32 indexed poolId,
        address indexed poolAddress,
        uint8 specialization
    );
    #[sol(rpc)]
    interface IBalancerVaultRead {
        function getPoolTokens(bytes32 poolId) external view returns (address[] tokens, uint256[] balances, uint256 lastChangeBlock);
    }
    #[sol(rpc)]
    interface IWeightedPool {
        function getNormalizedWeights() external view returns (uint256[] weights);
        function getSwapFeePercentage() external view returns (uint256 swapFeePercentage);
    }
    #[sol(rpc)]
    interface IERC20DecBal {
        function decimals() external view returns (uint8);
    }
    #[sol(rpc)]
    interface IMulticall3Bal {
        struct Call3 {
            address target;
            bool allowFailure;
            bytes callData;
        }
        struct Result {
            bool success;
            bytes returnData;
        }
        function aggregate3(Call3[] calldata calls) external payable returns (Result[] memory returnData);
    }
}

/// Canonical Multicall3 (same address on every wired chain).
const MULTICALL3: Address = address!("cA11bde05977b3631167028862bE2a173976CA11");
/// Default Balancer GraphQL endpoint (overridable via `BALANCER_API_URL`).
const BALANCER_API_URL: &str = "https://api-v3.balancer.fi/graphql";
/// Only fetch API pools above this USD TVL (the API filters server-side).
const MIN_TVL_USD: u64 = 250_000;
const WAD: f64 = 1e18;
const WAD_U: u128 = 1_000_000_000_000_000_000;
/// Smallest `eth_getLogs` window the splitter will produce; below this a
/// failing window is retried as-is and then skipped (partial discovery).
const MIN_BLOCK_PAGE: u64 = 1_000;
/// Pools per Multicall3 batch (3 calls each → 150 calls per eth_call).
const ENRICH_CHUNK: usize = 50;

pub struct BalancerDiscovery {
    /// Vault singleton — the `PoolRegistered` emitter and the swap/quote
    /// target stored on every emitted pool.
    pub vault: Address,
    /// Scan start: the Vault's first `PoolRegistered` block where measured,
    /// else its deployment block (see `constants.rs`).
    pub from_block: u64,
    /// Max blocks per `eth_getLogs` request (provider/chain cap).
    pub block_page: u64,
    /// Optional inclusive upper bound for a bounded scan (validation/tests);
    /// `BALANCER_TO_BLOCK` env overrides it.
    pub to_block: Option<u64>,
    pub api_url: String,
}

impl BalancerDiscovery {
    pub fn new(vault: Address, from_block: u64) -> Self {
        let api_url = std::env::var("BALANCER_API_URL")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| BALANCER_API_URL.to_string());
        Self { vault, from_block, block_page: 10_000, to_block: None, api_url }
    }

    /// Restrict the on-chain scan to an inclusive block range (bounded
    /// validation scan; env bounds still override).
    pub fn with_block_range(mut self, from_block: u64, to_block: u64) -> Self {
        self.from_block = from_block;
        self.to_block = Some(to_block);
        self
    }
}

fn env_u64(name: &str) -> Option<u64> {
    std::env::var(name).ok().and_then(|s| s.trim().parse::<u64>().ok())
}

/// Inclusive `[from, to]` windows of at most `page` blocks covering
/// `[start, end]` (empty when `start > end`).
fn windows(start: u64, end: u64, page: u64) -> Vec<(u64, u64)> {
    let page = page.max(1);
    let mut out = Vec::new();
    let mut from = start;
    while from <= end {
        let to = from.saturating_add(page - 1).min(end);
        out.push((from, to));
        if to == end { break; }
        from = to + 1;
    }
    out
}

/// Weighted-pool sanity gate on the enrichment reads: token/weight/balance
/// arities agree, at least 2 tokens, every weight positive and summing to
/// ~1e18 (normalized weights sum to exactly 1e18; tolerance covers
/// rounding in gradual-weight pools), and a plausible swap fee (< 50%).
fn is_weighted(tokens: &[Address], balances: &[U256], weights: &[U256], swap_fee: U256) -> bool {
    if tokens.len() < 2 || weights.len() != tokens.len() || balances.len() != tokens.len() {
        return false;
    }
    if swap_fee >= U256::from(WAD_U / 2) {
        return false;
    }
    let mut sum = U256::ZERO;
    for w in weights {
        if w.is_zero() { return false; }
        sum += *w;
    }
    let wad = U256::from(WAD_U);
    sum >= wad - wad / U256::from(100u64) && sum <= wad + wad / U256::from(100u64)
}

/// Dedupe key for merging on-chain + API results: pool contract + unordered
/// token pair (a multi-token pool legitimately emits several pairs).
fn pair_key(pool: &BalancerPool) -> (Address, Address, Address) {
    let (a, b) = (pool.tokens[0], pool.tokens[1]);
    if a <= b { (pool.id, a, b) } else { (pool.id, b, a) }
}

impl PoolDiscovery for BalancerDiscovery {
    async fn discover<P: Provider + Clone + 'static>(&self, provider: &P, chain: Chain) -> Result<Vec<AnyPool>, ArlandaError> {
        let mode = std::env::var("BALANCER_DISCOVERY")
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        match mode.as_str() {
            "api" => match self.discover_api(chain).await {
                Ok(pools) => Ok(pools),
                Err(e) => {
                    tracing::warn!("balancer: API discovery failed ({}) — returning no pools", e);
                    Ok(vec![])
                }
            },
            "both" => {
                let mut pools = match self.discover_onchain(provider, chain).await {
                    Ok(p) => p,
                    Err(e) => {
                        tracing::warn!("balancer: on-chain discovery failed ({}) — API only", e);
                        vec![]
                    }
                };
                match self.discover_api(chain).await {
                    Ok(api_pools) => {
                        let mut seen: HashSet<(Address, Address, Address)> = pools.iter()
                            .filter_map(|p| match p { AnyPool::Balancer(b) => Some(pair_key(b)), _ => None })
                            .collect();
                        let mut added = 0usize;
                        for p in api_pools {
                            let keep = match &p {
                                AnyPool::Balancer(b) => seen.insert(pair_key(b)),
                                _ => true,
                            };
                            if keep { pools.push(p); added += 1; }
                        }
                        tracing::info!("balancer: merged API results (+{} pool-pairs not seen on-chain)", added);
                    }
                    Err(e) => tracing::warn!("balancer: API merge failed ({}) — on-chain results only", e),
                }
                Ok(pools)
            }
            // Default: on-chain primary; API only as a fallback when the
            // scan errors or finds nothing (e.g. every getLogs window was
            // refused by the available endpoints).
            _ => {
                let onchain = self.discover_onchain(provider, chain).await;
                match onchain {
                    Ok(pools) if !pools.is_empty() => Ok(pools),
                    other => {
                        let reason = match &other {
                            Ok(_) => "found no pools".to_string(),
                            Err(e) => format!("failed ({})", e),
                        };
                        let fallback_off = std::env::var("BALANCER_API_FALLBACK")
                            .map(|v| v == "0" || v.eq_ignore_ascii_case("false"))
                            .unwrap_or(false);
                        if fallback_off || balancer_chain(chain).is_none() {
                            tracing::warn!("balancer: on-chain discovery {} — no API fallback", reason);
                            return Ok(other.unwrap_or_default());
                        }
                        tracing::warn!("balancer: on-chain discovery {} — trying GraphQL API fallback", reason);
                        match self.discover_api(chain).await {
                            Ok(pools) => Ok(pools),
                            Err(e) => {
                                tracing::warn!("balancer: API fallback also failed ({}) — returning no pools", e);
                                Ok(other.unwrap_or_default())
                            }
                        }
                    }
                }
            }
        }
    }
}

impl BalancerDiscovery {
    /// On-chain discovery: `PoolRegistered` scan + Multicall3 enrichment.
    async fn discover_onchain<P: Provider + Clone + 'static>(
        &self,
        provider: &P,
        chain: Chain,
    ) -> Result<Vec<AnyPool>, ArlandaError> {
        let mut latest = provider
            .get_block_number()
            .await
            .map_err(|e| ArlandaError::RpcError(format!("get_block_number: {}", e)))?;

        let env_from = env_u64("BALANCER_FROM_BLOCK");
        let env_to = env_u64("BALANCER_TO_BLOCK");
        let start = env_from.unwrap_or(self.from_block);

        // Same stale-head guard as onchain_v4: a head below the scan start
        // (without an explicit env bound) is a wrong RPC response, not an
        // empty chain.
        if latest < start && env_from.is_none() && env_to.is_none() && self.to_block.is_none() {
            for _ in 0..5 {
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                if let Ok(b) = provider.get_block_number().await {
                    latest = latest.max(b);
                    if latest >= start { break; }
                }
            }
            if latest < start {
                return Err(ArlandaError::RpcError(format!(
                    "balancer: RPC head block {} is below Vault {:?} first-PoolRegistered block {} — stale/wrong RPC response",
                    latest, self.vault, start
                )));
            }
        }

        let end = env_to.or(self.to_block).map(|t| t.min(latest)).unwrap_or(latest);
        if start > end {
            tracing::warn!("balancer: empty scan range [{}, {}] — no pools", start, end);
            return Ok(vec![]);
        }
        let page = env_u64("BALANCER_BLOCK_PAGE").unwrap_or(self.block_page).max(1);
        let wins = windows(start, end, page);
        let concurrency = env_u64("BALANCER_SCAN_CONCURRENCY")
            .map(|v| (v as usize).clamp(1, 32))
            .unwrap_or(6);
        tracing::info!(
            "balancer: scanning Vault {:?} PoolRegistered [{}, {}] in {} window(s) of <= {} blocks (concurrency {})",
            self.vault, start, end, wins.len(), page, concurrency
        );

        // Registered pools in scan order, deduped by poolId.
        let mut registered: Vec<(B256, Address)> = Vec::new();
        let mut seen_ids: HashSet<B256> = HashSet::new();
        let mut failed_windows = 0usize;
        for batch in wins.chunks(concurrency) {
            let results = join_all(batch.iter().map(|&(f, t)| {
                let provider = provider.clone();
                let vault = self.vault;
                async move { scan_window(&provider, vault, f, t).await }
            }))
            .await;
            for r in results {
                failed_windows += r.failed;
                for (pool_id, pool_addr) in r.pools {
                    if seen_ids.insert(pool_id) {
                        registered.push((pool_id, pool_addr));
                    }
                }
            }
        }
        if failed_windows > 0 {
            tracing::warn!(
                "balancer: {} getLogs window(s) failed after retries/splitting — discovery may be partial",
                failed_windows
            );
        }
        tracing::info!("balancer: {} registered pool(s) from PoolRegistered scan", registered.len());
        if let Some(cap) = env_u64("BALANCER_MAX_POOLS") {
            if (registered.len() as u64) > cap {
                tracing::info!("balancer: BALANCER_MAX_POOLS={} — enriching first {} registered pools", cap, cap);
                registered.truncate(cap as usize);
            }
        }
        if registered.is_empty() {
            return Ok(vec![]);
        }

        // Enrichment: getPoolTokens + getNormalizedWeights +
        // getSwapFeePercentage per pool, revert-tolerant.
        let mut calls: Vec<IMulticall3Bal::Call3> = Vec::with_capacity(registered.len() * 3);
        for (pool_id, pool_addr) in &registered {
            calls.push(call3(self.vault, IBalancerVaultRead::getPoolTokensCall { poolId: *pool_id }.abi_encode()));
            calls.push(call3(*pool_addr, IWeightedPool::getNormalizedWeightsCall {}.abi_encode()));
            calls.push(call3(*pool_addr, IWeightedPool::getSwapFeePercentageCall {}.abi_encode()));
        }
        let results = aggregate3(provider, calls, ENRICH_CHUNK * 3).await;

        struct Weighted {
            pool_id: B256,
            pool_addr: Address,
            tokens: Vec<Address>,
            balances: Vec<U256>,
            weights: Vec<U256>,
            swap_fee: U256,
        }
        let mut weighted: Vec<Weighted> = Vec::new();
        let mut skipped_non_weighted = 0usize;
        let mut skipped_unreadable = 0usize;
        for (i, (pool_id, pool_addr)) in registered.iter().enumerate() {
            let toks = decode::<IBalancerVaultRead::getPoolTokensCall>(&results, i * 3);
            let weights = decode::<IWeightedPool::getNormalizedWeightsCall>(&results, i * 3 + 1);
            let fee = decode::<IWeightedPool::getSwapFeePercentageCall>(&results, i * 3 + 2);
            match (toks, weights, fee) {
                (Some(t), Some(w), Some(f)) => {
                    if is_weighted(&t.tokens, &t.balances, &w, f) {
                        weighted.push(Weighted {
                            pool_id: *pool_id,
                            pool_addr: *pool_addr,
                            tokens: t.tokens,
                            balances: t.balances,
                            weights: w,
                            swap_fee: f,
                        });
                    } else {
                        skipped_non_weighted += 1;
                    }
                }
                // getNormalizedWeights reverting is the expected signal for
                // stable/linear/etc. pools; a missing getPoolTokens/fee with
                // weights present is an unreadable pool. Both are skips.
                (Some(_), None, _) => skipped_non_weighted += 1,
                _ => skipped_unreadable += 1,
            }
        }
        tracing::info!(
            "balancer: {} weighted pool(s), {} skipped (non-weighted), {} skipped (unreadable)",
            weighted.len(), skipped_non_weighted, skipped_unreadable
        );
        if weighted.is_empty() {
            return Ok(vec![]);
        }

        // decimals per unique token (revert-tolerant; failure drops pairs).
        let mut unique: Vec<Address> = weighted.iter().flat_map(|p| p.tokens.iter().copied()).collect();
        unique.sort_unstable();
        unique.dedup();
        let dec_calls: Vec<IMulticall3Bal::Call3> = unique.iter()
            .map(|t| call3(*t, IERC20DecBal::decimalsCall {}.abi_encode()))
            .collect();
        let dec_results = aggregate3(provider, dec_calls, 200).await;
        let decimals: HashMap<Address, Option<u8>> = unique.iter().enumerate()
            .map(|(i, t)| (*t, decode::<IERC20DecBal::decimalsCall>(&dec_results, i).map(|r| r)))
            .collect();

        let mut pools: Vec<AnyPool> = Vec::new();
        let mut skipped_empty_pairs = 0usize;
        let mut dropped_decimals = 0usize;
        for p in &weighted {
            for i in 0..p.tokens.len() {
                for j in (i + 1)..p.tokens.len() {
                    let (ti, tj) = (p.tokens[i], p.tokens[j]);
                    // The pool's own BPT is not a swap leg (join/exit only).
                    if ti == p.pool_addr || tj == p.pool_addr { continue; }
                    if p.balances[i].is_zero() || p.balances[j].is_zero() {
                        skipped_empty_pairs += 1;
                        continue;
                    }
                    let (Some(di), Some(dj)) = (
                        decimals.get(&ti).copied().flatten(),
                        decimals.get(&tj).copied().flatten(),
                    ) else {
                        dropped_decimals += 1;
                        continue;
                    };
                    pools.push(AnyPool::Balancer(BalancerPool::new(
                        chain, self.vault, p.pool_id, p.pool_addr,
                        ti, tj, di, dj,
                        p.balances[i], p.balances[j],
                        p.weights[i], p.weights[j],
                        p.swap_fee,
                    )));
                }
            }
        }
        tracing::info!(
            "balancer: {} weighted pool-pair(s) emitted on-chain ({:?}); {} empty-balance pair(s) skipped, {} pair(s) dropped (decimals)",
            pools.len(), chain, skipped_empty_pairs, dropped_decimals
        );
        Ok(pools)
    }
}

struct ScanOutcome {
    pools: Vec<(B256, Address)>,
    failed: usize,
}

/// Fetch `PoolRegistered` logs for one window. On error, split the window
/// in half (down to [`MIN_BLOCK_PAGE`]) — this absorbs both per-endpoint
/// block-range caps narrower than the configured page and result-count
/// limits — and only at the floor retry-then-skip like onchain_v4.
fn scan_window<'a, P: Provider + Clone + 'static>(
    provider: &'a P,
    vault: Address,
    from: u64,
    to: u64,
) -> Pin<Box<dyn Future<Output = ScanOutcome> + Send + 'a>> {
    Box::pin(async move {
        let filter = Filter::new()
            .address(vault)
            .event_signature(PoolRegistered::SIGNATURE_HASH)
            .from_block(from)
            .to_block(to);
        let span = to - from + 1;
        let attempts = if span <= MIN_BLOCK_PAGE { 5 } else { 2 };
        let mut last_err: Option<String> = None;
        for attempt in 0..attempts {
            match provider.get_logs(&filter).await {
                Ok(logs) => {
                    let pools = logs.iter()
                        .filter_map(|log| PoolRegistered::decode_log_data(log.data()).ok())
                        .map(|ev| (ev.poolId, ev.poolAddress))
                        .collect();
                    return ScanOutcome { pools, failed: 0 };
                }
                Err(e) => {
                    last_err = Some(e.to_string());
                    if attempt + 1 < attempts {
                        tokio::time::sleep(std::time::Duration::from_millis(40 * (attempt as u64 + 1))).await;
                    }
                }
            }
        }
        // Split only when a narrower window could plausibly succeed
        // (range/result caps). Archive-gated or rate-limited endpoints
        // refuse every sub-window too — splitting there would multiply
        // doomed requests, so those windows are skipped whole.
        if span > MIN_BLOCK_PAGE && last_err.as_deref().map(is_range_limit_error).unwrap_or(false) {
            let mid = from + span / 2 - 1;
            let left = scan_window(provider, vault, from, mid).await;
            let right = scan_window(provider, vault, mid + 1, to).await;
            let mut pools = left.pools;
            pools.extend(right.pools);
            return ScanOutcome { pools, failed: left.failed + right.failed };
        }
        tracing::debug!(
            "balancer: getLogs window [{}, {}] failed after retries (skipped): {}",
            from, to, last_err.as_deref().unwrap_or("?")
        );
        ScanOutcome { pools: vec![], failed: 1 }
    })
}

/// Does this `eth_getLogs` error look like a block-range / result-count
/// cap (narrower window may succeed), as opposed to archive gating, rate
/// limiting or a dead endpoint (narrower window will not help)?
fn is_range_limit_error(msg: &str) -> bool {
    let m = msg.to_ascii_lowercase();
    if m.contains("rate") || m.contains("429") || m.contains("too many requests")
        || m.contains("archive") || m.contains("personal token")
    {
        return false;
    }
    [
        "range", "too many", "more than", "exceed", "maximum", "response size",
        "query returned", "span", "allowed", "limit",
    ]
    .iter()
    .any(|k| m.contains(k))
}

fn call3(target: Address, data: Vec<u8>) -> IMulticall3Bal::Call3 {
    IMulticall3Bal::Call3 { target, allowFailure: true, callData: Bytes::from(data) }
}

fn decode<C: SolCall>(results: &[Option<Bytes>], index: usize) -> Option<C::Return> {
    C::abi_decode_returns(results.get(index)?.as_ref()?).ok()
}

/// Revert-tolerant batched eth_calls via Multicall3 `aggregate3`, chunked
/// to `chunk` calls per request (4 chunks in flight, order preserved) with
/// retries. If a chunk still fails (e.g. no Multicall3 on the chain, or an
/// endpoint rejecting the batch), fall back to individual `eth_call`s for
/// that chunk so one bad batch does not lose every pool in it.
/// `None` = call reverted / unreadable.
async fn aggregate3<P: Provider + Clone + 'static>(
    provider: &P,
    calls: Vec<IMulticall3Bal::Call3>,
    chunk: usize,
) -> Vec<Option<Bytes>> {
    let parts: Vec<Vec<IMulticall3Bal::Call3>> =
        calls.chunks(chunk.max(1)).map(|c| c.to_vec()).collect();
    let provider_owned = provider.clone();
    let chunk_results: Vec<Vec<Option<Bytes>>> = stream::iter(parts)
        .map(move |part| {
            let provider = provider_owned.clone();
            async move {
                let mc = IMulticall3Bal::new(MULTICALL3, &provider);
                for attempt in 0u64..3 {
                    let builder = mc.aggregate3(part.clone());
                    match tokio::time::timeout(std::time::Duration::from_secs(30), builder.call()).await {
                        Ok(Ok(res)) if res.len() == part.len() => {
                            return res.into_iter()
                                .map(|r| if r.success { Some(r.returnData) } else { None })
                                .collect();
                        }
                        _ => {
                            tokio::time::sleep(std::time::Duration::from_millis(200 * (attempt + 1))).await;
                        }
                    }
                }
                tracing::warn!(
                    "balancer: Multicall3 batch of {} call(s) failed — falling back to individual eth_calls",
                    part.len()
                );
                let singles_provider = provider.clone();
                stream::iter(part.into_iter())
                    .map(move |c| {
                        let provider = singles_provider.clone();
                        async move {
                            let tx = TransactionRequest {
                                to: Some(TxKind::Call(c.target)),
                                input: TransactionInput::new(c.callData),
                                ..Default::default()
                            };
                            match tokio::time::timeout(std::time::Duration::from_secs(15), provider.call(tx)).await {
                                Ok(Ok(out)) => Some(out),
                                _ => None,
                            }
                        }
                    })
                    // Ordered: results must line up with the chunk by index.
                    .buffered(8)
                    .collect::<Vec<Option<Bytes>>>()
                    .await
            }
        })
        .buffered(4)
        .collect()
        .await;
    chunk_results.into_iter().flatten().collect()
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

impl BalancerDiscovery {
    /// GraphQL API discovery (fallback / `both` merge source). Errors are
    /// returned to the caller, which logs and swallows them — an
    /// unreachable API must never sink the venue.
    async fn discover_api(&self, chain: Chain) -> Result<Vec<AnyPool>, ArlandaError> {
        let Some(gql_chain) = balancer_chain(chain) else {
            tracing::info!("balancer: chain {:?} not served by the Balancer API — skipped", chain);
            return Ok(vec![]);
        };
        // Short timeout: this is a fallback path, and from networks where
        // the API is unreachable (observed: 0 bytes, hanging to timeout)
        // each attempt otherwise stalls discovery for its full duration.
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(12))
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

            let data = fetch_api(&client, &self.api_url, query).await?;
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
        // (On-chain V3 discovery is out of scope here: the V3 Vault registers
        // pools under a different event/registry.)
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

        tracing::info!("balancer: API {} V2-weighted + {} V3-stable pool-pairs ({:?})", v2_pairs, pools.len() - v2_pairs, chain);
        Ok(pools)
    }
}

/// One retrying Balancer API request (transient transport/decode errors).
async fn fetch_api(client: &reqwest::Client, url: &str, query: String) -> Result<ApiData, ArlandaError> {
    let mut body: Option<ApiResponse> = None;
    let mut last = String::new();
    for attempt in 0u64..3 {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_cover_range_inclusively() {
        assert_eq!(windows(10, 25, 10), vec![(10, 19), (20, 25)]);
        assert_eq!(windows(5, 5, 10_000), vec![(5, 5)]);
        assert_eq!(windows(0, 9_999, 10_000), vec![(0, 9_999)]);
        assert!(windows(10, 9, 10).is_empty());
        // Arbitrum-scale range at the wide page: contiguous, no gaps.
        let ws = windows(224_873, 533_399_615, 1_000_000);
        assert_eq!(ws.first().unwrap().0, 224_873);
        assert_eq!(ws.last().unwrap().1, 533_399_615);
        for pair in ws.windows(2) {
            assert_eq!(pair[0].1 + 1, pair[1].0);
        }
    }

    #[test]
    fn weighted_gate() {
        let a = address!("0000000000000000000000000000000000000001");
        let b = address!("0000000000000000000000000000000000000002");
        let c = address!("0000000000000000000000000000000000000003");
        let wad = U256::from(WAD_U);
        let fee = U256::from(3_000_000_000_000_000u128); // 0.3%
        // 80/20 two-token and 50/30/20 three-token pass.
        assert!(is_weighted(&[a, b], &[wad, wad], &[wad * U256::from(4u64) / U256::from(5u64), wad / U256::from(5u64)], fee));
        assert!(is_weighted(
            &[a, b, c],
            &[wad, wad, wad],
            &[wad / U256::from(2u64), wad * U256::from(3u64) / U256::from(10u64), wad / U256::from(5u64)],
            fee
        ));
        // Arity mismatch / zero weight / unnormalized / absurd fee fail.
        assert!(!is_weighted(&[a, b], &[wad, wad], &[wad], fee));
        assert!(!is_weighted(&[a, b], &[wad, wad], &[wad, U256::ZERO], fee));
        assert!(!is_weighted(&[a, b], &[wad, wad], &[wad, wad], fee));
        assert!(!is_weighted(&[a, b], &[wad, wad], &[wad / U256::from(2u64), wad / U256::from(2u64)], wad));
        assert!(!is_weighted(&[a], &[wad], &[wad], fee));
    }

    #[test]
    fn range_limit_error_classifier() {
        // Observed provider messages (2026-12-15 probes).
        assert!(is_range_limit_error("query spans 533399562 blocks (0 to 533399561), but only 10000000 are allowed for this request; narrow the block range"));
        assert!(is_range_limit_error("block range too large: total block range in this request exceeds the maximum of 100 blocks"));
        assert!(is_range_limit_error("ranges over 100 blocks are not supported on free plan"));
        assert!(is_range_limit_error("exceed maximum block range: 50000"));
        assert!(!is_range_limit_error("Archive requests require a personal token. Get one at: https://www.allnodes.com/publicnode"));
        assert!(!is_range_limit_error("429 Too Many Requests: rate limit exceeded"));
        assert!(!is_range_limit_error("connection reset"));
    }

    /// Bounded live scan on Arbitrum (public RPC, read-only): the first
    /// 10M blocks from the Vault's first PoolRegistered held 114
    /// registrations when measured 2026-12-15. Asserts weighted pairs are
    /// emitted and the in-memory weighted quote matches the Vault's exact
    /// `queryBatchSwap` quote for one pool. Run with:
    /// `cargo test --lib balancer -- --ignored --nocapture`
    #[tokio::test]
    #[ignore = "requires live Arbitrum RPC; only read-only chain calls are made"]
    async fn arbitrum_bounded_scan_live() {
        use crate::pool::Pool as _;
        use alloy::providers::ProviderBuilder;

        let _ = tracing_subscriber::fmt::try_init();
        let rpc_url = std::env::var("BALANCER_TEST_RPC")
            .unwrap_or_else(|_| "https://arb1.arbitrum.io/rpc".to_string());
        let provider = ProviderBuilder::new().connect_http(rpc_url.parse().expect("valid RPC URL"));
        assert_eq!(provider.get_chain_id().await.unwrap(), 42161);

        let mut discovery = BalancerDiscovery::new(
            crate::constants::BALANCER_V2_VAULT,
            crate::constants::ARBITRUM_BALANCER_FROM_BLOCK,
        )
        .with_block_range(
            crate::constants::ARBITRUM_BALANCER_FROM_BLOCK,
            // BALANCER_TEST_TO_BLOCK widens the scan (e.g. to head for a
            // full-history run); default is the first 10M blocks.
            env_u64("BALANCER_TEST_TO_BLOCK")
                .unwrap_or(crate::constants::ARBITRUM_BALANCER_FROM_BLOCK + 10_000_000 - 1),
        );
        discovery.block_page = 1_000_000;

        let pools = discovery
            .discover_onchain(&provider, Chain::Arbitrum)
            .await
            .expect("bounded on-chain discovery succeeds");
        println!("bounded scan emitted {} pool-pairs", pools.len());
        assert!(!pools.is_empty(), "bounded scan returned no weighted pairs");

        // Quote consistency: in-memory weighted math vs Vault queryBatchSwap
        // on the deepest WETH pair (balances can drift between the two
        // reads, so allow 2%; the formula itself is exact for weighted
        // pools).
        let weth = address!("82aF49447D8a07e3bd95BD0d56f35241523fBab1");
        let weth_balance = |b: &BalancerPool| {
            if b.tokens[0] == weth { b.balance0 } else { b.balance1 }
        };
        let pool = pools.iter()
            .filter_map(|p| match p { AnyPool::Balancer(b) => Some(b), _ => None })
            .filter(|b| b.tokens.contains(&weth))
            .max_by_key(|b| weth_balance(b))
            .expect("at least one WETH Balancer pool");
        let token_out = if pool.tokens[0] == weth { pool.tokens[1] } else { pool.tokens[0] };
        let amount_in = weth_balance(pool) / U256::from(100u64);
        assert!(!amount_in.is_zero());
        let local = pool.quote_swap(weth, token_out, amount_in)
            .expect("in-memory quote succeeds");
        let exact = pool.eth_call_quote(&provider, weth, token_out, amount_in)
            .await
            .expect("Vault queryBatchSwap quote succeeds");
        println!(
            "pool {:?} WETH->{:?} weights {}/{} fee {} amount_in={} local_out={} vault_out={}",
            pool.id, token_out, pool.weight0, pool.weight1, pool.swap_fee,
            amount_in, local.amount_out, exact.amount_out
        );
        let (lo, hi) = if local.amount_out <= exact.amount_out {
            (local.amount_out, exact.amount_out)
        } else {
            (exact.amount_out, local.amount_out)
        };
        assert!(hi > U256::ZERO && lo * U256::from(100u64) >= hi * U256::from(98u64),
            "local quote {} vs vault quote {} diverge >2%", local.amount_out, exact.amount_out);
    }

    #[test]
    fn pair_key_is_order_insensitive() {
        let a = address!("0000000000000000000000000000000000000001");
        let b = address!("0000000000000000000000000000000000000002");
        let mk = |t0, t1| BalancerPool::new(
            Chain::Arbitrum, Address::ZERO, B256::ZERO, a, t0, t1, 18, 18,
            U256::from(1u64), U256::from(1u64),
            U256::from(WAD_U / 2), U256::from(WAD_U / 2), U256::ZERO,
        );
        assert_eq!(pair_key(&mk(a, b)), pair_key(&mk(b, a)));
    }
}
