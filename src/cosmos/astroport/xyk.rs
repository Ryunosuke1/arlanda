//! Astroport `xyk` (constant-product) pair and its closed-form `out-given-in`.
//!
//! Astroport's xyk swap math (`astroport-pair`) is the constant-product curve
//! with the commission (swap fee) taken from the **output**, not the input:
//!
//! ```text
//!   return_amount = ask_pool · offer_amount / (offer_pool + offer_amount)
//!   commission    = return_amount · commission_rate
//!   out           = return_amount − commission
//!               = (1 − fee) · R_out · dx / (R_in + dx)
//! ```
//!
//! This differs from Uniswap V2 (where the fee discounts the input *inside* the
//! denominator). It is still a Möbius transform
//! `out = p·x / (q·x + r)` with `p = (1−fee)·R_out, q = 1, r = R_in`, so the
//! whole-cycle composite stays Möbius and the analytic optimum is exact.

use crate::token_id::TokenId;

/// One asset side of an Astroport xyk pair.
#[derive(Clone, Debug)]
pub struct AstroAsset {
    /// Ecosystem-agnostic token identity. Native denom string, or the CW20
    /// contract address string (the CW20 token's identity).
    pub token: TokenId,
    /// Current reserve of this asset (base units of the denom).
    pub reserve: u128,
    /// Denom exponent (decimal places). Carried for downstream scaling; the
    /// closed-form quote operates in raw base units and does not need it.
    pub exponent: u8,
}

/// An Astroport xyk (constant-product) pair (detection-only).
#[derive(Clone, Debug)]
pub struct AstroportXykPool {
    /// The pair contract bech32 address string (its on-chain identity).
    pub contract: String,
    /// Pair assets (xyk pairs are 2-asset).
    pub assets: Vec<AstroAsset>,
    /// Total commission (swap fee) in basis points (Astroport default 0.30% →
    /// 30 bps; the LP/maker split does not change the trader's `out`).
    pub fee_bps: u32,
}

impl AstroportXykPool {
    /// Closed-form constant-product `out-given-in` for swapping `dx` (base
    /// units) of the asset at `in_idx` into the *other* asset. The Astroport
    /// commission is applied to the OUTPUT (matching the contract). Returns the
    /// output floored to an integer (the chain truncates).
    ///
    /// Returns 0 for a degenerate request (bad index, empty reserves, or a pair
    /// that is not exactly 2-asset).
    pub fn quote_out(&self, in_idx: usize, dx: u128) -> u128 {
        if self.assets.len() != 2 || in_idx > 1 {
            return 0;
        }
        let out_idx = 1 - in_idx;
        let r_in = self.assets[in_idx].reserve as f64;
        let r_out = self.assets[out_idx].reserve as f64;
        if r_in <= 0.0 || r_out <= 0.0 || dx == 0 {
            return 0;
        }
        let x = dx as f64;
        // return_amount = R_out·x / (R_in + x); commission on the output.
        let gross = r_out * x / (r_in + x);
        let fee_frac = self.fee_bps as f64 / 10_000.0;
        let out = gross * (1.0 - fee_frac);
        if out.is_finite() && out > 0.0 {
            out.floor() as u128
        } else {
            0
        }
    }

    /// Construct a 2-asset pair directly from raw reserves + a fee — used by
    /// unit tests and discovery wiring. Tokens are synthesized as interned
    /// Cosmos denoms so the pool carries real `TokenId`s.
    pub fn new_test(r_in: u128, r_out: u128, fee_bps: u32) -> Self {
        AstroportXykPool {
            contract: "astro-xyk-test".to_string(),
            assets: vec![
                AstroAsset {
                    token: TokenId::cosmos("astro-xyk-test/in"),
                    reserve: r_in,
                    exponent: 6,
                },
                AstroAsset {
                    token: TokenId::cosmos("astro-xyk-test/out"),
                    reserve: r_out,
                    exponent: 6,
                },
            ],
            fee_bps,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Constant-product with the commission on the output. Independently
    /// computed: gross = R_out·x/(R_in+x), out = gross·(1−fee).
    #[test]
    fn xyk_out_given_in_basic() {
        // 1e12 / 1e12 pool, 0.30% fee, 1e9 in.
        let p = AstroportXykPool::new_test(1_000_000_000_000, 1_000_000_000_000, 30);
        // gross = 1e12·1e9/(1e12+1e9) = 999_000_999.000999…; out = ·0.997 = 996_003_996.0…
        let out = p.quote_out(0, 1_000_000_000);
        assert_eq!(out, 996_003_996);
    }

    /// Fee is on the OUTPUT, not the input: with a zero fee the result is the
    /// pure constant-product figure (no input discount in the denominator).
    #[test]
    fn xyk_zero_fee_is_pure_cp() {
        let p = AstroportXykPool::new_test(2_000_000, 1_000_000, 0);
        // gross = 1e6·1000/(2e6+1000) = 499.750…
        let out = p.quote_out(0, 1_000);
        assert_eq!(out, 499);
    }

    #[test]
    fn xyk_quote_degenerate_inputs() {
        let p = AstroportXykPool::new_test(1_000_000, 2_000_000, 30);
        assert_eq!(p.quote_out(0, 0), 0); // zero input
        assert_eq!(p.quote_out(5, 1_000), 0); // bad index
        let empty = AstroportXykPool::new_test(0, 2_000_000, 30);
        assert_eq!(empty.quote_out(0, 1_000), 0); // empty reserve
    }
}
