//! Pool implementations.

pub use crate::pool::{DexType, Pool, PoolMetadata, PoolType, QuoteResponse};
pub use crate::errors::ArlandaError;

pub mod curve;
pub mod identity;
pub mod uniswap_v2;
pub mod uniswap_v3;
pub mod uniswap_v4;
pub mod aave;
pub mod sky;
pub mod velodrome_v1_volatile;
pub mod velodrome_v1_stable;
pub mod velodrome_v2_volatile;
pub mod velodrome_v2_stable;
pub mod velodrome_slipstream;
pub mod klayswap;
pub mod balancer;
pub mod liquidation;
pub mod iziswap;
pub mod maverick;
pub mod liquidity_book;
pub mod fluid;
pub mod pancake_infinity;
pub mod linear;
pub mod algebra;
pub mod metric;

pub use curve::CurvePool;
pub use identity::IdentityPool;
pub use uniswap_v2::UniswapV2Pool;
pub use uniswap_v3::UniswapV3Pool;
pub use uniswap_v4::UniswapV4Pool;
pub use aave::AavePool;
pub use sky::SkyPool;
pub use velodrome_v1_volatile::VelodromeV1VolatilePool;
pub use velodrome_v1_stable::VelodromeV1StablePool;
pub use velodrome_v2_volatile::VelodromeV2VolatilePool;
pub use velodrome_v2_stable::VelodromeV2StablePool;
pub use velodrome_slipstream::VelodromeSlipstreamPool;
pub use klayswap::KlaySwapPool;
pub use balancer::BalancerPool;
pub use liquidation::{LiquidationPool, LiquidationProtocol};
pub use iziswap::IziSwapPool;
pub use maverick::MaverickPool;
pub use liquidity_book::LiquidityBookPool;
pub use fluid::FluidPool;
pub use pancake_infinity::PancakeInfinityPool;
pub use linear::{LinearPool, LinearKind, LinearRateSource, StakeMode};
pub use algebra::{AlgebraPool, AlgebraVariant};
pub use metric::MetricPool;

use alloy::primitives::{Address, U256};
use alloy::providers::Provider;
use std::future::Future;

/// Batched reserve refresh shared by the Velodrome/Solidly pool families.
///
/// The old per-family loops ran 32-pool multicalls strictly sequentially:
/// Sonic's Shadow+Equalizer alone are ~20.7k Solidly pools (18,429 +
/// 2,273, measured 2026-12-22), i.e. ~650 sequential multicalls per refresh
/// against a 30s enumerator timeout — a guaranteed timeout at any RPC
/// latency above ~45ms/call, and one failed batch aborted the whole family.
/// This runs 256-pool multicalls 16-wide (Sonic: ~81 batches, ~6 waves;
/// mirrors the UniswapV2 concurrent refresh, scaled for 20k+ pool venues)
/// and returns `None` per pool in a failed batch so the caller marks just
/// those stale instead of aborting the refresh.
pub(crate) async fn batched_reserves<P, F, Fut>(
    provider: &P,
    ids: &[Address],
    fetch: F,
) -> Vec<Option<(U256, U256)>>
where
    P: Provider + Clone,
    F: Fn(P, Vec<Address>) -> Fut,
    Fut: Future<Output = Result<Vec<(U256, U256)>, ArlandaError>>,
{
    use futures::stream::{self, StreamExt};
    const BATCH: usize = 256;
    const CONCURRENCY: usize = 16;
    let batches: Vec<(usize, Vec<Address>)> = ids
        .chunks(BATCH)
        .enumerate()
        .map(|(i, c)| (i * BATCH, c.to_vec()))
        .collect();
    let results = stream::iter(batches)
        .map(|(start, batch_ids)| {
            let provider = provider.clone();
            let fut = fetch(provider, batch_ids);
            async move { (start, fut.await) }
        })
        .buffer_unordered(CONCURRENCY)
        .collect::<Vec<_>>()
        .await;
    let mut out: Vec<Option<(U256, U256)>> = vec![None; ids.len()];
    let mut failed = 0usize;
    for (start, res) in results {
        match res {
            Ok(reserves) => {
                for (k, r) in reserves.into_iter().enumerate() {
                    out[start + k] = Some(r);
                }
            }
            Err(_) => failed += BATCH.min(ids.len() - start),
        }
    }
    if failed > 0 {
        tracing::warn!("batched reserve refresh: {failed} pool(s) in failed batches (marked stale)");
    }
    out
}
