//! Core Pool trait, error types, and shared data types for Arlanda.

use ethers_core::types::{Address, U256};
use thiserror::Error;

/// Unique on-chain identifier for a pool (its contract address).
pub type PoolId = Address;

/// Protocol family a pool belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DexType {
    UniswapV2,
    Curve,
    /// Virtual/bridge pool with no on-chain contract (e.g. WETH↔ETH).
    Identity,
}

/// Invariant class of a pool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PoolType {
    /// Constant-product AMM (xy = k).
    AMM,
    /// Stableswap invariant (Curve-style).
    StableSwap,
    /// Trivial 1:1 conversion with zero slippage.
    Identity,
}

/// Static metadata that describes a pool.
#[derive(Debug, Clone)]
pub struct PoolMetadata {
    pub id: PoolId,
    pub dex_type: DexType,
    pub token0: Address,
    pub token1: Address,
    /// Trading fee in basis points (e.g. 30 = 0.30 %).
    pub fee_bps: u32,
}

/// Output of a `quote_swap` call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuoteResponse {
    /// Tokens received by the caller.
    pub amount_out: U256,
    /// Tokens retained as protocol fee.
    pub fee: U256,
    /// Estimated price impact in basis points.
    pub price_impact_bps: u32,
}

/// All errors that a pool implementation can return.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum PoolError {
    #[error("unsupported pair: {0:?} -> {1:?}")]
    UnsupportedPair(Address, Address),

    #[error("insufficient liquidity")]
    InsufficientLiquidity,

    #[error("rpc error: {0}")]
    RpcError(String),

    #[error("invalid state: {0}")]
    InvalidState(String),

    #[error("internal error: {0}")]
    Internal(String),
}

/// Core abstraction shared by every pool type.
///
/// Implementors must be deterministic for a given on-chain state snapshot:
/// the same inputs always produce the same output until `refresh` is called.
pub trait Pool {
    /// Compute the output amount for a hypothetical swap.
    fn quote_swap(
        &self,
        token_in: Address,
        token_out: Address,
        amount_in: U256,
    ) -> Result<QuoteResponse, PoolError>;

    /// Return the pool's current balance of the given token.
    ///
    /// Phase 1b: replace the mock implementation with a live RPC call.
    fn balance_of(&self, token: Address) -> Result<U256, PoolError>;

    /// Return `true` if the pool can trade `token_in` for `token_out`.
    fn supports_pair(&self, token_in: Address, token_out: Address) -> bool;

    /// Return static metadata for this pool.
    fn metadata(&self) -> PoolMetadata;

    /// Return the invariant class of this pool.
    fn pool_type(&self) -> PoolType;

    /// Return `true` if the cached state is too old to trust for quoting.
    fn is_stale(&self) -> bool;

    /// Refresh the pool's cached on-chain state.
    ///
    /// Phase 1b: replace the mock implementation with a live RPC call.
    fn refresh(&mut self) -> Result<(), PoolError>;
}
