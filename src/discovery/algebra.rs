//! Algebra pool discovery: GeckoTerminal enumeration + on-chain
//! verification, same trust model as [`super::geckoterminal_v3`].
//!
//! Algebra factories expose no `getPool(tokenA, tokenB, fee)`-style
//! enumeration we can scan cheaply (one pool per pair, created via
//! `PoolCreated` logs over full chain history — wide-range getLogs is
//! exactly what public RPCs cap), so candidates come from
//! GeckoTerminal's per-DEX pool list and every candidate is verified
//! on-chain: `factory()` must equal the venue factory, and
//! token0/token1/tickSpacing/decimals plus the initial `globalState()`
//! (price/tick/dynamic fee) are read from the contracts. A stale or
//! lying API can only cause missing pools, never wrong pools.
//!
//! Coverage caveat is the GT one: tracked pools with recent activity,
//! volume-ordered, `GT_MAX_PAGES` (default 10 = up to 200 pools/venue).

use alloy::primitives::{Address, U256};
use alloy::providers::Provider;
use alloy::sol;
use std::collections::HashMap;

use crate::engine::Chain;
use crate::errors::ArlandaError;
use crate::pool::AnyPool;
use crate::pools::algebra::{
    AlgebraPool, AlgebraVariant, IAlgebraPoolClassic, IAlgebraPoolDirectional,
    IAlgebraPoolIntegral,
};
use super::geckoterminal_v3::fetch_gt_candidates;
use super::PoolDiscovery;

sol! {
    #[sol(rpc)]
    interface IERC20DecAlgebra {
        function decimals() external view returns (uint8);
    }
}

pub struct AlgebraDiscovery {
    /// GeckoTerminal network slug (e.g. "polygon_pos").
    pub network: String,
    /// GeckoTerminal DEX slug (e.g. "quickswap_v3").
    pub dex: String,
    /// Expected factory — candidates whose on-chain `factory()` differs
    /// are dropped.
    pub factory: Address,
    pub variant: AlgebraVariant,
    /// Deployer param carried by quoter/router calls, if the venue's
    /// periphery requires it (KittenSwap: `Some(Address::ZERO)`).
    pub deployer: Option<Address>,
    pub quoter: Address,
    pub router: Address,
}

/// (token0, token1, tick_spacing, sqrt_price_x96, tick, fee_zto, fee_otz)
type PoolMeta = (Address, Address, i32, U256, i32, u32, u32);

impl PoolDiscovery for AlgebraDiscovery {
    async fn discover<P: Provider + Clone + 'static>(
        &self,
        provider: &P,
        chain: Chain,
    ) -> Result<Vec<AnyPool>, ArlandaError> {
        let candidates = fetch_gt_candidates(&self.network, &self.dex).await?;
        if candidates.is_empty() {
            tracing::warn!("algebra-gt: {}/{} enumerated ZERO pools", self.network, self.dex);
            return Ok(vec![]);
        }

        const CHUNK: usize = 50;
        let mut meta: HashMap<Address, PoolMeta> = HashMap::new();
        let mut wrong_factory = 0usize;
        for chunk in candidates.chunks(CHUNK) {
            // globalState shape is venue-homogeneous; read it typed per
            // variant. Any aggregate failure falls back to per-pool
            // calls so only the bad candidate is dropped.
            let states: Option<Vec<(U256, i32, u32, u32)>> = match self.variant {
                AlgebraVariant::Classic => {
                    let mut mc = provider.multicall().dynamic();
                    for &p in chunk {
                        mc = mc.add_dynamic(IAlgebraPoolClassic::new(p, provider).globalState());
                    }
                    mc.aggregate().await.ok().map(|ss| {
                        ss.into_iter()
                            .map(|s| (U256::from(s.price), s.tick.as_i32(), s.fee as u32, s.fee as u32))
                            .collect()
                    })
                }
                AlgebraVariant::DirectionalFee => {
                    let mut mc = provider.multicall().dynamic();
                    for &p in chunk {
                        mc = mc.add_dynamic(IAlgebraPoolDirectional::new(p, provider).globalState());
                    }
                    mc.aggregate().await.ok().map(|ss| {
                        ss.into_iter()
                            .map(|s| (U256::from(s.price), s.tick.as_i32(), s.feeZto as u32, s.feeOtz as u32))
                            .collect()
                    })
                }
                AlgebraVariant::Integral => {
                    let mut mc = provider.multicall().dynamic();
                    for &p in chunk {
                        mc = mc.add_dynamic(IAlgebraPoolIntegral::new(p, provider).globalState());
                    }
                    mc.aggregate().await.ok().map(|ss| {
                        ss.into_iter()
                            .map(|s| (U256::from(s.price), s.tick.as_i32(), s.fee as u32, s.fee as u32))
                            .collect()
                    })
                }
            };

            let mut mc_fac = provider.multicall().dynamic();
            let mut mc_t0 = provider.multicall().dynamic();
            let mut mc_t1 = provider.multicall().dynamic();
            let mut mc_ts = provider.multicall().dynamic();
            for &p in chunk {
                let pool = IAlgebraPoolClassic::new(p, provider);
                mc_fac = mc_fac.add_dynamic(pool.factory());
                mc_t0 = mc_t0.add_dynamic(pool.token0());
                mc_t1 = mc_t1.add_dynamic(pool.token1());
                mc_ts = mc_ts.add_dynamic(pool.tickSpacing());
            }
            let batch = async {
                let facs: Vec<Address> = mc_fac.aggregate().await.ok()?;
                let t0s: Vec<Address> = mc_t0.aggregate().await.ok()?;
                let t1s: Vec<Address> = mc_t1.aggregate().await.ok()?;
                let tss: Vec<alloy::primitives::Signed<24, 1>> = mc_ts.aggregate().await.ok()?;
                Some((facs, t0s, t1s, tss))
            }
            .await;

            match (batch, states) {
                (Some((facs, t0s, t1s, tss)), Some(states)) => {
                    for (i, &p) in chunk.iter().enumerate() {
                        if facs[i] != self.factory {
                            wrong_factory += 1;
                            continue;
                        }
                        let (sqrt_price, tick, fee_zto, fee_otz) = states[i];
                        meta.insert(p, (t0s[i], t1s[i], tss[i].as_i32(), sqrt_price, tick, fee_zto, fee_otz));
                    }
                }
                _ => {
                    // Per-pool fallback (also covers a globalState shape
                    // mismatch: the pool simply fails to read and drops).
                    for &p in chunk {
                        let pool = IAlgebraPoolClassic::new(p, provider);
                        let (Ok(fac), Ok(t0), Ok(t1), Ok(ts)) = (
                            pool.factory().call().await,
                            pool.token0().call().await,
                            pool.token1().call().await,
                            pool.tickSpacing().call().await,
                        ) else {
                            continue;
                        };
                        if fac != self.factory {
                            wrong_factory += 1;
                            continue;
                        }
                        let state = match self.variant {
                            AlgebraVariant::Classic => pool.globalState().call().await.ok()
                                .map(|s| (U256::from(s.price), s.tick.as_i32(), s.fee as u32, s.fee as u32)),
                            AlgebraVariant::DirectionalFee => {
                                IAlgebraPoolDirectional::new(p, provider).globalState().call().await.ok()
                                    .map(|s| (U256::from(s.price), s.tick.as_i32(), s.feeZto as u32, s.feeOtz as u32))
                            }
                            AlgebraVariant::Integral => {
                                IAlgebraPoolIntegral::new(p, provider).globalState().call().await.ok()
                                    .map(|s| (U256::from(s.price), s.tick.as_i32(), s.fee as u32, s.fee as u32))
                            }
                        };
                        let Some((sqrt_price, tick, fee_zto, fee_otz)) = state else { continue };
                        meta.insert(p, (t0, t1, ts.as_i32(), sqrt_price, tick, fee_zto, fee_otz));
                    }
                }
            }
        }
        if wrong_factory > 0 {
            tracing::warn!(
                "algebra-gt: {}/{} dropped {} candidate(s) whose factory() != {:?}",
                self.network, self.dex, wrong_factory, self.factory
            );
        }
        if meta.is_empty() {
            tracing::warn!(
                "algebra-gt: {}/{} — {} candidates, ZERO passed factory verification",
                self.network, self.dex, candidates.len()
            );
            return Ok(vec![]);
        }

        // Decimals per unique token; a token whose decimals() fails drops
        // its pools rather than defaulting to 18 (same policy as GT V3).
        let mut unique: Vec<Address> = meta.values().flat_map(|m| [m.0, m.1]).collect();
        unique.sort_unstable();
        unique.dedup();
        let mut decimals: HashMap<Address, Option<u8>> = HashMap::new();
        for chunk in unique.chunks(200) {
            let mut mc = provider.multicall().dynamic();
            for &t in chunk {
                mc = mc.add_dynamic(IERC20DecAlgebra::new(t, provider).decimals());
            }
            match mc.aggregate().await {
                Ok(ds) => {
                    let ds: Vec<u8> = ds;
                    for (t, d) in chunk.iter().zip(ds) {
                        decimals.insert(*t, Some(d));
                    }
                }
                Err(_) => {
                    for &t in chunk {
                        decimals.insert(
                            t,
                            IERC20DecAlgebra::new(t, provider).decimals().call().await.ok(),
                        );
                    }
                }
            }
        }

        let mut pools = Vec::with_capacity(meta.len());
        let mut dropped = 0usize;
        for (pool_addr, (t0, t1, tick_spacing, sqrt_price, tick, fee_zto, fee_otz)) in meta {
            let (Some(d0), Some(d1)) = (
                decimals.get(&t0).copied().flatten(),
                decimals.get(&t1).copied().flatten(),
            ) else {
                dropped += 1;
                continue;
            };
            let mut p = AlgebraPool::new(
                chain, pool_addr, t0, t1, d0, d1,
                self.variant, self.deployer, self.quoter, self.router,
            );
            p.tick_spacing = tick_spacing;
            p.inner.sqrt_price_x96 = sqrt_price;
            p.inner.tick = tick;
            p.fee_zto_ppm = fee_zto;
            p.fee_otz_ppm = fee_otz;
            p.inner.fee_ppm = fee_zto.max(fee_otz);
            pools.push(AnyPool::Algebra(p));
        }
        if dropped > 0 {
            tracing::warn!("algebra-gt: dropped {} pool(s) whose token decimals() failed", dropped);
        }
        tracing::info!(
            "algebra-gt: {}/{} -> {} pools ({} candidates enumerated)",
            self.network, self.dex, pools.len(), candidates.len()
        );
        Ok(pools)
    }
}
