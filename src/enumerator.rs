//! Pool enumerator and batch RPC logic with endpoint failover.

use alloy::primitives::Address;
use alloy::providers::Provider;
use std::time::Duration;
use tokio::time::timeout;
use crate::errors::ArlandaError;
use crate::pool::AnyPool;
use crate::pools::{UniswapV2Pool, CurvePool, IdentityPool};

/// Per-family refresh timeout. `REFRESH_TIMEOUT_SECS` raises the floor (never
/// lowers it) — useful against a lazily-fetched fork where the first refresh of
/// each pool is a slow upstream round trip.
fn refresh_timeout(default_secs: u64) -> Duration {
    let floor = std::env::var("REFRESH_TIMEOUT_SECS").ok()
        .and_then(|s| s.parse::<u64>().ok())
        .map(|e| e.max(default_secs))
        .unwrap_or(default_secs);
    Duration::from_secs(floor)
}

/// PoolEnumerator manages pool state refresh with configurable RPC transport.
pub struct PoolEnumerator<P: Provider> {
    pub provider: P,
}

impl<P: Provider + Clone + 'static> PoolEnumerator<P> {
    pub fn new(provider: P) -> Self {
        Self { provider }
    }

    pub async fn refresh_pools(&self, pools: &mut [AnyPool]) -> Result<(), ArlandaError> {
        let mut uniswap_v2 = Vec::new();
        let mut uniswap_v3 = Vec::new();
        let mut curve = Vec::new();
        let mut identity = Vec::new();
        let mut aave = Vec::new();
        let mut sky = Vec::new();
        let mut velo_v1_v = Vec::new();
        let mut velo_v1_s = Vec::new();
        let mut velo_v2_v = Vec::new();
        let mut velo_v2_s = Vec::new();
        let mut velo_slip = Vec::new();
        let mut uniswap_v4 = Vec::new();
        let mut klayswap = Vec::new();
        let mut balancer = Vec::new();
        let mut iziswap = Vec::new();
        let mut maverick = Vec::new();
        let mut liquidity_book = Vec::new();
        let mut fluid = Vec::new();
        let mut infinity = Vec::new();
        let mut linear = Vec::new();
        let mut algebra = Vec::new();
        let mut metric = Vec::new();

        for pool in pools.iter_mut() {
            match pool {
                AnyPool::UniswapV2(p) => uniswap_v2.push(p),
                AnyPool::UniswapV3(p) => uniswap_v3.push(p),
                AnyPool::UniswapV4(p) => uniswap_v4.push(p),
                AnyPool::Curve(p) => curve.push(p),
                AnyPool::Identity(p) => identity.push(p),
                AnyPool::Aave(p) => aave.push(p),
                AnyPool::Sky(p) => sky.push(p),
                AnyPool::VelodromeV1Volatile(p) => velo_v1_v.push(p),
                AnyPool::VelodromeV1Stable(p) => velo_v1_s.push(p),
                AnyPool::VelodromeV2Volatile(p) => velo_v2_v.push(p),
                AnyPool::VelodromeV2Stable(p) => velo_v2_s.push(p),
                AnyPool::VelodromeSlipstream(p) => velo_slip.push(p),
                AnyPool::KlaySwap(p) => klayswap.push(p),
                AnyPool::Balancer(p) => balancer.push(p),
                // Liquidation legs carry rate/cap supplied by their discovery (from
                // the latest oracle + position read) — nothing to batch-refresh here.
                AnyPool::Liquidation(_) => {}
                AnyPool::IziSwap(p) => iziswap.push(p),
                AnyPool::Maverick(p) => maverick.push(p),
                AnyPool::LiquidityBook(p) => liquidity_book.push(p),
                AnyPool::Fluid(p) => fluid.push(p),
                AnyPool::PancakeInfinity(p) => infinity.push(p),
                AnyPool::Linear(p) => linear.push(p),
                AnyPool::Algebra(p) => algebra.push(p),
                AnyPool::Metric(p) => metric.push(p),
                // Cosmos pools are refreshed wholesale by LCD discovery, not via
                // the on-chain batch-refresh path here.
                AnyPool::Cosmos(_) => {}
                // Solana pools are refreshed wholesale by discovery (API +
                // account reads), not via the EVM batch-refresh path.
                AnyPool::Solana(_) => {}
            }
        }

        // V4 + KLAYswap pools: refresh each individually (no batch path),
        // best-effort and concurrent via getCurrentPool/StateView. Wrapped in a
        // timeout so a chain with thousands of V4 pools (e.g. ~2.5k on Optimism)
        // can't hang the whole tick on the cold refresh — pools not reached keep
        // their last state (the CL-liquidity filter + Quoter still gate them).
        // FOLLOW-UP: batch these StateView reads via extsload (one call for many
        // pools) like the revm prefetch, instead of 2 sequential reads per pool.
        if !uniswap_v4.is_empty() {
            // Fast path: one extsload(bytes32[]) batch reads slot0+liquidity for
            // many pools at once. The PoolManager is per-chain (all V4 pools in a
            // run share the chain). Falls back to per-pool StateView reads if the
            // batch errors (e.g. chain without extsload). Timeout-bounded either way.
            let pm = crate::constants::uniswap_v4_pool_manager(uniswap_v4[0].chain);
            let batched = timeout(
                refresh_timeout(60),
                crate::pools::UniswapV4Pool::refresh_many_extsload(&self.provider, pm, uniswap_v4.as_mut_slice()),
            ).await;
            let ok = matches!(batched, Ok(Ok(())));
            if !ok {
                tracing::warn!("V4 extsload batch refresh failed/timed out — per-pool fallback");
                use futures::stream::{self, StreamExt};
                let provider = self.provider.clone();
                let conc: usize = std::env::var("V4_REFRESH_CONCURRENCY").ok()
                    .and_then(|s| s.parse().ok()).filter(|&n| n > 0).unwrap_or(24);
                let fut = stream::iter(uniswap_v4.iter_mut())
                    .for_each_concurrent(conc, |p| {
                        let provider = provider.clone();
                        async move { let _ = p.refresh(&provider).await; }
                    });
                let _ = timeout(refresh_timeout(60), fut).await;
            }
        }
        if !klayswap.is_empty() {
            use futures::stream::{self, StreamExt};
            let provider = self.provider.clone();
            stream::iter(klayswap.iter_mut())
                .for_each_concurrent(16, |p| {
                    let provider = provider.clone();
                    async move {
                        // On refresh failure, flag stale so quote_swap rejects it
                        // rather than pricing off last-known (now stale) reserves.
                        if p.refresh(&provider).await.is_err() {
                            p.stale = true;
                        }
                    }
                })
                .await;
        }
        if !balancer.is_empty() {
            use futures::stream::{self, StreamExt};
            let provider = self.provider.clone();
            stream::iter(balancer.iter_mut())
                .for_each_concurrent(16, |p| {
                    let provider = provider.clone();
                    async move {
                        // refresh() already flags the pool stale on failure.
                        let _ = p.refresh(&provider).await;
                    }
                })
                .await;
        }

        if !uniswap_v2.is_empty() {
            timeout(refresh_timeout(45), UniswapV2Pool::refresh_many(&self.provider, uniswap_v2.as_mut_slice()))
                .await
                .map_err(|_| ArlandaError::RpcError("RPC timeout during UniswapV2 pool refresh".to_string()))??;
        }
        if !uniswap_v3.is_empty() {
            timeout(refresh_timeout(120), crate::pools::UniswapV3Pool::refresh_many(&self.provider, uniswap_v3.as_mut_slice()))
                .await
                .map_err(|_| ArlandaError::RpcError("RPC timeout during UniswapV3 pool refresh".to_string()))??;
        }
        if !curve.is_empty() {
            timeout(refresh_timeout(60), CurvePool::refresh_many(&self.provider, curve.as_mut_slice()))
                .await
                .map_err(|_| ArlandaError::RpcError("RPC timeout during Curve pool refresh".to_string()))??;
        }
        if !identity.is_empty() {
            timeout(refresh_timeout(10), IdentityPool::refresh_many(&self.provider, identity.as_mut_slice()))
                .await
                .map_err(|_| ArlandaError::RpcError("RPC timeout during Identity pool refresh".to_string()))??;
        }
        if !aave.is_empty() {
            timeout(refresh_timeout(10), crate::pools::AavePool::refresh_many(&self.provider, aave.as_mut_slice()))
                .await
                .map_err(|_| ArlandaError::RpcError("RPC timeout during Aave pool refresh".to_string()))??;
        }
        if !sky.is_empty() {
            timeout(refresh_timeout(10), crate::pools::SkyPool::refresh_many(&self.provider, sky.as_mut_slice()))
                .await
                .map_err(|_| ArlandaError::RpcError("RPC timeout during Sky pool refresh".to_string()))??;
        }

        // Velodrome refresh many calls
        if !velo_v1_v.is_empty() {
            timeout(refresh_timeout(30), crate::pools::VelodromeV1VolatilePool::refresh_many(&self.provider, velo_v1_v.as_mut_slice()))
                .await
                .map_err(|_| ArlandaError::RpcError("RPC timeout during VelodromeV1Volatile refresh".to_string()))??;
        }
        if !velo_v1_s.is_empty() {
            timeout(refresh_timeout(30), crate::pools::VelodromeV1StablePool::refresh_many(&self.provider, velo_v1_s.as_mut_slice()))
                .await
                .map_err(|_| ArlandaError::RpcError("RPC timeout during VelodromeV1Stable refresh".to_string()))??;
        }
        if !velo_v2_v.is_empty() {
            timeout(refresh_timeout(30), crate::pools::VelodromeV2VolatilePool::refresh_many(&self.provider, velo_v2_v.as_mut_slice()))
                .await
                .map_err(|_| ArlandaError::RpcError("RPC timeout during VelodromeV2Volatile refresh".to_string()))??;
        }
        if !velo_v2_s.is_empty() {
            timeout(refresh_timeout(30), crate::pools::VelodromeV2StablePool::refresh_many(&self.provider, velo_v2_s.as_mut_slice()))
                .await
                .map_err(|_| ArlandaError::RpcError("RPC timeout during VelodromeV2Stable refresh".to_string()))??;
        }
        if !velo_slip.is_empty() {
            timeout(refresh_timeout(30), crate::pools::VelodromeSlipstreamPool::refresh_many(&self.provider, velo_slip.as_mut_slice()))
                .await
                .map_err(|_| ArlandaError::RpcError("RPC timeout during VelodromeSlipstream refresh".to_string()))??;
        }

        // iZiSwap + Maverick (ZKsync custom CL). Their refresh_many is tolerant
        // (per-pool errors → stale, never Err), and these are optional venues, so a
        // batch timeout is non-fatal: keep last state rather than abort the tick.
        if !iziswap.is_empty()
            && timeout(refresh_timeout(60), crate::pools::IziSwapPool::refresh_many(&self.provider, iziswap.as_mut_slice())).await.is_err() {
                tracing::warn!("iZiSwap pool refresh timed out — keeping last state");
            }
        if !maverick.is_empty()
            && timeout(refresh_timeout(60), crate::pools::MaverickPool::refresh_many(&self.provider, maverick.as_mut_slice())).await.is_err() {
                tracing::warn!("Maverick pool refresh timed out — keeping last state");
            }
        // Liquidity Book bin-window refresh (multicall batches, tolerant
        // per-pool). Non-fatal on timeout like iZiSwap/Maverick.
        if !liquidity_book.is_empty()
            && timeout(refresh_timeout(60), crate::pools::LiquidityBookPool::refresh_many(&self.provider, liquidity_book.as_mut_slice())).await.is_err() {
                tracing::warn!("LiquidityBook pool refresh timed out — keeping last state");
            }
        // Fluid (one resolver call refreshes the venue) + Pancake Infinity
        // (slot0/liquidity multicalls) — tolerant, non-fatal like Maverick.
        if !fluid.is_empty()
            && timeout(refresh_timeout(60), crate::pools::FluidPool::refresh_many(&self.provider, fluid.as_mut_slice())).await.is_err() {
                tracing::warn!("Fluid pool refresh timed out — keeping last state");
            }
        if !infinity.is_empty()
            && timeout(refresh_timeout(60), crate::pools::PancakeInfinityPool::refresh_many(&self.provider, infinity.as_mut_slice())).await.is_err() {
                tracing::warn!("Pancake Infinity pool refresh timed out — keeping last state");
            }
        // Algebra CL (globalState + liquidity multicalls, grouped by
        // variant inside refresh_many) — tolerant, non-fatal like Fluid.
        if !algebra.is_empty()
            && timeout(refresh_timeout(60), crate::pools::AlgebraPool::refresh_many(&self.provider, algebra.as_mut_slice())).await.is_err() {
                tracing::warn!("Algebra pool refresh timed out — keeping last state");
            }
        // Metric propAMM (slot0 + binStates + provider quote multicalls;
        // stale-oracle pools are marked stale inside refresh_many).
        // Non-fatal on timeout like Fluid/Algebra.
        if !metric.is_empty()
            && timeout(refresh_timeout(60), crate::pools::MetricPool::refresh_many(&self.provider, metric.as_mut_slice())).await.is_err() {
                tracing::warn!("Metric pool refresh timed out — keeping last state");
            }
        // Linear mint/redeem legs: rate + cap refresh (4626 previews,
        // wrapper rate views, PSM pocket/buf, aToken liquidity/supply cap).
        // Per-pool failures mark stale inside refresh_many; a batch timeout
        // is non-fatal (legs keep last state / stay stale if never refreshed).
        if !linear.is_empty()
            && timeout(refresh_timeout(30), crate::pools::LinearPool::refresh_many(&self.provider, linear.as_mut_slice())).await.is_err() {
                tracing::warn!("Linear pool refresh timed out — keeping last state");
            }

        Ok(())
    }

    pub async fn discover_uniswap_v2(&self, _factory: Address, _pairs: Vec<(Address, Address)>) -> Result<Vec<UniswapV2Pool>, ArlandaError> {
        Ok(vec![])
    }

    pub async fn discover_curve(&self, _registry: Address) -> Result<Vec<CurvePool>, ArlandaError> {
        Ok(vec![])
    }
}
