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

        // 1. allPairs(i) -> pair addresses (multicall batches).
        let mut pairs: Vec<Address> = Vec::with_capacity((len - start) as usize);
        let mut i = start;
        while i < len {
            let end = (i + BATCH as u64).min(len);
            let mut mc = provider.multicall().dynamic();
            for j in i..end {
                mc = mc.add_dynamic(IUniswapV2Factory::new(self.factory, provider).allPairs(U256::from(j)));
            }
            let res = mc.aggregate().await.map_err(|e| ArlandaError::RpcError(format!("allPairs batch: {}", e)))?;
            pairs.extend(res);
            i = end;
        }

        // 2. token0/token1 per pair (multicall batches).
        let mut tokens: Vec<(Address, Address)> = Vec::with_capacity(pairs.len());
        for chunk in pairs.chunks(BATCH) {
            let mut mc0 = provider.multicall().dynamic();
            let mut mc1 = provider.multicall().dynamic();
            for &p in chunk {
                mc0 = mc0.add_dynamic(IUniswapV2Pair::new(p, provider).token0());
                mc1 = mc1.add_dynamic(IUniswapV2Pair::new(p, provider).token1());
            }
            let (r0, r1) = futures::try_join!(mc0.aggregate(), mc1.aggregate())
                .map_err(|e| ArlandaError::RpcError(format!("token0/token1 batch: {}", e)))?;
            for (a, b) in r0.into_iter().zip(r1) {
                tokens.push((a, b));
            }
        }

        // 3. decimals per unique token, via multicall batches (one eth_call per
        //    BATCH tokens) run with bounded concurrency — NOT one RPC call per
        //    token fired all at once. The old unbounded `join_all` collapsed on
        //    rate-limited public RPCs: on Robinhood's V2 factory it dropped
        //    29,999 of 30,000 pairs (run-robinhood1.log, 2026-11-27) while a
        //    500-pair diagnostic succeeded 500/500, so the wiring was fine and
        //    the burst was the fault. A batch that fails (e.g. one token
        //    without decimals() reverts the whole multicall, or a transient
        //    429) falls back to per-token calls for just that batch, so the
        //    old semantics hold: only the failing token's pools are dropped,
        //    never a whole batch. A failed decimals() still drops the pools
        //    that use that token rather than defaulting to 18 — a wrong
        //    default misprices non-18-dec tokens (6-dec USDT etc.) by orders
        //    of magnitude.
        //
        // Ownership note: everything held across an await here is owned
        // (chunk Vecs, cloned providers) — no `&provider` / `&unique`
        // borrows cross an await, or the `discover` future stops being
        // `Send` and the background-refresh `tokio::spawn` in engine.rs
        // refuses to compile.
        const DECIMALS_CONCURRENCY: usize = 8;
        let mut unique: Vec<Address> = tokens.iter().flat_map(|(a, b)| [*a, *b]).collect();
        unique.sort_unstable();
        unique.dedup();
        let chunks: Vec<Vec<Address>> =
            unique.chunks(BATCH).map(|c| c.to_vec()).collect();
        let provider_owned = provider.clone();
        let chunk_results = stream::iter(chunks)
            .map(move |chunk| {
                let provider = provider_owned.clone();
                async move {
                    let mut mc = provider.multicall().dynamic();
                    for &t in &chunk {
                        mc = mc.add_dynamic(IERC20Dec::new(t, &provider).decimals());
                    }
                    match mc.aggregate().await {
                        Ok(ds) => {
                            let ds: Vec<u8> = ds;
                            chunk.into_iter().zip(ds.into_iter().map(Some)).collect::<Vec<_>>()
                        }
                        Err(_) => {
                            // Fall back to per-token calls, bounded, for this batch only.
                            let fallback_provider = provider.clone();
                            stream::iter(chunk)
                                .map(move |t| {
                                    let provider = fallback_provider.clone();
                                    async move {
                                        (t, IERC20Dec::new(t, &provider).decimals().call().await.ok())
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
        if dropped > 0 {
            tracing::warn!("onchain_v2: dropped {} pair(s) whose token decimals() failed", dropped);
        }
        tracing::info!("onchain_v2: built {} pools from factory {:?}", pools.len(), self.factory);
        Ok(pools)
    }
}
