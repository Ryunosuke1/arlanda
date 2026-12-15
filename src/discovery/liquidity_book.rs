//! On-chain Liquidity Book pool discovery (Trader Joe / LFJ, Merchant Moe)
//! via factory index enumeration.
//!
//! LBFactory keeps every pair in an array: `getNumberOfLBPairs()` +
//! `getLBPairAtIndex(i)`. We enumerate indices with Multicall3 batches
//! rather than scanning `LBPairCreated` logs — archive `eth_getLogs` is not
//! reliably available on the public RPCs for these chains (Avalanche
//! publicnode answers "not found" for old ranges, api.avax caps ranges at
//! 100 blocks), while `eth_call` enumeration works everywhere.
//!
//! The V2.2 factory is permissionless and spam-heavy (46,345 pairs on
//! Avalanche at wiring time, mostly dust seeded on both sides), so
//! discovery value-filters before returning: a pool must hold both tokens
//! and its total value (in whole tokenY units at the active-bin price;
//! tokenY is a factory quote asset — WAVAX/USDC/USDT/WETH-class) must clear
//! `LB_MIN_TVL_Y` (default 1.0). Survivors are sorted by value descending
//! and capped at `LB_MAX_POOLS` (default 500) per factory, bounding the
//! per-tick bin-window refresh. `LB_SCAN_PAIRS` optionally caps how many
//! indices are scanned (from index 0 — flagship pairs are the oldest;
//! default scans all). Full Avalanche V2.2 enumeration is ~230k subcalls
//! in 500-wide multicalls at bounded concurrency — minutes, cold-start
//! only; every other wired factory has ≤2,072 pairs.

use alloy::primitives::{Address, U256};
use alloy::providers::Provider;
use alloy::sol;
use futures::stream::{self, StreamExt};
use std::collections::HashMap;

use crate::engine::Chain;
use crate::errors::ArlandaError;
use crate::pool::AnyPool;
use crate::pools::liquidity_book::{lb_bin_price, ILBPair, LiquidityBookPool};
use super::PoolDiscovery;

sol! {
    #[sol(rpc)]
    interface ILBFactory {
        function getNumberOfLBPairs() external view returns (uint256);
        function getLBPairAtIndex(uint256 index) external view returns (address);
        function getAllLBPairs(address tokenX, address tokenY)
            external view returns (LBPairInformation[] memory);
    }
    struct LBPairInformation {
        uint16 binStep;
        address LBPair;
        bool createdByOwner;
        bool ignoredForRouting;
    }
    #[sol(rpc)]
    interface IERC20DecLb {
        function decimals() external view returns (uint8);
    }
}

/// Pairs per multicall batch (one homogeneous multicall per function).
const BATCH: usize = 500;
const CONCURRENCY: usize = 8;

pub struct LiquidityBookDiscovery {
    pub factory: Address,
    pub quoter: Address,
    pub router: Address,
}

impl LiquidityBookDiscovery {
    pub fn new(factory: Address, quoter: Address, router: Address) -> Self {
        Self { factory, quoter, router }
    }
}

fn env_f64(name: &str, default: f64) -> f64 {
    std::env::var(name).ok().and_then(|s| s.parse::<f64>().ok()).filter(|v| *v >= 0.0).unwrap_or(default)
}

impl PoolDiscovery for LiquidityBookDiscovery {
    async fn discover<P: Provider + Clone + 'static>(&self, provider: &P, chain: Chain) -> Result<Vec<AnyPool>, ArlandaError> {
        let factory = ILBFactory::new(self.factory, provider);
        // Pair count with retry (public RPCs can return empty "0x").
        let mut count: u64 = 0;
        let mut last_err = String::new();
        for attempt in 0u64..5 {
            match factory.getNumberOfLBPairs().call().await {
                Ok(n) => {
                    count = n.try_into().unwrap_or(0);
                    last_err.clear();
                    break;
                }
                Err(e) => {
                    last_err = e.to_string();
                    tokio::time::sleep(std::time::Duration::from_millis(200 * (attempt + 1))).await;
                }
            }
        }
        if !last_err.is_empty() {
            return Err(ArlandaError::RpcError(format!(
                "liquidity_book getNumberOfLBPairs on {:?} failed after retries ({})",
                self.factory, last_err
            )));
        }
        if count == 0 {
            return Ok(vec![]);
        }
        let scan_cap: u64 = std::env::var("LB_SCAN_PAIRS")
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
            .filter(|&n| n > 0)
            .unwrap_or(u64::MAX);
        let scan = count.min(scan_cap);
        tracing::info!(
            "liquidity_book: factory {:?} reports {} pairs (scanning {})",
            self.factory, count, scan
        );

        // Stage A: pair addresses by index (multicall batches, bounded
        // concurrency; a failed batch drops its indices, tolerant).
        let index_chunks: Vec<Vec<u64>> = (0..scan)
            .collect::<Vec<_>>()
            .chunks(BATCH)
            .map(|c| c.to_vec())
            .collect();
        let provider_owned = provider.clone();
        let factory_addr = self.factory;
        let pair_chunks = stream::iter(index_chunks)
            .map(move |chunk| {
                let provider = provider_owned.clone();
                async move {
                    let mut mc = provider.multicall().dynamic();
                    for &i in &chunk {
                        mc = mc.add_dynamic(
                            ILBFactory::new(factory_addr, &provider).getLBPairAtIndex(U256::from(i)),
                        );
                    }
                    match mc.try_aggregate(false).await {
                        Ok(results) => results
                            .iter()
                            .filter_map(|r| r.as_ref().ok().copied())
                            .filter(|a| !a.is_zero())
                            .collect::<Vec<_>>(),
                        Err(e) => {
                            tracing::warn!(
                                "liquidity_book: getLBPairAtIndex batch failed ({} indices dropped): {}",
                                chunk.len(), e
                            );
                            Vec::new()
                        }
                    }
                }
            })
            .buffer_unordered(CONCURRENCY)
            .collect::<Vec<_>>()
            .await;
        let pair_addrs: Vec<Address> = pair_chunks.into_iter().flatten().collect();
        if pair_addrs.is_empty() {
            tracing::warn!("liquidity_book: factory {:?} enumeration produced ZERO pairs", self.factory);
            return Ok(vec![]);
        }

        // Stage B: reserves + tokenY + binStep + activeId per pair (4
        // homogeneous multicalls per chunk, joined). tokenX/decimals are
        // only read for value-filter survivors in stage C.
        // (pair, reserveX, reserveY, tokenY, binStep, activeId)
        type StageB = (Address, u128, u128, Address, u16, u32);
        let chunks: Vec<Vec<Address>> = pair_addrs.chunks(BATCH).map(|c| c.to_vec()).collect();
        let provider_owned = provider.clone();
        let stage_b = stream::iter(chunks)
            .map(move |chunk| {
                let provider = provider_owned.clone();
                async move {
                    let mut mc_reserves = provider.multicall().dynamic();
                    let mut mc_token_y = provider.multicall().dynamic();
                    let mut mc_bin_step = provider.multicall().dynamic();
                    let mut mc_active = provider.multicall().dynamic();
                    for &pool in &chunk {
                        let pair = ILBPair::new(pool, &provider);
                        mc_reserves = mc_reserves.add_dynamic(pair.getReserves());
                        mc_token_y = mc_token_y.add_dynamic(pair.getTokenY());
                        mc_bin_step = mc_bin_step.add_dynamic(pair.getBinStep());
                        mc_active = mc_active.add_dynamic(pair.getActiveId());
                    }
                    let (r_reserves, r_token_y, r_bin_step, r_active) = futures::join!(
                        mc_reserves.try_aggregate(false),
                        mc_token_y.try_aggregate(false),
                        mc_bin_step.try_aggregate(false),
                        mc_active.try_aggregate(false),
                    );
                    let mut out: Vec<StageB> = Vec::new();
                    match (r_reserves, r_token_y, r_bin_step, r_active) {
                        (Ok(reserves), Ok(token_ys), Ok(bin_steps), Ok(actives)) => {
                            for (i, &pool) in chunk.iter().enumerate() {
                                let reserve = reserves.get(i).and_then(|r| r.as_ref().ok());
                                let token_y = token_ys.get(i).and_then(|r| r.as_ref().ok()).copied();
                                let bin_step = bin_steps.get(i).and_then(|r| r.as_ref().ok()).copied();
                                let active = actives.get(i).and_then(|r| r.as_ref().ok()).copied();
                                let (Some(r), Some(ty), Some(bs), Some(a)) =
                                    (reserve, token_y, bin_step, active)
                                else {
                                    continue;
                                };
                                if r.reserveX == 0 || r.reserveY == 0 {
                                    continue; // one-sided: no topology edges either way
                                }
                                out.push((
                                    pool,
                                    r.reserveX,
                                    r.reserveY,
                                    ty,
                                    bs,
                                    a.as_limbs()[0] as u32,
                                ));
                            }
                        }
                        _ => {
                            tracing::warn!(
                                "liquidity_book: stage-B multicall batch failed ({} pools dropped)",
                                chunk.len()
                            );
                        }
                    }
                    out
                }
            })
            .buffer_unordered(CONCURRENCY)
            .collect::<Vec<_>>()
            .await;
        let stage_b: Vec<StageB> = stage_b.into_iter().flatten().collect();

        // Decimals for the distinct tokenY set (factory quote assets — few).
        let mut unique_y: Vec<Address> = stage_b.iter().map(|b| b.3).collect();
        unique_y.sort_unstable();
        unique_y.dedup();
        let dec_y: HashMap<Address, Option<u8>> = stream::iter(unique_y)
            .map(|t| {
                let provider = provider.clone();
                async move { (t, IERC20DecLb::new(t, &provider).decimals().call().await.ok()) }
            })
            .buffer_unordered(CONCURRENCY)
            .collect()
            .await;

        // Value filter + sort + cap.
        let min_tvl_y = env_f64("LB_MIN_TVL_Y", 1.0);
        let max_pools: usize = std::env::var("LB_MAX_POOLS")
            .ok()
            .and_then(|s| s.parse::<usize>().ok())
            .filter(|&n| n > 0)
            .unwrap_or(500);
        let mut valued: Vec<(f64, StageB, u8)> = stage_b
            .into_iter()
            .filter_map(|b| {
                let dy = dec_y.get(&b.3).copied().flatten()?;
                let price = lb_bin_price(b.4, b.5);
                if !price.is_finite() || price <= 0.0 {
                    return None;
                }
                let value_y = (b.2 as f64 + b.1 as f64 * price) / 10.0f64.powi(dy as i32);
                if value_y >= min_tvl_y {
                    Some((value_y, b, dy))
                } else {
                    None
                }
            })
            .collect();
        valued.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
        let kept = valued.len().min(max_pools);
        tracing::info!(
            "liquidity_book: factory {:?} -> {} pools with TVL >= {} tokenY units (keeping {})",
            self.factory, valued.len(), min_tvl_y, kept
        );
        valued.truncate(max_pools);

        // Stage C: tokenX + its decimals for survivors only.
        let survivor_chunks: Vec<Vec<(f64, StageB, u8)>> =
            valued.chunks(BATCH).map(|c| c.to_vec()).collect();
        let provider_owned = provider.clone();
        let with_token_x = stream::iter(survivor_chunks)
            .map(move |chunk| {
                let provider = provider_owned.clone();
                async move {
                    let mut mc = provider.multicall().dynamic();
                    for (_, b, _) in &chunk {
                        mc = mc.add_dynamic(ILBPair::new(b.0, &provider).getTokenX());
                    }
                    let token_xs: Vec<Option<Address>> = match mc.try_aggregate(false).await {
                        Ok(results) => results
                            .iter()
                            .map(|r| r.as_ref().ok().copied())
                            .collect(),
                        Err(e) => {
                            tracing::warn!("liquidity_book: getTokenX batch failed: {}", e);
                            vec![None; chunk.len()]
                        }
                    };
                    chunk
                        .into_iter()
                        .zip(token_xs)
                        .filter_map(|((value_y, b, dy), tx)| tx.map(|tx| (value_y, b, dy, tx)))
                        .collect::<Vec<_>>()
                }
            })
            .buffer_unordered(CONCURRENCY)
            .collect::<Vec<_>>()
            .await;
        let with_token_x: Vec<_> = with_token_x.into_iter().flatten().collect();
        let mut unique_x: Vec<Address> = with_token_x.iter().map(|w| w.3).collect();
        unique_x.sort_unstable();
        unique_x.dedup();
        let dec_x: HashMap<Address, Option<u8>> = stream::iter(unique_x)
            .map(|t| {
                let provider = provider.clone();
                async move { (t, IERC20DecLb::new(t, &provider).decimals().call().await.ok()) }
            })
            .buffer_unordered(CONCURRENCY)
            .collect()
            .await;

        let mut pools = Vec::with_capacity(with_token_x.len());
        let mut dropped = 0usize;
        for (_value_y, b, dy, token_x) in with_token_x {
            let Some(dx) = dec_x.get(&token_x).copied().flatten() else {
                dropped += 1;
                continue;
            };
            let mut p = LiquidityBookPool::new(
                chain, b.0, token_x, b.3, dx, dy, b.4,
                self.factory, self.quoter, self.router,
            );
            p.reserve_x = U256::from(b.1);
            p.reserve_y = U256::from(b.2);
            p.active_id = b.5;
            // bins/fee/window land on first refresh; stale until then.
            pools.push(AnyPool::LiquidityBook(p));
        }
        if dropped > 0 {
            tracing::warn!(
                "liquidity_book: dropped {} pool(s) whose tokenX decimals() failed",
                dropped
            );
        }
        Ok(pools)
    }
}
