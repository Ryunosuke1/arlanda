//! On-chain Maverick V2 pool discovery (ZKsync) via factory enumeration.
//!
//! Maverick has no usable subgraph on ZKsync, so we enumerate from the factory:
//! `poolCount()` + `lookup(start, end)` (end-EXCLUSIVE, returns `address[]`), then
//! per pool read `tokenA()`/`tokenB()`, the D18-scale `fee(true)`, and the tokens'
//! `decimals()`. Reserves are left zero and hydrated by the pool's `balanceOf`
//! refresh (CP approximation); the exact amount-out comes from MaverickV2Quoter.
//!
//! On-chain ABI verified live on ZKsync Era (chain 324):
//!   factory `poolCount()` (sel 0xf525cb68) → 62; `lookup(uint256,uint256)`
//!   (sel 0xb4b9d1f1) range `[start,end)`; pool `fee(bool)` in D18 (1e18 = 100%),
//!   so `fee_ppm = fee_d18 / 1e12` (e.g. 3e15 → 3000 ppm = 0.3%).

use alloy::primitives::{Address, U256};
use alloy::providers::Provider;
use alloy::sol;
use futures::future::join_all;
use std::collections::HashMap;

use crate::engine::Chain;
use crate::errors::ArlandaError;
use crate::pool::AnyPool;
use crate::pools::MaverickPool;
use super::PoolDiscovery;

sol! {
    #[sol(rpc)]
    interface IMaverickV2Factory {
        function poolCount() external view returns (uint256);
        function lookup(uint256 startIndex, uint256 endIndex) external view returns (address[] memory pools);
    }
    #[sol(rpc)]
    interface IMaverickV2Pool {
        function tokenA() external view returns (address);
        function tokenB() external view returns (address);
        function fee(bool tokenAIn) external view returns (uint256);
    }
    #[sol(rpc)]
    interface IERC20Dec {
        function decimals() external view returns (uint8);
    }
}

/// Discovers all Maverick V2 pools of a factory by on-chain enumeration.
pub struct MaverickDiscovery {
    pub factory: Address,
    /// MaverickV2Quoter, attached to every pool for exact eth_call quotes.
    pub quoter: Address,
}

impl MaverickDiscovery {
    pub fn new(factory: Address, quoter: Address) -> Self {
        Self { factory, quoter }
    }
}

const BATCH: u64 = 200;
/// D18 → ppm divisor: fee_d18 / 1e12 = fee_ppm (1e18 = 1e6 ppm).
const D18_TO_PPM: u64 = 1_000_000_000_000;

impl PoolDiscovery for MaverickDiscovery {
    async fn discover<P: Provider + Clone + 'static>(&self, provider: &P, chain: Chain) -> Result<Vec<AnyPool>, ArlandaError> {
        let factory = IMaverickV2Factory::new(self.factory, provider);

        // poolCount with retry (public RPCs can return empty "0x" for a valid call).
        let mut count: u64 = 0;
        let mut last_err = String::new();
        for attempt in 0u64..5 {
            match factory.poolCount().call().await {
                Ok(n) => { count = n.try_into().unwrap_or(0); last_err.clear(); break; }
                Err(e) => {
                    last_err = e.to_string();
                    tokio::time::sleep(std::time::Duration::from_millis(200 * (attempt + 1))).await;
                }
            }
        }
        if !last_err.is_empty() {
            return Err(ArlandaError::RpcError(format!("maverick poolCount on {:?} failed after retries ({})", self.factory, last_err)));
        }
        if count == 0 {
            return Ok(vec![]);
        }
        let cap: u64 = std::env::var("MAVERICK_MAX_POOLS").ok().and_then(|s| s.parse().ok()).unwrap_or(1000);
        let scan = count.min(cap);
        tracing::info!("maverick: factory {:?} reports {} pools (scanning {})", self.factory, count, scan);

        // 1. lookup(start, end) → pool addresses (end-exclusive). Tolerant: a failed
        //    range logs + stops rather than aborting (keep what we have).
        let mut pool_addrs: Vec<Address> = Vec::with_capacity(scan as usize);
        let mut i = 0u64;
        while i < scan {
            let end = (i + BATCH).min(scan);
            match factory.lookup(U256::from(i), U256::from(end)).call().await {
                Ok(addrs) => pool_addrs.extend(addrs),
                Err(e) => {
                    tracing::warn!("maverick: lookup({}, {}) failed: {} — stopping enumeration", i, end, e);
                    break;
                }
            }
            i = end;
        }
        if pool_addrs.is_empty() {
            return Ok(vec![]);
        }

        // 2. tokenA/tokenB/fee per pool (tolerant multicall batches).
        let mut meta: Vec<(Address, Address, Address, u32)> = Vec::with_capacity(pool_addrs.len()); // (pool, tokenA, tokenB, fee_ppm)
        for chunk in pool_addrs.chunks(BATCH as usize) {
            let mut mc_a = provider.multicall().dynamic();
            let mut mc_b = provider.multicall().dynamic();
            let mut mc_fee = provider.multicall().dynamic();
            for &p in chunk {
                mc_a = mc_a.add_dynamic(IMaverickV2Pool::new(p, provider).tokenA());
                mc_b = mc_b.add_dynamic(IMaverickV2Pool::new(p, provider).tokenB());
                mc_fee = mc_fee.add_dynamic(IMaverickV2Pool::new(p, provider).fee(true));
            }
            let (ra, rb, rf) = match futures::join!(
                mc_a.try_aggregate(false),
                mc_b.try_aggregate(false),
                mc_fee.try_aggregate(false),
            ) {
                (Ok(a), Ok(b), Ok(f)) => (a, b, f),
                _ => {
                    tracing::warn!("maverick: tokenA/tokenB/fee batch failed for a chunk — skipping it");
                    continue;
                }
            };
            for (idx, &p) in chunk.iter().enumerate() {
                let (Some(ta), Some(tb), Some(fee_d18)) = (
                    ra.get(idx).and_then(|r| r.as_ref().ok()).copied(),
                    rb.get(idx).and_then(|r| r.as_ref().ok()).copied(),
                    rf.get(idx).and_then(|r| r.as_ref().ok()).copied(),
                ) else { continue };
                let fee_ppm: u32 = (fee_d18 / U256::from(D18_TO_PPM)).try_into().unwrap_or(3000);
                meta.push((p, ta, tb, fee_ppm));
            }
        }

        // 3. decimals per unique token (a failed read drops that token's pools, never
        //    defaults to 18 — would misprice 6-dec stables by orders of magnitude).
        let mut unique: Vec<Address> = meta.iter().flat_map(|(_, a, b, _)| [*a, *b]).collect();
        unique.sort_unstable();
        unique.dedup();
        let dec_results = join_all(unique.iter().map(|&t| {
            let provider = provider.clone();
            async move { (t, IERC20Dec::new(t, &provider).decimals().call().await.ok()) }
        })).await;
        let decimals: HashMap<Address, Option<u8>> = dec_results.into_iter().collect();

        // 4. Build pools (reserves hydrated later by MaverickPool::refresh via balanceOf).
        let mut pools = Vec::with_capacity(meta.len());
        let mut dropped = 0usize;
        for (pool_id, ta, tb, fee_ppm) in meta {
            let (Some(da), Some(db)) = (
                decimals.get(&ta).copied().flatten(),
                decimals.get(&tb).copied().flatten(),
            ) else { dropped += 1; continue };
            pools.push(AnyPool::Maverick(MaverickPool::new(
                chain, pool_id, ta, tb, da, db, U256::ZERO, U256::ZERO, fee_ppm, self.quoter,
            )));
        }
        if dropped > 0 {
            tracing::warn!("maverick: dropped {} pool(s) whose token decimals() failed", dropped);
        }
        tracing::info!("maverick: built {} pools from factory {:?}", pools.len(), self.factory);
        Ok(pools)
    }
}
