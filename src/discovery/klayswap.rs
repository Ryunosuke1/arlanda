//! KLAYswap on-chain pool discovery via factory enumeration.
//!
//! The factory exposes `getPoolCount()` + `getPoolAddress(i)`; each pool is an
//! exchange with `tokenA/tokenB/getCurrentPool/fee`. Most of the ~600 registered
//! pools are dust/dead, so we drop pools whose on-chain reserves are below a
//! minimum. Native KAIA (`0x0`) decimals default to 18; other tokens are read.

use alloy::primitives::{Address, U256};
use alloy::providers::Provider;
use alloy::sol;
use futures::future::join_all;
use std::collections::HashMap;

use crate::engine::Chain;
use crate::errors::ArlandaError;
use crate::pool::AnyPool;
use crate::pools::KlaySwapPool;
use super::PoolDiscovery;

sol! {
    #[sol(rpc)]
    interface IKLAYswapFactory {
        function getPoolCount() external view returns (uint256);
        function getPoolAddress(uint256 idx) external view returns (address);
    }
    #[sol(rpc)]
    interface IKLAYswapExchangeD {
        function tokenA() external view returns (address);
        function tokenB() external view returns (address);
        function getCurrentPool() external view returns (uint256, uint256);
        function fee() external view returns (uint256);
    }
    #[sol(rpc)]
    interface IERC20DecK {
        function decimals() external view returns (uint8);
    }
}

/// Discovers KLAYswap pools by factory enumeration. Pools whose reserves fall
/// below a per-token, decimal-aware dust floor (~0.001 token on each side) are
/// skipped.
pub struct KlaySwapDiscovery {
    pub factory: Address,
}

impl KlaySwapDiscovery {
    pub fn new(factory: Address) -> Self {
        Self { factory }
    }
}

/// Decimal-aware dust floor for one side: ~0.001 of a `dec`-decimal token. A
/// fixed RAW threshold (the old 1e15) is decimal-blind and wrongly discards the
/// deepest low-decimal pools (6-dec oUSDT/oUSDC, 8-dec oWBTC).
fn dust_floor(dec: u8) -> U256 {
    U256::from(10u64).pow(U256::from(dec as u32)) / U256::from(1000u64)
}

const BATCH: usize = 100;

impl PoolDiscovery for KlaySwapDiscovery {
    async fn discover<P: Provider + Clone + 'static>(&self, provider: &P, chain: Chain) -> Result<Vec<AnyPool>, ArlandaError> {
        let factory = IKLAYswapFactory::new(self.factory, provider);
        let count: u64 = factory
            .getPoolCount()
            .call()
            .await
            .map_err(|e| ArlandaError::RpcError(format!("getPoolCount: {}", e)))?
            .try_into()
            .unwrap_or(0);
        if count == 0 {
            return Ok(vec![]);
        }
        tracing::info!("klayswap: factory {:?} reports {} pools", self.factory, count);

        // 1. pool addresses (multicall batches).
        let mut pools_addr: Vec<Address> = Vec::with_capacity(count as usize);
        let mut i = 0u64;
        while i < count {
            let end = (i + BATCH as u64).min(count);
            let mut mc = provider.multicall().dynamic();
            for j in i..end {
                mc = mc.add_dynamic(IKLAYswapFactory::new(self.factory, provider).getPoolAddress(U256::from(j)));
            }
            let res = mc.aggregate().await.map_err(|e| ArlandaError::RpcError(format!("getPoolAddress batch: {}", e)))?;
            pools_addr.extend(res);
            i = end;
        }

        // 2. per-pool tokenA/tokenB/fee/getCurrentPool, concurrently per pool.
        //    (Mixed return types make a single multicall awkward; concurrent
        //    individual calls keep it simple and robust to odd pools.)
        let metas = join_all(pools_addr.iter().map(|&addr| {
            let provider = provider.clone();
            async move {
                let ex = IKLAYswapExchangeD::new(addr, &provider);
                let ta = ex.tokenA().call().await.ok()?;
                let tb = ex.tokenB().call().await.ok()?;
                let fee = ex.fee().call().await.ok()?;
                let cp = ex.getCurrentPool().call().await.ok()?;
                Some((addr, ta, tb, fee, cp._0, cp._1))
            }
        }))
        .await;

        // 3. decimals for unique non-native tokens.
        let mut unique: Vec<Address> = metas
            .iter()
            .flatten()
            .flat_map(|(_, ta, tb, _, _, _)| [*ta, *tb])
            .filter(|t| *t != Address::ZERO)
            .collect();
        unique.sort_unstable();
        unique.dedup();
        let dec_results = join_all(unique.iter().map(|&t| {
            let provider = provider.clone();
            async move { (t, IERC20DecK::new(t, &provider).decimals().call().await.unwrap_or(18)) }
        }))
        .await;
        let decimals: HashMap<Address, u8> = dec_results.into_iter().collect();
        let dec_of = |t: Address| if t == Address::ZERO { 18 } else { decimals.get(&t).copied().unwrap_or(18) };

        // 4. build pools, dropping dust.
        let mut out = Vec::new();
        let mut kept = 0usize;
        for m in metas.into_iter().flatten() {
            let (addr, ta, tb, fee, ra, rb) = m;
            let (d0, d1) = (dec_of(ta), dec_of(tb));
            // Decimal-aware dust floor (per side). Drops dead/dust pools without
            // discarding deep low-decimal stable pools (the old raw 1e15 bug).
            if ra < dust_floor(d0) || rb < dust_floor(d1) {
                continue;
            }
            let fee_ppm: u32 = TryInto::<u64>::try_into(fee).unwrap_or(30) as u32 * 100; // 0.01% units -> ppm
            out.push(AnyPool::KlaySwap(KlaySwapPool::new(
                chain, addr, ta, tb, d0, d1, ra, rb, fee_ppm,
            )));
            kept += 1;
        }
        tracing::info!("klayswap: kept {} pools above dust threshold (of {})", kept, count);
        Ok(out)
    }
}
