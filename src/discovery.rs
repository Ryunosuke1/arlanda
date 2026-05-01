use alloy::providers::Provider;
use crate::errors::ArlandaError;
use crate::pool::AnyPool;

pub mod uniswap_v2;
pub mod identity;

pub enum AnyDiscovery {
    UniswapV2(uniswap_v2::UniswapV2Discovery),
}

impl AnyDiscovery {
    pub async fn discover<P: Provider>(&self, provider: &P) -> Result<Vec<AnyPool>, ArlandaError> {
        match self {
            Self::UniswapV2(d) => d.discover(provider).await,
        }
    }
}

pub trait PoolDiscovery: Send + Sync {
    async fn discover<P: Provider>(&self, provider: &P) -> Result<Vec<AnyPool>, ArlandaError>;
}
