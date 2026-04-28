//! Identity pool — trivial 1:1 conversion with zero fee.
//!
//! Used to model lossless bridges between functionally equivalent tokens such as
//! WETH ↔ ETH and USDC ↔ USDC.e.  There is no on-chain contract; arbitrage
//! paths can treat the conversion as free.

use ethers_core::types::{Address, U256};

use crate::pool::{DexType, Pool, PoolError, PoolMetadata, PoolType, QuoteResponse};

/// A virtual, zero-fee 1:1 conversion pool.
///
/// # Phase 1b
/// `balance_of` returns a cached value; Phase 1b will replace this with a live
/// `eth_call` / `balanceOf` query.
#[derive(Debug, Clone)]
pub struct IdentityPool {
    /// Logical identifier (may be the zero address for virtual pools).
    pub id: Address,
    /// First token (e.g. WETH).
    pub token0: Address,
    /// Second token (e.g. ETH represented as the zero address).
    pub token1: Address,
    /// Cached available balance for `token0`.
    pub balance0: U256,
    /// Cached available balance for `token1`.
    pub balance1: U256,
    /// Whether the cached state is considered stale.
    pub stale: bool,
}

impl IdentityPool {
    /// Create a new identity pool with the given token pair and balances.
    pub fn new(
        id: Address,
        token0: Address,
        token1: Address,
        balance0: U256,
        balance1: U256,
    ) -> Self {
        Self {
            id,
            token0,
            token1,
            balance0,
            balance1,
            stale: false,
        }
    }
}

impl Pool for IdentityPool {
    /// Return `amount_in` as `amount_out` (1:1, zero fee).
    ///
    /// Fails with `InsufficientLiquidity` if the output side cannot cover the
    /// requested amount.
    fn quote_swap(
        &self,
        token_in: Address,
        token_out: Address,
        amount_in: U256,
    ) -> Result<QuoteResponse, PoolError> {
        if !self.supports_pair(token_in, token_out) {
            return Err(PoolError::UnsupportedPair(token_in, token_out));
        }
        if self.stale {
            return Err(PoolError::InvalidState("pool state is stale".to_string()));
        }

        // The output side balance caps what we can deliver
        let balance_out = if token_out == self.token1 {
            self.balance1
        } else {
            self.balance0
        };

        if balance_out < amount_in {
            return Err(PoolError::InsufficientLiquidity);
        }

        Ok(QuoteResponse {
            amount_out: amount_in,
            fee: U256::zero(),
            price_impact_bps: 0,
        })
    }

    /// Return the cached balance for the given token.
    ///
    /// # Phase 1b
    /// Replace with a live `balanceOf` ERC-20 call.
    fn balance_of(&self, token: Address) -> Result<U256, PoolError> {
        if token == self.token0 {
            Ok(self.balance0)
        } else if token == self.token1 {
            Ok(self.balance1)
        } else {
            Err(PoolError::UnsupportedPair(token, Address::zero()))
        }
    }

    fn supports_pair(&self, token_in: Address, token_out: Address) -> bool {
        (token_in == self.token0 && token_out == self.token1)
            || (token_in == self.token1 && token_out == self.token0)
    }

    fn metadata(&self) -> PoolMetadata {
        PoolMetadata {
            id: self.id,
            dex_type: DexType::Identity,
            token0: self.token0,
            token1: self.token1,
            fee_bps: 0,
        }
    }

    fn pool_type(&self) -> PoolType {
        PoolType::Identity
    }

    fn is_stale(&self) -> bool {
        self.stale
    }

    /// Mark the pool as fresh.
    ///
    /// # Phase 1b
    /// Replace with a live balance query.
    fn refresh(&mut self) -> Result<(), PoolError> {
        // Phase 1b: fetch updated balances from chain.
        self.stale = false;
        Ok(())
    }
}

// ─── Tests ───────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn addr(n: u8) -> Address {
        let mut bytes = [0u8; 20];
        bytes[19] = n;
        Address::from(bytes)
    }

    fn pool() -> IdentityPool {
        IdentityPool::new(
            addr(0),
            addr(1), // WETH
            addr(2), // ETH (zero address placeholder)
            U256::from(1_000_000u64),
            U256::from(1_000_000u64),
        )
    }

    #[test]
    fn test_identity_quote_one_to_one() {
        let p = pool();
        let amount = U256::from(500_000u64);
        let resp = p.quote_swap(addr(1), addr(2), amount).unwrap();
        assert_eq!(
            resp.amount_out, amount,
            "identity pool must return exactly amount_in"
        );
        assert_eq!(resp.fee, U256::zero(), "identity pool must have zero fee");
        assert_eq!(resp.price_impact_bps, 0);
    }

    #[test]
    fn test_identity_quote_reverse_direction() {
        let p = pool();
        let amount = U256::from(1u64);
        let resp = p.quote_swap(addr(2), addr(1), amount).unwrap();
        assert_eq!(resp.amount_out, amount);
        assert_eq!(resp.fee, U256::zero());
    }

    #[test]
    fn test_identity_unsupported_pair() {
        let p = pool();
        let err = p
            .quote_swap(addr(1), addr(9), U256::from(1u64))
            .unwrap_err();
        assert!(matches!(err, PoolError::UnsupportedPair(_, _)));
    }

    #[test]
    fn test_identity_insufficient_liquidity() {
        let p = pool();
        // Request more than balance1 holds
        let too_much = U256::from(2_000_000u64);
        let err = p.quote_swap(addr(1), addr(2), too_much).unwrap_err();
        assert_eq!(err, PoolError::InsufficientLiquidity);
    }

    #[test]
    fn test_identity_stale_state() {
        let mut p = pool();
        p.stale = true;
        assert!(p.is_stale());
        let err = p
            .quote_swap(addr(1), addr(2), U256::from(1u64))
            .unwrap_err();
        assert!(matches!(err, PoolError::InvalidState(_)));
        p.refresh().unwrap();
        assert!(!p.is_stale());
    }

    #[test]
    fn test_identity_balance_of() {
        let p = pool();
        assert_eq!(p.balance_of(addr(1)).unwrap(), U256::from(1_000_000u64));
        assert_eq!(p.balance_of(addr(2)).unwrap(), U256::from(1_000_000u64));
        assert!(p.balance_of(addr(9)).is_err());
    }

    #[test]
    fn test_identity_metadata() {
        let p = pool();
        let meta = p.metadata();
        assert_eq!(meta.dex_type, DexType::Identity);
        assert_eq!(meta.fee_bps, 0);
        assert_eq!(p.pool_type(), PoolType::Identity);
    }

    #[test]
    fn test_identity_zero_input() {
        let p = pool();
        let resp = p.quote_swap(addr(1), addr(2), U256::zero()).unwrap();
        assert_eq!(resp.amount_out, U256::zero());
    }
}
