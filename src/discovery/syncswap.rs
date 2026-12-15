//! On-chain SyncSwap pool discovery (ZKsync Era's largest DEX, ~$23M TVL).
//!
//! SyncSwap is a vault-based AMM with a NON-STANDARD pool interface — its pools do
//! not answer the usual `factory()` getter, and `getReserves()` returns
//! `(uint256, uint256)` (two words), not the Uniswap-V2 `(uint112,uint112,uint32)`.
//! So the generic [`onchain_v2`](super::onchain_v2) / [`onchain_solidly`](super::onchain_solidly)
//! enumerators can't be reused as-is. This module mirrors their structure
//! (factory/registry enumeration + multicall batches + tolerant aggregates +
//! decimal-aware dust filter + env cap), against SyncSwap's actual ABI.
//!
//! Enumeration uses the **PoolMaster** (the global registry shared by the Classic
//! and Stable pool factories), reverse-looked-up on-chain from a live pool's
//! `master()` getter. It exposes `poolsLength()` + `pools(i)` covering BOTH classic
//! and stable pools in one list. We then discriminate per pool by `poolType()`:
//!   - `poolType == 1` (CLASSIC) -> xy=k constant product -> [`UniswapV2Pool`].
//!   - `poolType == 2` (STABLE)  -> Solidly x³y+y³x curve   -> [`VelodromeV2StablePool`].
//!
//! Verified on-chain (RPC https://mainnet.era.zksync.io, 2026-06):
//!   - PoolMaster        `0xbB05918E9B4bA9Fe2c8384d223f0844867909Ffb` (master() of pools)
//!   - ClassicPoolFactory `0xf2DAd89f2788a8CD54625C60b55cD3d2D0ACa7Cb`
//!   - StablePoolFactory  `0x5b9f21d407F35b10CbfDDca17D5D84b129356ea3`
//!   - Vault              `0x621425a1Ef6abE91058E9712575dcc4258F8d091`
//!   - Live WETH/USDC.e classic pool `0x80115c708E12eDd42E504c1cD52Aea96C547c05c`
//!     -> master()=0xbB05…, vault()=0x621425…, poolType()=1, factory() REVERTS,
//!     getReserves()=(uint256,uint256), getSwapFee(…)=250.
//!   - USDC.e/USDT stable pool `0x0E595bfcAfb552F83E25d24e8a383F88c1Ab48A4`
//!     -> poolType()=2, getSwapFee(…)=10.
//!     master.poolsLength()=3821 at the time of verification.
//!
//! Fee: SyncSwap fees are in parts-per-100,000 (`MAX_FEE = 1e5`). We read the
//! per-pool `getSwapFee(sender, tokenIn, tokenOut, data)` and convert to ppm with
//! `*10` (250 -> 2500 ppm = 0.25%, 10 -> 100 ppm = 0.01%). Classic pools are
//! emitted as `UniswapV2Pool`, whose math hardcodes 0.3% — slightly conservative
//! vs the true 0.25%, which only *underestimates* output and so cannot create
//! false-positive cycles (the on-chain Quoter is the absolute-profit gate). Stable
//! pools carry the read fee exactly in `fee_ppm`.

use alloy::primitives::{Address, U256, Bytes};
use alloy::providers::Provider;
use alloy::sol;
use std::collections::HashMap;
use futures::stream::{self, StreamExt};

use crate::engine::Chain;
use crate::errors::ArlandaError;
use crate::pool::AnyPool;
use crate::pools::{UniswapV2Pool, VelodromeV2StablePool};
use super::PoolDiscovery;

sol! {
    // SyncSwap PoolMaster — the global registry across the Classic + Stable
    // factories. `pools(i)` / `poolsLength()` enumerate every pool of every type.
    #[sol(rpc)]
    interface ISyncSwapMaster {
        function poolsLength() external view returns (uint256);
        function pools(uint256) external view returns (address);
    }
    // SyncSwap pool — non-standard: no `factory()`, getReserves() is a 2-tuple,
    // poolType() discriminates classic(1) vs stable(2). `getSwapFee` is the
    // dynamic per-swap fee (we pass a zero sender + empty data for the base fee).
    #[sol(rpc)]
    interface ISyncSwapPool {
        function token0() external view returns (address);
        function token1() external view returns (address);
        function poolType() external view returns (uint16);
        function getReserves() external view returns (uint256 reserve0, uint256 reserve1);
        function getSwapFee(address sender, address tokenIn, address tokenOut, bytes data) external view returns (uint24);
        function master() external view returns (address);
    }
    #[sol(rpc)]
    interface IERC20DecSS {
        function decimals() external view returns (uint8);
    }
}

/// Canonical SyncSwap PoolMaster on ZKsync Era (verified on-chain). Used as the
/// default registry when no explicit master is supplied.
pub const SYNCSWAP_MASTER_ZKSYNC: Address =
    Address::new([
        0xBB, 0x05, 0x91, 0x8E, 0x9B, 0x4B, 0xA9, 0xFE, 0x2C, 0x83,
        0x84, 0xD2, 0x23, 0xF0, 0x84, 0x48, 0x67, 0x90, 0x9F, 0xFB,
    ]);

const POOL_TYPE_CLASSIC: u16 = 1;
const POOL_TYPE_STABLE: u16 = 2;

/// SyncSwap fees are parts-per-100,000 (MAX_FEE = 1e5). ppm (parts-per-1,000,000)
/// = raw * 10.
const FEE_RAW_TO_PPM: u32 = 10;

/// Fallback fees if `getSwapFee` reverts for a pool (sane SyncSwap defaults).
const DEFAULT_CLASSIC_FEE_PPM: u32 = 3000; // 0.30%
const DEFAULT_STABLE_FEE_PPM: u32 = 100; // 0.01%

const BATCH: usize = 100;
/// Bounded multicall-batch concurrency (mirrors onchain_v2; serial batches
/// made V2 enumeration the scan bottleneck on BSC, 2026-12-15).
const BATCH_CONCURRENCY: usize = 8;

/// Discovers SyncSwap classic + stable pools by enumerating the PoolMaster.
pub struct SyncSwapDiscovery {
    /// The SyncSwap PoolMaster (global pool registry). Enumerated via
    /// `poolsLength()` + `pools(i)`.
    pub master: Address,
}

impl SyncSwapDiscovery {
    pub fn new(master: Address) -> Self {
        Self { master }
    }

    /// Default to the verified ZKsync Era PoolMaster.
    pub fn zksync() -> Self {
        Self { master: SYNCSWAP_MASTER_ZKSYNC }
    }
}

fn dust_floor(dec: u8) -> U256 {
    U256::from(10u64).pow(U256::from(dec as u32)) / U256::from(1000u64)
}

impl PoolDiscovery for SyncSwapDiscovery {
    async fn discover<P: Provider + Clone + 'static>(
        &self,
        provider: &P,
        chain: Chain,
    ) -> Result<Vec<AnyPool>, ArlandaError> {
        let master = ISyncSwapMaster::new(self.master, provider);

        // poolsLength(): retry a few times. A public RPC under load can return "0x"
        // (empty data) for a valid view call — an HTTP-200 *success* the transport
        // retry layer can't catch — which would otherwise drop the whole DEX.
        let mut count: u64 = 0;
        let mut last_err = String::new();
        for attempt in 0u64..5 {
            match master.poolsLength().call().await {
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
                "SyncSwap poolsLength on master {:?} failed after retries ({}) — RPC may be returning empty data under load",
                self.master, last_err
            )));
        }
        if count == 0 {
            return Ok(vec![]);
        }

        // Cap via SYNCSWAP_MAX_POOLS: scan only the most RECENT N pools (highest
        // master indices = newest listings). 0 = all. The blue-chip pools sit at
        // low indices, so an operator wanting only the deep markets can set this
        // low; uncapped scans the whole registry. The engine's reachability / dust
        // filters prune the rest.
        let max: u64 = std::env::var("SYNCSWAP_MAX_POOLS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        let start = if max > 0 && count > max { count - max } else { 0 };
        let n_scan = count - start;
        tracing::info!(
            "syncswap: master {:?} reports {} pools (scanning {} from index {})",
            self.master, count, n_scan, start
        );

        // 1. pool addresses (multicall batches, bounded concurrency, order
        //    preserved). try_aggregate(false): a reverting index drops only
        //    itself; a failed batch drops its indices, not fatal.
        let t_phase = std::time::Instant::now();
        let index_chunks: Vec<Vec<u64>> = (start..count)
            .collect::<Vec<_>>()
            .chunks(BATCH)
            .map(|c| c.to_vec())
            .collect();
        let n_batches = index_chunks.len();
        let provider_owned = provider.clone();
        let master_addr = self.master;
        let addr_chunks = stream::iter(index_chunks)
            .map(move |chunk| {
                let provider = provider_owned.clone();
                async move {
                    let mut mc = provider.multicall().dynamic();
                    for &j in &chunk {
                        mc = mc.add_dynamic(
                            ISyncSwapMaster::new(master_addr, &provider).pools(U256::from(j)),
                        );
                    }
                    match mc.try_aggregate(false).await {
                        Ok(results) => results
                            .into_iter()
                            .filter_map(|r| r.ok())
                            .collect::<Vec<Address>>(),
                        Err(e) => {
                            tracing::warn!(
                                "syncswap: pools() batch failed ({} indices dropped): {}",
                                chunk.len(), e
                            );
                            Vec::new()
                        }
                    }
                }
            })
            .buffered(BATCH_CONCURRENCY)
            .collect::<Vec<Vec<Address>>>()
            .await;
        let pools_addrs: Vec<Address> = addr_chunks.into_iter().flatten().collect();
        tracing::info!(
            "syncswap: phase pools: {} addrs ({} batches) in {:.2}s",
            pools_addrs.len(), n_batches, t_phase.elapsed().as_secs_f64()
        );
        if pools_addrs.is_empty() {
            return Ok(vec![]);
        }

        // 2. token0/token1/poolType/getReserves/getSwapFee per pool
        //    (multicall batches, bounded concurrency, try_aggregate(false)
        //    per pass: a pool failing any pass drops alone).
        // meta = (addr, t0, t1, pool_type, r0, r1, fee_ppm)
        type Meta = (Address, Address, Address, u16, U256, U256, u32);
        let t_phase = std::time::Instant::now();
        let chunks: Vec<Vec<Address>> =
            pools_addrs.chunks(BATCH).map(|c| c.to_vec()).collect();
        let n_batches = chunks.len();
        let provider_owned = provider.clone();
        let meta_chunks = stream::iter(chunks)
            .map(move |batch| {
                let provider = provider_owned.clone();
                async move {
                    let mut mc_t0 = provider.multicall().dynamic();
                    let mut mc_t1 = provider.multicall().dynamic();
                    let mut mc_pt = provider.multicall().dynamic();
                    let mut mc_rs = provider.multicall().dynamic();
                    for &addr in &batch {
                        mc_t0 = mc_t0.add_dynamic(ISyncSwapPool::new(addr, &provider).token0());
                        mc_t1 = mc_t1.add_dynamic(ISyncSwapPool::new(addr, &provider).token1());
                        mc_pt = mc_pt.add_dynamic(ISyncSwapPool::new(addr, &provider).poolType());
                        mc_rs = mc_rs.add_dynamic(ISyncSwapPool::new(addr, &provider).getReserves());
                    }
                    let (r_t0, r_t1, r_pt, r_rs) = futures::join!(
                        mc_t0.try_aggregate(false),
                        mc_t1.try_aggregate(false),
                        mc_pt.try_aggregate(false),
                        mc_rs.try_aggregate(false),
                    );
                    let (t0s, t1s, pts, rss) = match (r_t0, r_t1, r_pt, r_rs) {
                        (Ok(a), Ok(b), Ok(c), Ok(d)) => (a, b, c, d),
                        _ => {
                            tracing::warn!(
                                "syncswap: meta batch failed ({} pools dropped)",
                                batch.len()
                            );
                            return Vec::new();
                        }
                    };
                    // Per-pool getSwapFee (dynamic fee): zero sender + in/out
                    // tokens + empty data for the base fee. Per-pool failure
                    // falls back to the per-type default, pool kept.
                    let mut mc_fee = provider.multicall().dynamic();
                    for k in 0..batch.len() {
                        let t0 = t0s.get(k).and_then(|r| r.as_ref().ok()).copied().unwrap_or(Address::ZERO);
                        let t1 = t1s.get(k).and_then(|r| r.as_ref().ok()).copied().unwrap_or(Address::ZERO);
                        mc_fee = mc_fee.add_dynamic(ISyncSwapPool::new(batch[k], &provider).getSwapFee(
                            Address::ZERO, t0, t1, Bytes::new(),
                        ));
                    }
                    let fees: Vec<Option<u32>> = match mc_fee.try_aggregate(false).await {
                        Ok(fs) => fs.into_iter().map(|f| f.ok().map(|v| v.to::<u32>())).collect(),
                        Err(e) => {
                            tracing::warn!("syncswap: getSwapFee batch fell back to defaults: {}", e);
                            vec![None; batch.len()]
                        }
                    };
                    let mut out: Vec<Meta> = Vec::new();
                    for k in 0..batch.len() {
                        let (Some(t0), Some(t1), Some(pt), Some(rs)) = (
                            t0s.get(k).and_then(|r| r.as_ref().ok()).copied(),
                            t1s.get(k).and_then(|r| r.as_ref().ok()).copied(),
                            pts.get(k).and_then(|r| r.as_ref().ok()).copied(),
                            rss.get(k).and_then(|r| r.as_ref().ok()),
                        ) else {
                            continue;
                        };
                        let fee_ppm = match fees.get(k).copied().flatten() {
                            Some(f) if f > 0 => f * FEE_RAW_TO_PPM,
                            _ if pt == POOL_TYPE_STABLE => DEFAULT_STABLE_FEE_PPM,
                            _ => DEFAULT_CLASSIC_FEE_PPM,
                        };
                        out.push((batch[k], t0, t1, pt, rs.reserve0, rs.reserve1, fee_ppm));
                    }
                    out
                }
            })
            .buffered(BATCH_CONCURRENCY)
            .collect::<Vec<Vec<Meta>>>()
            .await;
        let metas: Vec<Meta> = meta_chunks.into_iter().flatten().collect();
        tracing::info!(
            "syncswap: phase meta: {} pools ({} batches) in {:.2}s",
            metas.len(), n_batches, t_phase.elapsed().as_secs_f64()
        );

        // 3. decimals for unique tokens (multicall batches, bounded
        //    concurrency, try_aggregate(false): a token without decimals()
        //    drops only itself — no per-token fallback). A wrong default
        //    would misprice non-18-dec tokens (6-dec USDC.e/USDT) by orders
        //    of magnitude, so a failed decimals() drops the pools using it.
        let t_phase = std::time::Instant::now();
        let mut unique: Vec<Address> = metas.iter().flat_map(|m| [m.1, m.2]).collect();
        unique.sort_unstable();
        unique.dedup();
        let n_unique = unique.len();
        let chunks: Vec<Vec<Address>> =
            unique.chunks(BATCH).map(|c| c.to_vec()).collect();
        let n_batches = chunks.len();
        let provider_owned = provider.clone();
        let dec_chunks = stream::iter(chunks)
            .map(move |chunk| {
                let provider = provider_owned.clone();
                async move {
                    for attempt in 0..2 {
                        let mut mc = provider.multicall().dynamic();
                        for &t in &chunk {
                            mc = mc.add_dynamic(IERC20DecSS::new(t, &provider).decimals());
                        }
                        match mc.try_aggregate(false).await {
                            Ok(results) => {
                                return chunk
                                    .into_iter()
                                    .zip(results)
                                    .filter_map(|(t, r)| r.ok().map(|d| (t, d)))
                                    .collect::<Vec<(Address, u8)>>();
                            }
                            Err(e) => {
                                if attempt == 1 {
                                    tracing::warn!(
                                        "syncswap: decimals batch failed after retry ({} tokens unknown): {}",
                                        chunk.len(), e
                                    );
                                }
                            }
                        }
                    }
                    Vec::new()
                }
            })
            .buffered(BATCH_CONCURRENCY)
            .collect::<Vec<Vec<(Address, u8)>>>()
            .await;
        let decimals: HashMap<Address, u8> =
            dec_chunks.into_iter().flatten().collect();
        tracing::info!(
            "syncswap: phase decimals: {} unique tokens ({} resolved, {} batches) in {:.2}s",
            n_unique, decimals.len(), n_batches, t_phase.elapsed().as_secs_f64()
        );

        // 4. build pools, dropping dust + decimals-failed + unknown pool types.
        let mut out = Vec::new();
        let mut kept_classic = 0usize;
        let mut kept_stable = 0usize;
        let mut dropped_dust = 0usize;
        let mut dropped_other = 0usize;
        for (addr, t0, t1, pool_type, r0, r1, fee_ppm) in metas {
            let (Some(&d0), Some(&d1)) = (decimals.get(&t0), decimals.get(&t1)) else {
                dropped_other += 1;
                continue;
            };
            if r0 < dust_floor(d0) || r1 < dust_floor(d1) {
                dropped_dust += 1;
                continue;
            }
            match pool_type {
                POOL_TYPE_CLASSIC => {
                    // xy=k constant product. Reserves filled here (SyncSwap's
                    // getReserves is a 2-tuple the V2 refresh decoder can't read).
                    out.push(AnyPool::UniswapV2(UniswapV2Pool::new(
                        chain, addr, t0, t1, d0, d1, r0, r1,
                    )));
                    kept_classic += 1;
                }
                POOL_TYPE_STABLE => {
                    // Solidly x³y+y³x. Carry the read fee exactly.
                    out.push(AnyPool::VelodromeV2Stable(VelodromeV2StablePool::new(
                        chain, addr, t0, t1, d0, d1, r0, r1, fee_ppm,
                    )));
                    kept_stable += 1;
                }
                other => {
                    tracing::debug!("syncswap: skipping pool {:?} with unknown poolType {}", addr, other);
                    dropped_other += 1;
                }
            }
        }
        tracing::info!(
            "syncswap: kept {} classic + {} stable pools (dropped {} dust, {} other) of {} scanned",
            kept_classic, kept_stable, dropped_dust, dropped_other, n_scan
        );
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn master_const_matches_checksum() {
        // The verified ZKsync Era PoolMaster, parsed from its checksummed string,
        // must equal the byte-literal const (guards typos in the byte array).
        let parsed: Address = "0xbB05918E9B4bA9Fe2c8384d223f0844867909Ffb"
            .parse()
            .unwrap();
        assert_eq!(SYNCSWAP_MASTER_ZKSYNC, parsed);
    }

    #[test]
    fn zksync_uses_canonical_master() {
        assert_eq!(SyncSwapDiscovery::zksync().master, SYNCSWAP_MASTER_ZKSYNC);
    }

    #[test]
    fn fee_conversion_units() {
        // SyncSwap raw fee is per-100,000; ppm = raw * 10.
        // classic 250 -> 2500 ppm (0.25%), stable 10 -> 100 ppm (0.01%).
        assert_eq!(250u32 * FEE_RAW_TO_PPM, 2500);
        assert_eq!(10u32 * FEE_RAW_TO_PPM, 100);
    }

    #[test]
    fn dust_floor_scales_with_decimals() {
        // 0.001 of one whole token.
        assert_eq!(dust_floor(18), U256::from(10u64).pow(U256::from(15u32)));
        assert_eq!(dust_floor(6), U256::from(1000u64));
    }
}
