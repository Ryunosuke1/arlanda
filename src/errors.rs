use ethers::prelude::*;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ArlandaError {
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

    #[error("solver error: {0}")]
    SolverError(String),

    #[error("provider error: {0}")]
    ProviderError(#[from] ProviderError),
}
