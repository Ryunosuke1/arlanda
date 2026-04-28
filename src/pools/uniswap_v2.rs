//! UniswapV2 constant-product pool (xy = k) with a 30 bps trading fee.
//!
//! The standard Uniswap V2 swap formula after applying the fee on the input:
//!
//!   amount_out = (amount_in_with_fee * reserve_out)
//!                / (reserve_in * 1000 + amount_in_with_fee)
//!
//! where `amount_in_with_fee = amount_in * 997`  (i.e. 0.30 % fee retained).

use ethers_core::types::{Address, U256};

use crate::pool::{DexType, Pool, PoolError, PoolMetadata, PoolType, QuoteResponse};

/// A cached snapshot of a UniswapV2 / SushiSwap liquidity pool.
///
/// # Phase 1b
/// `balance_of` and `refresh` are currently backed by in-memory state.
/// Phase 1b will replace these with live RPC calls via `ethers::Provider`.
#[derive(Debug, Clone)]
pub struct UniswapV2Pool {
    /// Contract address of the pair.
    pub id: Address,
    /// First token of the pair.
    pub token0: Address,
    /// Second token of the pair.
    pub token1: Address,
    /// Cached reserve for `token0`.
    pub reserve0: U256,
    /// Cached reserve for `token1`.
    pub reserve1: U256,
    /// Whether the cached state is considered stale.
    pub stale: bool,
}

impl UniswapV2Pool {
    /// Create a new pool snapshot.
    pub fn new(
        id: Address,
        token0: Address,
        token1: Address,
        reserve0: U256,
        reserve1: U256,
    ) -> Self {
        Self {
            id,
            token0,
            token1,
            reserve0,
            reserve1,
            stale: false,
        }
    }
}

impl Pool for UniswapV2Pool {
    /// Constant-product quote with 30 bps fee applied to the input.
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

        let (reserve_in, reserve_out) = if token_in == self.token0 {
            (self.reserve0, self.reserve1)
        } else {
            (self.reserve1, self.reserve0)
        };

        if reserve_in.is_zero() || reserve_out.is_zero() {
            return Err(PoolError::InsufficientLiquidity);
        }

        // Uniswap V2 fee: 0.30 % (997 / 1000)
        let amount_in_with_fee = amount_in
            .checked_mul(U256::from(997u32))
            .ok_or_else(|| PoolError::Internal("overflow in fee calculation".to_string()))?;

        let numerator = amount_in_with_fee
            .checked_mul(reserve_out)
            .ok_or_else(|| PoolError::Internal("overflow in numerator".to_string()))?;

        let denominator = reserve_in
            .checked_mul(U256::from(1000u32))
            .and_then(|v| v.checked_add(amount_in_with_fee))
            .ok_or_else(|| PoolError::Internal("overflow in denominator".to_string()))?;

        let amount_out = numerator / denominator;

        if amount_out.is_zero() {
            return Err(PoolError::InsufficientLiquidity);
        }
        if amount_out > reserve_out {
            return Err(PoolError::InsufficientLiquidity);
        }

        // Fee retained = amount_in * 3 / 1000
        let fee = amount_in
            .checked_mul(U256::from(3u32))
            .map(|v| v / U256::from(1000u32))
            .unwrap_or(U256::zero());

        // Price impact: (amount_in / reserve_in) expressed in bps
        let price_impact_bps = if !reserve_in.is_zero() {
            let impact = amount_in.saturating_mul(U256::from(10_000u32)) / reserve_in;
            impact.min(U256::from(u32::MAX)).as_u32()
        } else {
            0
        };

        Ok(QuoteResponse {
            amount_out,
            fee,
            price_impact_bps,
        })
    }

    /// Return the pool's cached balance for the given token.
    ///
    /// # Phase 1b
    /// Replace with a live `eth_call` to the ERC-20 `balanceOf` method.
    fn balance_of(&self, token: Address) -> Result<U256, PoolError> {
        if token == self.token0 {
            Ok(self.reserve0)
        } else if token == self.token1 {
            Ok(self.reserve1)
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
            dex_type: DexType::UniswapV2,
            token0: self.token0,
            token1: self.token1,
            fee_bps: 30,
        }
    }

    fn pool_type(&self) -> PoolType {
        PoolType::AMM
    }

    fn is_stale(&self) -> bool {
        self.stale
    }

    /// Mark the pool as fresh.
    ///
    /// # Phase 1b
    /// Replace with a live `getReserves` RPC call to update `reserve0`/`reserve1`.
    fn refresh(&mut self) -> Result<(), PoolError> {
        // Phase 1b: fetch updated reserves from chain.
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

    fn pool() -> UniswapV2Pool {
        UniswapV2Pool::new(
            addr(0),
            addr(1),
            addr(2),
            U256::from(1_000_000u64), // 1 M token0
            U256::from(1_000_000u64), // 1 M token1
        )
    }

    #[test]
    fn test_uniswap_v2_quote_happy_path() {
        let p = pool();
        // Swap 1 000 token0 for token1
        let resp = p
            .quote_swap(addr(1), addr(2), U256::from(1_000u64))
            .unwrap();
        // With xy=k and 30 bps fee, amount_out < amount_in
        assert!(resp.amount_out > U256::zero());
        assert!(resp.amount_out < U256::from(1_000u64));
        assert!(resp.fee > U256::zero());
    }

    #[test]
    fn test_uniswap_v2_unsupported_pair() {
        let p = pool();
        let err = p
            .quote_swap(addr(1), addr(9), U256::from(100u64))
            .unwrap_err();
        assert!(matches!(err, PoolError::UnsupportedPair(_, _)));
    }

    #[test]
    fn test_uniswap_v2_insufficient_liquidity_zero_reserves() {
        let p = UniswapV2Pool::new(addr(0), addr(1), addr(2), U256::zero(), U256::zero());
        let err = p
            .quote_swap(addr(1), addr(2), U256::from(100u64))
            .unwrap_err();
        assert_eq!(err, PoolError::InsufficientLiquidity);
    }

    #[test]
    fn test_uniswap_v2_stale_state() {
        let mut p = pool();
        p.stale = true;
        let err = p
            .quote_swap(addr(1), addr(2), U256::from(100u64))
            .unwrap_err();
        assert!(matches!(err, PoolError::InvalidState(_)));
        // refresh clears stale flag
        p.refresh().unwrap();
        assert!(!p.is_stale());
    }

    #[test]
    fn test_uniswap_v2_balance_of() {
        let p = pool();
        assert_eq!(p.balance_of(addr(1)).unwrap(), U256::from(1_000_000u64));
        assert_eq!(p.balance_of(addr(2)).unwrap(), U256::from(1_000_000u64));
        assert!(p.balance_of(addr(9)).is_err());
    }

    #[test]
    fn test_uniswap_v2_metadata() {
        let p = pool();
        let meta = p.metadata();
        assert_eq!(meta.dex_type, DexType::UniswapV2);
        assert_eq!(meta.fee_bps, 30);
        assert_eq!(p.pool_type(), PoolType::AMM);
    }

    #[test]
    fn test_uniswap_v2_supports_pair_bidirectional() {
        let p = pool();
        assert!(p.supports_pair(addr(1), addr(2)));
        assert!(p.supports_pair(addr(2), addr(1)));
        assert!(!p.supports_pair(addr(1), addr(9)));
    }

    #[test]
    fn test_uniswap_v2_xy_k_invariant() {
        let p = pool();
        let amount_in = U256::from(1_000u64);
        let resp = p.quote_swap(addr(1), addr(2), amount_in).unwrap();

        // Verify the constant-product invariant holds after the swap
        let new_reserve_in = p.reserve0 + amount_in;
        let new_reserve_out = p.reserve1 - resp.amount_out;
        // k after >= k before (fee means k grows slightly)
        assert!(new_reserve_in * new_reserve_out >= p.reserve0 * p.reserve1);
    }

    #[test]
    fn test_uniswap_v2_price_impact_large_input() {
        let p = UniswapV2Pool::new(
            addr(0),
            addr(1),
            addr(2),
            U256::from(10_000_000_000_000_000_000u128), // 10 ETH
            U256::from(10_000_000_000_000_000_000u128),
        );

        // amount_in = u64::MAX + 1
        let amount_in = U256::from(u64::MAX) + U256::one();
        let resp = p.quote_swap(addr(1), addr(2), amount_in).unwrap();

        // Price impact should be calculated even for large inputs
        assert_ne!(resp.price_impact_bps, 0);
    }

    #[test]
    fn test_uniswap_v2_zero_input() {
        let p = pool();
        let err = p.quote_swap(addr(1), addr(2), U256::zero()).unwrap_err();
        assert_eq!(err, PoolError::InsufficientLiquidity);
    }

    #[test]
    fn test_uniswap_v2_extreme_reserves_overflow() {
        let p = UniswapV2Pool::new(
            addr(0),
            addr(1),
            addr(2),
            U256::max_value(),
            U256::max_value(),
        );
        let amount_in = U256::from(100u64);
        let err = p.quote_swap(addr(1), addr(2), amount_in).unwrap_err();
        assert!(matches!(err, PoolError::Internal(_)));
    }

    #[test]
    fn test_uniswap_v2_large_input_exceeding_reserves_no_overflow() {
        let p = pool();
        let amount_in = U256::from(10u128.pow(18));
        let resp = p.quote_swap(addr(1), addr(2), amount_in).unwrap();
        assert!(resp.amount_out <= p.reserve1);
    }
}
