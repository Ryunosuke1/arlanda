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
    }
    #[sol(rpc)]
    interface IERC20DecS {
        function decimals() external view returns (uint8);
    }
}

/// Discovers Solidly-fork pools by factory enumeration.
pub struct SolidlySwapFactoryDiscovery {
    pub factory: Address,
}

impl SolidlySwapFactoryDiscovery {
    pub fn new(factory: Address) -> Self {
        Self { factory }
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
            let v = factory.getFee(false).call().await.map(|f| TryInto::<u64>::try_into(f).unwrap_or(0) as u32 * 100).unwrap_or(0);
            let s = factory.getFee(true).call().await.map(|f| TryInto::<u64>::try_into(f).unwrap_or(0) as u32 * 100).unwrap_or(0);
            (v, s)
        };
        tracing::info!("onchain_solidly: factory {:?} {} pools (scanning {} from index {}, use_pools={}), factory fee vol={} stb={} ppm", self.factory, count, n_scan, start, use_pools, fee_vol_ppm, fee_stb_ppm);

        // 1. pool addresses (multicall batches).
        let mut pairs: Vec<Address> = Vec::with_capacity(n_scan as usize);
        let mut i = start;
        while i < count {
            let end = (i + BATCH as u64).min(count);
            // allPools/allPairs are distinct call types, so each getter needs its own
            // (monomorphic) Dynamic multicall builder — both return `address`.
            let res: Vec<Address> = if use_pools {
                let mut mc = provider.multicall().dynamic();
                for j in i..end { mc = mc.add_dynamic(ISolidlyFactory::new(self.factory, provider).allPools(U256::from(j))); }
                mc.aggregate().await.map_err(|e| ArlandaError::RpcError(format!("allPools batch: {}", e)))?
            } else {
                let mut mc = provider.multicall().dynamic();
                for j in i..end { mc = mc.add_dynamic(ISolidlyFactory::new(self.factory, provider).allPairs(U256::from(j))); }
                mc.aggregate().await.map_err(|e| ArlandaError::RpcError(format!("allPairs batch: {}", e)))?
            };
            pairs.extend(res);
            i = end;
        }

        // 2. token0/token1/stable/getReserves via multicall batches (4 passes per
        // batch, sequential to stay gentle on public RPCs). A bad batch is dropped,
        // not fatal.
        let mut metas: Vec<(Address, Address, Address, bool, U256, U256, u32)> = Vec::with_capacity(pairs.len());
        for batch in pairs.chunks(BATCH) {
            let mut mc_t0 = provider.multicall().dynamic();
            let mut mc_t1 = provider.multicall().dynamic();
            let mut mc_st = provider.multicall().dynamic();
            let mut mc_rs = provider.multicall().dynamic();
            for &addr in batch {
                mc_t0 = mc_t0.add_dynamic(ISolidlyPair::new(addr, provider).token0());
                mc_t1 = mc_t1.add_dynamic(ISolidlyPair::new(addr, provider).token1());
                mc_st = mc_st.add_dynamic(ISolidlyPair::new(addr, provider).stable());
                mc_rs = mc_rs.add_dynamic(ISolidlyPair::new(addr, provider).getReserves());
            }
            let t0s = match mc_t0.aggregate().await { Ok(v) => v, Err(e) => { tracing::warn!("onchain_solidly: token0 batch dropped: {}", e); continue; } };
            let t1s = match mc_t1.aggregate().await { Ok(v) => v, Err(e) => { tracing::warn!("onchain_solidly: token1 batch dropped: {}", e); continue; } };
            let sts = match mc_st.aggregate().await { Ok(v) => v, Err(e) => { tracing::warn!("onchain_solidly: stable batch dropped: {}", e); continue; } };
            let rss = match mc_rs.aggregate().await { Ok(v) => v, Err(e) => { tracing::warn!("onchain_solidly: reserves batch dropped: {}", e); continue; } };
            // Per-pool fee for Velodrome/Aerodrome; factory defaults for original Solidly.
            let fees_ppm: Vec<u32> = if use_pools {
                let mut mc_fee = provider.multicall().dynamic();
                for (k, &addr) in batch.iter().enumerate() {
                    mc_fee = mc_fee.add_dynamic(IAerodromeFactory::new(self.factory, provider).getFee(addr, sts[k]));
                }
                match mc_fee.aggregate().await {
                    Ok(fs) => fs.iter().map(|f| TryInto::<u64>::try_into(*f).unwrap_or(0) as u32 * 100).collect(),
                    Err(e) => { tracing::warn!("onchain_solidly: getFee batch dropped: {}", e); continue; }
                }
            } else {
                (0..batch.len()).map(|k| if sts[k] { fee_stb_ppm } else { fee_vol_ppm }).collect()
            };
            for k in 0..batch.len() {
                metas.push((batch[k], t0s[k], t1s[k], sts[k], rss[k].r0, rss[k].r1, fees_ppm[k]));
            }
        }

        // 3. decimals for unique tokens (multicall batches; per-token fallback).
        let mut unique: Vec<Address> = metas.iter().flat_map(|(_, a, b, _, _, _, _)| [*a, *b]).collect();
        unique.sort_unstable();
        unique.dedup();
        let mut decimals: HashMap<Address, u8> = HashMap::new();
        for batch in unique.chunks(BATCH) {
            let mut mc = provider.multicall().dynamic();
            for &t in batch { mc = mc.add_dynamic(IERC20DecS::new(t, provider).decimals()); }
            match mc.aggregate().await {
                Ok(ds) => for (k, &t) in batch.iter().enumerate() { decimals.insert(t, ds[k]); },
                Err(_) => for &t in batch {
                    if let Ok(d) = IERC20DecS::new(t, provider).decimals().call().await { decimals.insert(t, d); }
                },
            }
        }

        // 4. build pools, dropping dust + decimals-failed.
        let mut out = Vec::new();
        let mut kept = 0usize;
        for (addr, t0, t1, stable, r0, r1, fee_ppm) in metas {
            let (Some(&d0), Some(&d1)) = (decimals.get(&t0), decimals.get(&t1)) else { continue };
            if r0 < dust_floor(d0) || r1 < dust_floor(d1) {
                continue;
            }
            let pool = if stable {
                AnyPool::VelodromeV2Stable(VelodromeV2StablePool::new(chain, addr, t0, t1, d0, d1, r0, r1, fee_ppm))
            } else {
                AnyPool::VelodromeV2Volatile(VelodromeV2VolatilePool::new(chain, addr, t0, t1, d0, d1, r0, r1, fee_ppm))
            };
            out.push(pool);
            kept += 1;
        }
        tracing::info!("onchain_solidly: kept {} pools above dust (of {} scanned)", kept, n_scan);
        Ok(out)
    }
}
