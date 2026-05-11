//! Pool implementations.

pub use crate::pool::{DexType, Pool, PoolMetadata, PoolType, QuoteResponse};
pub use crate::errors::ArlandaError;

pub mod curve;
pub mod identity;
pub mod uniswap_v2;
pub mod uniswap_v3;
pub mod aave;
pub mod sky;

pub use curve::CurvePool;
pub use identity::IdentityPool;
pub use uniswap_v2::UniswapV2Pool;
pub use uniswap_v3::UniswapV3Pool;
pub use aave::AavePool;
pub use sky::SkyPool;
