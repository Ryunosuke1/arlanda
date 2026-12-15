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
pub use linear::{LinearPool, LinearKind, LinearRateSource};
