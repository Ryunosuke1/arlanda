//! Osmosis concentrated-liquidity (CL) pool and its V3-style virtual-reserve
//! `out-given-in` quote.
//!
//! Osmosis CL is Uniswap-V3-like: liquidity is concentrated between discrete
//! ticks and the pool tracks a `current_sqrt_price` (a plain decimal `sqrt(P)`,
//! NOT the X96-scaled fixed point that Uniswap stores) plus the active-range
//! `current_tick_liquidity` (`L`). Price `P` is quoted as token1-per-token0.
//!
//! For the loop solver we only need a *local* (in-range / single-tick) quote to
//! find candidate cycles — the same single-range virtual-reserve approximation
//! the engine already uses for Uniswap V3 / iZiSwap (`src/pools/uniswap_v3.rs`,
//! `src/pools/iziswap.rs`). With `sqrtP` unscaled the V3 closed form is:
//!
//! ```text
//!   token0 → token1:  out = P·L·dx' / (L + sqrtP·dx')
//!   token1 → token0:  out =   L·dx' / (L·P − sqrtP·dx')
//! ```
//!
//! where `P = sqrtP²` and `dx'` is the input after the pool spread fee. This is
//! a **single-tick approximation**: it assumes the swap does not cross an
//! initialized tick, which holds for the small probe sizes the cycle-finder
//! uses. We deliberately do NOT traverse ticks in Rust — the EXACT amount-out
//! (with tick crossings) comes from the poolmanager LCD `estimate` at confirm
//! time. The unit test below cross-checks the in-range form against that live
//! estimate.
//!
//! As with GAMM this models only the pool **spread fee** (`spread_factor`); the
//! poolmanager **taker fee** is a routing-layer concern applied to the input
//! before the curve. The golden cross-check composes the two and reproduces the
//! live integer to machine precision.
//!
//! Quotes use `f64`, consistent with the engine's analytic/loop-solver leg math.

use crate::token_id::TokenId;

/// An Osmosis concentrated-liquidity pool (detection-only).
#[derive(Clone, Debug)]
pub struct OsmosisClPool {
    /// Numeric Osmosis pool id.
    pub pool_id: u64,
    /// `token0` identity (Cosmos denom). Price is token1-per-token0.
    pub token0: TokenId,
    /// `token1` identity (Cosmos denom).
    pub token1: TokenId,
    /// Current price's square root, as a plain decimal `sqrt(P)` (NOT X96).
    pub sqrt_price: f64,
    /// Active-range liquidity `L` (`current_tick_liquidity`).
    pub liquidity: f64,
    /// Tick spacing (carried for downstream tick math; not used by the
    /// single-tick quote).
    pub tick_spacing: u64,
    /// Pool spread fee in basis points (e.g. `spread_factor` 0.002 → 20 bps).
    pub swap_fee_bps: u32,
    /// `(token0, token1)` denom exponents (decimal places). Carried for
    /// downstream scaling; the virtual-reserve quote works in raw base units.
    pub decimals: (u8, u8),
}

impl OsmosisClPool {
    /// Single-tick (in-range) V3 virtual-reserve `out-given-in` for swapping
    /// `dx` (base units) of the asset at `in_idx` (0 = token0, 1 = token1) into
    /// the other asset. Applies the pool spread fee only (no taker fee). Returns
    /// the output in the other asset's base units, floored to an integer
    /// (matching the chain's truncating behaviour).
    ///
    /// Returns 0 for a degenerate request (bad index, zero liquidity / price, or
    /// an input large enough to drain the single-range token0 reserve, where the
    /// local model breaks down and the real chain would cross ticks).
    pub fn quote_out(&self, in_idx: usize, dx: u128) -> u128 {
        if in_idx > 1 {
            return 0;
        }
        let sp = self.sqrt_price;
        let liq = self.liquidity;
        if !(sp > 0.0 && liq > 0.0) || dx == 0 {
            return 0;
        }

        // Amount in after the pool spread fee.
        let fee_frac = self.swap_fee_bps as f64 / 10_000.0;
        let dx_after_fee = (dx as f64) * (1.0 - fee_frac);
        let p = sp * sp;

        let out = if in_idx == 0 {
            // token0 → token1: out = P·L·dx' / (L + sqrtP·dx')
            let denom = liq + sp * dx_after_fee;
            if denom <= 0.0 {
                0.0
            } else {
                p * liq * dx_after_fee / denom
            }
        } else {
            // token1 → token0: out = L·dx' / (L·P − sqrtP·dx')
            let denom = liq * p - sp * dx_after_fee;
            if denom <= 0.0 {
                0.0
            } else {
                liq * dx_after_fee / denom
            }
        };

        if out.is_finite() && out > 0.0 {
            out.floor() as u128
        } else {
            0
        }
    }

    /// Construct a pool directly from raw fields — used by unit tests and
    /// discovery wiring. Tokens are synthesized as interned Cosmos denoms
    /// (`cl-test/0`, `cl-test/1`) so the pool carries real `TokenId`s.
    pub fn new_test(sqrt_price: f64, liquidity: f64, fee_bps: u32, tick_spacing: u64) -> Self {
        OsmosisClPool {
            pool_id: 0,
            token0: TokenId::cosmos("cl-test/0"),
            token1: TokenId::cosmos("cl-test/1"),
            sqrt_price,
            liquidity,
            tick_spacing,
            swap_fee_bps: fee_bps,
            decimals: (6, 6),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// In-range V3 virtual-reserve quote vs the LIVE Osmosis poolmanager
    /// estimate for CL pool 1134 (uosmo/ibc-…25DC5, spread_factor 0.002):
    ///
    /// ```text
    /// GET /osmosis/poolmanager/v1beta1/1134/estimate/
    ///       swap_exact_amount_in_with_primitive_types
    ///     token_in=1000000uosmo
    ///     routes_pool_id=1134
    ///     routes_token_out_denom=ibc/EA1D43981D5C9A1C4AAEA9C23BB1D4FA126BA9BC7020A25E0AE4AA841EA25DC5
    ///  -> {"token_out_amount":"25502389847282"}   (~block height 64272164)
    /// ```
    ///
    /// State at that block: L=19449553849908931.36510656…,
    /// current_sqrt_price=5075.389648418871350378…, spread_factor 0.002.
    /// The poolmanager applies the 0.008 taker fee (OSMO pairs) on the input
    /// FIRST, then the 0.002 spread fee in the CL curve. Our `quote_out` models
    /// the pure spread-fee curve; composing it with the live taker fee
    /// reproduces the on-chain integer to ~1e-14 relative — proving the
    /// single-tick virtual-reserve form matches the chain in range.
    #[test]
    fn cl_out_given_in_in_range() {
        const SQRT_P: f64 = 5075.389648418871350378374809347456288122;
        const LIQ: f64 = 19449553849908931.365106567059294014;
        const TAKER_BPS: u32 = 80; // 0.008 taker fee on OSMO pairs

        let p = OsmosisClPool::new_test(SQRT_P, LIQ, /*fee_bps*/ 20, /*tick_spacing*/ 100);

        // Pure spread-fee curve (no taker), 1.0 OSMO (1e6 uosmo) of token0 in.
        let pure = p.quote_out(0, 1_000_000);
        assert_eq!(pure, 25_708_054_227_973);

        // Compose with the live taker fee: shrink the input by the taker fee,
        // then run the CL curve — emulating the poolmanager path.
        let dx_after_taker = 1_000_000u128 * (10_000 - TAKER_BPS) as u128 / 10_000;
        let live = p.quote_out(0, dx_after_taker);
        // Live on-chain golden from the LCD estimate endpoint.
        assert_eq!(live, 25_502_389_847_282);
    }

    #[test]
    fn cl_quote_round_trips_directions() {
        // P = 4 (sqrtP = 2): token0 is worth 4 token1.
        let p = OsmosisClPool::new_test(2.0, 1_000_000_000_000.0, 0, 100);
        // Selling a little token0 yields ~4x token1.
        let out01 = p.quote_out(0, 1_000_000);
        assert!(out01 > 3_900_000 && out01 < 4_000_001, "out01={out01}");
        // Selling a little token1 yields ~0.25x token0.
        let out10 = p.quote_out(1, 1_000_000);
        assert!(out10 > 240_000 && out10 < 250_001, "out10={out10}");
    }

    #[test]
    fn cl_quote_degenerate_inputs() {
        let p = OsmosisClPool::new_test(2.0, 1_000_000_000.0, 20, 100);
        assert_eq!(p.quote_out(0, 0), 0); // zero input
        assert_eq!(p.quote_out(5, 1_000), 0); // bad index
        let empty = OsmosisClPool::new_test(2.0, 0.0, 20, 100);
        assert_eq!(empty.quote_out(0, 1_000), 0); // zero liquidity
        let no_price = OsmosisClPool::new_test(0.0, 1_000_000.0, 20, 100);
        assert_eq!(no_price.quote_out(0, 1_000), 0); // zero price
    }

    /// Offline construction test: fields round-trip onto the struct.
    #[test]
    fn cl_construction() {
        let p = OsmosisClPool {
            pool_id: 1134,
            token0: TokenId::cosmos("uosmo"),
            token1: TokenId::cosmos("ibc/EA1D"),
            sqrt_price: 5075.389648418871,
            liquidity: 19449553849908931.0,
            tick_spacing: 100,
            swap_fee_bps: 20,
            decimals: (6, 6),
        };
        assert_eq!(p.pool_id, 1134);
        assert_eq!(p.token0, TokenId::cosmos("uosmo"));
        assert_eq!(p.tick_spacing, 100);
        assert_eq!(p.swap_fee_bps, 20);
        assert!(p.quote_out(0, 1_000_000) > 0);
    }

    /// Gated live test: hit the real poolmanager estimate for CL pool 1134 and
    /// assert our in-range quote (composed with the taker fee) matches within a
    /// small relative tolerance. State is re-fetched live, so the match is a
    /// loose rel-err bound (price moves between blocks). Runs only when
    /// `COSMOS_LIVE=1`.
    #[tokio::test]
    async fn cl_quote_matches_live_estimate() {
        if std::env::var("COSMOS_LIVE").is_err() {
            return; // gated
        }
        use crate::cosmos::client::CosmosLcdClient;
        use serde::Deserialize;

        const POOL_ID: u64 = 1134;
        const TOKEN1: &str =
            "ibc/EA1D43981D5C9A1C4AAEA9C23BB1D4FA126BA9BC7020A25E0AE4AA841EA25DC5";
        const TAKER_BPS: u32 = 80;
        const DX: u128 = 1_000_000;

        let client = CosmosLcdClient::new("https://lcd.osmosis.zone");

        // 1) Fetch fresh pool state.
        #[derive(Deserialize)]
        struct PoolsResp {
            #[serde(default)]
            pools: Vec<RawCl>,
        }
        #[derive(Deserialize)]
        struct RawCl {
            #[serde(default)]
            id: Option<String>,
            #[serde(default)]
            current_tick_liquidity: Option<String>,
            #[serde(default)]
            current_sqrt_price: Option<String>,
            #[serde(default)]
            spread_factor: Option<String>,
            #[serde(default)]
            tick_spacing: Option<String>,
        }
        let resp: PoolsResp = client
            .get_json("/osmosis/concentratedliquidity/v1beta1/pools?pagination.limit=200")
            .await
            .unwrap();
        let raw = resp
            .pools
            .iter()
            .find(|p| p.id.as_deref() == Some("1134"))
            .expect("CL pool 1134 should exist");
        let sqrt_price: f64 = raw.current_sqrt_price.as_deref().unwrap().parse().unwrap();
        let liquidity: f64 = raw.current_tick_liquidity.as_deref().unwrap().parse().unwrap();
        let fee_bps =
            (raw.spread_factor.as_deref().unwrap().parse::<f64>().unwrap() * 10_000.0).round()
                as u32;
        let tick_spacing: u64 = raw.tick_spacing.as_deref().unwrap().parse().unwrap();

        let pool = OsmosisClPool {
            pool_id: POOL_ID,
            token0: TokenId::cosmos("uosmo"),
            token1: TokenId::cosmos(TOKEN1),
            sqrt_price,
            liquidity,
            tick_spacing,
            swap_fee_bps: fee_bps,
            decimals: (6, 6),
        };

        // 2) Live golden from the poolmanager estimate.
        #[derive(Deserialize)]
        struct EstResp {
            token_out_amount: String,
        }
        let path = format!(
            "/osmosis/poolmanager/v1beta1/{POOL_ID}/estimate/swap_exact_amount_in_with_primitive_types?token_in={DX}uosmo&routes_pool_id={POOL_ID}&routes_token_out_denom={}",
            urlencode(TOKEN1)
        );
        let est: EstResp = client.get_json(&path).await.unwrap();
        let golden: f64 = est.token_out_amount.parse().unwrap();

        // 3) Our in-range quote composed with the taker fee.
        let dx_after_taker = DX * (10_000 - TAKER_BPS) as u128 / 10_000;
        let ours = pool.quote_out(0, dx_after_taker) as f64;

        let rel = (ours - golden).abs() / golden;
        assert!(
            rel < 1.0e-3,
            "CL in-range quote vs live estimate rel err {rel} too large (ours={ours}, golden={golden})"
        );
    }

    /// Percent-encode `/` for the IBC denom in the live test URL.
    #[cfg(test)]
    fn urlencode(s: &str) -> String {
        s.replace('/', "%2F")
    }
}
