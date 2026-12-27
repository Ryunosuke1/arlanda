use std::collections::HashSet;
use alloy::providers::Provider;
use crate::errors::ArlandaError;
use crate::engine::Chain;
use crate::pool::AnyPool;
use crate::constants::default_ethereum_token_set;

pub mod uniswap_v2;
pub mod uniswap_v3;
pub mod uniswap_v4;
pub mod identity;
pub mod curve;
pub mod aave;
pub mod sky;
pub mod velodrome_slipstream;
pub mod velodrome_v2;
pub mod velodrome_v2_messari;
pub mod onchain_v2;
pub mod onchain_v3;
pub mod onchain_v4;
pub mod onchain_solidly;
pub mod syncswap;
pub mod izumi;
pub mod maverick;
pub mod liquidity_book;
pub mod klayswap;
pub mod balancer;
pub mod messari_v3;
pub mod geckoterminal_v3;
pub mod geckoterminal_v4;
pub mod curve_factory;
pub mod aave_liquidation;
pub mod morpho_liquidation;
pub mod comet_liquidation;
pub mod venus_liquidation;
pub mod fluid;
pub mod pancake_infinity;
pub mod onchain_slipstream;
pub mod algebra;
pub mod metric;

#[derive(Debug, Clone)]
pub struct DiscoveryConfig {
    pub allowed_tokens: Option<HashSet<crate::token_id::TokenId>>,
}

impl DiscoveryConfig {
    pub fn unfiltered() -> Self {
        Self {
            allowed_tokens: None,
        }
    }
}

impl Default for DiscoveryConfig {
    fn default() -> Self {
        Self {
            allowed_tokens: Some(default_ethereum_token_set()),
        }
    }
}

pub enum AnyDiscovery {
    UniswapV2(uniswap_v2::UniswapV2Discovery),
    UniswapV3(uniswap_v3::UniswapV3Discovery),
    UniswapV4(uniswap_v4::UniswapV4Discovery),
    Curve(curve::CurveDiscovery),
    Aave(aave::AaveDiscovery),
    Sky(sky::SkyDiscovery),
    Velodrome(velodrome_v2::VelodromeDiscovery),
    VelodromeV2Messari(velodrome_v2_messari::VelodromeV2MessariDiscovery),
    VelodromeSlipstream(velodrome_slipstream::VelodromeSlipstreamDiscovery),
    /// On-chain V2 factory enumeration (for chains without a usable subgraph).
    UniswapV2Factory(onchain_v2::UniswapV2FactoryDiscovery),
    /// On-chain V3 PoolCreated event scan (for chains without a usable subgraph).
    UniswapV3Factory(onchain_v3::UniswapV3FactoryDiscovery),
    /// On-chain V4 PoolManager `Initialize` event scan (for chains whose V4
    /// subgraph is unusable — Arbitrum's broken token0 entities, Base's
    /// unhealthy gateway allocation).
    UniswapV4Onchain(onchain_v4::UniswapV4OnchainDiscovery),
    /// KLAYswap (custom constant-product AMM on Kaia) factory enumeration.
    KlaySwap(klayswap::KlaySwapDiscovery),
    /// On-chain Solidly/Velodrome-fork factory enumeration (Equilibre on Kava).
    SolidlySwapFactory(onchain_solidly::SolidlySwapFactoryDiscovery),
    /// SyncSwap (ZKsync's largest DEX) — PoolMaster enumeration; classic pools
    /// emit as UniswapV2 (xy=k), stable pools as VelodromeV2Stable (Solidly).
    SyncSwap(syncswap::SyncSwapDiscovery),
    /// iZiSwap (iZUMi DL-AMM, ZKsync) — subgraph discovery; emits Izumi legs.
    Izumi(izumi::IzumiDiscovery),
    /// Maverick V2 (bin AMM, ZKsync) — on-chain factory enumeration; emits Maverick legs.
    Maverick(maverick::MaverickDiscovery),
    /// Balancer V2 weighted-pool discovery via the Vault `PoolRegistered`
    /// event scan (GraphQL API as fallback).
    /// Liquidity Book (Trader Joe / Merchant Moe bin AMM) — LBPairCreated
    /// event scan + reserves value filter; emits LiquidityBook legs.
    LiquidityBook(liquidity_book::LiquidityBookDiscovery),
    /// Balancer V2 weighted-pool discovery via the Balancer GraphQL API.
    Balancer(balancer::BalancerDiscovery),
    /// Uniswap-V3-fork discovery via a Messari-schema subgraph (e.g. SushiSwap V3).
    MessariV3(messari_v3::MessariV3Discovery),
    /// On-chain Curve StableSwap-NG factory enumeration.
    CurveFactory(curve_factory::CurveStableNgFactoryDiscovery),
    /// On-chain Curve Tricrypto-NG (CryptoSwap) factory enumeration.
    CurveTricryptoFactory(curve_factory::CurveTricryptoNgFactoryDiscovery),
    /// On-chain Curve Twocrypto-NG (2-coin CryptoSwap) factory enumeration.
    CurveTwocryptoFactory(curve_factory::CurveTwocryptoNgFactoryDiscovery),
    /// Aave-V3-family lending liquidations (Aave V3 + Spark) — emits Liquidation legs.
    AaveLiquidation(aave_liquidation::AaveLiquidationDiscovery),
    /// Morpho Blue lending liquidations.
    MorphoLiquidation(morpho_liquidation::MorphoLiquidationDiscovery),
    /// Uniswap-V3-fork discovery via GeckoTerminal pool enumeration +
    /// on-chain factory verification (chains with dead subgraphs and a
    /// tiny eth_getLogs range cap, e.g. Monad).
    GeckoTerminalV3(geckoterminal_v3::GeckoTerminalV3Discovery),
    /// Uniswap V4 discovery via GeckoTerminal pool enumeration + PoolId-hash
    /// verification of the reconstructed PoolKey (chains whose Initialize
    /// scan is impractical at the eth_getLogs range cap, e.g. Monad).
    GeckoTerminalV4(geckoterminal_v4::GeckoTerminalV4Discovery),
    /// Compound V3 (Comet) liquidations (buyCollateral storefront).
    CometLiquidation(comet_liquidation::CometLiquidationDiscovery),
    /// Venus (Compound-V2 fork) liquidations — BNB Core + zkSync isolated pools.
    VenusLiquidation(venus_liquidation::VenusLiquidationDiscovery),
    /// Fluid DEX T1 — DexReservesResolver.getAllPoolsReserves enumeration.
    Fluid(fluid::FluidDiscovery),
    /// PancakeSwap Infinity CL — CLPoolManager Initialize event scan.
    PancakeInfinity(pancake_infinity::PancakeInfinityDiscovery),
    /// Slipstream CLFactory allPools enumeration (Aero cross-chain /
    /// Velodrome Superchain; chains without a usable subgraph).
    SlipstreamOnchain(onchain_slipstream::SlipstreamOnchainDiscovery),
    /// Algebra CL (QuickSwap V3 / Camelot V3 / KittenSwap / nest) —
    /// GeckoTerminal enumeration + on-chain factory verification.
    Algebra(algebra::AlgebraDiscovery),
    /// Metric propAMM — metadata-API (healthy pools) or factory
    /// enumeration, on-chain verified either way.
    Metric(metric::MetricDiscovery),
}

impl AnyDiscovery {
    pub async fn discover<P: Provider + Clone + 'static>(
        &self,
        provider: &P,
        chain: Chain,
        config: &DiscoveryConfig,
    ) -> Result<Vec<AnyPool>, ArlandaError> {
        let mut pools = match self {
            Self::UniswapV2(d) => d.discover(provider, chain).await,
            Self::UniswapV3(d) => d.discover(provider, chain).await,
            Self::UniswapV4(d) => d.discover(provider, chain).await,
            Self::Curve(d) => d.discover(provider, chain).await,
            Self::Aave(d) => d.discover(provider, chain).await,
            Self::Sky(d) => d.discover(provider, chain).await,
            Self::Velodrome(d) => d.discover(provider, chain).await,
            Self::VelodromeV2Messari(d) => d.discover(provider, chain).await,
            Self::VelodromeSlipstream(d) => d.discover(provider, chain).await,
            Self::UniswapV2Factory(d) => d.discover(provider, chain).await,
            Self::UniswapV3Factory(d) => d.discover(provider, chain).await,
            Self::UniswapV4Onchain(d) => d.discover(provider, chain).await,
            Self::KlaySwap(d) => d.discover(provider, chain).await,
            Self::SolidlySwapFactory(d) => d.discover(provider, chain).await,
            Self::SyncSwap(d) => d.discover(provider, chain).await,
            Self::Izumi(d) => d.discover(provider, chain).await,
            Self::Maverick(d) => d.discover(provider, chain).await,
            Self::LiquidityBook(d) => d.discover(provider, chain).await,
            Self::Balancer(d) => d.discover(provider, chain).await,
            Self::MessariV3(d) => d.discover(provider, chain).await,
            Self::GeckoTerminalV3(d) => d.discover(provider, chain).await,
            Self::GeckoTerminalV4(d) => d.discover(provider, chain).await,
            Self::CurveFactory(d) => d.discover(provider, chain).await,
            Self::CurveTricryptoFactory(d) => d.discover(provider, chain).await,
            Self::CurveTwocryptoFactory(d) => d.discover(provider, chain).await,
            Self::AaveLiquidation(d) => d.discover(provider, chain).await,
            Self::MorphoLiquidation(d) => d.discover(provider, chain).await,
            Self::CometLiquidation(d) => d.discover(provider, chain).await,
            Self::VenusLiquidation(d) => d.discover(provider, chain).await,
            Self::Fluid(d) => d.discover(provider, chain).await,
            Self::PancakeInfinity(d) => d.discover(provider, chain).await,
            Self::SlipstreamOnchain(d) => d.discover(provider, chain).await,
            Self::Algebra(d) => d.discover(provider, chain).await,
            Self::Metric(d) => d.discover(provider, chain).await,
        }?;

        if let Some(allowed) = &config.allowed_tokens {
            pools.retain(|pool| {
                pool.tokens().iter().all(|t| allowed.contains(t))
            });
        }

        Ok(pools)
    }
}

/// Pool discovery driver. Subgraph-based impls ignore `provider`; on-chain
/// factory-enumeration impls use it (multicall / event scan), hence the
/// `Clone + 'static` bound (required by alloy multicall, matching the engine's
/// provider bound).
#[allow(async_fn_in_trait)]
pub trait PoolDiscovery: Send + Sync {
    async fn discover<P: Provider + Clone + 'static>(&self, provider: &P, chain: Chain) -> Result<Vec<AnyPool>, ArlandaError>;
}
