//! Osmosis-specific Cosmos integration.
//!
//! - [`gamm`] — GAMM weighted-product pool + closed-form `out-given-in` quote.
//! - [`cl`] — concentrated-liquidity pool + V3-style virtual-reserve quote.
//! - [`stableswap`] — stableswap pool + Solidly scaled-invariant quote.
//! - [`discovery`] — LCD pool-list discovery into `AnyPool::Cosmos`.
pub mod cl;
pub mod discovery;
pub mod gamm;
pub mod stableswap;
