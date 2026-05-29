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
use futures::future::join_all;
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
        function getFee(bool stable) external view returns (uint256);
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
        let count: u64 = factory
            .allPairsLength()
            .call()
            .await
            .map_err(|e| ArlandaError::RpcError(format!("allPairsLength: {}", e)))?
            .try_into()
            .unwrap_or(0);
        if count == 0 {
            return Ok(vec![]);
        }
        // Fee per kind (0.01% units -> ppm). Read once.
        let fee_vol_ppm = factory.getFee(false).call().await.map(|f| TryInto::<u64>::try_into(f).unwrap_or(0) as u32 * 100).unwrap_or(0);
        let fee_stb_ppm = factory.getFee(true).call().await.map(|f| TryInto::<u64>::try_into(f).unwrap_or(0) as u32 * 100).unwrap_or(0);
        tracing::info!("onchain_solidly: factory {:?} {} pairs, fee vol={} stb={} ppm", self.factory, count, fee_vol_ppm, fee_stb_ppm);

        // 1. pair addresses (multicall batches).
        let mut pairs: Vec<Address> = Vec::with_capacity(count as usize);
        let mut i = 0u64;
        while i < count {
            let end = (i + BATCH as u64).min(count);
            let mut mc = provider.multicall().dynamic();
            for j in i..end {
                mc = mc.add_dynamic(ISolidlyFactory::new(self.factory, provider).allPairs(U256::from(j)));
            }
            let res = mc.aggregate().await.map_err(|e| ArlandaError::RpcError(format!("allPairs batch: {}", e)))?;
            pairs.extend(res);
            i = end;
        }

        // 2. per-pair token0/token1/stable/getReserves, concurrently.
        let metas = join_all(pairs.iter().map(|&addr| {
            let provider = provider.clone();
            async move {
                let p = ISolidlyPair::new(addr, &provider);
                let t0 = p.token0().call().await.ok()?;
                let t1 = p.token1().call().await.ok()?;
                let stable = p.stable().call().await.ok()?;
                let r = p.getReserves().call().await.ok()?;
                Some((addr, t0, t1, stable, r.r0, r.r1))
            }
        }))
        .await;

        // 3. decimals for unique tokens (drop pools whose decimals() fails).
        let mut unique: Vec<Address> = metas.iter().flatten().flat_map(|(_, a, b, _, _, _)| [*a, *b]).collect();
        unique.sort_unstable();
        unique.dedup();
        let dec_results = join_all(unique.iter().map(|&t| {
            let provider = provider.clone();
            async move { (t, IERC20DecS::new(t, &provider).decimals().call().await.ok()) }
        }))
        .await;
        let decimals: HashMap<Address, Option<u8>> = dec_results.into_iter().collect();

        // 4. build pools, dropping dust + decimals-failed.
        let mut out = Vec::new();
        let mut kept = 0usize;
        for m in metas.into_iter().flatten() {
            let (addr, t0, t1, stable, r0, r1) = m;
            let (Some(d0), Some(d1)) = (decimals.get(&t0).copied().flatten(), decimals.get(&t1).copied().flatten()) else { continue };
            if r0 < dust_floor(d0) || r1 < dust_floor(d1) {
                continue;
            }
            let pool = if stable {
                AnyPool::VelodromeV2Stable(VelodromeV2StablePool::new(chain, addr, t0, t1, d0, d1, r0, r1, fee_stb_ppm))
            } else {
                AnyPool::VelodromeV2Volatile(VelodromeV2VolatilePool::new(chain, addr, t0, t1, d0, d1, r0, r1, fee_vol_ppm))
            };
            out.push(pool);
            kept += 1;
        }
        tracing::info!("onchain_solidly: kept {} pools above dust (of {})", kept, count);
        Ok(out)
    }
}
