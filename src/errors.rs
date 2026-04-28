use thiserror::Error;
use ethers_core::types::{Address};

#[derive(Debug, Error)]
pub enum ArlandaError {
    #[error("pool error: {0}")]
    Pool(#[from] PoolError),

    #[error("solver error: {0}")]
    Solver(String),

    #[error("enumerator error: {0}")]
    Enumerator(String),

    #[error("rpc error: {0}")]
    Rpc(String),

    #[error("internal error: {0}")]
    Internal(String),
}

#[derive(Debug, Error, PartialEq, Eq, Clone)]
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

    #[error("overflow in {0}")]
    Overflow(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_pool_error_display() {
        let err = PoolError::InsufficientLiquidity;
        assert_eq!(format!("{}", err), "insufficient liquidity");

        let err = PoolError::Internal("test".to_string());
        assert_eq!(format!("{}", err), "internal error: test");
    }

    #[test]
    fn test_arlanda_error_from_pool_error() {
        let pool_err = PoolError::InsufficientLiquidity;
        let arlanda_err: ArlandaError = pool_err.into();
        match arlanda_err {
            ArlandaError::Pool(PoolError::InsufficientLiquidity) => (),
            _ => panic!("Expected ArlandaError::Pool"),
        }
    }

    #[test]
    fn test_arlanda_error_display() {
        let err = ArlandaError::Solver("solve fail".to_string());
        assert_eq!(format!("{}", err), "solver error: solve fail");

        let err = ArlandaError::Enumerator("enum fail".to_string());
        assert_eq!(format!("{}", err), "enumerator error: enum fail");

        let err = ArlandaError::Rpc("rpc fail".to_string());
        assert_eq!(format!("{}", err), "rpc error: rpc fail");
    }
}
