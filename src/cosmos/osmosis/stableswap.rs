//! Osmosis stableswap pool and its closed-form `out-given-in` quote.
//!
//! Osmosis stableswap pools use a Solidly/Curve-style scaled invariant. Each
//! asset carries a per-asset `scaling_factor`; the curve operates on the
//! *scaled* reserves `x_i = reserve_i / scaling_factor_i`, on which the 2-asset
//! invariant is the Solidly cubic
//!
//! ```text
//!   f(x, y) = x^3·y + x·y^3 = k
//! ```
//!
//! (the same invariant the engine's VelodromeV2Stable / Curve stable legs use,
//! see `src/pools/velodrome_v2_stable.rs`). The scaling factors normalize away
//! the assets' differing decimals / pegs so a $1↔$1 stable pair sits at the
//! symmetric point of the curve. A swap of `dx` (raw base units) of the input
//! asset (after the pool swap fee) is:
//!
//! ```text
//!   x_in'  = reserve_in / sf_in + dx·(1-fee) / sf_in
//!   y_out' = solve_y(x_in', k)                       // cubic root
//!   out    = (reserve_out / sf_out − y_out') · sf_out
//! ```
//!
//! `solve_y` is the closed-form (Cardano) root of the depressed cubic
//! `y^3 + x^2·y − k/x = 0`, identical to the Velodrome V2 stable solver — no
//! Newton iteration needed for the 2-asset case.
//!
//! As with GAMM/CL this models only the pool **swap fee**; the poolmanager
//! **taker fee** is a routing-layer concern applied to the input before the
//! curve. The golden cross-check composes the two and reproduces the live
//! poolmanager estimate.
//!
//! Quotes use `f64`, consistent with the engine's analytic/loop-solver leg math.

use crate::token_id::TokenId;

/// One asset side of an Osmosis stableswap pool.
#[derive(Clone, Debug)]
pub struct StableAsset {
    /// Ecosystem-agnostic token identity (Cosmos denom for Osmosis).
    pub token: TokenId,
    /// Current reserve of this asset (base units of the denom).
    pub reserve: u128,
    /// Per-asset scaling factor that normalizes reserves onto the shared curve.
    /// The invariant operates on `reserve / scaling_factor`.
    pub scaling_factor: u64,
    /// Denom exponent (decimal places). Carried for downstream scaling; the
    /// closed-form quote operates in scaled reserve units and does not need it.
    pub exponent: u8,
}

/// An Osmosis stableswap pool (detection-only). 2-asset for our purposes.
#[derive(Clone, Debug)]
pub struct OsmosisStablePool {
    /// Numeric Osmosis pool id.
    pub pool_id: u64,
    /// Pool assets (we model the 2-asset stableswap shape).
    pub assets: Vec<StableAsset>,
    /// Pool swap fee in basis points (e.g. 0.0005 → 5 bps, 0.003 → 30 bps).
    pub swap_fee_bps: u32,
}

impl OsmosisStablePool {
    /// Solidly stable invariant `f(x, y) = x^3·y + x·y^3` on scaled reserves.
    fn f(x: f64, y: f64) -> f64 {
        if x <= 0.0 || y <= 0.0 {
            return 0.0;
        }
        x * x * x * y + x * y * y * y
    }

    /// Closed-form (Cardano) root of `x·y^3 + x^3·y = k` solved for `y` given a
    /// new `x` and invariant `k`. Reduces to the depressed cubic
    /// `y^3 + x^2·y − k/x = 0`. Mirrors the Velodrome V2 stable solver.
    fn solve_y(x: f64, k: f64) -> f64 {
        if x <= 0.0 || k <= 0.0 {
            return 0.0;
        }
        let p = x * x;
        let q = -k / x;
        let half_q = q / 2.0;
        let p_3 = p / 3.0;
        let disc = half_q * half_q + p_3 * p_3 * p_3;
        let sqrt_disc = disc.sqrt();
        let u = (-half_q + sqrt_disc).cbrt();
        let v = (-half_q - sqrt_disc).cbrt();
        u + v
    }

    /// Closed-form stableswap `out-given-in` for swapping `dx` (base units) of
    /// the asset at `in_idx` into the *other* asset. Applies the pool swap fee
    /// only (no taker fee). Returns the output in the other asset's base units,
    /// floored to an integer (matching the chain's truncating behaviour).
    ///
    /// Returns 0 for a degenerate request (bad index, empty reserves / scaling
    /// factors, or a pool that is not exactly 2-asset).
    pub fn quote_out(&self, in_idx: usize, dx: u128) -> u128 {
        if self.assets.len() != 2 || in_idx > 1 {
            return 0;
        }
        let out_idx = 1 - in_idx;
        let a_in = &self.assets[in_idx];
        let a_out = &self.assets[out_idx];

        let sf_in = a_in.scaling_factor as f64;
        let sf_out = a_out.scaling_factor as f64;
        if sf_in <= 0.0 || sf_out <= 0.0 || dx == 0 {
            return 0;
        }

        // Scaled reserves on the shared curve.
        let x_in = a_in.reserve as f64 / sf_in;
        let x_out = a_out.reserve as f64 / sf_out;
        if x_in <= 0.0 || x_out <= 0.0 {
            return 0;
        }

        // Invariant from the current (scaled) reserves.
        let k = Self::f(x_in, x_out);
        if k <= 0.0 {
            return 0;
        }

        // Apply the pool swap fee to the input, then scale onto the curve.
        let fee_frac = self.swap_fee_bps as f64 / 10_000.0;
        let dx_after_fee = (dx as f64) * (1.0 - fee_frac);
        if dx_after_fee <= 0.0 {
            return 0;
        }
        let new_x_in = x_in + dx_after_fee / sf_in;

        // Solve the invariant for the new (scaled) out-reserve, then unscale the
        // delta back to the out asset's base units.
        let new_x_out = Self::solve_y(new_x_in, k);
        let out_scaled = x_out - new_x_out;
        if !(out_scaled.is_finite() && out_scaled > 0.0) {
            return 0;
        }
        let out = out_scaled * sf_out;
        if out.is_finite() && out > 0.0 {
            out.floor() as u128
        } else {
            0
        }
    }

    /// Construct a 2-asset pool directly from raw `(reserve, scaling_factor)`
    /// pairs for each side plus a swap fee — used by unit tests and discovery
    /// wiring. Tokens are synthesized as interned Cosmos denoms
    /// (`stable-test/in`, `stable-test/out`) so the pool carries real
    /// `TokenId`s.
    pub fn new_test(
        r_in: u128,
        sf_in: u64,
        r_out: u128,
        sf_out: u64,
        fee_bps: u32,
    ) -> Self {
        OsmosisStablePool {
            pool_id: 0,
            assets: vec![
                StableAsset {
                    token: TokenId::cosmos("stable-test/in"),
                    reserve: r_in,
                    scaling_factor: sf_in,
                    exponent: 6,
                },
                StableAsset {
                    token: TokenId::cosmos("stable-test/out"),
                    reserve: r_out,
                    scaling_factor: sf_out,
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

    /// Offline 2-asset symmetric stableswap: equal reserves + equal scaling
    /// factors sit at the symmetric point of the Solidly curve, so a small swap
    /// is ~1:1 and a large swap shows the curve's characteristic LOW slippage
    /// (far below the constant-product `dx/(R+dx)` slope). Values computed
    /// independently from the closed form.
    #[test]
    fn stable_out_given_in_symmetric() {
        const R: u128 = 1_000_000_000;

        // No fee, 1.0 unit (1e6) in: ~1:1 (one base unit lost to the floor).
        let p = OsmosisStablePool::new_test(R, 1, R, 1, /*fee_bps*/ 0);
        assert_eq!(p.quote_out(0, 1_000_000), 999_999);

        // 30 bps fee, 1e6 in: ~1:1 minus the 0.3% fee.
        let pf = OsmosisStablePool::new_test(R, 1, R, 1, /*fee_bps*/ 30);
        assert_eq!(pf.quote_out(0, 1_000_000), 996_999);

        // Large swap (100e6 = 10% of reserves), no fee: only ~0.05% slippage,
        // i.e. WAY less than the ~9% a constant-product pool would lose. This is
        // the stableswap curve's defining property.
        let big = p.quote_out(0, 100_000_000);
        assert_eq!(big, 99_950_051);
        // Sanity: stableswap output beats the constant-product output for the
        // same swap by a wide margin.
        let cp = (R as f64) * 100_000_000.0 / (R as f64 + 100_000_000.0);
        assert!(
            (big as f64) > cp * 1.08,
            "stableswap {big} should far exceed constant-product {cp}"
        );
    }

    #[test]
    fn stable_quote_round_trips_directions() {
        // Symmetric pool, no fee: both directions give the same ~1:1 quote.
        let p = OsmosisStablePool::new_test(500_000_000, 1, 500_000_000, 1, 0);
        let out01 = p.quote_out(0, 1_000_000);
        let out10 = p.quote_out(1, 1_000_000);
        assert_eq!(out01, out10);
        assert!(out01 > 990_000 && out01 <= 1_000_000, "out01={out01}");
    }

    /// Scaling factors normalize differing decimals: with `sf_out = 1000` the
    /// out asset has 1000× more raw base units per scaled unit, so a swap that
    /// is ~1:1 in *scaled* terms returns ~1000× the input in raw out units.
    #[test]
    fn stable_quote_respects_scaling_factors() {
        // in: sf=1 (reserve 1e9 → scaled 1e9), out: sf=1000 (reserve 1e12 →
        // scaled 1e9). The pool is value-symmetric in scaled terms. A 1e6 raw
        // input is ~1:1 on the curve, then the scaled out-delta is multiplied
        // back by sf_out=1000 → ~1e9 raw out units.
        let p = OsmosisStablePool::new_test(1_000_000_000, 1, 1_000_000_000_000, 1000, 0);
        let out = p.quote_out(0, 1_000_000);
        // 999_999.999… scaled × 1000 → 999_999_999 raw out base units.
        assert_eq!(out, 999_999_999);
    }

    #[test]
    fn stable_quote_degenerate_inputs() {
        let p = OsmosisStablePool::new_test(1_000_000, 1, 2_000_000, 1, 30);
        assert_eq!(p.quote_out(0, 0), 0); // zero input
        assert_eq!(p.quote_out(5, 1_000), 0); // bad index
        let empty = OsmosisStablePool::new_test(0, 1, 2_000_000, 1, 30);
        assert_eq!(empty.quote_out(0, 1_000), 0); // empty reserve
        let bad_sf = OsmosisStablePool::new_test(1_000_000, 0, 2_000_000, 1, 30);
        assert_eq!(bad_sf.quote_out(0, 1_000), 0); // zero scaling factor
    }

    /// Gated live test: hit the real poolmanager estimate for a known Osmosis
    /// stableswap pool and assert our closed-form quote (composed with the taker
    /// fee) matches within a small relative tolerance. State is re-fetched live
    /// from the stableswap pools endpoint, so the match is a loose rel-err bound
    /// (reserves move between blocks). Runs only when `COSMOS_LIVE=1`.
    #[tokio::test]
    async fn stable_quote_matches_live_estimate() {
        if std::env::var("COSMOS_LIVE").is_err() {
            return; // gated
        }
        use crate::cosmos::client::CosmosLcdClient;
        use serde::Deserialize;

        let client = CosmosLcdClient::new("https://lcd.osmosis.zone");

        // 1) Find a live stableswap pool from the pools list. Stableswap pools
        //    carry `pool_liquidity` (a coin array) + `scaling_factors`.
        #[derive(Deserialize)]
        struct PoolsResp {
            #[serde(default)]
            pools: Vec<RawPool>,
        }
        #[derive(Deserialize)]
        struct RawPool {
            #[serde(rename = "@type", default)]
            type_url: Option<String>,
            #[serde(default)]
            id: Option<String>,
            #[serde(default)]
            pool_params: Option<RawParams>,
            #[serde(default)]
            pool_liquidity: Vec<Coin>,
            #[serde(default)]
            scaling_factors: Vec<String>,
        }
        #[derive(Deserialize)]
        struct RawParams {
            #[serde(default)]
            swap_fee: Option<String>,
        }
        #[derive(Deserialize)]
        struct Coin {
            denom: String,
            amount: String,
        }

        let resp: PoolsResp = client
            .get_json("/osmosis/gamm/v1beta1/pools?pagination.limit=2000")
            .await
            .unwrap();

        // Pick the first 2-asset stableswap pool with non-empty reserves.
        let raw = resp
            .pools
            .iter()
            .find(|p| {
                p.type_url
                    .as_deref()
                    .map(|t| t.to_lowercase().contains("stableswap"))
                    .unwrap_or(false)
                    && p.pool_liquidity.len() == 2
                    && p.scaling_factors.len() == 2
                    && p.pool_liquidity.iter().all(|c| c.amount != "0")
            })
            .expect("expected at least one 2-asset stableswap pool");

        let pool_id: u64 = raw.id.as_deref().unwrap().parse().unwrap();
        let fee_bps = (raw
            .pool_params
            .as_ref()
            .and_then(|pp| pp.swap_fee.as_deref())
            .unwrap_or("0")
            .parse::<f64>()
            .unwrap()
            * 10_000.0)
            .round() as u32;

        let mut assets = Vec::with_capacity(2);
        for (i, c) in raw.pool_liquidity.iter().enumerate() {
            assets.push(StableAsset {
                token: TokenId::cosmos(&c.denom),
                reserve: c.amount.parse().unwrap(),
                scaling_factor: raw.scaling_factors[i].parse().unwrap(),
                exponent: 6,
            });
        }
        let denom_in = raw.pool_liquidity[0].denom.clone();
        let denom_out = raw.pool_liquidity[1].denom.clone();
        let pool = OsmosisStablePool {
            pool_id,
            assets,
            swap_fee_bps: fee_bps,
        };

        // 2) Live golden from the poolmanager estimate. Size the input at ~0.1%
        //    of the in-reserve so we stay well inside the curve.
        let dx: u128 = (pool.assets[0].reserve / 1000).max(1_000_000);
        #[derive(Deserialize)]
        struct EstResp {
            token_out_amount: String,
        }
        let path = format!(
            "/osmosis/poolmanager/v1beta1/{pool_id}/estimate/swap_exact_amount_in_with_primitive_types?token_in={dx}{denom_in}&routes_pool_id={pool_id}&routes_token_out_denom={}",
            urlencode(&denom_out)
        );
        let est: EstResp = client.get_json(&path).await.unwrap();
        let golden: f64 = est.token_out_amount.parse().unwrap();

        // 3) Our closed-form quote. The estimate applies the taker fee on the
        //    input first; stable pairs typically use the 0.0015 default. Compose
        //    it, then compare with a loose tolerance (the estimate also applies
        //    the swap fee that our curve already models).
        const TAKER_BPS: u32 = 15; // 0.0015 default taker fee on stable pairs
        let dx_after_taker = dx * (10_000 - TAKER_BPS) as u128 / 10_000;
        let ours = pool.quote_out(0, dx_after_taker) as f64;

        let rel = (ours - golden).abs() / golden;
        assert!(
            rel < 1.0e-2,
            "stableswap closed-form vs live estimate rel err {rel} too large (ours={ours}, golden={golden}, pool={pool_id})"
        );
    }

    /// Percent-encode `/` for the IBC denom in the live test URL.
    #[cfg(test)]
    fn urlencode(s: &str) -> String {
        s.replace('/', "%2F")
    }
}
