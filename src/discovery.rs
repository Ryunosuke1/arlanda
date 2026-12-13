use std::collections::HashSet;
use alloy::primitives::Address;
use alloy::providers::Provider;
use crate::errors::ArlandaError;
use crate::engine::Chain;
use crate::pool::AnyPool;
use crate::constants::default_ethereum_token_set;

pub mod uniswap_v2;
pub mod uniswap_v3;
pub mod identity;
pub mod curve;
pub mod aave;
pub mod sky;
pub mod velodrome_slipstream;
pub mod velodrome_v2;
pub mod liquidity_book;

#[derive(Debug, Clone)]
pub struct DiscoveryConfig {
    pub allowed_tokens: Option<HashSet<Address>>,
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
    Curve(curve::CurveDiscovery),
    Aave(aave::AaveDiscovery),
    Sky(sky::SkyDiscovery),
    Velodrome(velodrome_v2::VelodromeDiscovery),
    LiquidityBook(liquidity_book::LiquidityBookDiscovery),
}

impl AnyDiscovery {
    pub async fn discover<P: Provider>(
        &self,
        provider: &P,
        chain: Chain,
        config: &DiscoveryConfig,
    ) -> Result<Vec<AnyPool>, ArlandaError> {
        let mut pools = match self {
            Self::UniswapV2(d) => d.discover(provider, chain).await,
            Self::UniswapV3(d) => d.discover(provider, chain).await,
            Self::Curve(d) => d.discover(provider, chain).await,
            Self::Aave(d) => d.discover(provider, chain).await,
            Self::Sky(d) => d.discover(provider, chain).await,
            Self::Velodrome(d) => d.discover(provider, chain).await,
            Self::LiquidityBook(d) => d.discover(provider, chain).await,
        }?;

        if let Some(allowed) = &config.allowed_tokens {
            pools.retain(|pool| {
                pool.tokens().iter().all(|t| allowed.contains(t))
            });
        }

        Ok(pools)
    }
}

#[allow(async_fn_in_trait)]
pub trait PoolDiscovery: Send + Sync {
    async fn discover<P: Provider>(&self, provider: &P, chain: Chain) -> Result<Vec<AnyPool>, ArlandaError>;
}
