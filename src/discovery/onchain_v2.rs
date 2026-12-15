//! On-chain Uniswap-V2-fork pool discovery via factory enumeration.
//!
//! For chains/DEXes without a usable subgraph (e.g. DragonSwap on Kaia, whose
//! The Graph subgraph has no indexer allocations), we enumerate pools directly
//! from the factory: `allPairsLength()` + `allPairs(i)`, then read each pair's
//! `token0`/`token1` and the tokens' `decimals`. Reserves are left zero and
//! filled by the engine's later on-chain refresh, exactly like the subgraph path.

use alloy::primitives::{Address, U256};
use alloy::providers::Provider;
use alloy::sol;
use futures::stream::{self, StreamExt};
use std::collections::HashMap;

use crate::engine::Chain;
use crate::errors::ArlandaError;
use crate::pool::AnyPool;
use crate::pools::UniswapV2Pool;
use super::PoolDiscovery;

sol! {
    #[sol(rpc)]
    interface IUniswapV2Factory {
        function allPairsLength() external view returns (uint256);
        function allPairs(uint256) external view returns (address);
    }
    #[sol(rpc)]
    interface IUniswapV2Pair {
        function token0() external view returns (address);
        function token1() external view returns (address);
    }
    #[sol(rpc)]
    interface IERC20Dec {
        function decimals() external view returns (uint8);
    }
}

/// Discovers all pairs of a Uniswap-V2-fork factory by on-chain enumeration.
pub struct UniswapV2FactoryDiscovery {
    pub factory: Address,
    /// Skip pairs whose enumeration index is below this (rarely needed). 0 = all.
    pub start_index: u64,
    /// Swap router attached to every discovered pool (for the execution leg).
    /// `None` = use the chain default; forks (SushiSwap V2) set their own.
    pub router: Option<Address>,
}

impl UniswapV2FactoryDiscovery {
    pub fn new(factory: Address) -> Self {
        Self { factory, start_index: 0, router: None }
    }
    pub fn with_router(mut self, router: Address) -> Self {
        self.router = Some(router);
        self
    }
}

const BATCH: usize = 200;
/// Bounded multicall-batch concurrency for every discovery phase. Batches are
/// independent eth_calls; running them serially made V2 enumeration the scan
/// bottleneck (BSC: Pancake 109s + Sushi 90s of a 412s scan, 2026-12-15).
/// 8 in flight spreads over the FallbackLayer endpoints without bursting a
/// single rate-limited RPC the way unbounded join_all did (Robinhood 2026-11-27).
const BATCH_CONCURRENCY: usize = 8;

impl PoolDiscovery for UniswapV2FactoryDiscovery {
    async fn discover<P: Provider + Clone + 'static>(&self, provider: &P, chain: Chain) -> Result<Vec<AnyPool>, ArlandaError> {
        let factory = IUniswapV2Factory::new(self.factory, provider);
        // Retry `allPairsLength`: a public RPC under load can return "0x" (no data)
        // for a perfectly valid factory call, which alloy surfaces as a decode error
        // — and which the transport-level retry layer CANNOT catch (it's an HTTP-200
        // *successful* response, not a 429/timeout). Without this, one bad response
        // drops the whole DEX. Re-fetch a few times before giving up.
        let mut len: u64 = 0;
        let mut last_err = String::new();
        for attempt in 0u64..5 {
            match factory.allPairsLength().call().await {
                Ok(n) => { len = n.try_into().unwrap_or(0); last_err.clear(); break; }
                Err(e) => {
                    last_err = e.to_string();
                    tokio::time::sleep(std::time::Duration::from_millis(200 * (attempt + 1))).await;
                }
            }
        }
        if !last_err.is_empty() {
            return Err(ArlandaError::RpcError(format!(
                "allPairsLength on {:?} failed after retries ({}) — RPC may be returning empty data under load",
                self.factory, last_err
            )));
        }
        if len == 0 {
            return Ok(vec![]);
        }
        tracing::info!("onchain_v2: factory {:?} reports {} pairs", self.factory, len);

        // Cap enumeration for dust-heavy chains — e.g. Arc testnet's no-code token
        // factories spawn 25k+ throwaway UnitFlow pairs. `ONCHAIN_V2_MAX_POOLS` keeps
        // the NEWEST N pairs (highest indices = most recently created, likelier to be
        // live); the post-refresh liquidity filter drops any remaining zero-reserve dust.
        let cap: u64 = std::env::var("ONCHAIN_V2_MAX_POOLS").ok().and_then(|s| s.parse().ok()).unwrap_or(u64::MAX);
        let start = self.start_index.max(len.saturating_sub(cap));
        if start > self.start_index {
            tracing::info!("onchain_v2: capping to newest {} of {} pairs (ONCHAIN_V2_MAX_POOLS={})", len - start, len, cap);
        }

        // 1. allPairs(i) -> pair addresses (multicall batches, bounded
        //    concurrency, order preserved). try_aggregate(false): a single
        //    reverting index drops only itself, not the batch.
        let t_phase = std::time::Instant::now();
        let index_chunks: Vec<Vec<u64>> = (start..len)
            .collect::<Vec<_>>()
            .chunks(BATCH)
            .map(|c| c.to_vec())
            .collect();
        let n_batches = index_chunks.len();
        let provider_owned = provider.clone();
        let factory_addr = self.factory;
        let pair_chunks = stream::iter(index_chunks)
            .map(move |chunk| {
                let provider = provider_owned.clone();
                async move {
                    let mut mc = provider.multicall().dynamic();
                    for &j in &chunk {
                        mc = mc.add_dynamic(
                            IUniswapV2Factory::new(factory_addr, &provider).allPairs(U256::from(j)),
                        );
                    }
                    match mc.try_aggregate(false).await {
                        Ok(results) => results
                            .into_iter()
                            .map(|r| r.ok())
                            .collect::<Vec<Option<Address>>>(),
                        Err(e) => {
                            tracing::warn!(
                                "onchain_v2: allPairs batch failed ({} indices dropped): {}",
                                chunk.len(), e
                            );
                            vec![None; chunk.len()]
                        }
                    }
                }
            })
            .buffered(BATCH_CONCURRENCY)
            .collect::<Vec<Vec<Option<Address>>>>()
            .await;
        let pairs: Vec<Address> = pair_chunks.into_iter().flatten().flatten().collect();
        tracing::info!(
            "onchain_v2: phase allPairs: {} pairs ({} batches) in {:.2}s",
            pairs.len(), n_batches, t_phase.elapsed().as_secs_f64()
        );

        // 2. token0/token1 per pair (multicall batches, bounded concurrency).
        //    try_aggregate(false) both sides; a pair whose token0 or token1
        //    reverts is dropped alone, never the batch.
        let t_phase = std::time::Instant::now();
        let chunks: Vec<Vec<Address>> = pairs.chunks(BATCH).map(|c| c.to_vec()).collect();
        let n_batches = chunks.len();
        let provider_owned = provider.clone();
        let token_chunks = stream::iter(chunks)
            .map(move |chunk| {
                let provider = provider_owned.clone();
                async move {
                    let mut mc0 = provider.multicall().dynamic();
                    let mut mc1 = provider.multicall().dynamic();
                    for &p in &chunk {
                        mc0 = mc0.add_dynamic(IUniswapV2Pair::new(p, &provider).token0());
                        mc1 = mc1.add_dynamic(IUniswapV2Pair::new(p, &provider).token1());
                    }
                    let (r0, r1) = futures::join!(
                        mc0.try_aggregate(false),
                        mc1.try_aggregate(false)
                    );
                    match (r0, r1) {
                        (Ok(t0s), Ok(t1s)) => chunk
                            .into_iter()
                            .zip(t0s)
                            .zip(t1s)
                            .filter_map(|((pair, t0), t1)| match (t0.ok(), t1.ok()) {
                                (Some(a), Some(b)) => Some((pair, a, b)),
                                _ => None,
                            })
                            .collect::<Vec<(Address, Address, Address)>>(),
                        (Err(e), _) | (_, Err(e)) => {
                            tracing::warn!(
                                "onchain_v2: token0/token1 batch failed ({} pairs dropped): {}",
                                chunk.len(), e
                            );
                            Vec::new()
                        }
                    }
                }
            })
            .buffered(BATCH_CONCURRENCY)
            .collect::<Vec<Vec<(Address, Address, Address)>>>()
            .await;
        let triples: Vec<(Address, Address, Address)> =
            token_chunks.into_iter().flatten().collect();
        let token_dropped = pairs.len() - triples.len();
        tracing::info!(
            "onchain_v2: phase token0/token1: {} pairs ({} dropped, {} batches) in {:.2}s",
            triples.len(), token_dropped, n_batches, t_phase.elapsed().as_secs_f64()
        );
        let (pairs, tokens): (Vec<Address>, Vec<(Address, Address)>) = triples
            .into_iter()
            .map(|(pair, t0, t1)| (pair, (t0, t1)))
            .unzip();

        // 3. decimals per unique token, multicall batches with bounded
        //    concurrency (see BATCH_CONCURRENCY). A failed decimals() drops
        //    the pools using that token rather than defaulting to 18 — a
        //    wrong default misprices non-18-dec tokens (6-dec USDT etc.) by
        //    orders of magnitude.
        //
        // Ownership note: everything held across an await here is owned
        // (chunk Vecs, cloned providers) — no `&provider` / `&unique`
        // borrows cross an await, or the `discover` future stops being
        // `Send` and the background-refresh `tokio::spawn` in engine.rs
        // refuses to compile.
        let t_phase = std::time::Instant::now();
        let mut unique: Vec<Address> = tokens.iter().flat_map(|(a, b)| [*a, *b]).collect();
        unique.sort_unstable();
        unique.dedup();
        let n_unique = unique.len();
        let chunks: Vec<Vec<Address>> =
            unique.chunks(BATCH).map(|c| c.to_vec()).collect();
        let n_batches = chunks.len();
        let provider_owned = provider.clone();
        let chunk_results = stream::iter(chunks)
            .map(move |chunk| {
                let provider = provider_owned.clone();
                async move {
                    // try_aggregate(false): a token without decimals() drops
                    // only itself. The old aggregate()+per-token fallback
                    // turned one bad token into 200 individual calls — with
                    // bad tokens scattered (Sushi BSC: 65 pairs dropped),
                    // most batches took the slow path. A whole-batch
                    // transport error retries once, then marks the batch
                    // unknown (pools dropped, same as failed decimals).
                    for attempt in 0..2 {
                        let mut mc = provider.multicall().dynamic();
                        for &t in &chunk {
                            mc = mc.add_dynamic(IERC20Dec::new(t, &provider).decimals());
                        }
                        match mc.try_aggregate(false).await {
                            Ok(results) => {
                                return chunk
                                    .into_iter()
                                    .zip(results.into_iter().map(|r| r.ok()))
                                    .collect::<Vec<(Address, Option<u8>)>>();
                            }
                            Err(e) => {
                                if attempt == 1 {
                                    tracing::warn!(
                                        "onchain_v2: decimals batch failed after retry ({} tokens unknown): {}",
                                        chunk.len(), e
                                    );
                                }
                            }
                        }
                    }
                    chunk.into_iter().map(|t| (t, None)).collect()
                }
            })
            .buffered(BATCH_CONCURRENCY)
            .collect::<Vec<Vec<(Address, Option<u8>)>>>()
            .await;
        let decimals: HashMap<Address, Option<u8>> =
            chunk_results.into_iter().flatten().collect();

        // 4. Build pools (reserves filled later by refresh).
        let mut pools = Vec::with_capacity(pairs.len());
        let mut dropped = 0usize;
        for (pair, (t0, t1)) in pairs.into_iter().zip(tokens) {
            let (Some(d0), Some(d1)) = (
                decimals.get(&t0).copied().flatten(),
                decimals.get(&t1).copied().flatten(),
            ) else {
                dropped += 1;
                continue;
            };
            let mut pool = UniswapV2Pool::new(chain, pair, t0, t1, d0, d1, U256::ZERO, U256::ZERO);
            if let Some(r) = self.router { pool = pool.with_router(r); }
            pools.push(AnyPool::UniswapV2(pool));
        }
        let decimals_failed = decimals.values().filter(|d| d.is_none()).count();
        tracing::info!(
            "onchain_v2: phase decimals: {} unique tokens ({} failed, {} batches) in {:.2}s",
            n_unique, decimals_failed, n_batches, t_phase.elapsed().as_secs_f64()
        );
        if dropped > 0 {
            tracing::warn!("onchain_v2: dropped {} pair(s) whose token decimals() failed", dropped);
        }
        tracing::info!("onchain_v2: built {} pools from factory {:?}", pools.len(), self.factory);
        Ok(pools)
    }
}
