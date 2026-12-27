//! Pricing, gas conversion, probe sizing, liquidity floors.
use std::collections::HashMap;
use alloy::primitives::{Address, U256};
use crate::pool::AnyPool;

/// In-range concentrated-liquidity floor predicate for the topology graph.
///
/// V3, V4 and iZiSwap all expose the same uint128 active `liquidity` (L); a pool
/// below the floor has dust in-range liquidity and reverts `NotEnoughLiquidity` at
/// quote time, so admitting it only wastes validation RPC and pollutes the
/// negative-cycle candidate set. Critically, a dust CL pool's virtual-reserve
/// (`reserves()` from sqrtPrice·L) can be so degenerate that the analytic Möbius
/// invents a giant phantom edge — observed a ~$38.7k phantom from an unfiltered
/// iZiSwap pool that the on-chain Quoter rejected but that crowded real cycles out
/// of the candidate budget (validated 8→5). iZiSwap reuses the V3 floor.
/// Constant-product / Solidly V2 pools carry no stored L, but sqrt(r0·r1) over
/// the raw reserves is exactly the same quantity (for V3, L = sqrt(x·y) over
/// virtual reserves), so the same floor applies to them: a dust V2 pool's spot
/// rate is just as degenerate and its phantom cycles crowd the candidate cap
/// the same way (the CL-only floor left that hole open). Remaining non-CL
/// pools (Curve, Balancer, Maverick, …) carry no comparable L and always
/// pass — their own discovery TVL gate handles them. Note the raw-unit floor
/// is supply/decimals-sensitive (a huge-supply meme side inflates sqrt(r0·r1));
/// it is a dust screen, not a USD TVL gate.
/// Human (decimals-normalized) marginal price of `base` denominated in
/// `quote` — how many human `quote` one human `base` buys at the margin —
/// from the deepest discovered pool pairing the two tokens (depth = the
/// pool's human reserve of `quote`; conversion reliability scales with
/// it). Uses the pool's spot override when one exists (stable pools and
/// hooked V4 pools, whose raw reserve ratio is NOT the price), else the
/// decimals-normalized reserve ratio — the same convention topology
/// pricing uses. `None` when no discovered pool pairs the two tokens.
pub(super) fn deepest_pair_price(
    pools: &[AnyPool],
    overrides: &HashMap<Address, (f64, f64)>,
    base: Address,
    quote: Address,
) -> Option<f64> {
    let mut best: Option<(f64, f64)> = None; // (quote-side human depth, price)
    for p in pools {
        let m = p.metadata();
        let (i_base, i_quote) = if m.tokens[0] == base && m.tokens[1] == quote {
            (0usize, 1usize)
        } else if m.tokens[1] == base && m.tokens[0] == quote {
            (1usize, 0usize)
        } else {
            continue;
        };
        let (r0, r1) = p.reserves();
        let reserves = [r0, r1];
        let decs = [m.token0_decimals, m.token1_decimals];
        let h_quote = crate::pool::u256_to_f64(reserves[i_quote]) / 10f64.powi(decs[i_quote] as i32);
        if h_quote <= 0.0 {
            continue;
        }
        let price = if let Some((r01, r10)) = overrides.get(&m.id) {
            if i_base == 0 { *r01 } else { *r10 }
        } else {
            let h_base = crate::pool::u256_to_f64(reserves[i_base]) / 10f64.powi(decs[i_base] as i32);
            if h_base <= 0.0 {
                continue;
            }
            h_quote / h_base
        };
        if !price.is_finite() || price <= 0.0 {
            continue;
        }
        if best.map_or(true, |(d, _)| h_quote > d) {
            best = Some((h_quote, price));
        }
    }
    best.map(|(_, price)| price)
}

/// Human price of one human `token` denominated in `usdc`: directly from
/// a token/USDC pool, or two-hop via the wrapped native. 1.0 when the
/// token IS the config's USDC. `None` when no pool path exists.
pub(super) fn token_price_in_usdc(
    pools: &[AnyPool],
    overrides: &HashMap<Address, (f64, f64)>,
    token: Address,
    weth: Address,
    usdc: Address,
) -> Option<f64> {
    if token == usdc {
        return Some(1.0);
    }
    if let Some(p) = deepest_pair_price(pools, overrides, token, usdc) {
        return Some(p);
    }
    let in_weth = deepest_pair_price(pools, overrides, token, weth)?;
    let weth_in_usdc = deepest_pair_price(pools, overrides, weth, usdc)?;
    Some(in_weth * weth_in_usdc)
}

/// Factor converting a gas cost in native wei into profit-token wei:
/// `profit_wei = native_wei * factor`. Exactly 1.0 when the profit token
/// IS the chain's wrapped gas token (the default on every wired chain —
/// WETH/WMNT/WBNB/WAVAX are all 1:1 with the gas token at 18 decimals).
/// Otherwise derived from the deepest pool path native → profit (direct,
/// or via USDC), scaled by the two tokens' decimals. `None` when no pool
/// path exists; the caller then keeps the legacy 1:1 assumption and says
/// so, rather than silently mispricing gas.
pub(super) fn gas_to_profit_factor(
    pools: &[AnyPool],
    overrides: &HashMap<Address, (f64, f64)>,
    profit: Address,
    weth: Address,
    usdc: Address,
    profit_decimals: u32,
) -> Option<f64> {
    if profit == weth {
        return Some(1.0);
    }
    // Human price of 1 native (human) denominated in the profit token.
    let human = if profit == usdc {
        deepest_pair_price(pools, overrides, weth, usdc)?
    } else if let Some(p) = deepest_pair_price(pools, overrides, weth, profit) {
        p
    } else {
        let weth_in_usdc = deepest_pair_price(pools, overrides, weth, usdc)?;
        let usdc_in_profit = deepest_pair_price(pools, overrides, usdc, profit)?;
        weth_in_usdc * usdc_in_profit
    };
    // native wei → human native (÷10^18) → human profit (×human) → profit wei.
    let factor = human * 10f64.powi(profit_decimals as i32 - 18);
    if factor.is_finite() && factor > 0.0 {
        Some(factor)
    } else {
        None
    }
}

/// Scale a wei amount by an f64 factor (gas-gate conversions only — the
/// gate already carries a 25% revm buffer, so f64 precision is ample).
pub(super) fn scale_wei_by_factor(v: U256, factor: f64) -> U256 {
    if (factor - 1.0).abs() < 1e-12 {
        return v;
    }
    let scaled = crate::pool::u256_to_f64(v) * factor;
    if scaled.is_finite() && scaled >= 0.0 {
        U256::from(scaled as u128)
    } else {
        v
    }
}

/// Probe sizes for one candidate cycle in the revm size search.
///
/// Non-V4 cycles sweep `min_shift..=max_shift` around the solver seed.
/// V4-containing cycles were historically probed at the seed only
/// ("can't be resized via the TAKE seed alone"), but since the encoder
/// dynamic-leg fix (amount_in == 0 legs encode as full-balance dynamic,
/// PR #69) resizing leg 0 resizes the whole cycle, so they get a
/// DOWNWARD ladder instead: the analytic optimum is a within-tick
/// upper bound and thin CL pools peak far below the seed (Unichain
/// 2026-12-16: seed 0.008192 ETH was 2,109× the entry pool's virtual
/// WETH reserve; the real gross peak was ~5 orders below the analytic
/// prediction). Shifts -16..=0 step 4 (seed/65,536 .. seed, 5 probes)
/// bracket that peak without multiplying revm calls.
pub(super) fn cycle_probe_sizes(base: U256, has_v4: bool, min_shift: i32, max_shift: i32, step: i32) -> Vec<U256> {
    let (lo, hi, st) = if has_v4 { (-16, 0, 4) } else { (min_shift, max_shift, step.max(1)) };
    let mut out = Vec::new();
    let mut k = lo;
    while k <= hi {
        let s = if k < 0 { base >> ((-k) as usize) } else { base << (k as usize) };
        if !s.is_zero() {
            out.push(s);
        }
        k += st;
    }
    if out.is_empty() && !base.is_zero() {
        out.push(base);
    }
    out
}

#[cfg(test)]
pub(super) fn passes_cl_liquidity_floor(pool: &AnyPool, min_v3: u128, min_v4: u128) -> bool {
    passes_liquidity_floor(pool, min_v3, min_v4, 0)
}

/// Liquidity-floor predicate for the topology graph: CL pools by active L,
/// constant-product / Solidly V2 pools by sqrt(r0·r1) over raw reserves (same
/// units as CL L), everything else passes. A 0 floor disables that leg.
pub(super) fn passes_liquidity_floor(pool: &AnyPool, min_v3: u128, min_v4: u128, min_v2: u128) -> bool {
    match pool {
        AnyPool::UniswapV3(v3) => v3.liquidity >= min_v3,
        AnyPool::UniswapV4(v4) => v4.liquidity >= min_v4,
        AnyPool::PancakeInfinity(p) => p.liquidity >= min_v4,
        // Algebra CL liquidity is V3-scale active liquidity.
        AnyPool::Algebra(p) => p.inner.liquidity >= min_v3,
        AnyPool::IziSwap(p) => p.liquidity >= min_v3,
        // Liquidity Book: the active-bin spot is exact, but a dust pool's
        // active id can sit far from market (stale one-sided bins), which
        // would surface phantom cycles. Require real depth in the fetched
        // bin window, valued in whole tokenY units (tokenY is a factory
        // quote asset). `LB_MIN_WINDOW_VALUE_Y` overrides (default 1.0).
        // Solana CL (Raydium CLMM / Orca Whirlpool): active liquidity L is
        // V3-scale; dust-L pools have degenerate spot prices far from market
        // (measured 2026-12-27: a $32k-TVL CLMM pool with L=1.6e9 quoted
        // 2.53x the Jupiter oracle for 1 SOL) and fill the candidate cap
        // with phantom cycles. Same floor as V3.
        AnyPool::Solana(p) => match p.curve {
            crate::solana::pool::SolanaCurve::Concentrated { liquidity, .. } => {
                liquidity >= min_v3
            }
            _ => true,
        },
        AnyPool::LiquidityBook(p) => {
            let min = std::env::var("LB_MIN_WINDOW_VALUE_Y")
                .ok()
                .and_then(|s| s.parse::<f64>().ok())
                .filter(|v| *v >= 0.0)
                .unwrap_or(1.0);
            p.window_value_y >= min
        }
        AnyPool::UniswapV2(_)
        | AnyPool::VelodromeV1Volatile(_)
        | AnyPool::VelodromeV1Stable(_)
        | AnyPool::VelodromeV2Volatile(_)
        | AnyPool::VelodromeV2Stable(_) => {
            if min_v2 == 0 {
                return true;
            }
            let (r0, r1) = pool.reserves();
            // Compare sqrt(r0·r1) >= min_v2 as r0·r1 >= min_v2^2 in f64:
            // reserves can exceed u128 product range, and f64 precision is
            // ample for a dust screen.
            crate::pool::u256_to_f64(r0) * crate::pool::u256_to_f64(r1)
                >= (min_v2 as f64) * (min_v2 as f64)
        }
        _ => true,
    }
}

/// (min_v3, min_v4, min_v2) liquidity floors from env. Defaults: V3 = 1e12,
/// V4 and V2 inherit the V3 value. Set any to 0 to disable that leg.
pub(super) fn liquidity_floors_from_env() -> (u128, u128, u128) {
    let get = |k: &str| std::env::var(k).ok().and_then(|v| v.parse::<u128>().ok());
    let min_v3 = get("MIN_V3_LIQUIDITY").unwrap_or(1_000_000_000_000u128);
    let min_v4 = get("MIN_V4_LIQUIDITY").unwrap_or(min_v3);
    let min_v2 = get("MIN_V2_LIQUIDITY").unwrap_or(min_v3);
    (min_v3, min_v4, min_v2)
}


/// Analytic gross profit minus estimated execution gas, both in
/// profit-token wei. `gas_factor` converts native wei to profit-token
/// wei (exactly 1 for the wrapped-native profit token).
pub(super) fn analytic_net_of_gas(gross_wei: f64, gas_units: u64, gas_price_wei: u128, gas_factor: f64) -> (f64, f64) {
    let gas_cost = gas_units as f64 * gas_price_wei as f64 * gas_factor;
    (gross_wei - gas_cost, gas_cost)
}
