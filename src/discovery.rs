use alloy::providers::Provider;
use crate::errors::ArlandaError;
use crate::engine::Chain;
use crate::pool::AnyPool;

pub mod uniswap_v2;
pub mod uniswap_v3;
pub mod identity;
pub mod curve;
pub mod aave;
pub mod sky;

pub enum AnyDiscovery {
    UniswapV2(uniswap_v2::UniswapV2Discovery),
    UniswapV3(uniswap_v3::UniswapV3Discovery),
    Curve(curve::CurveDiscovery),
    Aave(aave::AaveDiscovery),
    Sky(sky::SkyDiscovery),
}

impl AnyDiscovery {
    pub async fn discover<P: Provider>(&self, provider: &P, chain: Chain) -> Result<Vec<AnyPool>, ArlandaError> {
        match self {
            Self::UniswapV2(d) => d.discover(provider, chain).await,
            Self::UniswapV3(d) => d.discover(provider, chain).await,
            Self::Curve(d) => d.discover(provider, chain).await,
            Self::Aave(d) => d.discover(provider, chain).await,
            Self::Sky(d) => d.discover(provider, chain).await,
        }
    }
}

#[allow(async_fn_in_trait)]
pub trait PoolDiscovery: Send + Sync {
    async fn discover<P: Provider>(&self, provider: &P, chain: Chain) -> Result<Vec<AnyPool>, ArlandaError>;
}
