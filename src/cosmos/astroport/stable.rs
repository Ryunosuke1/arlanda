//! Astroport `stable` pair and its closed-form `out-given-in`.
//!
//! Astroport stableswap uses the **Curve StableSwap invariant with an
//! amplification coefficient `A`** (NOT the Solidly `x³y + xy³` cubic the
//! Osmosis stable legs use). For an `n`-coin pool the invariant `D` solves
//!
//! ```text
//!   A·nⁿ·Σxᵢ + D = A·D·nⁿ + Dⁿ⁺¹ / (nⁿ·Πxᵢ)
//! ```
//!
//! We model the 2-coin case (`n = 2`). The Astroport contract normalizes every
//! reserve to a common decimal precision before running the curve (the curve is
//! decimal-agnostic and assumes a 1:1 peg at the symmetric point), then
//! un-normalizes the output. We mirror that: each asset carries its `exponent`
//! and we scale reserves to the pool's greatest precision, run the invariant in
//! `f64`, and scale the output delta back.
//!
//! The commission (swap fee) is taken from the **output**, as in xyk:
//! `out = (1 − fee) · Δy`. Both `D` and `get_y` are solved by Newton iteration
//! (the standard Curve closed-form solvers); they converge in a handful of
//! steps for the 2-coin case. Quotes use `f64`, consistent with the engine's
//! analytic / loop-solver leg math.

use crate::token_id::TokenId;

/// One asset side of an Astroport stable pair.
#[derive(Clone, Debug)]
pub struct AstroStableAsset {
    /// Ecosystem-agnostic token identity. Native denom string, or the CW20
    /// contract address string (the CW20 token's identity).
    pub token: TokenId,
    /// Current reserve of this asset (base units of the denom).
    pub reserve: u128,
    /// Denom exponent (decimal places). Used to normalize reserves onto the
    /// shared (greatest-precision) curve before the invariant is solved.
    pub exponent: u8,
}

/// An Astroport stable (Curve-invariant) pair (detection-only). 2-asset.
#[derive(Clone, Debug)]
pub struct AstroportStablePool {
    /// The pair contract bech32 address string (its on-chain identity).
    pub contract: String,
    /// Pair assets (we model the 2-asset stable shape).
    pub assets: Vec<AstroStableAsset>,
    /// Amplification coefficient `A` (the *human* value, e.g. 100 — NOT the
    /// `A·AMP_PRECISION` integer the contract stores).
    pub amp: f64,
    /// Total commission (swap fee) in basis points.
    pub fee_bps: u32,
}

impl AstroportStablePool {
    /// Solve the 2-coin Curve invariant `D` for normalized balances `(x, y)`
    /// and amplification `amp` via Newton iteration.
    ///
    /// With `n = 2`: `Ann = A·n^n = 4·A`, `S = x + y`, `P = x·y`, and `D`
    /// satisfies `Ann·S + 2·Dp = (Ann − 1)·D + 3·Dp` where
    /// `Dp = D³ / (n^n·P) = D³ / (4·x·y)`. The Newton step is the canonical
    /// Curve `get_D`.
    fn invariant_d(x: f64, y: f64, amp: f64) -> f64 {
        let s = x + y;
        if s <= 0.0 {
            return 0.0;
        }
        let ann = amp * 4.0; // A · n^n, n = 2
        let mut d = s;
        for _ in 0..255 {
            // Dp = D^(n+1) / (n^n · Π x) = D^3 / (4·x·y).
            let dp = d * d * d / (4.0 * x * y);
            let d_prev = d;
            // D = (Ann·S + n·Dp)·D / ((Ann − 1)·D + (n + 1)·Dp).
            d = (ann * s + 2.0 * dp) * d / ((ann - 1.0) * d + 3.0 * dp);
            if (d - d_prev).abs() <= 1e-6 {
                break;
            }
        }
        d
    }

    /// Solve the Curve `get_y`: given the new normalized in-balance `x`, the
    /// invariant `d`, and amplification `amp`, return the new normalized
    /// out-balance `y` via Newton iteration (canonical Curve solver, `n = 2`).
    fn get_y(x: f64, d: f64, amp: f64) -> f64 {
        if x <= 0.0 || d <= 0.0 {
            return 0.0;
        }
        let ann = amp * 4.0; // A · n^n, n = 2
        // c = D^(n+1) / (n^n · x · Ann) = D^3 / (4·x·Ann);  b = x + D/Ann.
        let c = d * d * d / (4.0 * x * ann);
        let b = x + d / ann;
        let mut y = d;
        for _ in 0..255 {
            let y_prev = y;
            // y = (y² + c) / (2y + b − D).
            y = (y * y + c) / (2.0 * y + b - d);
            if (y - y_prev).abs() <= 1e-6 {
                break;
            }
        }
        y
    }

    /// Closed-form Curve-stable `out-given-in` for swapping `dx` (base units) of
    /// the asset at `in_idx` into the *other* asset. Reserves are normalized to
    /// the pool's greatest precision before the invariant is solved, the output
    /// delta is un-normalized, and the Astroport commission (swap fee) is taken
    /// from the output. Returns the output floored to an integer.
    ///
    /// Returns 0 for a degenerate request (bad index, empty reserves, bad amp,
    /// or a pair that is not exactly 2-asset).
    pub fn quote_out(&self, in_idx: usize, dx: u128) -> u128 {
        if self.assets.len() != 2 || in_idx > 1 || self.amp <= 0.0 || dx == 0 {
            return 0;
        }
        let out_idx = 1 - in_idx;
        let a_in = &self.assets[in_idx];
        let a_out = &self.assets[out_idx];

        // Normalize both reserves (and the input) to the greatest precision so
        // the curve sees a peg-symmetric pool. `scale_i = 10^(prec − exp_i)`.
        let prec = a_in.exponent.max(a_out.exponent) as i32;
        let scale = |exp: u8| -> f64 { 10f64.powi(prec - exp as i32) };
        let s_in = scale(a_in.exponent);
        let s_out = scale(a_out.exponent);
        if !(s_in.is_finite() && s_out.is_finite() && s_in > 0.0 && s_out > 0.0) {
            return 0;
        }

        let x_in = a_in.reserve as f64 * s_in;
        let x_out = a_out.reserve as f64 * s_out;
        if x_in <= 0.0 || x_out <= 0.0 {
            return 0;
        }

        let d = Self::invariant_d(x_in, x_out, self.amp);
        if !(d.is_finite() && d > 0.0) {
            return 0;
        }

        // New normalized in-balance, then solve for the new out-balance.
        let new_x_in = x_in + dx as f64 * s_in;
        let new_x_out = Self::get_y(new_x_in, d, self.amp);
        if !(new_x_out.is_finite() && new_x_out > 0.0) {
            return 0;
        }
        let out_norm = x_out - new_x_out;
        if !(out_norm.is_finite() && out_norm > 0.0) {
            return 0;
        }

        // Un-normalize back to the out asset's base units, then apply the fee.
        let gross = out_norm / s_out;
        let fee_frac = self.fee_bps as f64 / 10_000.0;
        let out = gross * (1.0 - fee_frac);
        if out.is_finite() && out > 0.0 {
            out.floor() as u128
        } else {
            0
        }
    }

    /// Construct a 2-asset pair directly from raw reserves, an amp, and a fee —
    /// used by unit tests and discovery wiring. Both assets share `exponent`
    /// (6), so no decimal normalization is applied. Tokens are synthesized as
    /// interned Cosmos denoms so the pool carries real `TokenId`s.
    pub fn new_test(r_in: u128, r_out: u128, amp: f64, fee_bps: u32) -> Self {
        AstroportStablePool {
            contract: "astro-stable-test".to_string(),
            assets: vec![
                AstroStableAsset {
                    token: TokenId::cosmos("astro-stable-test/in"),
                    reserve: r_in,
                    exponent: 6,
                },
                AstroStableAsset {
                    token: TokenId::cosmos("astro-stable-test/out"),
                    reserve: r_out,
                    exponent: 6,
                },
            ],
            amp,
            fee_bps,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Symmetric Curve-stable pool (equal reserves, no fee): a small swap is
    /// ~1:1 and a large swap shows the characteristic LOW slippage (well below
    /// the constant-product `dx/(R+dx)` slope). The defining stableswap
    /// property. Amp = 100 (a typical Astroport stable amp).
    #[test]
    fn stable_out_given_in_symmetric() {
        const R: u128 = 1_000_000_000;
        let p = AstroportStablePool::new_test(R, R, 100.0, 0);

        // 1e6 in at the symmetric point: ~1:1 (rounding aside).
        let small = p.quote_out(0, 1_000_000);
        assert!((999_990..=1_000_000).contains(&small), "small={small}");

        // 10% of reserves in: stableswap loses far less than constant product.
        let big = p.quote_out(0, 100_000_000);
        let cp = (R as f64) * 100_000_000.0 / (R as f64 + 100_000_000.0);
        assert!(
            (big as f64) > cp * 1.05,
            "Curve-stable {big} should beat constant-product {cp} by a wide margin"
        );
        // And it must still be below the input (slippage > 0).
        assert!(big < 100_000_000, "big={big}");
    }

    /// The fee is taken from the output: a 30 bps fee reduces a ~1:1 swap by
    /// ~0.3%.
    #[test]
    fn stable_fee_on_output() {
        const R: u128 = 1_000_000_000;
        let no_fee = AstroportStablePool::new_test(R, R, 100.0, 0).quote_out(0, 1_000_000);
        let with_fee = AstroportStablePool::new_test(R, R, 100.0, 30).quote_out(0, 1_000_000);
        // with_fee ≈ no_fee · 0.997.
        let expected = (no_fee as f64 * 0.997).floor() as u128;
        assert_eq!(with_fee, expected, "no_fee={no_fee} with_fee={with_fee}");
    }

    /// Higher amplification ⇒ flatter curve ⇒ less slippage on a large swap.
    #[test]
    fn stable_amp_flattens_curve() {
        const R: u128 = 1_000_000_000;
        let lo = AstroportStablePool::new_test(R, R, 10.0, 0).quote_out(0, 200_000_000);
        let hi = AstroportStablePool::new_test(R, R, 1000.0, 0).quote_out(0, 200_000_000);
        assert!(hi > lo, "higher amp should slip less: hi={hi} lo={lo}");
    }

    #[test]
    fn stable_quote_degenerate_inputs() {
        let p = AstroportStablePool::new_test(1_000_000, 2_000_000, 100.0, 30);
        assert_eq!(p.quote_out(0, 0), 0); // zero input
        assert_eq!(p.quote_out(5, 1_000), 0); // bad index
        let empty = AstroportStablePool::new_test(0, 2_000_000, 100.0, 30);
        assert_eq!(empty.quote_out(0, 1_000), 0); // empty reserve
        let bad_amp = AstroportStablePool::new_test(1_000_000, 2_000_000, 0.0, 30);
        assert_eq!(bad_amp.quote_out(0, 1_000), 0); // zero amp
    }
}
