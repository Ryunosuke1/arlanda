//! Osmosis GAMM (Generalized Automated Market Maker) weighted-product pool and
//! its closed-form `out-given-in` quote.
//!
//! GAMM pools are Balancer-style weighted-product CFMMs. For a swap of `dx` of
//! the input asset (after the pool swap fee) the output is the Balancer
//! `calcOutGivenIn`:
//!
//! ```text
//!   amountOut = R_out * ( 1 - ( R_in / (R_in + dx·(1-fee)) )^(w_in / w_out) )
//! ```
//!
//! where `R_*` are the pool reserves and `w_*` the asset weights. When the two
//! weights are equal (the common 50/50 pool) the exponent is 1 and the formula
//! collapses to the constant-product form
//! `out = R_out·dx·(1-fee) / (R_in + dx·(1-fee))`.
//!
//! This models the **gamm-module** swap math only: the pool `swap_fee`. The
//! poolmanager-level **taker fee** is NOT applied here — it is a routing-layer
//! concern, not part of the CFMM curve. (The golden cross-checks below show
//! that composing this closed form with the documented taker fee reproduces the
//! live `poolmanager` estimate.)
//!
//! Quotes use `f64`, consistent with the engine's analytic/loop-solver leg math.

use crate::token_id::TokenId;

/// One asset side of a GAMM pool.
#[derive(Clone, Debug)]
pub struct GammAsset {
    /// Ecosystem-agnostic token identity (Cosmos denom for Osmosis).
    pub token: TokenId,
    /// Pool weight (raw GAMM units; only the ratio between sides matters).
    pub weight: u64,
    /// Current reserve of this asset (base units of the denom).
    pub reserve: u128,
    /// Denom exponent (decimal places). Carried for downstream scaling; the
    /// closed-form quote operates in raw base units and does not need it.
    pub exponent: u8,
}

/// An Osmosis GAMM weighted-product pool (detection-only).
#[derive(Clone, Debug)]
pub struct OsmosisGammPool {
    /// Numeric Osmosis pool id.
    pub pool_id: u64,
    /// Pool assets (Osmosis GAMM pools are always 2-asset for our purposes).
    pub assets: Vec<GammAsset>,
    /// Pool swap fee in basis points (e.g. 0.002 → 20 bps, 0.003 → 30 bps).
    pub swap_fee_bps: u32,
}

impl OsmosisGammPool {
    /// Closed-form Balancer `calcOutGivenIn` for swapping `dx` (base units) of
    /// the asset at `in_idx` into the *other* asset. Applies the pool swap fee
    /// only (no taker fee). Returns the output in the other asset's base units,
    /// floored to an integer (matching the chain's truncating behaviour).
    ///
    /// Returns 0 for a degenerate request (bad index, empty reserves, or a pool
    /// that is not exactly 2-asset).
    pub fn quote_out(&self, in_idx: usize, dx: u128) -> u128 {
        if self.assets.len() != 2 || in_idx > 1 {
            return 0;
        }
        let out_idx = 1 - in_idx;
        let a_in = &self.assets[in_idx];
        let a_out = &self.assets[out_idx];

        let r_in = a_in.reserve as f64;
        let r_out = a_out.reserve as f64;
        if r_in <= 0.0 || r_out <= 0.0 || dx == 0 {
            return 0;
        }

        // Amount in after the pool swap fee.
        let fee_frac = self.swap_fee_bps as f64 / 10_000.0;
        let dx_after_fee = (dx as f64) * (1.0 - fee_frac);

        let w_in = a_in.weight as f64;
        let w_out = a_out.weight as f64;
        if w_in <= 0.0 || w_out <= 0.0 {
            return 0;
        }

        // Balancer calcOutGivenIn.
        // base = R_in / (R_in + dx*(1-fee)); out = R_out * (1 - base^(w_in/w_out)).
        let base = r_in / (r_in + dx_after_fee);
        let exp = w_in / w_out;
        let out = r_out * (1.0 - base.powf(exp));
        if out <= 0.0 {
            0
        } else {
            out.floor() as u128
        }
    }

    /// Construct a 2-asset pool directly from raw `(reserve, weight)` pairs for
    /// each side plus a swap fee — used by unit tests and discovery wiring.
    ///
    /// Tokens are synthesized as interned Cosmos denoms (`gamm-test/in`,
    /// `gamm-test/out`) so the pool carries real `TokenId`s.
    pub fn new_test(r_in: u128, w_in: u64, r_out: u128, w_out: u64, fee_bps: u32) -> Self {
        OsmosisGammPool {
            pool_id: 0,
            assets: vec![
                GammAsset {
                    token: TokenId::cosmos("gamm-test/in"),
                    weight: w_in,
                    reserve: r_in,
                    exponent: 6,
                },
                GammAsset {
                    token: TokenId::cosmos("gamm-test/out"),
                    weight: w_out,
                    reserve: r_out,
                    exponent: 6,
                },
            ],
            swap_fee_bps: fee_bps,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 50/50 GAMM reduces to constant product. Golden captured from the LIVE
    /// Osmosis poolmanager estimate for pool 1 (ATOM/OSMO, swap_fee 0.002):
    ///
    /// ```text
    /// GET /osmosis/poolmanager/v1beta1/1/estimate/swap_exact_amount_in_with_primitive_types
    ///     token_in=1000000000uosmo
    ///     routes_pool_id=1
    ///     routes_token_out_denom=ibc/27394FB092D2ECCD56123C74F36E4C1F926001CEADA9CA97EA622B25F41E5EB2
    ///  -> {"token_out_amount":"23333500"}   (block height 64195006)
    /// ```
    ///
    /// Reserves at that block: uosmo=10_016_544_548_255, ATOM=236_101_380_001.
    /// The poolmanager figure applies the 0.0015–0.008 taker fee on the input
    /// FIRST, then the 0.002 swap fee in the GAMM curve. Our `quote_out` models
    /// the pure GAMM curve (swap fee only); composing it with the live taker
    /// fee (0.008 for the ATOM/OSMO pair) reproduces the on-chain integer
    /// EXACTLY — proving the closed form matches the chain.
    #[test]
    fn gamm_out_given_in_50_50() {
        const R_OSMO: u128 = 10_016_544_548_255;
        const R_ATOM: u128 = 236_101_380_001;
        const TAKER_BPS: u32 = 80; // 0.008 taker fee on the ATOM/OSMO pair

        let p = OsmosisGammPool::new_test(R_OSMO, 1, R_ATOM, 1, /*fee_bps*/ 20);

        // Pure GAMM closed form (swap fee only), 1.0 OSMO (1e9 uosmo) in.
        let pure = p.quote_out(0, 1_000_000_000);
        // Independently computed expected: r_out*eff/(r_in+eff), eff=dx*(1-0.002).
        assert_eq!(pure, 23_521_654);

        // Compose with the live taker fee: emulate the poolmanager path by
        // shrinking the input by the taker fee, then running the GAMM curve.
        let dx_after_taker = 1_000_000_000u128 * (10_000 - TAKER_BPS) as u128 / 10_000;
        let live = p.quote_out(0, dx_after_taker);
        // Live on-chain golden from the LCD estimate endpoint.
        assert_eq!(live, 23_333_500);
    }

    /// Non-50/50 (30/70) weighted pool. Golden captured from the LIVE Osmosis
    /// poolmanager estimate for pool 6 (swap_fee 0.003, weights 0.3/0.7):
    ///
    /// ```text
    /// GET /osmosis/poolmanager/v1beta1/6/estimate/swap_exact_amount_in_with_primitive_types
    ///     token_in=100000000<ibc/27394...>   (the w=0.3 asset)
    ///     routes_pool_id=6
    ///     routes_token_out_denom=ibc/9712... (the w=0.7 asset)
    ///  -> {"token_out_amount":"3024917127782"}
    /// ```
    ///
    /// Reserves: in(27394)=4_062_202_169 (w=0.3), out(9712)=293_040_570_665_519
    /// (w=0.7). Taker fee for the pair = 0.0015. The full weighted Balancer
    /// `calcOutGivenIn` (with the fractional w_in/w_out exponent) composed with
    /// the taker fee reproduces the chain to ~13 significant figures — the
    /// residual ppm-scale gap is Osmosis's `BigDec` Pow vs `f64::powf`. We
    /// assert that relative match here; the exact-integer assertion lives in the
    /// 50/50 test (exponent = 1, no fractional Pow).
    #[test]
    fn gamm_out_given_in_30_70() {
        const R_IN: u128 = 4_062_202_169; // weight 0.3 side
        const R_OUT: u128 = 293_040_570_665_519; // weight 0.7 side
        const TAKER_BPS: u32 = 15; // 0.0015

        // weights 0.3 / 0.7 (raw GAMM units share a common factor; ratio is what matters)
        let p = OsmosisGammPool::new_test(R_IN, 3, R_OUT, 7, /*fee_bps*/ 30);

        // Pure GAMM weighted quote, independently computed:
        //   eff = 1e8*(1-0.003); out = R_OUT*(1-(R_IN/(R_IN+eff))^(0.3/0.7))
        let pure = p.quote_out(0, 100_000_000);
        assert_eq!(pure, 3_029_383_385_555);

        // Compose with the taker fee to compare against the live golden.
        let dx_after_taker = 100_000_000u128 * (10_000 - TAKER_BPS) as u128 / 10_000;
        let live = p.quote_out(0, dx_after_taker) as f64;
        let golden = 3_024_917_127_782.0f64;
        let rel = (live - golden).abs() / golden;
        assert!(
            rel < 1.0e-6,
            "30/70 GAMM closed-form vs live golden rel err {rel} too large (live={live}, golden={golden})"
        );
    }

    #[test]
    fn quote_out_degenerate_inputs() {
        let p = OsmosisGammPool::new_test(1_000_000, 1, 2_000_000, 1, 30);
        assert_eq!(p.quote_out(0, 0), 0); // zero input
        assert_eq!(p.quote_out(5, 1_000), 0); // bad index
        let empty = OsmosisGammPool::new_test(0, 1, 2_000_000, 1, 30);
        assert_eq!(empty.quote_out(0, 1_000), 0); // empty reserve
    }
}
