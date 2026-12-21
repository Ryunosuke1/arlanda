//! Uniswap V4 pool discovery via GeckoTerminal pool enumeration +
//! PoolId-hash verification of the reconstructed PoolKey.
//!
//! For chains where the `Initialize` event scan is impractical: Monad's
//! public RPC caps `eth_getLogs` at 100 blocks/request and the PoolManager's
//! first-`Initialize` block is ~100M blocks behind head, so a full-history
//! scan is ~1M windows and blocks the resident's first tick indefinitely
//! (measured 2026-12-20/21: monad-wmon stuck in discovery, 0 ticks, VM and
//! Mac). The same chain already discovers its V3 venues this way
//! ([`super::geckoterminal_v3`]); this is the V4 counterpart.
//!
//! GeckoTerminal's free API enumerates candidate pools per DEX
//! (`/networks/{network}/dexes/{dex}/pools`, 20/page, volume-ordered). For
//! V4 the pool `address` is the bytes32 PoolId and the base/quote token
//! relationships carry the two currencies — but not the PoolKey's
//! fee/tickSpacing/hooks. Nothing from the API is trusted: a candidate is
//! admitted only when a reconstructed PoolKey hashes to exactly the
//! enumerated PoolId (`keccak256(abi.encode(PoolKey))`, see
//! [`compute_pool_id`]). The search grid is the standard fee tiers (plus the
//! fee parsed from the pool name, e.g. `0.05%`), standard tick spacings,
//! both currency orders, and `hooks = address(0)`. A hash match proves the
//! key; a lying or stale API can therefore only cause missing pools, never
//! wrong pools. Hooked pools (nonzero hooks) and exotic fee/tickSpacing
//! combos do not match the grid and are skipped with a count — on Monad
//! 2026-12-21 that was 155/200 enumerated pools admitted, covering 98.9% of
//! enumerated reserve USD (the skipped tail is mostly hooked dust).
//!
//! Live slot0/liquidity start at zero and are filled by the engine's
//! extsload/StateView refresh, exactly as for on-chain-scan pools (whose
//! liquidity also starts at zero). Currency decimals are read on-chain via
//! multicall; the native currency `address(0)` is 18 by definition.
//!
//! Coverage caveat (same as the V3 driver): GeckoTerminal lists pools it
//! tracks (recent activity), not every pool ever initialized, and pages are
//! volume-ordered. `GT_MAX_PAGES` (default 10 = up to 200 pools/venue)
//! bounds the fetch. Chains with a feasible `Initialize` scan keep
//! [`super::onchain_v4`], which remains the complete-coverage path.

use alloy::primitives::{Address, B256, U256};
use alloy::providers::Provider;
use alloy::sol;
use futures::stream::{self, StreamExt};
use serde::Deserialize;
use std::collections::HashMap;

use crate::engine::Chain;
use crate::errors::ArlandaError;
use crate::pool::AnyPool;
use crate::pools::UniswapV4Pool;
use crate::pools::uniswap_v4::{compute_pool_id, DYNAMIC_FEE_FLAG};
use super::PoolDiscovery;

sol! {
    #[sol(rpc)]
    interface IERC20DecGt4 {
        function decimals() external view returns (uint8);
    }
}

const DEFAULT_API_BASE: &str = "https://api.geckoterminal.com/api/v2";
/// GeckoTerminal page size.
const PAGE_SIZE: usize = 20;
/// Multicall batch size for decimals() calls (mirrors onchain_v4).
const BATCH: usize = 200;
/// Fee tiers tried when reconstructing a PoolKey (ppm), besides the fee
/// parsed from the pool name. The dynamic-fee sentinel is included so a
/// dynamic pool is recognized (and skipped like the on-chain scan) rather
/// than silently unmatched.
const FEE_GRID: &[u32] = &[
    0, 50, 80, 100, 200, 250, 300, 400, 500, 1000, 2500, 3000, 5000, 10000,
    DYNAMIC_FEE_FLAG,
];
/// Tick spacings tried when reconstructing a PoolKey.
const TICK_GRID: &[i32] = &[1, 2, 5, 10, 20, 50, 60, 100, 200, 500, 1000];

pub struct GeckoTerminalV4Discovery {
    /// GeckoTerminal network slug (e.g. "monad").
    pub network: String,
    /// GeckoTerminal DEX slug (e.g. "uniswap-v4-monad").
    pub dex: String,
    /// The chain's singleton V4 PoolManager. Carried for logging/identity;
    /// PoolId-hash matching is the verification, so no call is made to it
    /// during discovery (the engine refresh reads it via extsload).
    pub pool_manager: Address,
}

impl GeckoTerminalV4Discovery {
    pub fn new(network: &str, dex: &str, pool_manager: Address) -> Self {
        Self { network: network.to_string(), dex: dex.to_string(), pool_manager }
    }
}

/// One enumerated candidate: PoolId + the two currencies + the fee parsed
/// from the pool name (ppm), if present.
#[derive(Clone, Copy)]
struct Candidate {
    pool_id: B256,
    base: Address,
    quote: Address,
    name_fee_ppm: Option<u32>,
}

#[derive(Deserialize)]
struct GtPage {
    data: Vec<GtPool>,
}

#[derive(Deserialize)]
struct GtPool {
    attributes: GtPoolAttributes,
    relationships: GtRelationships,
}

#[derive(Deserialize)]
struct GtPoolAttributes {
    /// For V4 this is the bytes32 PoolId, not a contract address.
    address: String,
    name: String,
}

#[derive(Deserialize)]
struct GtRelationships {
    base_token: GtRelation,
    quote_token: GtRelation,
}

#[derive(Deserialize)]
struct GtRelation {
    data: GtRelationData,
}

#[derive(Deserialize)]
struct GtRelationData {
    /// `"{network}_{token_address}"`.
    id: String,
}

/// Parse the fee from a GeckoTerminal V4 pool name (`"MON / USDC 0.05%"` ->
/// 500 ppm). Names without a trailing percent carry no fee hint.
fn parse_name_fee_ppm(name: &str) -> Option<u32> {
    let pct = name.trim().strip_suffix('%')?;
    let num = pct.rsplit(char::is_whitespace).next()?;
    let v: f64 = num.parse().ok()?;
    if !(v.is_finite() && v >= 0.0) {
        return None;
    }
    Some((v * 10_000.0).round() as u32)
}

/// Extract candidates from one GeckoTerminal pools page. Split out for unit
/// testing without network. Malformed entries are skipped, not fatal.
fn parse_page(json: &str) -> Result<Vec<Candidate>, ArlandaError> {
    let page: GtPage = serde_json::from_str(json)
        .map_err(|e| ArlandaError::RpcError(format!("geckoterminal_v4: bad page JSON: {}", e)))?;
    let mut out = Vec::with_capacity(page.data.len());
    for p in page.data {
        let Ok(pool_id) = p.attributes.address.parse::<B256>() else { continue };
        let token = |rel: &GtRelation| -> Option<Address> {
            rel.data.id.split_once('_')?.1.parse::<Address>().ok()
        };
        let (Some(base), Some(quote)) =
            (token(&p.relationships.base_token), token(&p.relationships.quote_token))
        else {
            continue;
        };
        out.push(Candidate {
            pool_id,
            base,
            quote,
            name_fee_ppm: parse_name_fee_ppm(&p.attributes.name),
        });
    }
    Ok(out)
}

/// Reconstruct the PoolKey for a candidate by grid search, verified by the
/// PoolId hash. Returns `(currency0, currency1, fee, tick_spacing)` with
/// `hooks = address(0)`, or `None` when no grid key reproduces the PoolId
/// (hooked pool, or an exotic fee/tickSpacing outside the grid).
fn reconstruct_key(c: &Candidate) -> Option<(Address, Address, u32, i32)> {
    let mut fees: Vec<u32> = FEE_GRID.to_vec();
    if let Some(f) = c.name_fee_ppm {
        if !fees.contains(&f) {
            fees.push(f);
        }
    }
    for (c0, c1) in [(c.base, c.quote), (c.quote, c.base)] {
        for &fee in &fees {
            for &tick in TICK_GRID {
                if compute_pool_id(c0, c1, fee, tick, Address::ZERO) == c.pool_id {
                    return Some((c0, c1, fee, tick));
                }
            }
        }
    }
    None
}

impl GeckoTerminalV4Discovery {
    /// Page through the DEX's pool list. Mirrors the V3 driver: retries 429
    /// (free-tier ~30 req/min) with backoff; a hard failure on page 1 is an
    /// error, on later pages it truncates (partial discovery).
    async fn fetch_candidates(&self) -> Result<Vec<Candidate>, ArlandaError> {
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
            .map_err(|e| ArlandaError::RpcError(format!("geckoterminal_v4: client: {}", e)))?;

        let mut candidates: Vec<Candidate> = Vec::new();
        for page in 1..=max_pages {
            let url = format!(
                "{}/networks/{}/dexes/{}/pools?page={}&include=base_token,quote_token",
                base.trim_end_matches('/'), self.network, self.dex, page
            );
            let mut body: Option<String> = None;
            let mut last_err = String::new();
            for attempt in 0u64..4 {
                match client.get(&url).header("Accept", "application/json").send().await {
                    Ok(resp) if resp.status().is_success() => {
                        match resp.text().await {
                            Ok(t) => { body = Some(t); break; }
                            Err(e) => last_err = e.without_url().to_string(),
                        }
                    }
                    Ok(resp) if resp.status().as_u16() == 429 => {
                        last_err = "HTTP 429".to_string();
                        tokio::time::sleep(std::time::Duration::from_secs(5 * (attempt + 1))).await;
                        continue;
                    }
                    Ok(resp) => last_err = format!("HTTP {}", resp.status()),
                    Err(e) => last_err = e.without_url().to_string(),
                }
                tokio::time::sleep(std::time::Duration::from_millis(500 * (attempt + 1))).await;
            }
            let Some(body) = body else {
                if page == 1 {
                    return Err(ArlandaError::RpcError(format!(
                        "geckoterminal_v4: {}/{} page 1 failed: {}",
                        self.network, self.dex, last_err
                    )));
                }
                tracing::warn!(
                    "geckoterminal_v4: {}/{} page {} failed ({}) — partial discovery ({} candidates)",
                    self.network, self.dex, page, last_err, candidates.len()
                );
                break;
            };
            let page_candidates = parse_page(&body)?;
            let n = page_candidates.len();
            candidates.extend(page_candidates);
            if n < PAGE_SIZE {
                break;
            }
            // Stay well under the free-tier ~30 req/min when paging.
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        }
        candidates.sort_unstable_by_key(|c| c.pool_id);
        candidates.dedup_by_key(|c| c.pool_id);
        Ok(candidates)
    }
}

impl PoolDiscovery for GeckoTerminalV4Discovery {
    async fn discover<P: Provider + Clone + 'static>(&self, provider: &P, chain: Chain) -> Result<Vec<AnyPool>, ArlandaError> {
        let candidates = self.fetch_candidates().await?;
        if candidates.is_empty() {
            tracing::warn!(
                "geckoterminal_v4: {}/{} enumerated ZERO pools (PoolManager {:?})",
                self.network, self.dex, self.pool_manager
            );
            return Ok(vec![]);
        }

        // PoolId-hash verification of the reconstructed PoolKey. Dynamic-fee
        // pools are skipped like the on-chain scan (the real fee is decided
        // by the hook at swap time); unmatched candidates are hooked pools
        // or exotic keys outside the grid.
        let mut verified: Vec<(Candidate, Address, Address, u32, i32)> = Vec::new();
        let mut skipped_unmatched = 0usize;
        let mut skipped_dynamic_fee = 0usize;
        for c in &candidates {
            match reconstruct_key(c) {
                Some((_, _, fee, _)) if fee == DYNAMIC_FEE_FLAG => skipped_dynamic_fee += 1,
                Some((c0, c1, fee, tick)) => verified.push((*c, c0, c1, fee, tick)),
                None => skipped_unmatched += 1,
            }
        }
        tracing::info!(
            "geckoterminal_v4: {}/{} -> {} candidates, {} PoolKey-verified, {} skipped (hooked/exotic key), {} skipped (dynamic fee)",
            self.network, self.dex, candidates.len(), verified.len(),
            skipped_unmatched, skipped_dynamic_fee
        );
        if verified.is_empty() {
            return Ok(vec![]);
        }

        // decimals per unique currency, via multicall batches with a
        // per-token fallback (same pattern as onchain_v4). The native
        // currency `address(0)` is 18 by definition and pre-seeded.
        const DECIMALS_CONCURRENCY: usize = 8;
        let mut unique: Vec<Address> = verified.iter().flat_map(|(_, c0, c1, _, _)| [*c0, *c1]).collect();
        unique.sort_unstable();
        unique.dedup();
        let mut decimals: HashMap<Address, Option<u8>> = HashMap::new();
        if unique.contains(&Address::ZERO) {
            decimals.insert(Address::ZERO, Some(18));
        }
        let call_tokens: Vec<Address> = unique.into_iter().filter(|a| *a != Address::ZERO).collect();
        let chunks: Vec<Vec<Address>> =
            call_tokens.chunks(BATCH).map(|c| c.to_vec()).collect();
        let provider_owned = provider.clone();
        let chunk_results = stream::iter(chunks)
            .map(move |chunk| {
                let provider = provider_owned.clone();
                async move {
                    let mut mc = provider.multicall().dynamic();
                    for &t in &chunk {
                        mc = mc.add_dynamic(IERC20DecGt4::new(t, &provider).decimals());
                    }
                    match mc.aggregate().await {
                        Ok(ds) => {
                            let ds: Vec<u8> = ds;
                            chunk.into_iter().zip(ds.into_iter().map(Some)).collect::<Vec<_>>()
                        }
                        Err(_) => {
                            let fallback_provider = provider.clone();
                            stream::iter(chunk)
                                .map(move |t| {
                                    let provider = fallback_provider.clone();
                                    async move {
                                        (t, IERC20DecGt4::new(t, &provider).decimals().call().await.ok())
                                    }
                                })
                                .buffer_unordered(DECIMALS_CONCURRENCY)
                                .collect::<Vec<_>>()
                                .await
                        }
                    }
                }
            })
            .buffer_unordered(DECIMALS_CONCURRENCY)
            .collect::<Vec<Vec<(Address, Option<u8>)>>>()
            .await;
        decimals.extend(chunk_results.into_iter().flatten());

        let mut pools = Vec::with_capacity(verified.len());
        let mut dropped = 0usize;
        for (c, c0, c1, fee, tick) in verified {
            let (Some(d0), Some(d1)) = (
                decimals.get(&c0).copied().flatten(),
                decimals.get(&c1).copied().flatten(),
            ) else {
                dropped += 1;
                continue;
            };
            // sqrtPrice/liquidity/tick start at zero; the engine's
            // extsload/StateView refresh fills live state before topology
            // use, as it does for on-chain-scan pools (liquidity 0 there).
            pools.push(AnyPool::UniswapV4(UniswapV4Pool::new(
                chain, c.pool_id, c0, c1, d0, d1,
                U256::ZERO, 0, 0, fee, tick, Address::ZERO,
            )));
        }
        if dropped > 0 {
            tracing::warn!("geckoterminal_v4: dropped {} pool(s) whose currency decimals() failed", dropped);
        }
        tracing::info!("geckoterminal_v4: {} pools usable", pools.len());
        Ok(pools)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::primitives::address;

    #[test]
    fn parse_name_fee() {
        assert_eq!(parse_name_fee_ppm("MON / USDC 0.05%"), Some(500));
        assert_eq!(parse_name_fee_ppm("AUSD / USDC 0.005%"), Some(50));
        assert_eq!(parse_name_fee_ppm("MON / USDC 3%"), Some(30_000));
        assert_eq!(parse_name_fee_ppm("AUSD / USDC"), None);
    }

    #[test]
    fn reconstructs_live_monad_pool_key() {
        // Live GeckoTerminal entry measured 2026-12-21: Monad Uniswap V4
        // MON/USDC 0.05%, PoolId below. The reconstructed key (native
        // currency0, USDC currency1, fee 500, tickSpacing 10, no hooks)
        // must hash to exactly that PoolId.
        let c = Candidate {
            pool_id: "0x18a9fc874581f3ba12b7898f80a683c66fd5877fd74b26a85ba9a3a79c549954"
                .parse()
                .unwrap(),
            base: Address::ZERO,
            quote: address!("754704Bc059F8C67012fEd69BC8A327a5aafb603"),
            name_fee_ppm: Some(500),
        };
        let (c0, c1, fee, tick) = reconstruct_key(&c).expect("key reconstructs");
        assert_eq!(c0, Address::ZERO);
        assert_eq!(c1, c.quote);
        assert_eq!((fee, tick), (500, 10));
    }

    #[test]
    fn unmatched_pool_id_is_rejected() {
        // A PoolId no grid key reproduces (e.g. a hooked pool) must not be
        // admitted on the API's say-so.
        let c = Candidate {
            pool_id: B256::repeat_byte(0xab),
            base: Address::ZERO,
            quote: address!("754704Bc059F8C67012fEd69BC8A327a5aafb603"),
            name_fee_ppm: Some(500),
        };
        assert!(reconstruct_key(&c).is_none());
    }

    /// Gated live test: enumerate Monad Uniswap V4 on GeckoTerminal and
    /// PoolKey-verify the candidates. Run explicitly:
    /// `cargo test --lib geckoterminal_v4_live -- --ignored --nocapture`
    #[tokio::test]
    #[ignore]
    async fn geckoterminal_v4_live_monad() {
        let d = GeckoTerminalV4Discovery::new(
            "monad",
            "uniswap-v4-monad",
            address!("188d586Ddcf52439676Ca21A244753fA19F9Ea8e"),
        );
        let candidates = d.fetch_candidates().await.expect("GT enumeration");
        let verified = candidates.iter().filter(|c| reconstruct_key(c).is_some()).count();
        println!("geckoterminal_v4 live: {} candidates, {} PoolKey-verified", candidates.len(), verified);
        assert!(candidates.len() >= 100, "expected >=100 enumerated pools");
        assert!(verified >= 100, "expected >=100 verified PoolKeys");
    }

    #[test]
    fn parse_page_extracts_candidates() {
        let json = r#"{"data":[{
            "attributes":{"address":"0x18a9fc874581f3ba12b7898f80a683c66fd5877fd74b26a85ba9a3a79c549954","name":"MON / USDC 0.05%"},
            "relationships":{
                "base_token":{"data":{"id":"monad_0x0000000000000000000000000000000000000000"}},
                "quote_token":{"data":{"id":"monad_0x754704bc059f8c67012fed69bc8a327a5aafb603"}}
            }
        }]}"#;
        let cs = parse_page(json).unwrap();
        assert_eq!(cs.len(), 1);
        assert_eq!(cs[0].base, Address::ZERO);
        assert_eq!(cs[0].name_fee_ppm, Some(500));
    }
}
