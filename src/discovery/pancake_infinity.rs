//! On-chain PancakeSwap Infinity CL pool discovery via the CLPoolManager
//! `Initialize` event scan — mirrors [`super::onchain_v4`]: windowed
//! `eth_getLogs` from the manager's deploy block, bounded concurrency,
//! per-window retries, failed windows skipped with a warning, and an
//! `INFINITY_FROM_BLOCK` env override of the scan start.
//!
//! Each `Initialize` log carries the PoolId (topic1), currencies (topics
//! 2/3), hooks, fee, `parameters` (hook bitmap + tickSpacing), and the
//! initial sqrtPrice/tick. Live slot0/liquidity/lpFee are filled by the
//! enumerator refresh (`getSlot0`/`getLiquidity` on the manager).
//!
//! Semantics:
//! - dynamic-fee pools (key fee = `0x800000`) are ADMITTED (unlike V4):
//!   Infinity's blue-chip pools are mostly dynamic-fee, the live fee is
//!   refreshed from `getSlot0().lpFee`, and the CLQuoter gate is exact.
//! - pools whose hook bitmap enables before/afterSwapReturnDelta are
//!   skipped unless `INFINITY_INCLUDE_HOOKED` is set (closed-form math
//!   invalid; same rule as V4 custom-math hooks).
//! - currency0 may be `address(0)` (native BNB/ETH): mapped to the wrapped
//!   native for the graph, raw currency kept for quoter calldata.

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
use crate::pools::pancake_infinity::parameters_has_custom_swap_math;
use crate::pools::PancakeInfinityPool;
use super::PoolDiscovery;

sol! {
    /// Infinity CLPoolManager event emitted on each pool initialization.
    event Initialize(
        bytes32 indexed id,
        address indexed currency0,
        address indexed currency1,
        address hooks,
        uint24 fee,
        bytes32 parameters,
        uint160 sqrtPriceX96,
        int24 tick
    );
    #[sol(rpc)]
    interface IERC20DecInf {
        function decimals() external view returns (uint8);
    }
}

const BATCH: usize = 200;

#[derive(Clone, Copy)]
struct InitPool {
    currency0: Address,
    currency1: Address,
    hooks: Address,
    fee: u32,
    parameters: B256,
    sqrt_price: U256,
    tick: i32,
}

pub struct PancakeInfinityDiscovery {
    /// The singleton CLPoolManager (the `Initialize` emitter).
    pub pool_manager: Address,
    /// CLQuoter attached to every pool for exact quotes.
    pub quoter: Address,
    /// Wrapped native for mapping native `address(0)` currency0.
    pub wrapped_native: Address,
    /// CLPoolManager deploy block — scan starts here.
    pub from_block: u64,
    /// Max blocks per `eth_getLogs` request.
    pub block_page: u64,
}

impl PancakeInfinityDiscovery {
    pub fn new(pool_manager: Address, quoter: Address, wrapped_native: Address, from_block: u64) -> Self {
        Self { pool_manager, quoter, wrapped_native, from_block, block_page: 10_000 }
    }
}

impl PoolDiscovery for PancakeInfinityDiscovery {
    async fn discover<P: Provider + Clone + 'static>(&self, provider: &P, chain: Chain) -> Result<Vec<AnyPool>, ArlandaError> {
        let mut latest = provider.get_block_number().await
            .map_err(|e| ArlandaError::RpcError(format!("get_block_number: {}", e)))?;
        if latest < self.from_block {
            for _ in 0..5 {
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                if let Ok(b) = provider.get_block_number().await {
                    latest = latest.max(b);
                    if latest >= self.from_block { break; }
                }
            }
            if latest < self.from_block {
                return Err(ArlandaError::RpcError(format!(
                    "pancake_infinity: RPC head {} below CLPoolManager {:?} deploy block {} — stale/wrong RPC",
                    latest, self.pool_manager, self.from_block)));
            }
        }

        let start = std::env::var("INFINITY_FROM_BLOCK").ok()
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
            })).await;
            for r in results {
                match r {
                    Ok(logs) => {
                        for log in &logs {
                            if let Ok(ev) = Initialize::decode_log_data(log.data()) {
                                seen.insert(ev.id, InitPool {
                                    currency0: ev.currency0,
                                    currency1: ev.currency1,
                                    hooks: ev.hooks,
                                    fee: ev.fee.try_into().unwrap_or(0),
                                    parameters: ev.parameters,
                                    sqrt_price: U256::from(ev.sqrtPriceX96),
                                    tick: ev.tick.as_i32(),
                                });
                            }
                        }
                    }
                    Err((f, t, _)) => {
                        failed += 1;
                        tracing::debug!("pancake_infinity: window [{},{}] failed after retries (skipped)", f, t);
                    }
                }
            }
        }
        if failed > 0 {
            tracing::warn!("pancake_infinity: {} window(s) failed after retries — discovery may be partial", failed);
        }
        if seen.is_empty() {
            tracing::warn!(
                "pancake_infinity: CLPoolManager {:?} produced ZERO pools scanning [{}, {}]",
                self.pool_manager, start, latest);
            return Ok(vec![]);
        }
        tracing::info!("pancake_infinity: CLPoolManager {:?} -> {} pools from Initialize scan",
            self.pool_manager, seen.len());

        // Decimals per unique currency; native address(0) is 18 by definition.
        const DECIMALS_CONCURRENCY: usize = 8;
        let mut unique: Vec<Address> = seen.values().flat_map(|p| [p.currency0, p.currency1]).collect();
        unique.sort_unstable();
        unique.dedup();
        let mut decimals: HashMap<Address, Option<u8>> = HashMap::new();
        if unique.contains(&Address::ZERO) {
            decimals.insert(Address::ZERO, Some(18));
        }
        let call_tokens: Vec<Address> = unique.into_iter().filter(|a| *a != Address::ZERO).collect();
        let chunks: Vec<Vec<Address>> = call_tokens.chunks(BATCH).map(|c| c.to_vec()).collect();
        let provider_owned = provider.clone();
        let chunk_results = stream::iter(chunks)
            .map(move |chunk| {
                let provider = provider_owned.clone();
                async move {
                    let mut mc = provider.multicall().dynamic();
                    for &t in &chunk {
                        mc = mc.add_dynamic(IERC20DecInf::new(t, &provider).decimals());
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
                                        (t, IERC20DecInf::new(t, &provider).decimals().call().await.ok())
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

        let include_hooked = std::env::var("INFINITY_INCLUDE_HOOKED").is_ok();
        let map_token = |t: Address| if t == Address::ZERO { self.wrapped_native } else { t };
        let mut pools = Vec::with_capacity(seen.len());
        let mut dropped = 0usize;
        let mut skipped_hooked = 0usize;
        for (pool_id, p) in seen {
            if p.hooks != Address::ZERO
                && parameters_has_custom_swap_math(p.parameters)
                && !include_hooked
            {
                skipped_hooked += 1;
                continue;
            }
            let (Some(d0), Some(d1)) = (
                decimals.get(&p.currency0).copied().flatten(),
                decimals.get(&p.currency1).copied().flatten(),
            ) else {
                dropped += 1;
                continue;
            };
            let tokens = [map_token(p.currency0), map_token(p.currency1)];
            if tokens[0] == tokens[1] {
                dropped += 1;
                continue;
            }
            pools.push(AnyPool::PancakeInfinity(PancakeInfinityPool::new(
                chain, pool_id, tokens, [p.currency0, p.currency1],
                d0, d1, p.sqrt_price, p.tick, p.fee,
                p.hooks, p.parameters, self.pool_manager, self.quoter,
            )));
        }
        if dropped > 0 {
            tracing::warn!("pancake_infinity: dropped {} pool(s) (decimals failure / collapsed pair)", dropped);
        }
        if skipped_hooked > 0 {
            tracing::info!("pancake_infinity: {} pools usable, {} skipped (return-delta hooks)",
                pools.len(), skipped_hooked);
        }
        Ok(pools)
    }
}
