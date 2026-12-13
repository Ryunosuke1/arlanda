//! On-chain Uniswap V4 pool discovery via the PoolManager `Initialize` event
//! scan — the on-chain counterpart to the subgraph driver in
//! [`super::uniswap_v4`], for chains whose V4 subgraph is unusable (Arbitrum's
//! deployment carries pools with missing `token0` entities that null the whole
//! query; Base's gateway allocation is unhealthy — both return 0 pools).
//!
//! Mirrors [`super::onchain_v3`]: windowed `eth_getLogs` from the PoolManager's
//! first-`Initialize` block, bounded concurrency, per-window retries, failed
//! windows skipped with a warning, and a `V4_FROM_BLOCK` env override of the
//! scan start. Each `Initialize` log carries the full PoolKey
//! (currency0/currency1/fee/tickSpacing/hooks) plus the initial sqrtPrice/tick;
//! the bytes32 topic is the PoolId itself. Live slot0/liquidity are filled by
//! the engine's extsload/StateView refresh, exactly as for subgraph pools.
//!
//! Semantics shared with the subgraph path:
//! - dynamic-fee pools (key fee = `0x800000` sentinel) are skipped — the real
//!   fee is decided by the hook at swap time, so the closed-form math can't
//!   model them;
//! - pools whose hook can override the swap delta are skipped unless
//!   `V4_INCLUDE_HOOKED` is set (revm spot-override quoting);
//! - currency0 may be `address(0)` (native ETH) — decimals are 18 by
//!   definition and no `decimals()` call is made for it.

use alloy::primitives::{Address, B256, U256};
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
use crate::pools::UniswapV4Pool;
use crate::pools::uniswap_v4::DYNAMIC_FEE_FLAG;
use super::PoolDiscovery;

sol! {
    /// Uniswap V4 PoolManager event emitted on each pool initialization.
    event Initialize(
        bytes32 indexed id,
        address indexed currency0,
        address indexed currency1,
        uint24 fee,
        int24 tickSpacing,
        address hooks,
        uint160 sqrtPriceX96,
        int24 tick
    );
    #[sol(rpc)]
    interface IERC20Dec4 {
        function decimals() external view returns (uint8);
    }
}

/// Multicall batch size for decimals() calls (mirrors onchain_v3).
const BATCH: usize = 200;

/// One decoded `Initialize` event (the PoolKey + initial state).
#[derive(Clone, Copy)]
struct InitPool {
    currency0: Address,
    currency1: Address,
    fee: u32,
    tick_spacing: i32,
    hooks: Address,
    sqrt_price: U256,
    tick: i32,
}

/// Discovers all pools of a chain's Uniswap V4 PoolManager via `Initialize`
/// event scan.
pub struct UniswapV4OnchainDiscovery {
    /// The chain's singleton V4 PoolManager (the `Initialize` emitter).
    pub pool_manager: Address,
    /// Block of the PoolManager's first `Initialize` — scan starts here.
    pub from_block: u64,
    /// Max blocks per `eth_getLogs` request (provider/chain cap).
    pub block_page: u64,
}

impl UniswapV4OnchainDiscovery {
    pub fn new(pool_manager: Address, from_block: u64) -> Self {
        Self { pool_manager, from_block, block_page: 10_000 }
    }
}

impl PoolDiscovery for UniswapV4OnchainDiscovery {
    async fn discover<P: Provider + Clone + 'static>(&self, provider: &P, chain: Chain) -> Result<Vec<AnyPool>, ArlandaError> {
        let mut latest = provider
            .get_block_number()
            .await
            .map_err(|e| ArlandaError::RpcError(format!("get_block_number: {}", e)))?;

        // Same stale-head guard as onchain_v3: a head below the first-Initialize
        // block is a wrong RPC response, not an empty chain.
        if latest < self.from_block {
            for _ in 0..5 {
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                if let Ok(b) = provider.get_block_number().await { latest = latest.max(b); if latest >= self.from_block { break; } }
            }
            if latest < self.from_block {
                return Err(ArlandaError::RpcError(format!(
                    "onchain_v4: RPC head block {} is below PoolManager {:?} first-Initialize block {} — stale/wrong RPC response",
                    latest, self.pool_manager, self.from_block
                )));
            }
        }

        // `V4_FROM_BLOCK` env overrides the scan start (mirrors `V3_FROM_BLOCK`).
        let start = std::env::var("V4_FROM_BLOCK").ok()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(self.from_block);
        let mut windows: Vec<(u64, u64)> = Vec::new();
        let mut from = start;
        while from <= latest {
            let to = (from + self.block_page - 1).min(latest);
            windows.push((from, to));
            from = to + 1;
        }
        const CONCURRENCY: usize = 6;
        let mut seen: HashMap<B256, InitPool> = HashMap::new();
        let mut failed = 0usize;
        for batch in windows.chunks(CONCURRENCY) {
            let results = join_all(batch.iter().map(|&(f, t)| {
                let provider = provider.clone();
                let pm = self.pool_manager;
                async move {
                    let filter = Filter::new()
                        .address(pm)
                        .event_signature(Initialize::SIGNATURE_HASH)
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
                            if let Ok(ev) = Initialize::decode_log_data(log.data()) {
                                let fee: u32 = ev.fee.try_into().unwrap_or(0);
                                seen.insert(ev.id, InitPool {
                                    currency0: ev.currency0,
                                    currency1: ev.currency1,
                                    fee,
                                    tick_spacing: ev.tickSpacing.as_i32(),
                                    hooks: ev.hooks,
                                    sqrt_price: U256::from(ev.sqrtPriceX96),
                                    tick: ev.tick.as_i32(),
                                });
                            }
                        }
                    }
                    Err((f, t, _)) => {
                        failed += 1;
                        tracing::debug!("onchain_v4: window [{},{}] failed after retries (skipped)", f, t);
                    }
                }
            }
        }
        if failed > 0 {
            tracing::warn!("onchain_v4: {} window(s) failed after retries — V4 discovery may be partial", failed);
        }
        if seen.is_empty() {
            tracing::warn!(
                "onchain_v4: PoolManager {:?} produced ZERO pools scanning [{}, {}] — check from_block ({}) is at/before the first Initialize",
                self.pool_manager, self.from_block, latest, self.from_block
            );
            return Ok(vec![]);
        }
        tracing::info!("onchain_v4: PoolManager {:?} -> {} pools from Initialize scan", self.pool_manager, seen.len());

        // decimals per unique currency, via multicall batches with a per-token
        // fallback for a failing batch (same pattern as onchain_v3). The native
        // currency `address(0)` has no contract — its decimals are 18 by
        // definition, so it is excluded from the calls and pre-seeded.
        const DECIMALS_CONCURRENCY: usize = 8;
        let mut unique: Vec<Address> = seen.values().flat_map(|p| [p.currency0, p.currency1]).collect();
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
                        mc = mc.add_dynamic(IERC20Dec4::new(t, &provider).decimals());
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
                                        (t, IERC20Dec4::new(t, &provider).decimals().call().await.ok())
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

        let include_hooked = std::env::var("V4_INCLUDE_HOOKED").is_ok();
        let mut pools = Vec::with_capacity(seen.len());
        let mut dropped = 0usize;
        let mut skipped_dynamic_fee = 0usize;
        let mut skipped_hooked = 0usize;
        let mut admitted_hooked = 0usize;
        for (pool_id, p) in seen {
            // Dynamic-fee pools: the key fee is the sentinel, not a real ppm
            // fee — the solver can't model them. Skip before constructing
            // (same as the subgraph path).
            if p.fee == DYNAMIC_FEE_FLAG {
                skipped_dynamic_fee += 1;
                continue;
            }
            let (Some(d0), Some(d1)) = (
                decimals.get(&p.currency0).copied().flatten(),
                decimals.get(&p.currency1).copied().flatten(),
            ) else {
                dropped += 1;
                continue;
            };
            let v4 = UniswapV4Pool::new(
                chain, pool_id, p.currency0, p.currency1,
                d0, d1,
                p.sqrt_price, 0, p.tick, p.fee, p.tick_spacing, p.hooks,
            );
            // Custom-swap-math hooks: closed-form rate invalid — skip by
            // default, admit under `V4_INCLUDE_HOOKED` for the revm spot pass
            // (same rule as the subgraph path).
            if v4.has_custom_swap_math() {
                if include_hooked {
                    admitted_hooked += 1;
                } else {
                    skipped_hooked += 1;
                    continue;
                }
            }
            pools.push(AnyPool::UniswapV4(v4));
        }
        if dropped > 0 {
            tracing::warn!("onchain_v4: dropped {} pool(s) whose currency decimals() failed", dropped);
        }
        if skipped_hooked > 0 || skipped_dynamic_fee > 0 || admitted_hooked > 0 {
            tracing::info!(
                "onchain_v4: {} pools usable, {} admitted (custom-math hooks, revm-quoted), {} skipped (custom-math hooks), {} skipped (dynamic fee)",
                pools.len(), admitted_hooked, skipped_hooked, skipped_dynamic_fee
            );
        }
        Ok(pools)
    }
}
