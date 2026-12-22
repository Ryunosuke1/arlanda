//! On-chain Solidly/Velodrome-fork pool discovery via factory enumeration.
//!
//! For Solidly forks without a usable subgraph (Equilibre on Kava), enumerate the
//! PairFactory: `allPairsLength()` + `allPairs(i)`, then per pair read
//! token0/token1, the `stable()` flag, and reserves. The fee is held by the
//! factory (`getFee(bool stable)`, in 0.01% units → ppm = ×100), not the pair.
//! Stable pairs become [`VelodromeV2StablePool`] (x³y+y³x curve), volatile pairs
//! [`VelodromeV2VolatilePool`] (constant product). Decimal-aware dust filter.

use alloy::primitives::{Address, U256};
use alloy::providers::Provider;
use alloy::sol;
use std::collections::HashMap;

use crate::engine::Chain;
use crate::errors::ArlandaError;
use crate::pool::AnyPool;
use crate::pools::{VelodromeV2VolatilePool, VelodromeV2StablePool};
use super::PoolDiscovery;

sol! {
    #[sol(rpc)]
    interface ISolidlyFactory {
        function allPairsLength() external view returns (uint256);
        function allPairs(uint256) external view returns (address);
        // Velodrome/Aerodrome PoolFactory naming (the original Solidly uses Pairs).
        function allPoolsLength() external view returns (uint256);
        function allPools(uint256) external view returns (address);
        function getFee(bool stable) external view returns (uint256);
    }
    // Velodrome/Aerodrome moved the fee to a per-pool getter (the original Solidly
    // factory's getFee(bool) reverts on these). Separate interface to avoid an
    // overloaded `getFee` on ISolidlyFactory.
    #[sol(rpc)]
    interface IAerodromeFactory {
        function getFee(address pool, bool stable) external view returns (uint256);
    }
    #[sol(rpc)]
    interface ISolidlyPair {
        function token0() external view returns (address);
        function token1() external view returns (address);
        function stable() external view returns (bool);
        function getReserves() external view returns (uint256 r0, uint256 r1, uint256 ts);
        // Ramses-lineage forks (Shadow/Etherex) hold the fee on the pair in
        // ppm (measured 2026-12-16: Shadow 10000 = 1%, Etherex 3000 = 0.3%)
        // and their factory getFee getters revert.
        function fee() external view returns (uint256);
    }
    #[sol(rpc)]
    interface IERC20DecS {
        function decimals() external view returns (uint8);
    }
}

/// Discovers Solidly-fork pools by factory enumeration.
pub struct SolidlySwapFactoryDiscovery {
    pub factory: Address,
    /// Execution router for this fork (per-pool; see pool field docs).
    pub router: Option<Address>,
    /// Velodrome-style Route (carries factory) vs original Solidly Route.
    pub route_with_factory: bool,
}

impl SolidlySwapFactoryDiscovery {
    pub fn new(factory: Address) -> Self {
        Self { factory, router: None, route_with_factory: false }
    }

    pub fn with_exec(mut self, router: Option<Address>, route_with_factory: bool) -> Self {
        self.router = router;
        self.route_with_factory = route_with_factory;
        self
    }
}

/// Normalize a raw Solidly fee reading to ppm. Forks disagree on units
/// (all measured on-chain 2026-12-16):
/// - original Solidly / Velodrome / SwapX / Lynex factory getFee: 0.01%
///   units (30 = 0.3% = 3000 ppm) → ×100
/// - Equalizer factory getFee: 1e18 scale (1e16 = 1%) → ÷1e12
/// - Ramses-lineage pair fee(): ppm directly (3000/10000)
/// The ranges do not overlap in practice: 0.01%-unit fees are ≤ ~1000
/// (≤10%), ppm fees for these forks are ≥ 1000, 1e18-scale is ≥ 1e12.
pub(crate) fn fee_to_ppm(raw: U256) -> u32 {
    if raw >= U256::from(1_000_000_000_000u64) {
        // 1e18 scale → ppm (1e16 = 1% = 10000 ppm).
        (raw / U256::from(1_000_000_000_000u64)).try_into().unwrap_or(0)
    } else if raw > U256::from(1000u64) {
        // Already ppm.
        raw.try_into().unwrap_or(0)
    } else {
        // 0.01% units → ppm.
        (raw * U256::from(100u64)).try_into().unwrap_or(0)
    }
}

fn dust_floor(dec: u8) -> U256 {
    U256::from(10u64).pow(U256::from(dec as u32)) / U256::from(1000u64)
}

const BATCH: usize = 100;

impl PoolDiscovery for SolidlySwapFactoryDiscovery {
    async fn discover<P: Provider + Clone + 'static>(&self, provider: &P, chain: Chain) -> Result<Vec<AnyPool>, ArlandaError> {
        let factory = ISolidlyFactory::new(self.factory, provider);
        // Velodrome/Aerodrome forks expose allPools{Length}; the original Solidly
        // (Equilibre on Kava) uses allPairs{Length}. Try the original, fall back.
        let (count, use_pools): (u64, bool) = match factory.allPairsLength().call().await {
            Ok(n) => (n.try_into().unwrap_or(0), false),
            Err(_) => match factory.allPoolsLength().call().await {
                Ok(n) => (n.try_into().unwrap_or(0), true),
                Err(e) => return Err(ArlandaError::RpcError(format!("allPairsLength/allPoolsLength: {}", e))),
            },
        };
        if count == 0 {
            return Ok(vec![]);
        }

        // Cap via SOLIDLY_MAX_POOLS: scan only the most RECENT N pools (highest
        // factory indices = newest listings, where meme pairs live). 0 = all. On a
        // big factory (Aerodrome ~28k) an uncapped on-chain scan would hammer the
        // RPC; cap it. The engine's reachability/dust filters prune the rest.
        let max: u64 = std::env::var("SOLIDLY_MAX_POOLS").ok().and_then(|s| s.parse().ok()).unwrap_or(0);
        let start = if max > 0 && count > max { count - max } else { 0 };
        let n_scan = count - start;

        // Fee (0.01% units -> ppm). Original Solidly (Equilibre) exposes a factory
        // -wide getFee(bool); Velodrome/Aerodrome use a per-pool getFee(address,bool)
        // (read in the meta loop below), so the factory-wide read is skipped there.
        let (fee_vol_ppm, fee_stb_ppm) = if use_pools {
            (0u32, 0u32)
        } else {
            let v = factory.getFee(false).call().await.map(fee_to_ppm).unwrap_or(0);
            let s = factory.getFee(true).call().await.map(fee_to_ppm).unwrap_or(0);
            (v, s)
        };
        tracing::info!("onchain_solidly: factory {:?} {} pools (scanning {} from index {}, use_pools={}), factory fee vol={} stb={} ppm", self.factory, count, n_scan, start, use_pools, fee_vol_ppm, fee_stb_ppm);

        // Batches run concurrently (bounded, order preserved): sequential
        // batches made Sonic Shadow discovery (18,430 pools) take ~9 min
        // of pure RPC latency (measured 2026-12-22), dwarfing the refresh
        // it feeds. 8 in flight matches the other discovery scans.
        use futures::stream::{self, StreamExt};
        const CONCURRENCY: usize = 8;
        let factory = self.factory;

        // 1. pool addresses (multicall batches).
        let ranges: Vec<(u64, u64)> = (start..count)
            .step_by(BATCH)
            .map(|i| (i, (i + BATCH as u64).min(count)))
            .collect();
        let pair_batches: Vec<Result<Vec<Address>, ArlandaError>> = stream::iter(ranges)
            .map(|(i, end)| {
                let provider = provider.clone();
                async move {
                    // allPools/allPairs are distinct call types, so each getter needs its own
                    // (monomorphic) Dynamic multicall builder — both return `address`.
                    if use_pools {
                        let mut mc = provider.multicall().dynamic();
                        for j in i..end { mc = mc.add_dynamic(ISolidlyFactory::new(factory, &provider).allPools(U256::from(j))); }
                        mc.aggregate().await.map_err(|e| ArlandaError::RpcError(format!("allPools batch: {}", e)))
                    } else {
                        let mut mc = provider.multicall().dynamic();
                        for j in i..end { mc = mc.add_dynamic(ISolidlyFactory::new(factory, &provider).allPairs(U256::from(j))); }
                        mc.aggregate().await.map_err(|e| ArlandaError::RpcError(format!("allPairs batch: {}", e)))
                    }
                }
            })
            .buffered(CONCURRENCY)
            .collect()
            .await;
        let mut pairs: Vec<Address> = Vec::with_capacity(n_scan as usize);
        for batch in pair_batches {
            pairs.extend(batch?);
        }

        // 2. token0/token1/stable/getReserves via multicall batches (4-5
        // passes per batch, sequential within a batch, batches concurrent).
        // A bad batch is dropped, not fatal.
        type Meta = (Address, Address, Address, bool, U256, U256, u32);
        let meta_batches: Vec<Vec<Meta>> = stream::iter(pairs.chunks(BATCH).map(|c| c.to_vec()).collect::<Vec<_>>())
            .map(|batch| {
                let provider = provider.clone();
                async move {
                    let mut mc_t0 = provider.multicall().dynamic();
                    let mut mc_t1 = provider.multicall().dynamic();
                    let mut mc_st = provider.multicall().dynamic();
                    let mut mc_rs = provider.multicall().dynamic();
                    for &addr in &batch {
                        mc_t0 = mc_t0.add_dynamic(ISolidlyPair::new(addr, &provider).token0());
                        mc_t1 = mc_t1.add_dynamic(ISolidlyPair::new(addr, &provider).token1());
                        mc_st = mc_st.add_dynamic(ISolidlyPair::new(addr, &provider).stable());
                        mc_rs = mc_rs.add_dynamic(ISolidlyPair::new(addr, &provider).getReserves());
                    }
                    let t0s = match mc_t0.aggregate().await { Ok(v) => v, Err(e) => { tracing::warn!("onchain_solidly: token0 batch dropped: {}", e); return vec![]; } };
                    let t1s = match mc_t1.aggregate().await { Ok(v) => v, Err(e) => { tracing::warn!("onchain_solidly: token1 batch dropped: {}", e); return vec![]; } };
                    let sts = match mc_st.aggregate().await { Ok(v) => v, Err(e) => { tracing::warn!("onchain_solidly: stable batch dropped: {}", e); return vec![]; } };
                    let rss = match mc_rs.aggregate().await { Ok(v) => v, Err(e) => { tracing::warn!("onchain_solidly: reserves batch dropped: {}", e); return vec![]; } };
                    // Per-pool fee for Velodrome/Aerodrome; factory defaults for original Solidly.
                    let fees_ppm: Vec<u32> = if use_pools {
                        let mut mc_fee = provider.multicall().dynamic();
                        for (k, &addr) in batch.iter().enumerate() {
                            mc_fee = mc_fee.add_dynamic(IAerodromeFactory::new(factory, &provider).getFee(addr, sts[k]));
                        }
                        match mc_fee.aggregate().await {
                            Ok(fs) => fs.iter().map(|f| fee_to_ppm(*f)).collect(),
                            Err(e) => { tracing::warn!("onchain_solidly: getFee batch dropped: {}", e); return vec![]; }
                        }
                    } else if fee_vol_ppm == 0 && fee_stb_ppm == 0 {
                        // Factory getFee reverts (Ramses-lineage Shadow/Etherex):
                        // read the per-pair fee() in ppm. Per-call failures leave
                        // that pool at fee 0 rather than dropping the batch.
                        let mut mc_fee = provider.multicall().dynamic();
                        for &addr in &batch {
                            mc_fee = mc_fee.add_dynamic(ISolidlyPair::new(addr, &provider).fee());
                        }
                        match mc_fee.try_aggregate(false).await {
                            Ok(fs) => fs.iter().map(|f| f.as_ref().map(|v| fee_to_ppm(*v)).unwrap_or(0)).collect(),
                            Err(e) => { tracing::warn!("onchain_solidly: pair fee batch failed: {}", e); vec![0; batch.len()] }
                        }
                    } else {
                        (0..batch.len()).map(|k| if sts[k] { fee_stb_ppm } else { fee_vol_ppm }).collect()
                    };
                    (0..batch.len())
                        .map(|k| (batch[k], t0s[k], t1s[k], sts[k], rss[k].r0, rss[k].r1, fees_ppm[k]))
                        .collect()
                }
            })
            .buffered(CONCURRENCY)
            .collect()
            .await;
        let metas: Vec<Meta> = meta_batches.into_iter().flatten().collect();

        // 3. decimals for unique tokens (multicall batches; per-token fallback).
        let mut unique: Vec<Address> = metas.iter().flat_map(|(_, a, b, _, _, _, _)| [*a, *b]).collect();
        unique.sort_unstable();
        unique.dedup();
        let dec_batches: Vec<Vec<(Address, u8)>> =
            stream::iter(unique.chunks(BATCH).map(|c| c.to_vec()).collect::<Vec<_>>())
                .map(|batch| {
                    let provider = provider.clone();
                    async move {
                        let mut mc = provider.multicall().dynamic();
                        for &t in &batch { mc = mc.add_dynamic(IERC20DecS::new(t, &provider).decimals()); }
                        match mc.aggregate().await {
                            Ok(ds) => batch.iter().copied().zip(ds).collect(),
                            Err(_) => {
                                let mut out = Vec::new();
                                for &t in &batch {
                                    if let Ok(d) = IERC20DecS::new(t, &provider).decimals().call().await {
                                        out.push((t, d));
                                    }
                                }
                                out
                            }
                        }
                    }
                })
                .buffered(CONCURRENCY)
                .collect()
                .await;
        let decimals: HashMap<Address, u8> = dec_batches.into_iter().flatten().collect();

        // 4. build pools, dropping dust + decimals-failed.
        let mut out = Vec::new();
        let mut kept = 0usize;
        for (addr, t0, t1, stable, r0, r1, fee_ppm) in metas {
            let (Some(&d0), Some(&d1)) = (decimals.get(&t0), decimals.get(&t1)) else { continue };
            if r0 < dust_floor(d0) || r1 < dust_floor(d1) {
                continue;
            }
            let pool = if stable {
                AnyPool::VelodromeV2Stable(VelodromeV2StablePool::new(chain, addr, t0, t1, d0, d1, r0, r1, fee_ppm)
                    .with_exec(self.router, Some(self.factory), self.route_with_factory))
            } else {
                AnyPool::VelodromeV2Volatile(VelodromeV2VolatilePool::new(chain, addr, t0, t1, d0, d1, r0, r1, fee_ppm)
                    .with_exec(self.router, Some(self.factory), self.route_with_factory))
            };
            out.push(pool);
            kept += 1;
        }
        tracing::info!("onchain_solidly: kept {} pools above dust (of {} scanned)", kept, n_scan);
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fee_units_normalize_to_ppm() {
        // 0.01% units (Velodrome/SwapX/Lynex factory getFee).
        assert_eq!(fee_to_ppm(U256::from(30u64)), 3000);
        assert_eq!(fee_to_ppm(U256::from(1u64)), 100);
        assert_eq!(fee_to_ppm(U256::from(100u64)), 10000);
        // ppm directly (Shadow/Etherex pair fee()).
        assert_eq!(fee_to_ppm(U256::from(3000u64)), 3000);
        assert_eq!(fee_to_ppm(U256::from(10000u64)), 10000);
        // 1e18 scale (Equalizer factory getFee: 2e14 = 0.02%, 1e16 = 1%).
        assert_eq!(fee_to_ppm(U256::from(200_000_000_000_000u64)), 200);
        assert_eq!(fee_to_ppm(U256::from(10_000_000_000_000_000u64)), 10000);
        assert_eq!(fee_to_ppm(U256::ZERO), 0);
    }
}
