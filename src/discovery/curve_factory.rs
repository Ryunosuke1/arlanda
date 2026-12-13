//! On-chain Curve StableSwap-NG pool discovery via factory enumeration.
//!
//! The NG factory exposes `pool_count()` + `pool_list(i)` + `get_coins(pool)`,
//! so we enumerate every registered pool, read its coins and amplification, and
//! emit a 2-coin [`CurvePool`] (NG's `get_dy(int128,int128,uint256)` is the same
//! ABI `CurvePool` already gates on). Pools with !=2 active coins are skipped
//! (the engine models 2-token edges); crypto pools that lack the int128 `get_dy`
//! simply revert the on-chain quote gate and get filtered downstream.

use alloy::primitives::{Address, U256};
use alloy::providers::Provider;
use alloy::sol;
use futures::future::join_all;
use std::collections::HashMap;

use crate::engine::Chain;
use crate::errors::ArlandaError;
use crate::pool::AnyPool;
use crate::pools::CurvePool;
use super::PoolDiscovery;

sol! {
    #[sol(rpc)]
    interface ICurveNgFactory {
        function pool_count() external view returns (uint256);
        function pool_list(uint256 i) external view returns (address);
        function get_coins(address pool) external view returns (address[]);
    }
    /// Tricrypto-NG factory — `get_coins` returns a FIXED `address[3]`.
    #[sol(rpc)]
    interface ICurveCryptoFactory {
        function pool_count() external view returns (uint256);
        function pool_list(uint256 i) external view returns (address);
        function get_coins(address pool) external view returns (address[3]);
    }
    /// Twocrypto-NG factory — `get_coins` returns a FIXED `address[2]`.
    #[sol(rpc)]
    interface ICurveTwocryptoFactory {
        function pool_count() external view returns (uint256);
        function pool_list(uint256 i) external view returns (address);
        function get_coins(address pool) external view returns (address[2]);
    }
    #[sol(rpc)]
    interface ICurveNgPool {
        function A() external view returns (uint256);
    }
    #[sol(rpc)]
    interface IERC20DecCurve {
        function decimals() external view returns (uint8);
    }
}

pub struct CurveStableNgFactoryDiscovery {
    pub factory: Address,
}

impl CurveStableNgFactoryDiscovery {
    pub fn new(factory: Address) -> Self {
        Self { factory }
    }
}

const BATCH: usize = 100;

impl PoolDiscovery for CurveStableNgFactoryDiscovery {
    async fn discover<P: Provider + Clone + 'static>(&self, provider: &P, chain: Chain) -> Result<Vec<AnyPool>, ArlandaError> {
        let factory = ICurveNgFactory::new(self.factory, provider);
        let count: u64 = factory.pool_count().call().await
            .map_err(|e| ArlandaError::RpcError(format!("curve pool_count: {}", e)))?
            .try_into().unwrap_or(0);
        if count == 0 { return Ok(vec![]); }
        tracing::info!("curve_ng: factory {:?} reports {} pools", self.factory, count);

        // 1. pool_list(i) -> addresses.
        let mut pool_addrs: Vec<Address> = Vec::with_capacity(count as usize);
        // CURVE_MAX_POOLS: enumerate only the NEWEST N pools (highest indices) on
        // dust-heavy chains — Arc testnet has 2700+ throwaway Curve pools. The
        // post-refresh balance filter drops remaining empty pools.
        let cap: u64 = std::env::var("CURVE_MAX_POOLS").ok().and_then(|s| s.parse().ok()).unwrap_or(u64::MAX);
        let mut i = count.saturating_sub(cap);
        if i > 0 { tracing::info!("curve: capping to newest {} of {} pools (CURVE_MAX_POOLS={})", count - i, count, cap); }
        while i < count {
            let end = (i + BATCH as u64).min(count);
            let mut mc = provider.multicall().dynamic();
            for j in i..end {
                mc = mc.add_dynamic(ICurveNgFactory::new(self.factory, provider).pool_list(U256::from(j)));
            }
            let res = mc.aggregate().await.map_err(|e| ArlandaError::RpcError(format!("curve pool_list batch: {}", e)))?;
            pool_addrs.extend(res);
            i = end;
        }

        // 2. get_coins(pool) + A(pool) per pool. get_coins can revert / vary, so
        //    fetch each concurrently with .ok() and keep only clean 2-coin pools.
        const CONC: usize = 8;
        struct Found { pool: Address, c0: Address, c1: Address, amp: u64 }
        let mut found: Vec<Found> = Vec::new();
        for batch in pool_addrs.chunks(CONC) {
            let results = join_all(batch.iter().map(|&pool| {
                let provider = provider.clone();
                let factory = self.factory;
                async move {
                    let coins = ICurveNgFactory::new(factory, &provider).get_coins(pool).call().await.ok()?;
                    let active: Vec<Address> = coins.into_iter().filter(|a| !a.is_zero()).collect();
                    if active.len() != 2 { return None; }
                    let amp: u64 = ICurveNgPool::new(pool, &provider).A().call().await.ok()
                        .and_then(|a| a.try_into().ok()).unwrap_or(1000);
                    Some(Found { pool, c0: active[0], c1: active[1], amp })
                }
            })).await;
            found.extend(results.into_iter().flatten());
        }
        tracing::info!("curve_ng: {} two-coin pools (others skipped)", found.len());
        if found.is_empty() { return Ok(vec![]); }

        // 3. decimals per unique coin (drop a pool if a coin's decimals() fails —
        //    a wrong default would misprice the in-memory stableswap quote).
        let mut unique: Vec<Address> = found.iter().flat_map(|f| [f.c0, f.c1]).collect();
        unique.sort_unstable();
        unique.dedup();
        let dec_results = join_all(unique.iter().map(|&t| {
            let provider = provider.clone();
            async move { (t, IERC20DecCurve::new(t, &provider).decimals().call().await.ok()) }
        })).await;
        let decimals: HashMap<Address, Option<u8>> = dec_results.into_iter().collect();

        // 4. Build pools (reserves filled later by refresh; Curve fee ~0.04% / pool
        //    fee varies but the on-chain get_dy gate is exact, so 400 ppm is a
        //    ranking-only default consistent with the subgraph discovery).
        let mut pools = Vec::new();
        let mut dropped = 0usize;
        for f in &found {
            let (Some(d0), Some(d1)) = (
                decimals.get(&f.c0).copied().flatten(),
                decimals.get(&f.c1).copied().flatten(),
            ) else { dropped += 1; continue };
            pools.push(AnyPool::Curve(CurvePool::new(
                chain, f.pool, f.c0, f.c1, d0, d1, U256::ZERO, U256::ZERO, f.amp, 400,
            )));
        }
        if dropped > 0 {
            tracing::warn!("curve_ng: dropped {} pool(s) whose coin decimals() failed", dropped);
        }
        tracing::info!("curve_ng: built {} pools from factory {:?}", pools.len(), self.factory);
        Ok(pools)
    }
}

/// On-chain Curve Tricrypto-NG (CryptoSwap) discovery. Pools are 3-coin; each
/// tradeable pair becomes a crypto `CurvePool` carrying its coin indices and the
/// uint256 `get_dy` gate. The in-memory quote uses constant-product.
pub struct CurveTricryptoNgFactoryDiscovery {
    pub factory: Address,
}

impl CurveTricryptoNgFactoryDiscovery {
    pub fn new(factory: Address) -> Self {
        Self { factory }
    }
}

impl PoolDiscovery for CurveTricryptoNgFactoryDiscovery {
    async fn discover<P: Provider + Clone + 'static>(&self, provider: &P, chain: Chain) -> Result<Vec<AnyPool>, ArlandaError> {
        let factory = ICurveCryptoFactory::new(self.factory, provider);
        let count: u64 = factory.pool_count().call().await
            .map_err(|e| ArlandaError::RpcError(format!("tricrypto pool_count: {}", e)))?
            .try_into().unwrap_or(0);
        if count == 0 { return Ok(vec![]); }
        tracing::info!("curve_tricrypto: factory {:?} reports {} pools", self.factory, count);

        // 1. pool_list(i) -> addresses.
        let mut pool_addrs: Vec<Address> = Vec::with_capacity(count as usize);
        // CURVE_MAX_POOLS: enumerate only the NEWEST N pools (highest indices) on
        // dust-heavy chains — Arc testnet has 2700+ throwaway Curve pools. The
        // post-refresh balance filter drops remaining empty pools.
        let cap: u64 = std::env::var("CURVE_MAX_POOLS").ok().and_then(|s| s.parse().ok()).unwrap_or(u64::MAX);
        let mut i = count.saturating_sub(cap);
        if i > 0 { tracing::info!("curve: capping to newest {} of {} pools (CURVE_MAX_POOLS={})", count - i, count, cap); }
        while i < count {
            let end = (i + BATCH as u64).min(count);
            let mut mc = provider.multicall().dynamic();
            for j in i..end {
                mc = mc.add_dynamic(ICurveCryptoFactory::new(self.factory, provider).pool_list(U256::from(j)));
            }
            let res = mc.aggregate().await.map_err(|e| ArlandaError::RpcError(format!("tricrypto pool_list batch: {}", e)))?;
            pool_addrs.extend(res);
            i = end;
        }

        // 2. get_coins(pool) -> [c0,c1,c2] (concurrent, tolerant).
        const CONC: usize = 8;
        let mut found: Vec<(Address, [Address; 3])> = Vec::new();
        for batch in pool_addrs.chunks(CONC) {
            let results = join_all(batch.iter().map(|&pool| {
                let provider = provider.clone();
                let factory = self.factory;
                async move {
                    let coins = ICurveCryptoFactory::new(factory, &provider).get_coins(pool).call().await.ok()?;
                    if coins.iter().any(|a| a.is_zero()) { return None; }
                    Some((pool, coins))
                }
            })).await;
            found.extend(results.into_iter().flatten());
        }
        tracing::info!("curve_tricrypto: {} pools with 3 coins", found.len());
        if found.is_empty() { return Ok(vec![]); }

        // 3. decimals per unique coin.
        let mut unique: Vec<Address> = found.iter().flat_map(|(_, c)| c.iter().copied()).collect();
        unique.sort_unstable();
        unique.dedup();
        let dec_results = join_all(unique.iter().map(|&t| {
            let provider = provider.clone();
            async move { (t, IERC20DecCurve::new(t, &provider).decimals().call().await.ok()) }
        })).await;
        let decimals: HashMap<Address, Option<u8>> = dec_results.into_iter().collect();

        // 4. Emit one crypto CurvePool per tradeable pair (3 per pool). fee_ppm is
        //    an in-memory-ranking default (~0.3%); the on-chain get_dy gate is exact.
        let mut pools = Vec::new();
        let pairs: [(usize, usize); 3] = [(0, 1), (0, 2), (1, 2)];
        for (pool, coins) in &found {
            for &(a, b) in &pairs {
                let (ta, tb) = (coins[a], coins[b]);
                let (Some(da), Some(db)) = (
                    decimals.get(&ta).copied().flatten(),
                    decimals.get(&tb).copied().flatten(),
                ) else { continue };
                pools.push(AnyPool::Curve(
                    CurvePool::new(chain, *pool, ta, tb, da, db, U256::ZERO, U256::ZERO, 0, 300)
                        .with_crypto([a as u8, b as u8]),
                ));
            }
        }
        tracing::info!("curve_tricrypto: built {} pool-pairs from factory {:?}", pools.len(), self.factory);
        Ok(pools)
    }
}

/// On-chain Curve Twocrypto-NG (2-coin CryptoSwap) discovery. Each pool has
/// exactly two volatile coins, so it emits one crypto `CurvePool` for the single
/// `[0,1]` pair carrying the uint256 `get_dy` gate; the in-memory quote is
/// constant-product (reserves are value-balanced). Mirrors the Tricrypto driver
/// but `get_coins` returns a fixed `address[2]`.
pub struct CurveTwocryptoNgFactoryDiscovery {
    pub factory: Address,
}

impl CurveTwocryptoNgFactoryDiscovery {
    pub fn new(factory: Address) -> Self {
        Self { factory }
    }
}

impl PoolDiscovery for CurveTwocryptoNgFactoryDiscovery {
    async fn discover<P: Provider + Clone + 'static>(&self, provider: &P, chain: Chain) -> Result<Vec<AnyPool>, ArlandaError> {
        let factory = ICurveTwocryptoFactory::new(self.factory, provider);
        let count: u64 = factory.pool_count().call().await
            .map_err(|e| ArlandaError::RpcError(format!("twocrypto pool_count: {}", e)))?
            .try_into().unwrap_or(0);
        if count == 0 { return Ok(vec![]); }
        tracing::info!("curve_twocrypto: factory {:?} reports {} pools", self.factory, count);

        // 1. pool_list(i) -> addresses.
        let mut pool_addrs: Vec<Address> = Vec::with_capacity(count as usize);
        // CURVE_MAX_POOLS: enumerate only the NEWEST N pools (highest indices) on
        // dust-heavy chains — Arc testnet has 2700+ throwaway Curve pools. The
        // post-refresh balance filter drops remaining empty pools.
        let cap: u64 = std::env::var("CURVE_MAX_POOLS").ok().and_then(|s| s.parse().ok()).unwrap_or(u64::MAX);
        let mut i = count.saturating_sub(cap);
        if i > 0 { tracing::info!("curve: capping to newest {} of {} pools (CURVE_MAX_POOLS={})", count - i, count, cap); }
        while i < count {
            let end = (i + BATCH as u64).min(count);
            let mut mc = provider.multicall().dynamic();
            for j in i..end {
                mc = mc.add_dynamic(ICurveTwocryptoFactory::new(self.factory, provider).pool_list(U256::from(j)));
            }
            let res = mc.aggregate().await.map_err(|e| ArlandaError::RpcError(format!("twocrypto pool_list batch: {}", e)))?;
            pool_addrs.extend(res);
            i = end;
        }

        // 2. get_coins(pool) -> [c0,c1] (concurrent, tolerant).
        const CONC: usize = 8;
        let mut found: Vec<(Address, [Address; 2])> = Vec::new();
        for batch in pool_addrs.chunks(CONC) {
            let results = join_all(batch.iter().map(|&pool| {
                let provider = provider.clone();
                let factory = self.factory;
                async move {
                    let coins = ICurveTwocryptoFactory::new(factory, &provider).get_coins(pool).call().await.ok()?;
                    if coins.iter().any(|a| a.is_zero()) { return None; }
                    Some((pool, coins))
                }
            })).await;
            found.extend(results.into_iter().flatten());
        }
        tracing::info!("curve_twocrypto: {} pools with 2 coins", found.len());
        if found.is_empty() { return Ok(vec![]); }

        // 3. decimals per unique coin.
        let mut unique: Vec<Address> = found.iter().flat_map(|(_, c)| c.iter().copied()).collect();
        unique.sort_unstable();
        unique.dedup();
        let dec_results = join_all(unique.iter().map(|&t| {
            let provider = provider.clone();
            async move { (t, IERC20DecCurve::new(t, &provider).decimals().call().await.ok()) }
        })).await;
        let decimals: HashMap<Address, Option<u8>> = dec_results.into_iter().collect();

        // 4. Emit one crypto CurvePool per pool (the single [0,1] pair). fee_ppm is
        //    an in-memory-ranking default (~0.3%); the on-chain get_dy gate is exact.
        let mut pools = Vec::new();
        for (pool, coins) in &found {
            let (Some(d0), Some(d1)) = (
                decimals.get(&coins[0]).copied().flatten(),
                decimals.get(&coins[1]).copied().flatten(),
            ) else { continue };
            pools.push(AnyPool::Curve(
                CurvePool::new(chain, *pool, coins[0], coins[1], d0, d1, U256::ZERO, U256::ZERO, 0, 300)
                    .with_crypto([0, 1]),
            ));
        }
        tracing::info!("curve_twocrypto: built {} pools from factory {:?}", pools.len(), self.factory);
        Ok(pools)
    }
}
