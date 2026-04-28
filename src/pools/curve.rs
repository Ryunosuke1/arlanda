//! Curve-style stableswap pool.
//!
//! # Phase 1a — Simplified implementation
//! The full Newton-Raphson stableswap invariant solver is deferred to Phase 2.
//! For now we use the **constant-product** formula as a conservative lower-bound
//! approximation; the only difference from UniswapV2 is the lower fee (4 bps)
//! and the stored amplification factor `amp` (used by Phase 2).
//!
//! The stableswap invariant for n = 2 tokens is:
//!
//!   A·4·(x + y) + D = A·4·D + D³/(4·x·y)
//!
//! Solving for y_new given x_new requires Newton-Raphson iteration, which
//! Phase 2 will implement.  The constant-product approximation used here is
//! conservative (slightly under-estimates output for stable pairs) and safe.

use ethers_core::types::{Address, U256};

use crate::pool::{DexType, Pool, PoolError, PoolMetadata, PoolType, QuoteResponse};

/// A cached snapshot of a Curve stableswap pool.
///
/// # Phase 1b
/// `balance_of` and `refresh` are currently backed by in-memory state.
/// Phase 1b will replace these with live RPC calls.
#[derive(Debug, Clone)]
pub struct CurvePool {
    /// Contract address of the pool.
    pub id: Address,
    /// First token in the pool.
    pub token0: Address,
    /// Second token in the pool.
    pub token1: Address,
    /// Cached reserve for `token0`.
    pub reserve0: U256,
    /// Cached reserve for `token1`.
    pub reserve1: U256,
    /// Amplification coefficient (e.g. 100–2000 for most Curve pools).
    /// Stored for Phase 2; not yet used in the approximation formula.
    pub amp: u64,
    /// Trading fee in basis points (typically 4 bps = 0.04 % for Curve).
    pub fee_bps: u32,
    /// Whether the cached state is considered stale.
    pub stale: bool,
}

impl CurvePool {
    /// Create a new Curve pool snapshot.
    ///
    /// `amp` is the amplification coefficient (see Curve whitepaper, §2).
    /// `fee_bps` is the trading fee in basis points (e.g. 4 for 0.04 %).
    pub fn new(
        id: Address,
        token0: Address,
        token1: Address,
        reserve0: U256,
        reserve1: U256,
        amp: u64,
        fee_bps: u32,
    ) -> Self {
        Self {
            id,
            token0,
            token1,
            reserve0,
            reserve1,
            amp,
            fee_bps,
            stale: false,
        }
    }
}

impl Pool for CurvePool {
    /// Stableswap quote (Phase 1a: constant-product approximation).
    ///
    /// Applies `fee_bps` to the input, then uses the xy=k formula as a
    /// conservative estimate.  Phase 2 will replace this with the correct
    /// Newton-Raphson stableswap solution.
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

        // Phase 1a: apply fee then use constant-product formula.
        // Phase 2: replace the block below with the Newton-Raphson
        // stableswap invariant: A·n^n·Σ(xᵢ) + D = A·n^n·D + D^(n+1)/(n^n·Πxᵢ)
        let fee_denom = U256::from(10_000u32);
        let fee_num = U256::from(10_000u32 - self.fee_bps);

        let amount_in_with_fee = amount_in
            .checked_mul(fee_num)
            .ok_or_else(|| PoolError::Internal("overflow in fee calculation".to_string()))?
            / fee_denom;

        let numerator = amount_in_with_fee
            .checked_mul(reserve_out)
            .ok_or_else(|| PoolError::Internal("overflow in numerator".to_string()))?;

        let denominator = reserve_in
            .checked_add(amount_in_with_fee)
            .ok_or_else(|| PoolError::Internal("overflow in denominator".to_string()))?;

        let amount_out = numerator / denominator;

        if amount_out.is_zero() {
            return Err(PoolError::InsufficientLiquidity);
        }
        if amount_out > reserve_out {
            return Err(PoolError::InsufficientLiquidity);
        }

        let fee = amount_in
            .checked_mul(U256::from(self.fee_bps))
            .map(|v| v / fee_denom)
            .unwrap_or(U256::zero());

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
    /// Replace with a live `eth_call` to the Curve pool's `balances(i)` method.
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
            dex_type: DexType::Curve,
            token0: self.token0,
            token1: self.token1,
            fee_bps: self.fee_bps,
        }
    }

    fn pool_type(&self) -> PoolType {
        PoolType::StableSwap
    }

    fn is_stale(&self) -> bool {
        self.stale
    }

    /// Mark the pool as fresh.
    ///
    /// # Phase 1b
    /// Replace with a live `balances(0)` / `balances(1)` RPC call.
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

    /// Curve-style pool with 1 M reserves, amp=100, fee=4 bps.
    fn pool() -> CurvePool {
        CurvePool::new(
            addr(0),
            addr(1),
            addr(2),
            U256::from(1_000_000u64),
            U256::from(1_000_000u64),
            100,
            4,
        )
    }

    #[test]
    fn test_curve_quote_happy_path() {
        let p = pool();
        let resp = p
            .quote_swap(addr(1), addr(2), U256::from(1_000u64))
            .unwrap();
        assert!(resp.amount_out > U256::zero());
        // Output must be less than or equal to input (fees + slippage)
        assert!(resp.amount_out <= U256::from(1_000u64));
        // Curve fee (4 bps) is much lower than Uniswap (30 bps):
        // fee ≤ 1 for 1 000 in with 4 bps
        assert!(resp.fee <= U256::from(1u64));
    }

    #[test]
    fn test_curve_output_exceeds_uniswap_for_same_reserves() {
        // With lower fee, Curve should give more output than UniswapV2.
        use crate::pools::uniswap_v2::UniswapV2Pool;

        let curve = pool();
        let uni = UniswapV2Pool::new(
            addr(0),
            addr(1),
            addr(2),
            U256::from(1_000_000u64),
            U256::from(1_000_000u64),
        );
        let amount_in = U256::from(10_000u64);
        let curve_out = curve
            .quote_swap(addr(1), addr(2), amount_in)
            .unwrap()
            .amount_out;
        let uni_out = uni
            .quote_swap(addr(1), addr(2), amount_in)
            .unwrap()
            .amount_out;
        assert!(
            curve_out > uni_out,
            "lower fee → more output: {curve_out} > {uni_out}"
        );
    }

    #[test]
    fn test_curve_unsupported_pair() {
        let p = pool();
        let err = p
            .quote_swap(addr(1), addr(9), U256::from(100u64))
            .unwrap_err();
        assert!(matches!(err, PoolError::UnsupportedPair(_, _)));
    }

    #[test]
    fn test_curve_insufficient_liquidity_zero_reserves() {
        let p = CurvePool::new(
            addr(0),
            addr(1),
            addr(2),
            U256::zero(),
            U256::zero(),
            100,
            4,
        );
        let err = p
            .quote_swap(addr(1), addr(2), U256::from(100u64))
            .unwrap_err();
        assert_eq!(err, PoolError::InsufficientLiquidity);
    }

    #[test]
    fn test_curve_stale_state() {
        let mut p = pool();
        p.stale = true;
        let err = p
            .quote_swap(addr(1), addr(2), U256::from(1u64))
            .unwrap_err();
        assert!(matches!(err, PoolError::InvalidState(_)));
        p.refresh().unwrap();
        assert!(!p.is_stale());
    }

    #[test]
    fn test_curve_balance_of() {
        let p = pool();
        assert_eq!(p.balance_of(addr(1)).unwrap(), U256::from(1_000_000u64));
        assert_eq!(p.balance_of(addr(2)).unwrap(), U256::from(1_000_000u64));
        assert!(p.balance_of(addr(9)).is_err());
    }

    #[test]
    fn test_curve_metadata() {
        let p = pool();
        let meta = p.metadata();
        assert_eq!(meta.dex_type, DexType::Curve);
        assert_eq!(meta.fee_bps, 4);
        assert_eq!(p.pool_type(), PoolType::StableSwap);
    }

    #[test]
    fn test_curve_precision_loss() {
        let p = CurvePool::new(
            addr(0),
            addr(1),
            addr(2),
            U256::from(1_000_000_000_000u64),
            U256::from(1_000_000_000_000u64),
            100,
            4,
        );

        // amount_in = 1
        // 1 * 9996 / 10000 = 0 -> amount_out = 0 -> InsufficientLiquidity
        let err = p.quote_swap(addr(1), addr(2), U256::one()).unwrap_err();
        assert_eq!(err, PoolError::InsufficientLiquidity);
    }
}
