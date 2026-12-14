//! On-chain Uniswap-V3-fork pool discovery via `PoolCreated` event scan.
//!
//! For V3-fork DEXes without a usable subgraph (DragonSwap V3 on Kaia), there is
//! no `allPools`/length enumeration, so we scan the factory's `PoolCreated` logs
//! from its deploy block to head, paged under the chain's `eth_getLogs` block-
//! range cap (Kaia: 10k blocks/request). Each event carries token0/token1/fee/
//! pool; we read the tokens' decimals and attach the fork's QuoterV2 so on-chain
//! quotes hit the right contract. slot0/liquidity are filled by later refresh.

use alloy::primitives::{Address, U256};
use alloy::providers::Provider;
use alloy::rpc::types::Filter;
use alloy::sol;
use alloy::sol_types::SolEvent;
use futures::future::join_all;
use futures::stream::{self, StreamExt};
use std::collections::HashMap;

use crate::engine::Chain;
use crate::errors::ArlandaError;
use crate::pool::AnyPool;
use crate::pools::UniswapV3Pool;
use super::PoolDiscovery;

sol! {
    /// Uniswap/Pancake V3 factory event emitted on each pool creation.
    event PoolCreated(
        address indexed token0,
        address indexed token1,
        uint24 indexed fee,
        int24 tickSpacing,
        address pool
    );
    #[sol(rpc)]
    interface IERC20Dec3 {
        function decimals() external view returns (uint8);
    }
}

/// Multicall batch size for decimals() calls (mirrors onchain_v2).
const BATCH: usize = 200;

/// Discovers all pools of a Uniswap-V3-fork factory via PoolCreated event scan.
pub struct UniswapV3FactoryDiscovery {
    pub factory: Address,
    /// QuoterV2 address attached to every discovered pool (fork-specific).
    pub quoter: Address,
    /// Block the factory was deployed at — scan starts here. Scanning from 0 on
    /// a high-block chain would be thousands of paged requests.
    pub from_block: u64,
    /// Max blocks per `eth_getLogs` request (provider/chain cap; Kaia = 10_000).
    pub block_page: u64,
    /// Ramses V3 semantics: the fork's QuoterV2 keys pools by tickSpacing
    /// (not fee) and the pool fee is dynamic — discovered pools get
    /// `quote_key = tickSpacing` + live-fee refresh. False = standard
    /// Uniswap/Pancake semantics (`quote_key = fee`, immutable fee).
    pub quote_by_tick_spacing: bool,
    /// Optional inclusive upper bound for a bounded scan (e.g. validation/tests).
    pub to_block: Option<u64>,
}

impl UniswapV3FactoryDiscovery {
    pub fn new(factory: Address, quoter: Address, from_block: u64) -> Self {
        Self { factory, quoter, from_block, block_page: 10_000, quote_by_tick_spacing: false, to_block: None }
    }

    /// Restrict discovery to an inclusive block range, ignoring `V3_FROM_BLOCK`.
    pub fn with_block_range(mut self, from_block: u64, to_block: u64) -> Self {
        self.from_block = from_block;
        self.to_block = Some(to_block);
        self
    }

    /// Enable Ramses V3 quoter semantics (tickSpacing-keyed quotes + dynamic fee).
    pub fn with_quote_by_tick_spacing(mut self) -> Self {
        self.quote_by_tick_spacing = true;
        self
    }
}

impl PoolDiscovery for UniswapV3FactoryDiscovery {
    async fn discover<P: Provider + Clone + 'static>(&self, provider: &P, chain: Chain) -> Result<Vec<AnyPool>, ArlandaError> {
        let mut latest = provider
            .get_block_number()
            .await
            .map_err(|e| ArlandaError::RpcError(format!("get_block_number: {}", e)))?;

        // A head below the factory's deploy block is impossible (the chain only
        // grows), so the RPC returned a stale/wrong value — some endpoints do this
        // transiently, and the retry layer can't catch a *successful* bad response.
        // Without this guard the window loop builds nothing and the scan silently
        // yields 0 pools, mis-blamed on `from_block`. Re-fetch a few times.
        if latest < self.from_block {
            for _ in 0..5 {
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                if let Ok(b) = provider.get_block_number().await { latest = latest.max(b); if latest >= self.from_block { break; } }
            }
            if latest < self.from_block {
                return Err(ArlandaError::RpcError(format!(
                    "onchain_v3: RPC head block {} is below factory {:?} deploy block {} — stale/wrong RPC response",
                    latest, self.factory, self.from_block
                )));
            }
        }

        // Build the list of [from,to] windows (each <= block_page), then fetch
        // them with bounded concurrency. `V3_FROM_BLOCK` env overrides the start
        // (e.g. the factory deploy block, or `latest - N` for a fast partial scan
        // on a chain with a huge block height). Dedup defensively by pool addr.
        let start = if self.to_block.is_some() {
            self.from_block
        } else {
            std::env::var("V3_FROM_BLOCK").ok()
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(self.from_block)
        };
        let end = self.to_block.unwrap_or(latest).min(latest);
        if end < start {
            return Err(ArlandaError::RpcError(format!(
                "onchain_v3: scan end block {} is before start block {}",
                end, start
            )));
        }
        let mut windows: Vec<(u64, u64)> = Vec::new();
        let mut from = start;
        while from <= end {
            let to = (from + self.block_page - 1).min(end);
            windows.push((from, to));
            from = to + 1;
        }
        // Modest concurrency + per-window retry with backoff: public RPCs rate-
        // limit a 12-wide burst (HTTP 429), and a single failed window must not
        // abort the whole scan — we skip it (partial discovery) and warn.
        const CONCURRENCY: usize = 6;
        let mut seen: HashMap<Address, (Address, Address, u32, i32)> = HashMap::new();
        let mut failed = 0usize;
        for batch in windows.chunks(CONCURRENCY) {
            let results = join_all(batch.iter().map(|&(f, t)| {
                let provider = provider.clone();
                let factory = self.factory;
                async move {
                    let filter = Filter::new()
                        .address(factory)
                        .event_signature(PoolCreated::SIGNATURE_HASH)
                        .from_block(f)
                        .to_block(t);
                    let mut last = None;
                    for attempt in 0u64..5 {
                        match provider.get_logs(&filter).await {
                            Ok(logs) => return Ok(logs),
                            Err(e) => {
                                last = Some(e);
                                tokio::time::sleep(std::time::Duration::from_millis(40 * (attempt + 1))).await;
                            }
                        }
                    }
                    Err((f, t, last))
                }
            }))
            .await;
            for r in results {
                match r {
                    Ok(logs) => {
                        for log in &logs {
                            if let Ok(ev) = PoolCreated::decode_log_data(log.data()) {
                                let fee: u32 = ev.fee.try_into().unwrap_or(0);
                                let tick_spacing: i32 = ev.tickSpacing.as_i32();
                                seen.insert(ev.pool, (ev.token0, ev.token1, fee, tick_spacing));
                            }
                        }
                    }
                    Err((f, t, _)) => {
                        failed += 1;
                        tracing::debug!("onchain_v3: window [{},{}] failed after retries (skipped)", f, t);
                    }
                }
            }
        }
        if failed > 0 {
            tracing::warn!("onchain_v3: {} window(s) failed after retries — V3 discovery may be partial", failed);
        }
        if seen.is_empty() {
            // Most likely `from_block` is past the factory deploy (so the scan
            // missed every PoolCreated), not that the DEX is empty. Warn loudly —
            // a silent empty result looks like "no pools" but is a config bug.
            tracing::warn!(
                "onchain_v3: factory {:?} produced ZERO pools scanning [{}, {}] — check from_block ({}) is at/before the factory deploy",
                self.factory, self.from_block, latest, self.from_block
            );
            return Ok(vec![]);
        }
        tracing::info!("onchain_v3: factory {:?} -> {} pools from PoolCreated scan", self.factory, seen.len());

        // decimals per unique token, via multicall batches (one eth_call per
        //    BATCH tokens) run with bounded concurrency — NOT one RPC call per
        //    token fired all at once. The old unbounded `join_all` collapsed on
        //    rate-limited public RPCs: on Arc mainnet's V3 factory it dropped
        //    41,003 of 41,009 pools (run-arcmainnet1.log, 2026-12-01), the same
        //    failure mode onchain_v2 hit on Robinhood (29,999/30,000 dropped)
        //    before its multicall batching. A batch that fails (e.g. one token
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
        let mut unique: Vec<Address> = seen.values().flat_map(|(a, b, _, _)| [*a, *b]).collect();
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
                        mc = mc.add_dynamic(IERC20Dec3::new(t, &provider).decimals());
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
                                        (t, IERC20Dec3::new(t, &provider).decimals().call().await.ok())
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

        let mut pools = Vec::with_capacity(seen.len());
        let mut dropped = 0usize;
        for (pool, (t0, t1, fee, tick_spacing)) in seen {
            let (Some(d0), Some(d1)) = (
                decimals.get(&t0).copied().flatten(),
                decimals.get(&t1).copied().flatten(),
            ) else {
                dropped += 1;
                continue;
            };
            let mut p = UniswapV3Pool::new(chain, pool, t0, t1, d0, d1, U256::ZERO, 0, 0, fee)
                .with_quoter(self.quoter);
            if self.quote_by_tick_spacing {
                p = p.with_quote_key(tick_spacing as u32).with_dynamic_fee();
            }
            pools.push(AnyPool::UniswapV3(p));
        }
        if dropped > 0 {
            tracing::warn!("onchain_v3: dropped {} pool(s) whose token decimals() failed", dropped);
        }
        Ok(pools)
    }
}
