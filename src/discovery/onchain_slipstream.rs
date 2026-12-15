//! On-chain Slipstream (Aerodrome/Velodrome/Aero CL) pool discovery via
//! CLFactory enumeration: `allPoolsLength()` + `allPools(i)`, then per-pool
//! `token0/token1/tickSpacing/fee` multicall reads.
//!
//! This is the cross-chain counterpart to the subgraph driver in
//! [`super::velodrome_slipstream`]: Aero (the unified Aerodrome+Velodrome
//! deployment, launched 2026-10) runs Slipstream CLFactories on Ethereum,
//! Arbitrum, Base (new factory), Robinhood Chain and Elysium with no usable
//! subgraphs, and Velodrome's Superchain LeafCLPoolFactory sits on Unichain.
//! Verified on-chain 2026-12-15 (`allPoolsLength`): Ethereum Aero
//! `0xf4fd2e6c…` = 148 pools, Arbitrum Aero `0x88a60ee7…` = 82 (factory
//! read back from a live WETH/USDC pool's `factory()`), Base Aero
//! `0x9cb22058…` = 789, Robinhood Aero `0xc63d7338…` = 180, Elysium Aero
//! `0xefd7a089…` = 31, Unichain Leaf `0x718E46d0…` = 0 (deployed, no pools
//! yet — wired so future pools are picked up automatically).
//!
//! `SLIPSTREAM_MAX_POOLS` caps enumeration (default 5000, newest pools kept
//! when capped — `allPools` is chronological). Base's legacy Aerodrome
//! factories (12k+ pools) stay on the TVL-filtered subgraph driver; only
//! the new Aero factory is enumerated here, and engine dedup by pool id
//! absorbs any overlap with the subgraph set.

use alloy::primitives::{Address, U256};
use alloy::providers::Provider;
use alloy::sol;
use futures::future::join_all;
use std::collections::HashMap;

use crate::engine::Chain;
use crate::errors::ArlandaError;
use crate::pool::AnyPool;
use crate::pools::VelodromeSlipstreamPool;
use super::PoolDiscovery;

sol! {
    #[sol(rpc)]
    interface ISlipstreamCLFactory {
        function allPoolsLength() external view returns (uint256);
        function allPools(uint256 index) external view returns (address);
    }
    #[sol(rpc)]
    interface ISlipstreamCLPool {
        function token0() external view returns (address);
        function token1() external view returns (address);
        function tickSpacing() external view returns (int24);
        function fee() external view returns (uint24);
    }
    #[sol(rpc)]
    interface IERC20DecSlip {
        function decimals() external view returns (uint8);
    }
}

const BATCH: usize = 200;

pub struct SlipstreamOnchainDiscovery {
    pub factory: Address,
    /// Execution-leg SwapRouter for this factory (from the DexEntry).
    /// `None` = unverified router for this chain/factory: pools are
    /// detection/validation only and their legs are skipped at encode.
    pub router: Option<Address>,
}

impl SlipstreamOnchainDiscovery {
    pub fn new(factory: Address) -> Self {
        Self { factory, router: None }
    }

    pub fn with_router(mut self, router: Option<Address>) -> Self {
        self.router = router;
        self
    }
}

impl PoolDiscovery for SlipstreamOnchainDiscovery {
    async fn discover<P: Provider + Clone + 'static>(&self, provider: &P, chain: Chain) -> Result<Vec<AnyPool>, ArlandaError> {
        let factory = ISlipstreamCLFactory::new(self.factory, provider);
        // allPoolsLength with retry (public RPCs can return empty "0x").
        let mut count: u64 = 0;
        let mut last_err = String::new();
        for attempt in 0u64..5 {
            match factory.allPoolsLength().call().await {
                Ok(n) => { count = n.try_into().unwrap_or(0); last_err.clear(); break; }
                Err(e) => {
                    last_err = e.to_string();
                    tokio::time::sleep(std::time::Duration::from_millis(200 * (attempt + 1))).await;
                }
            }
        }
        if !last_err.is_empty() {
            return Err(ArlandaError::RpcError(format!(
                "slipstream allPoolsLength on {:?} failed after retries ({})", self.factory, last_err)));
        }
        if count == 0 {
            tracing::info!("slipstream: factory {:?} reports 0 pools", self.factory);
            return Ok(vec![]);
        }
        let cap: u64 = std::env::var("SLIPSTREAM_MAX_POOLS").ok()
            .and_then(|s| s.parse().ok()).unwrap_or(5000);
        // allPools is chronological; when capped keep the newest `cap`.
        let start = count.saturating_sub(cap);
        tracing::info!("slipstream: factory {:?} reports {} pools (enumerating {}..{})",
            self.factory, count, start, count);

        // 1. allPools(i) → pool addresses (tolerant multicall batches).
        let mut pool_addrs: Vec<Address> = Vec::with_capacity((count - start) as usize);
        let mut i = start;
        while i < count {
            let end = (i + BATCH as u64).min(count);
            let mut mc = provider.multicall().dynamic();
            for idx in i..end {
                mc = mc.add_dynamic(factory.allPools(U256::from(idx)));
            }
            match mc.try_aggregate(false).await {
                Ok(results) => {
                    for r in results {
                        if let Ok(addr) = r { pool_addrs.push(addr); }
                    }
                }
                Err(e) => {
                    tracing::warn!("slipstream: allPools batch [{}, {}) failed: {} — skipping", i, end, e);
                }
            }
            i = end;
        }
        if pool_addrs.is_empty() {
            return Ok(vec![]);
        }

        // 2. token0/token1/tickSpacing/fee per pool (tolerant multicall).
        //    sqrtPrice/liquidity are filled by the enumerator refresh.
        struct Meta { pool: Address, token0: Address, token1: Address, tick_spacing: i32, fee_ppm: u32 }
        let mut meta: Vec<Meta> = Vec::with_capacity(pool_addrs.len());
        for chunk in pool_addrs.chunks(BATCH) {
            let mut mc_t0 = provider.multicall().dynamic();
            let mut mc_t1 = provider.multicall().dynamic();
            let mut mc_ts = provider.multicall().dynamic();
            let mut mc_fee = provider.multicall().dynamic();
            for &p in chunk {
                let pool = ISlipstreamCLPool::new(p, provider);
                mc_t0 = mc_t0.add_dynamic(pool.token0());
                mc_t1 = mc_t1.add_dynamic(pool.token1());
                mc_ts = mc_ts.add_dynamic(pool.tickSpacing());
                mc_fee = mc_fee.add_dynamic(pool.fee());
            }
            let (r0, r1, rts, rfee) = match futures::join!(
                mc_t0.try_aggregate(false),
                mc_t1.try_aggregate(false),
                mc_ts.try_aggregate(false),
                mc_fee.try_aggregate(false),
            ) {
                (Ok(a), Ok(b), Ok(c), Ok(d)) => (a, b, c, d),
                _ => {
                    tracing::warn!("slipstream: pool metadata batch failed for a chunk — skipping it");
                    continue;
                }
            };
            for (idx, &p) in chunk.iter().enumerate() {
                let (Some(t0), Some(t1), Some(ts), Some(fee)) = (
                    r0.get(idx).and_then(|r| r.as_ref().ok()).copied(),
                    r1.get(idx).and_then(|r| r.as_ref().ok()).copied(),
                    rts.get(idx).and_then(|r| r.as_ref().ok()).copied(),
                    rfee.get(idx).and_then(|r| r.as_ref().ok()).copied(),
                ) else { continue };
                meta.push(Meta {
                    pool: p, token0: t0, token1: t1,
                    tick_spacing: ts.as_i32(),
                    fee_ppm: fee.to::<u32>(),
                });
            }
        }

        // 3. Decimals per unique token (failed read drops the pool — never
        //    default to 18, would misprice 6-dec stables).
        let mut unique: Vec<Address> = meta.iter().flat_map(|m| [m.token0, m.token1]).collect();
        unique.sort_unstable();
        unique.dedup();
        let dec_results = join_all(unique.iter().map(|&t| {
            let provider = provider.clone();
            async move { (t, IERC20DecSlip::new(t, &provider).decimals().call().await.ok()) }
        })).await;
        let decimals: HashMap<Address, Option<u8>> = dec_results.into_iter().collect();

        let mut pools = Vec::with_capacity(meta.len());
        let mut dropped = 0usize;
        for m in meta {
            let (Some(d0), Some(d1)) = (
                decimals.get(&m.token0).copied().flatten(),
                decimals.get(&m.token1).copied().flatten(),
            ) else { dropped += 1; continue };
            pools.push(AnyPool::VelodromeSlipstream(
                VelodromeSlipstreamPool::new(
                    chain, m.pool, m.token0, m.token1, d0, d1,
                    U256::ZERO, 0, 0, m.fee_ppm, m.tick_spacing,
                ).with_router(self.router),
            ));
        }
        if dropped > 0 {
            tracing::warn!("slipstream: dropped {} pool(s) whose token decimals() failed", dropped);
        }
        tracing::info!("slipstream: built {} pools from factory {:?}", pools.len(), self.factory);
        Ok(pools)
    }
}
