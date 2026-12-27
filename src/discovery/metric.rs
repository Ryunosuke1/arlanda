//! Metric propAMM discovery.
//!
//! Two modes, both ending in on-chain verification (the API is a ranking /
//! health filter, never a trust root):
//!
//! - **Metadata API chains** (Ethereum 1, BSC 56, Robinhood 4663, Base
//!   8453 — the public `GET /public/v1/evm/{chain_id}/metadata` endpoint,
//!   no key): pools sorted by 24h volume, kept only when
//!   `priceProviderStatus == "healthy"`, `pauseLevel == 0`, not dormant,
//!   and the reported factory/quoter match the wired deployment. Measured
//!   2026-12-27: totals 99/159/99/42, healthy+unpaused 82/134/66/35.
//!   Bid/ask/route API endpoints require a Trading API key and are NOT
//!   used — quoting is on-chain (see pools::metric).
//! - **Factory enumeration chains** (Arbitrum/Polygon/Avalanche/HyperEVM/
//!   Monad/XLayer/Elysium — SDK v1 deployment exists but the metadata API
//!   returns 404): `nextPoolIdx` + `idxToPool` multicall. Measured pool
//!   counts 2026-12-27: 50/19/8/15/12/3/25.
//!
//! Every candidate is verified on-chain: `getImmutables()` token pair must
//! match (API mode) and pools carrying the swap-allowlist extension are
//! skipped (sender-gated execution). Initial state is loaded with
//! `MetricPool::refresh_many`; pools whose oracle word is stale at
//! discovery stay in the set marked stale and re-enter on a later refresh.

use alloy::primitives::Address;
use alloy::providers::Provider;
use alloy::sol;
use serde::Deserialize;
use std::collections::HashMap;

use crate::engine::Chain;
use crate::errors::ArlandaError;
use crate::pool::AnyPool;
use crate::pools::metric::{
    IMetricDataProvider, IMetricPool, IMetricPoolFactory, MetricPool,
    METRIC_SWAP_ALLOWLIST_EXTENSION,
};
use super::PoolDiscovery;

sol! {
    #[sol(rpc)]
    interface IERC20DecMetric {
        function decimals() external view returns (uint8);
    }
}

/// Cap on API-mode pools per chain (volume-sorted; refresh cost is one
/// multicall triple per 16 pools).
const METRIC_API_MAX_POOLS: usize = 200;
/// Cap on factory-enumeration pools (BSC's 1,825 factory pools are served
/// by the API mode instead; this bounds a surprise registry growth).
const METRIC_FACTORY_MAX_POOLS: u64 = 512;

pub struct MetricDiscovery {
    pub factory: Address,
    pub quoter: Address,
    pub router: Address,
    pub data_provider: Address,
    /// Some(chain_id) → metadata API mode; None → factory enumeration.
    pub api_chain_id: Option<u64>,
}

impl MetricDiscovery {
    pub fn new(
        factory: Address,
        quoter: Address,
        router: Address,
        data_provider: Address,
        api_chain_id: Option<u64>,
    ) -> Self {
        Self { factory, quoter, router, data_provider, api_chain_id }
    }
}

#[derive(Debug, Deserialize)]
struct MetadataResponse {
    data: Vec<MetadataPool>,
    total: u64,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct MetadataPool {
    pool_address: Address,
    token0: Address,
    token1: Address,
    token0_decimals: u8,
    token1_decimals: u8,
    price_provider_status: Option<String>,
    pause_level: Option<u8>,
    dormant: Option<bool>,
    pool_factory_address: Option<Address>,
    quoter_address: Option<Address>,
}

struct Candidate {
    pool: Address,
    token0: Option<Address>,
    token1: Option<Address>,
    decimals: Option<(u8, u8)>,
}

impl MetricDiscovery {
    async fn api_candidates(&self, chain_id: u64) -> Result<Vec<Candidate>, ArlandaError> {
        let url = format!(
            "https://api.metric.xyz/public/v1/evm/{chain_id}/metadata?count=500&sortBy=volume"
        );
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(30))
            .build()
            .map_err(|e| ArlandaError::RpcError(format!("Metric API client: {e}")))?;
        let resp: MetadataResponse = client
            .get(&url)
            .send()
            .await
            .map_err(|e| ArlandaError::RpcError(format!("Metric metadata API: {e}")))?
            .error_for_status()
            .map_err(|e| ArlandaError::RpcError(format!("Metric metadata API: {e}")))?
            .json()
            .await
            .map_err(|e| ArlandaError::RpcError(format!("Metric metadata API decode: {e}")))?;
        tracing::info!(
            "metric: metadata chain {chain_id} total {} returned {}",
            resp.total,
            resp.data.len()
        );
        let mut out = Vec::new();
        for p in resp.data {
            if p.price_provider_status.as_deref() != Some("healthy")
                || p.pause_level != Some(0)
                || p.dormant == Some(true)
            {
                continue;
            }
            if p.pool_factory_address.is_some_and(|f| f != self.factory)
                || p.quoter_address.is_some_and(|q| q != self.quoter)
            {
                continue;
            }
            out.push(Candidate {
                pool: p.pool_address,
                token0: Some(p.token0),
                token1: Some(p.token1),
                decimals: Some((p.token0_decimals, p.token1_decimals)),
            });
            if out.len() >= METRIC_API_MAX_POOLS {
                break;
            }
        }
        Ok(out)
    }

    async fn factory_candidates<P: Provider + Clone + 'static>(
        &self,
        provider: &P,
    ) -> Result<Vec<Candidate>, ArlandaError> {
        let factory = IMetricPoolFactory::new(self.factory, provider);
        let next = factory
            .nextPoolIdx()
            .call()
            .await
            .map_err(|e| ArlandaError::RpcError(format!("Metric nextPoolIdx: {e}")))?;
        let count: u64 = next.try_into().unwrap_or(u64::MAX).min(METRIC_FACTORY_MAX_POOLS);
        let mut out = Vec::with_capacity(count as usize);
        const CHUNK: u64 = 128;
        let mut start = 0u64;
        while start < count {
            let end = (start + CHUNK).min(count);
            let mut mc = provider.multicall().dynamic();
            for idx in start..end {
                mc = mc.add_dynamic(factory.idxToPool(alloy::primitives::U256::from(idx)));
            }
            let results = mc
                .try_aggregate(false)
                .await
                .map_err(|e| ArlandaError::RpcError(format!("Metric idxToPool multicall: {e}")))?;
            for r in results {
                if let Ok(pool) = r {
                    if pool != Address::ZERO {
                        out.push(Candidate { pool, token0: None, token1: None, decimals: None });
                    }
                }
            }
            start = end;
        }
        tracing::info!("metric: factory {:?} nextPoolIdx {next} -> {} candidates", self.factory, out.len());
        Ok(out)
    }
}

impl PoolDiscovery for MetricDiscovery {
    async fn discover<P: Provider + Clone + 'static>(
        &self,
        provider: &P,
        chain: Chain,
    ) -> Result<Vec<AnyPool>, ArlandaError> {
        let candidates = match self.api_chain_id {
            Some(chain_id) => self.api_candidates(chain_id).await?,
            None => self.factory_candidates(provider).await?,
        };
        if candidates.is_empty() {
            return Ok(Vec::new());
        }
        // On-chain verification: immutables per candidate (multicall).
        let mut immutables: Vec<Option<IMetricPool::PoolImmutables>> =
            Vec::with_capacity(candidates.len());
        const CHUNK: usize = 64;
        for chunk in candidates.chunks(CHUNK) {
            let mut mc = provider.multicall().dynamic();
            for c in chunk {
                mc = mc.add_dynamic(IMetricPool::new(c.pool, provider).getImmutables());
            }
            match mc.try_aggregate(false).await {
                Ok(results) => {
                    for r in results {
                        immutables.push(r.ok());
                    }
                }
                Err(_) => immutables.extend(chunk.iter().map(|_| None)),
            }
        }
        // Decimals for factory-mode candidates (API mode carries them).
        let mut decimals: HashMap<Address, u8> = HashMap::new();
        {
            let mut tokens: Vec<Address> = Vec::new();
            for (c, imm) in candidates.iter().zip(immutables.iter()) {
                if c.decimals.is_none() {
                    if let Some(imm) = imm {
                        tokens.push(imm.token0);
                        tokens.push(imm.token1);
                    }
                }
            }
            tokens.sort_unstable();
            tokens.dedup();
            for chunk in tokens.chunks(CHUNK) {
                let mut mc = provider.multicall().dynamic();
                for t in chunk {
                    mc = mc.add_dynamic(IERC20DecMetric::new(*t, provider).decimals());
                }
                if let Ok(results) = mc.try_aggregate(false).await {
                    for (t, r) in chunk.iter().zip(results) {
                        if let Ok(d) = r {
                            decimals.insert(*t, d);
                        }
                    }
                }
            }
        }
        // Resolve price providers for rotatable pools (immutable == 0).
        let mut providers: HashMap<Address, Address> = HashMap::new();
        {
            let need: Vec<Address> = candidates
                .iter()
                .zip(immutables.iter())
                .filter(|(_, imm)| {
                    imm.as_ref().is_some_and(|i| i.immutablePriceProvider == Address::ZERO)
                })
                .map(|(c, _)| c.pool)
                .collect();
            for chunk in need.chunks(CHUNK) {
                let mut mc = provider.multicall().dynamic();
                for pool in chunk {
                    mc = mc.add_dynamic(
                        IMetricDataProvider::new(self.data_provider, provider).priceProvider(*pool),
                    );
                }
                if let Ok(results) = mc.try_aggregate(false).await {
                    for (pool, r) in chunk.iter().zip(results) {
                        if let Ok(pp) = r {
                            providers.insert(*pool, pp);
                        }
                    }
                }
            }
        }

        let mut pools: Vec<MetricPool> = Vec::new();
        let mut dropped = 0usize;
        for (c, imm) in candidates.iter().zip(immutables.iter()) {
            let Some(imm) = imm else {
                dropped += 1;
                continue;
            };
            if imm.factory != self.factory
                || c.token0.is_some_and(|t| t != imm.token0)
                || c.token1.is_some_and(|t| t != imm.token1)
                || imm.token0 == imm.token1
            {
                dropped += 1;
                continue;
            }
            let extensions = [
                imm.extension1, imm.extension2, imm.extension3, imm.extension4,
                imm.extension5, imm.extension6, imm.extension7,
            ];
            if extensions.contains(&METRIC_SWAP_ALLOWLIST_EXTENSION) {
                dropped += 1;
                continue;
            }
            let (d0, d1) = match c.decimals {
                Some(d) => d,
                None => match (decimals.get(&imm.token0), decimals.get(&imm.token1)) {
                    (Some(&a), Some(&b)) => (a, b),
                    _ => {
                        dropped += 1;
                        continue;
                    }
                },
            };
            let price_provider = if imm.immutablePriceProvider != Address::ZERO {
                imm.immutablePriceProvider
            } else {
                match providers.get(&c.pool) {
                    Some(&pp) if pp != Address::ZERO => pp,
                    _ => {
                        dropped += 1;
                        continue;
                    }
                }
            };
            let lowest: i16 = imm.lowestBin.try_into().unwrap_or(-128);
            let highest: i16 = imm.highestBin.try_into().unwrap_or(127);
            if highest < lowest || (highest as i32 - lowest as i32) > 512 {
                dropped += 1;
                continue;
            }
            pools.push(MetricPool::new(
                chain,
                c.pool,
                imm.token0,
                imm.token1,
                d0,
                d1,
                lowest,
                highest,
                price_provider,
                self.quoter,
                self.router,
                self.data_provider,
            ));
        }
        if dropped > 0 {
            tracing::warn!("metric: dropped {dropped} candidate(s) at on-chain verification");
        }
        // Initial state load; stale-oracle pools remain, marked stale.
        {
            let mut refs: Vec<&mut MetricPool> = pools.iter_mut().collect();
            let _ = MetricPool::refresh_many(provider, refs.as_mut_slice()).await;
        }
        let live = pools.iter().filter(|p| !p.stale).count();
        tracing::info!("metric: {} pools verified, {live} live at discovery", pools.len());
        Ok(pools.into_iter().map(AnyPool::Metric).collect())
    }
}
