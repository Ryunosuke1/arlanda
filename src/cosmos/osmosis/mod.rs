//! Osmosis-specific Cosmos integration.
//!
//! - [`gamm`] — GAMM weighted-product pool + closed-form `out-given-in` quote.
//! - [`discovery`] — LCD pool-list discovery into `AnyPool::Cosmos`.
pub mod discovery;
pub mod gamm;
