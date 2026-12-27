use alloy::primitives::{address, Address, U256};
use alloy::providers::Provider;
use alloy::sol;
use std::collections::HashMap;

use crate::errors::ArlandaError;
use crate::pool::{u256_to_f64, AnyPool, DexType, Pool};
use crate::solver::TradeInstruction;

/// Multicall3 — canonical address, deployed on virtually every chain incl.
/// Unichain (verified on-chain). Batches many independent `eth_call`s into one.
const MULTICALL3: Address = address!("cA11bde05977b3631167028862bE2a173976CA11");

sol! {
    #[sol(rpc)]
    interface IMulticall3 {
        struct Call3 { address target; bool allowFailure; bytes callData; }
        struct Result { bool success; bytes returnData; }
        function aggregate3(Call3[] calldata calls) external payable returns (Result[] memory returnData);
    }
}

/// Closed-form optimal input size for a cycle of constant-product legs.
///
/// Each leg is a Möbius transform `out = γ·R_out·x / (R_in + γ·x)`, and the
/// composition of Möbius transforms is again Möbius, so the WHOLE cycle reduces
/// to `out(x) = A·x / (B·x + C)`. Profit `p(x)=out(x)−x` is maximized where
/// `p'(x)=A·C/(B·x+C)² − 1 = 0`, i.e.
/// ```text
///     x* = (√(A·C) − C) / B          (real & positive iff A > C, i.e. the cycle
///                                     is profitable at infinitesimal size)
/// ```
/// This is exact for V2 and for V3/V4 *within the current tick* (virtual
/// reserves). Tick crossings and hooks bend the curve, so `x*` is used as a
/// near-exact SEED for a small on-chain verification — replacing a brute-force
/// size ladder with one formula + a couple of probes.
///
/// Capped linear legs (ERC-4626/PSM/LST mint-redeem, aToken, liquidation,
/// identity) are the q=0 degenerate Möbius `out = rate·x` up to an input
/// cap. Cycle profit is then concave piecewise in x with kinks where a
/// linear leg saturates, so candidates are evaluated at BOTH the interior
/// stationary point and every cap boundary (the input x at which that leg's
/// input reaches its cap, solved through the prefix composite) — the max
/// is the exact optimum of the piecewise model.
///
/// Returns `(x_star_wei, predicted_max_profit_wei)` in profit-token units, or
/// `None` if the cycle isn't profitable at the margin or a leg lacks usable
/// constant-product reserves (Curve/Balancer — fall back to a probe ladder).
pub fn analytic_optimal_input(
    cycle: &[TradeInstruction],
    pools: &[AnyPool],
) -> Option<(U256, f64)> {
    analytic_optimal_input_with(cycle, &|id| pools.iter().find(|p| p.metadata().id == id))
}

/// [`analytic_optimal_input`] with a pre-built pool-id index, for scoring
/// many cycles against the same pool set (candidate ranking): the slice
/// form rescans `pools` per leg, which is O(candidates × legs × pools).
/// First pool wins on duplicate ids, matching the slice form's `find`.
pub fn analytic_optimal_input_indexed(
    cycle: &[TradeInstruction],
    pools_by_id: &HashMap<Address, &AnyPool>,
) -> Option<(U256, f64)> {
    analytic_optimal_input_with(cycle, &|id| pools_by_id.get(&id).copied())
}

fn analytic_optimal_input_with<'a>(
    cycle: &[TradeInstruction],
    pool_of: &dyn Fn(Address) -> Option<&'a AnyPool>,
) -> Option<(U256, f64)> {
    // Composite Möbius coefficients for out(x) = A·x / (B·x + C); identity start.
    let (mut a, mut b, mut c) = (1.0f64, 0.0f64, 1.0f64);
    // Cap-boundary candidates: for each capped linear leg, the cycle input x
    // at which that leg's input reaches its cap. The leg input as a function
    // of x is the prefix composite `A_pre·x/(B_pre·x + C_pre)`; solving
    // `= cap` gives `x = cap·C_pre/(A_pre − cap·B_pre)` (no boundary when
    // the denominator is ≤ 0 — the leg input asymptotes below the cap).
    let mut cap_boundaries: Vec<f64> = Vec::new();
    // Set when a leg's swap curve is NOT a Möbius transform (a general-weight GAMM
    // pool whose `out(x)` carries a fractional power). The composite Möbius answer
    // is then invalid, so we fall back to a tolerance-bounded numeric optimize of
    // the exact composed cycle. We still run the Möbius loop to (a) reject obvious
    // non-arb cycles and (b) seed the numeric search.
    let mut needs_numeric = false;
    for leg in cycle.iter() {
        let pool = pool_of(leg.pool_id)?;
        // Capped linear leg (mint/redeem, PSM, aToken, liquidation, identity):
        // `out = rate·x` (no slippage) up to its input cap. Möbius
        // (p,q,r)=(rate,0,1) ⇒ A'=rate·A, B'=B, C'=C. The cap kink is
        // recorded as a boundary candidate via the prefix composite.
        if let (Ok(ti), Ok(to)) = (leg.token_in.as_evm(), leg.token_out.as_evm())
            && let Some((rate, cap)) = pool.linear_leg(ti, to)
        {
            if let Some(cap) = cap {
                if !(cap.is_finite() && cap > 0.0) {
                    return None; // zero-cap direction: leg cannot settle
                }
                let denom = a - cap * b;
                if denom > 0.0 {
                    let x_boundary = cap * c / denom;
                    if x_boundary.is_finite() && x_boundary > 0.0 {
                        cap_boundaries.push(x_boundary);
                    }
                }
            }
            a *= rate; // q=0, r=1 leave B,C unchanged
            if !(a.is_finite() && b.is_finite() && c.is_finite()) {
                return None;
            }
            continue;
        }
        // Osmosis GAMM (Balancer-style weighted-product) leg.
        // For w_in == w_out (the common 50/50 pool) the curve collapses to the
        // constant-product Möbius `out = γ·R_out·x/(R_in + γ·x)` — accumulate it
        // exactly like a V2 leg. For general weights the curve is
        // `out = R_out·(1 − (R_in/(R_in+γ·x))^(w_in/w_out))`, which is NOT a Möbius
        // transform; we still fold in the *linearized* (50/50-equivalent) Möbius to
        // keep A/B/C meaningful for the profitability screen + seed, then flag the
        // cycle for a numeric optimize of the exact composed curve.
        if let crate::pool::AnyPool::Cosmos(crate::pool::CosmosPool::OsmosisGamm(g)) = pool {
            if g.assets.len() != 2 {
                return None;
            }
            let in_idx = if g.assets[0].token == leg.token_in {
                0
            } else if g.assets[1].token == leg.token_in {
                1
            } else {
                return None;
            };
            let out_idx = 1 - in_idx;
            let r_in = g.assets[in_idx].reserve as f64;
            let r_out = g.assets[out_idx].reserve as f64;
            let w_in = g.assets[in_idx].weight as f64;
            let w_out = g.assets[out_idx].weight as f64;
            if !(r_in > 0.0 && r_out > 0.0 && w_in > 0.0 && w_out > 0.0) {
                return None;
            }
            let gamma = (1.0 - g.swap_fee_bps as f64 / 10_000.0).max(0.0);
            if gamma <= 0.0 {
                return None;
            }
            // Linearized (CP / 50/50-equivalent) Möbius leg: out = p·i/(q·i + r).
            // This is exact when w_in == w_out and a first-order seed otherwise.
            let (p, q, rr) = (gamma * r_out, gamma, r_in);
            let a_old = a;
            a = p * a_old;
            b = q * a_old + rr * b;
            c *= rr;
            if !(a.is_finite() && b.is_finite() && c.is_finite()) {
                return None;
            }
            if (w_in - w_out).abs() > 1e-9 {
                needs_numeric = true;
            }
            continue;
        }
        // Osmosis concentrated-liquidity (V3-style) leg. The single-tick virtual
        // reserves (x = L/sqrtP, y = L·sqrtP) make the in-range curve EXACTLY the
        // constant-product Möbius `out = γ·R_out·x/(R_in + γ·x)` — same as a V2
        // leg, no numeric fallback needed. (Tick crossings are deferred to the
        // confirm-time LCD estimate, like every CL/V3 venue here.)
        if let crate::pool::AnyPool::Cosmos(crate::pool::CosmosPool::OsmosisCl(cl)) = pool {
            let in_idx = if cl.token0 == leg.token_in {
                0usize
            } else if cl.token1 == leg.token_in {
                1usize
            } else {
                return None;
            };
            let sp = cl.sqrt_price;
            let liq = cl.liquidity;
            if !(sp > 0.0 && liq > 0.0) {
                return None;
            }
            // Virtual reserves: token0 = L/sqrtP, token1 = L·sqrtP.
            let (vx, vy) = (liq / sp, liq * sp);
            let (r_in, r_out) = if in_idx == 0 { (vx, vy) } else { (vy, vx) };
            if !(r_in > 0.0 && r_out > 0.0 && r_in.is_finite() && r_out.is_finite()) {
                return None;
            }
            let gamma = (1.0 - cl.swap_fee_bps as f64 / 10_000.0).max(0.0);
            if gamma <= 0.0 {
                return None;
            }
            let (p, q, rr) = (gamma * r_out, gamma, r_in);
            let a_old = a;
            a = p * a_old;
            b = q * a_old + rr * b;
            c *= rr;
            if !(a.is_finite() && b.is_finite() && c.is_finite()) {
                return None;
            }
            continue;
        }
        // Osmosis stableswap (Solidly scaled-invariant) leg. The stable curve is
        // NOT a Möbius transform, but near the symmetric point it is locally ~1:1.
        // We fold in the marginal-price Möbius (out'(0) = γ·(dy/dx)|₀) as a seed
        // for the profitability screen, then flag the cycle for a numeric optimize
        // of the EXACT composed curve via `cycle_out_exact`.
        if let crate::pool::AnyPool::Cosmos(crate::pool::CosmosPool::OsmosisStable(ss)) = pool {
            if ss.assets.len() != 2 {
                return None;
            }
            let in_idx = if ss.assets[0].token == leg.token_in {
                0
            } else if ss.assets[1].token == leg.token_in {
                1
            } else {
                return None;
            };
            let out_idx = 1 - in_idx;
            let sf_in = ss.assets[in_idx].scaling_factor as f64;
            let sf_out = ss.assets[out_idx].scaling_factor as f64;
            if !(sf_in > 0.0 && sf_out > 0.0) {
                return None;
            }
            let x_in = ss.assets[in_idx].reserve as f64 / sf_in;
            let x_out = ss.assets[out_idx].reserve as f64 / sf_out;
            if !(x_in > 0.0 && x_out > 0.0) {
                return None;
            }
            let gamma = (1.0 - ss.swap_fee_bps as f64 / 10_000.0).max(0.0);
            if gamma <= 0.0 {
                return None;
            }
            // Marginal price (out per in) at the current scaled reserves, in RAW
            // out-units per raw in-unit: m = (dy/dx)·sf_out/sf_in. For the Solidly
            // invariant x³y + xy³ = k, dy/dx = −(3x²y + y³)/(x³ + 3xy²).
            let num = 3.0 * x_in * x_in * x_out + x_out * x_out * x_out;
            let den = x_in * x_in * x_in + 3.0 * x_in * x_out * x_out;
            if !(num > 0.0 && den > 0.0) {
                return None;
            }
            let marginal = (num / den) * (sf_out / sf_in);
            // Seed Möbius matching the marginal slope at x→0: out ≈ γ·m·i with a
            // gentle curvature (treat the scaled in-reserve as the CP denom). This
            // keeps A/B/C meaningful for the screen; the exact value is refined.
            let r_in_raw = ss.assets[in_idx].reserve as f64;
            let (p, q, rr) = (gamma * marginal * r_in_raw, gamma, r_in_raw);
            let a_old = a;
            a = p * a_old;
            b = q * a_old + rr * b;
            c *= rr;
            if !(a.is_finite() && b.is_finite() && c.is_finite()) {
                return None;
            }
            needs_numeric = true;
            continue;
        }
        // Astroport xyk (constant-product) leg. Unlike Uniswap V2, the Astroport
        // commission is taken from the OUTPUT, so the curve is
        // `out = (1−f)·R_out·x / (R_in + x)` — still a Möbius transform with
        // `p = (1−f)·R_out, q = 1, r = R_in` (no fee discount inside the
        // denominator). Exact; no numeric fallback needed.
        if let crate::pool::AnyPool::Cosmos(crate::pool::CosmosPool::AstroportXyk(xp)) = pool {
            if xp.assets.len() != 2 {
                return None;
            }
            let in_idx = if xp.assets[0].token == leg.token_in {
                0
            } else if xp.assets[1].token == leg.token_in {
                1
            } else {
                return None;
            };
            let out_idx = 1 - in_idx;
            let r_in = xp.assets[in_idx].reserve as f64;
            let r_out = xp.assets[out_idx].reserve as f64;
            if !(r_in > 0.0 && r_out > 0.0) {
                return None;
            }
            let gamma = (1.0 - xp.fee_bps as f64 / 10_000.0).max(0.0);
            if gamma <= 0.0 {
                return None;
            }
            // Fee on the OUTPUT: out = γ·R_out·x/(R_in + x) ⇒ (p,q,r)=(γ·R_out, 1, R_in).
            let (p, q, rr) = (gamma * r_out, 1.0, r_in);
            let a_old = a;
            a = p * a_old;
            b = q * a_old + rr * b;
            c *= rr;
            if !(a.is_finite() && b.is_finite() && c.is_finite()) {
                return None;
            }
            continue;
        }
        // Astroport stable (Curve StableSwap invariant WITH amplification) leg.
        // The Curve curve is NOT a Möbius transform; near the symmetric point it
        // is locally ~1:1. We fold in the marginal-price Möbius (out'(0)) as a
        // seed for the profitability screen, then flag the cycle for a numeric
        // optimize of the EXACT composed curve via `cycle_out_exact`. Marginal
        // price for the Curve invariant is dy/dx = (Ann·x² + 2·xy + ... )-style;
        // we read it cheaply via a tiny finite difference on the exact quote
        // (one base unit), which is robust across amp / decimals.
        if let crate::pool::AnyPool::Cosmos(crate::pool::CosmosPool::AstroportStable(sp)) = pool {
            if sp.assets.len() != 2 {
                return None;
            }
            let in_idx = if sp.assets[0].token == leg.token_in {
                0
            } else if sp.assets[1].token == leg.token_in {
                1
            } else {
                return None;
            };
            let out_idx = 1 - in_idx;
            let r_in_raw = sp.assets[in_idx].reserve as f64;
            let r_out_raw = sp.assets[out_idx].reserve as f64;
            if !(r_in_raw > 0.0 && r_out_raw > 0.0 && sp.amp > 0.0) {
                return None;
            }
            let gamma = (1.0 - sp.fee_bps as f64 / 10_000.0).max(0.0);
            if gamma <= 0.0 {
                return None;
            }
            // Marginal out-per-in (already fee-inclusive: quote_out applies the
            // commission). Probe with ~0.01% of the in-reserve to stay numerically
            // stable yet local; fall back to a unit probe for tiny pools.
            let probe = (r_in_raw / 10_000.0).max(1.0);
            let out_probe = sp.quote_out(in_idx, probe as u128) as f64;
            let marginal = if probe > 0.0 { (out_probe / probe).max(0.0) } else { 0.0 };
            if !(marginal.is_finite() && marginal > 0.0) {
                return None;
            }
            // Seed Möbius matching the marginal slope at x→0 with a gentle CP-style
            // curvature (treat the raw in-reserve as the denom). `marginal` already
            // includes γ, so do NOT multiply by γ again here.
            let (p, q, rr) = (marginal * r_in_raw, gamma, r_in_raw);
            let a_old = a;
            a = p * a_old;
            b = q * a_old + rr * b;
            c *= rr;
            if !(a.is_finite() && b.is_finite() && c.is_finite()) {
                return None;
            }
            needs_numeric = true;
            continue;
        }
        // Metric propAMM leg: the exact curve is piecewise square-root
        // across oracle-anchored bins (in = α·out + β·out² per bin), NOT
        // Möbius. Fold in the curvature-matched virtual-reserve Möbius as
        // the screen/seed, then numeric-optimize the exact local bin walk
        // via cycle_out_exact (needs_numeric).
        if let crate::pool::AnyPool::Metric(mp) = pool {
            if mp.is_stale() {
                return None;
            }
            let meta = mp.metadata();
            let (r0, r1) = mp.reserves();
            let (r_in, r_out) = if leg.token_in == crate::token_id::TokenId::evm(meta.tokens[0]) {
                (u256_to_f64(r0), u256_to_f64(r1))
            } else {
                (u256_to_f64(r1), u256_to_f64(r0))
            };
            if !(r_in > 0.0 && r_out > 0.0 && r_in.is_finite() && r_out.is_finite()) {
                return None;
            }
            let gamma = (1.0 - meta.fee_ppm as f64 / 1_000_000.0).max(0.0);
            if gamma <= 0.0 {
                return None;
            }
            let (p, q, rr) = (gamma * r_out, gamma, r_in);
            let a_old = a;
            a = p * a_old;
            b = q * a_old + rr * b;
            c *= rr;
            if !(a.is_finite() && b.is_finite() && c.is_finite()) {
                return None;
            }
            needs_numeric = true;
            continue;
        }
        // Solana leg (Raydium CP/CLMM, Orca Whirlpool, stake-pool LST).
        // CP and CL (single-range virtual reserves) are the exact CP Möbius
        // form; the LST mint leg is capped-linear (q=0) with a cap boundary,
        // exactly like the EVM LinearPool leg above. Own-capital sizing: no
        // flash leg exists on Solana in this adapter.
        if let crate::pool::AnyPool::Solana(sp) = pool {
            let Some(in_idx) = sp.side_of(leg.token_in) else { return None };
            if sp.side_of(leg.token_out) != Some(1 - in_idx) {
                return None;
            }
            if let Some((rate, cap)) = sp.linear_leg(in_idx) {
                if let Some(cap) = cap {
                    if !(cap.is_finite() && cap > 0.0) {
                        return None;
                    }
                    let denom = a - cap * b;
                    if denom > 0.0 {
                        let x_boundary = cap * c / denom;
                        if x_boundary.is_finite() && x_boundary > 0.0 {
                            cap_boundaries.push(x_boundary);
                        }
                    }
                }
                a *= rate;
                if !(a.is_finite() && b.is_finite() && c.is_finite()) {
                    return None;
                }
                continue;
            }
            // Linear reverse (redeem) is suppressed: not atomic.
            if matches!(sp.curve, crate::solana::pool::SolanaCurve::Linear { .. }) {
                return None;
            }
            let (r_a, r_b) = sp.virtual_reserves_f64();
            let (r_in, r_out) = if in_idx == 0 { (r_a, r_b) } else { (r_b, r_a) };
            if !(r_in > 0.0 && r_out > 0.0 && r_in.is_finite() && r_out.is_finite()) {
                return None;
            }
            let gamma = (1.0 - sp.fee_ppm as f64 / 1_000_000.0).max(0.0);
            if gamma <= 0.0 {
                return None;
            }
            let (p, q, rr) = (gamma * r_out, gamma, r_in);
            let a_old = a;
            a = p * a_old;
            b = q * a_old + rr * b;
            c *= rr;
            if !(a.is_finite() && b.is_finite() && c.is_finite()) {
                return None;
            }
            continue;
        }
        // Only constant-product / concentrated-liquidity legs are Möbius beyond this.
        // iZiSwap (DL-AMM), Maverick (bin AMM) and Liquidity Book (bin AMM) all
        // expose a `reserves()` in the right form — iZiSwap as V3-style virtual
        // reserves (sqrtPrice·liquidity), Maverick as CP reserves (pool
        // balances), Liquidity Book as virtual reserves at the active-bin
        // price scaled by bin-window depth — so the same CP Möbius local
        // linearization applies; the exact eth_call quote remains the profit gate.
        let meta = pool.metadata();
        // Slipstream CL pools expose the same V3-style virtual reserves
        // (sqrtPrice·liquidity) + dynamic fee_ppm, so the CP Möbius
        // linearization applies exactly as for UniswapV3.
        if !matches!(meta.dex_type, DexType::UniswapV2 | DexType::UniswapV3 | DexType::UniswapV4 | DexType::VelodromeSlipstream | DexType::IziSwap | DexType::Maverick | DexType::LiquidityBook) {
            return None;
        }
        let (r0, r1) = pool.reserves();
        let (r_in, r_out) = if leg.token_in == crate::token_id::TokenId::evm(meta.tokens[0]) {
            (u256_to_f64(r0), u256_to_f64(r1))
        } else {
            (u256_to_f64(r1), u256_to_f64(r0))
        };
        if !(r_in > 0.0 && r_out > 0.0 && r_in.is_finite() && r_out.is_finite()) {
            return None;
        }
        let gamma = (1.0 - meta.fee_ppm as f64 / 1_000_000.0).max(0.0);
        if gamma <= 0.0 {
            return None;
        }
        // Leg Möbius (p,q,r): out = p·i/(q·i + r), p=γ·R_out, q=γ, r=R_in.
        let (p, q, rr) = (gamma * r_out, gamma, r_in);
        // Compose: A'=p·A, B'=q·A + r·B, C'=r·C (use the OLD A for B').
        let a_old = a;
        a = p * a_old;
        b = q * a_old + rr * b;
        c *= rr;
        if !(a.is_finite() && b.is_finite() && c.is_finite()) {
            return None;
        }
    }
    // Profitable at the margin requires A > C (out'(0) = A/C > 1) and C > 0.
    if !(a > c && c > 0.0) {
        return None;
    }
    // Candidate inputs: the interior stationary point (B>0) when it lies at
    // or below the first cap boundary, plus every cap boundary. Profit is
    // concave piecewise with kinks only at boundaries, and past the first
    // boundary a saturated leg makes cycle output constant (profit strictly
    // decreasing), so the max over these candidates is the exact optimum.
    // B==0 ⇒ all legs linear, profit is linear in x, optimum is a boundary;
    // without any cap it is unbounded → reject.
    let first_boundary = cap_boundaries.iter().copied().reduce(f64::min);
    let mut candidates: Vec<f64> = cap_boundaries.clone();
    if b > 0.0 {
        let xs = ((a * c).sqrt() - c) / b;
        if xs.is_finite() && xs > 0.0 && first_boundary.is_none_or(|fb| xs <= fb) {
            candidates.push(xs);
        }
    }
    if candidates.is_empty() {
        return None;
    }
    // Evaluate candidates on the exact (cap-aware) composed cycle. For the
    // pure Möbius/linear model this equals A·x/(B·x+C) below the first
    // boundary and the saturated output at/above it.
    let (x_star, _) = candidates
        .iter()
        .map(|&x| (x, cycle_out_exact_with(cycle, pool_of, x) - x))
        .filter(|(_, p)| p.is_finite())
        .max_by(|u, v| u.1.partial_cmp(&v.1).unwrap_or(std::cmp::Ordering::Equal))?;
    if !(x_star.is_finite() && x_star > 0.0) || x_star >= 1.79e308 {
        return None;
    }
    // General-weight GAMM / stableswap leg present: the composite Möbius is only a
    // first-order model, so optimize the EXACT composed cycle numerically. Seed at
    // the Möbius x_star and refine: a coarse geometric sweep to bracket the peak,
    // then a golden-section search on the bracket. The cap (if any) bounds the
    // domain.
    //
    // The marginal-slope seed can be a poor *scale* estimate, esp. for stableswap:
    // the Solidly curve stays near 1:1 well past where a constant-product curve
    // would have priced in the arb, so the true optimum can sit far ABOVE the seed.
    // We therefore use a wide initial window and, if the coarse sweep's best lands
    // on the upper edge, expand the window outward and re-sweep until the peak is
    // interior (or the cap / a finite-arithmetic guard stops us).
    if needs_numeric {
        let profit_at = |x: f64| -> f64 { cycle_out_exact_with(cycle, pool_of, x) - x };
        let cap_upper = first_boundary.filter(|cap| *cap > 0.0);
        let lower = (x_star / 64.0).max(1.0);
        // Coarse geometric sweep to bracket the argmax; widen the upper bound and
        // re-sweep while the best sits on the top edge (peak not yet bracketed).
        let n = 96usize;
        let mut upper = match cap_upper {
            Some(cap) => cap.min(x_star * 64.0),
            None => x_star * 64.0,
        };
        let (mut bx, mut bp) = (lower, profit_at(lower));
        let mut ratio = 1.0f64;
        for _ in 0..8 {
            if !(upper.is_finite() && upper > lower) {
                return None;
            }
            ratio = upper / lower;
            bx = lower;
            bp = profit_at(lower);
            let mut edge_k = 0usize;
            for k in 1..=n {
                let t = k as f64 / n as f64;
                let x = lower * ratio.powf(t);
                let p = profit_at(x);
                if p > bp {
                    bp = p;
                    bx = x;
                    edge_k = k;
                }
            }
            // Peak interior, or we've hit the liquidation cap → stop widening.
            let at_cap = cap_upper.is_some_and(|cap| upper >= cap);
            if edge_k < n || at_cap {
                break;
            }
            let next = upper * 64.0;
            upper = match cap_upper {
                Some(cap) => cap.min(next),
                None => next,
            };
        }
        // Golden-section refine around the best grid point's neighbours.
        let step = ratio.powf(1.0 / n as f64);
        let mut lo = (bx / step).max(lower);
        let mut hi = (bx * step).min(upper);
        let phi = 0.5 * (5.0f64.sqrt() - 1.0); // 0.618...
        let mut x1 = hi - phi * (hi - lo);
        let mut x2 = lo + phi * (hi - lo);
        let (mut f1, mut f2) = (profit_at(x1), profit_at(x2));
        for _ in 0..60 {
            if (hi - lo).abs() <= 1.0 {
                break;
            }
            if f1 < f2 {
                lo = x1;
                x1 = x2;
                f1 = f2;
                x2 = lo + phi * (hi - lo);
                f2 = profit_at(x2);
            } else {
                hi = x2;
                x2 = x1;
                f2 = f1;
                x1 = hi - phi * (hi - lo);
                f1 = profit_at(x1);
            }
        }
        let (x_opt, p_opt) = if f1 >= f2 { (x1, f1) } else { (x2, f2) };
        // Compare against the bracketing best in case the bracket was off.
        let (x_opt, p_opt) = if bp > p_opt { (bx, bp) } else { (x_opt, p_opt) };
        if !(x_opt.is_finite() && x_opt > 0.0 && p_opt.is_finite() && p_opt > 0.0) {
            return None;
        }
        let x_wei = U256::from(x_opt.max(1.0) as u128);
        return Some((x_wei, p_opt));
    }
    let profit = cycle_out_exact_with(cycle, pool_of, x_star) - x_star;
    if !(profit.is_finite() && profit > 0.0) {
        return None;
    }
    let x_wei = U256::from(x_star.max(1.0) as u128);
    Some((x_wei, profit))
}

/// Exact output of a cycle at input `x` (profit-token base units), composing each
/// leg's true swap curve. Currently only the Osmosis GAMM weighted-product curve
/// needs the exact (non-Möbius) form; other leg types fall back to their CP/V3
/// Möbius local model, which is what the analytic seed already uses. Used by the
/// general-weight GAMM numeric fallback in [`analytic_optimal_input`].
fn cycle_out_exact(cycle: &[TradeInstruction], pools: &[AnyPool], x: f64) -> f64 {
    cycle_out_exact_with(cycle, &|id| pools.iter().find(|p| p.metadata().id == id), x)
}

fn cycle_out_exact_with<'a>(
    cycle: &[TradeInstruction],
    pool_of: &dyn Fn(Address) -> Option<&'a AnyPool>,
    x: f64,
) -> f64 {
    let mut amt = x;
    if !(amt.is_finite() && amt >= 0.0) {
        return 0.0;
    }
    for leg in cycle {
        let Some(pool) = pool_of(leg.pool_id) else {
            return 0.0;
        };
        match pool {
            AnyPool::Cosmos(crate::pool::CosmosPool::OsmosisCl(cl)) => {
                let in_idx = if cl.token0 == leg.token_in { 0 } else { 1 };
                amt = cl.quote_out(in_idx, amt.max(0.0) as u128) as f64;
            }
            AnyPool::Cosmos(crate::pool::CosmosPool::OsmosisGamm(g)) => {
                if g.assets.len() != 2 {
                    return 0.0;
                }
                let in_idx = if g.assets[0].token == leg.token_in { 0 } else { 1 };
                amt = g.quote_out(in_idx, amt.max(0.0) as u128) as f64;
            }
            AnyPool::Cosmos(crate::pool::CosmosPool::OsmosisStable(ss)) => {
                if ss.assets.len() != 2 {
                    return 0.0;
                }
                let in_idx = if ss.assets[0].token == leg.token_in { 0 } else { 1 };
                amt = ss.quote_out(in_idx, amt.max(0.0) as u128) as f64;
            }
            AnyPool::Cosmos(crate::pool::CosmosPool::AstroportXyk(xp)) => {
                if xp.assets.len() != 2 {
                    return 0.0;
                }
                let in_idx = if xp.assets[0].token == leg.token_in { 0 } else { 1 };
                amt = xp.quote_out(in_idx, amt.max(0.0) as u128) as f64;
            }
            AnyPool::Cosmos(crate::pool::CosmosPool::AstroportStable(sp)) => {
                if sp.assets.len() != 2 {
                    return 0.0;
                }
                let in_idx = if sp.assets[0].token == leg.token_in { 0 } else { 1 };
                amt = sp.quote_out(in_idx, amt.max(0.0) as u128) as f64;
            }
            crate::pool::AnyPool::Metric(mp) => {
                // Exact local bin walk on the refreshed snapshot.
                let (Ok(ti), Ok(to)) = (leg.token_in.as_evm(), leg.token_out.as_evm()) else {
                    return 0.0;
                };
                if !(amt.is_finite() && amt >= 0.0) || amt > 3.0e38 {
                    return 0.0;
                }
                match crate::pool::Pool::quote_swap(mp, ti, to, U256::from(amt as u128)) {
                    Ok(q) => amt = u256_to_f64(q.amount_out),
                    Err(_) => return 0.0,
                }
            }
            AnyPool::Solana(sp) => {
                let Some(in_idx) = sp.side_of(leg.token_in) else { return 0.0 };
                amt = sp.quote_out(in_idx, amt.max(0.0) as u128) as f64;
            }
            _ if leg.token_in.as_evm().is_ok()
                && leg.token_out.as_evm().is_ok()
                && pool
                    .linear_leg(leg.token_in.as_evm().unwrap(), leg.token_out.as_evm().unwrap())
                    .is_some() =>
            {
                // Capped linear leg: out = rate · min(in, cap). Saturation
                // (not revert) is the right model here — this function
                // evaluates candidate sizes, and the optimizer only returns
                // sizes at/below the first cap boundary.
                let (rate, cap) = pool
                    .linear_leg(leg.token_in.as_evm().unwrap(), leg.token_out.as_evm().unwrap())
                    .unwrap();
                let eff_in = cap.map_or(amt, |cap| amt.min(cap));
                amt = rate * eff_in;
            }
            _ => {
                // CP / V3 / Maverick / iZiSwap local Möbius (matches the seed model).
                let meta = pool.metadata();
                let (r0, r1) = pool.reserves();
                let (r_in, r_out) = if leg.token_in == crate::token_id::TokenId::evm(meta.tokens[0]) {
                    (u256_to_f64(r0), u256_to_f64(r1))
                } else {
                    (u256_to_f64(r1), u256_to_f64(r0))
                };
                let gamma = (1.0 - meta.fee_ppm as f64 / 1_000_000.0).max(0.0);
                if r_in <= 0.0 {
                    return 0.0;
                }
                amt = gamma * r_out * amt / (r_in + gamma * amt);
            }
        }
        if !amt.is_finite() {
            return 0.0;
        }
    }
    amt
}

/// Rough L2 execution-gas estimate for executing `legs` as one atomic cycle via
/// the arbitrage router. Per-leg constants by DEX type + a fixed router/settle
/// overhead. This is a DETECTION screen, not the exact figure — only the router's
/// `eth_estimateGas` (or a real tx) gives that, and on OP-stack L2s the L1 data
/// fee (calldata posting) is an ADDITIONAL cost not included here. So a cycle that
/// clears this estimate is a *candidate* net-positive, to be confirmed before
/// trading. Tunable via `GAS_*` envs.
pub fn estimate_cycle_gas(
    legs: &[TradeInstruction],
    pool_info: &HashMap<Address, (DexType, u32)>,
) -> u64 {
    let env_u64 = |k: &str, d: u64| std::env::var(k).ok().and_then(|s| s.parse().ok()).unwrap_or(d);
    let base = env_u64("GAS_BASE", 60_000); // router entry + flash take/settle + sweep
    let g_v2 = env_u64("GAS_V2", 90_000);
    let g_v3 = env_u64("GAS_V3", 120_000);
    let g_v4 = env_u64("GAS_V4", 140_000);
    let g_other = env_u64("GAS_OTHER", 150_000); // Curve/Balancer/Sky etc. — heavier
    // Liquidity Book: LBRouter Path swap + pair getSwapOut clamp; bin
    // crossings add per-bin cost, so this sits above g_other.
    let g_lb = env_u64("GAS_LB", 250_000);
    // Measured 2026-12-15 via eth_estimateGas + state-override router code
    // on mainnet: single-leg multicall totals were Fluid 318,513 (ETH,
    // USDC->USDT, real V4 unlock) and Infinity 287,402 (BSC BNB->CAKE,
    // mock V4 host), i.e. leg costs well above g_other after the 60k base.
    let g_fluid = env_u64("GAS_FLUID", 260_000);
    let g_infinity = env_u64("GAS_INFINITY", 240_000);
    // Metric SimpleRouter + pool callback + bin walk. Fork-measured
    // 2026-12-27 (Base WETH/USDC roundtrip internal gas 414k-440k for
    // 2 legs incl. approvals; MetricPropAmmFork.t.sol).
    let g_metric = env_u64("GAS_METRIC", 210_000);
    let mut gas = base;
    for leg in legs {
        let dex = pool_info.get(&leg.pool_id).map(|&(d, _)| d).unwrap_or(DexType::UniswapV2);
        gas += match dex {
            DexType::UniswapV2 => g_v2,
            // Algebra router swap is V3-shaped work (CL swap + plugin fee).
            DexType::UniswapV3 | DexType::VelodromeSlipstream | DexType::Algebra => g_v3,
            DexType::UniswapV4 => g_v4,
            DexType::LiquidityBook => g_lb,
            DexType::Fluid => g_fluid,
            DexType::PancakeInfinity => g_infinity,
            DexType::Metric => g_metric,
            _ => g_other,
        };
    }
    gas
}

/// Multicall3-batched, analytic-seeded size optimization for MANY cycles at once.
///
/// For each cycle it probes a geometric size ladder seeded at the closed-form
/// optimum [`analytic_optimal_input`] (real optimum is at/below it for thin pools),
/// and simulates every (cycle, size) chain by HOP LAYER: at each round, every live
/// run's next-leg quote is batched into ONE `Multicall3.aggregate3` (independent of
/// which cycle/hop it belongs to), so the whole validation collapses to ~max_hops
/// round-trips instead of (cycles × sizes × hops) serial `eth_call`s. Cycles with a
/// leg that isn't batch-quotable (non-V3/V4) fall back to the sequential
/// [`optimize_cycle_size_onchain`].
///
/// Returns, per input cycle, the best feasible `(best_in, best_out, sized_legs)`
/// (gross out>in), or `None`. Net-of-gas filtering stays with the caller.
pub async fn optimize_cycles_batched<P: Provider>(
    cycles: &[Vec<TradeInstruction>],
    pools: &[AnyPool],
    provider: &P,
) -> Vec<Option<(U256, U256, Vec<TradeInstruction>)>> {
    let pool_idx: HashMap<Address, &AnyPool> =
        pools.iter().map(|p| (p.metadata().id, p)).collect();

    // Size ladder shape (geometric around the analytic seed). Probe mostly DOWN
    // from x* (the within-tick upper bound; thin pools peak below it) plus a step
    // up in case x* under-shoots a deep pool.
    let lo: i32 = std::env::var("SIZE_ONCHAIN_MIN_SHIFT").ok().and_then(|s| s.parse().ok()).unwrap_or(-14);
    let hi: i32 = std::env::var("SIZE_ONCHAIN_MAX_SHIFT").ok().and_then(|s| s.parse().ok()).unwrap_or(2);
    let step: i32 = std::env::var("SIZE_ONCHAIN_STEP").ok().and_then(|s| s.parse().ok()).filter(|&s| s >= 1).unwrap_or(2);
    // Each sub-call is a full V3/V4 Quoter swap simulation — heavy server-side, so
    // keep `aggregate3` batches SMALL (a 250-call batch overruns the node's
    // eth_call gas and hangs). And cap how many batches are in flight at once
    // (an unbounded fan-out 429-storms the RPC). Tunable.
    let chunk: usize = std::env::var("MULTICALL3_CHUNK").ok().and_then(|s| s.parse().ok()).filter(|&n| n > 0).unwrap_or(25);
    let wave: usize = std::env::var("MULTICALL3_WAVE").ok().and_then(|s| s.parse().ok()).filter(|&n| n > 0).unwrap_or(8);
    // Hard per-batch timeout: the shared provider's retry layer would otherwise
    // retry a failed/over-gas aggregate3 ~10× with backoff (~minutes). A timed-out
    // batch just drops its runs — bounds the whole pass. Tunable.
    let batch_timeout = std::time::Duration::from_millis(
        std::env::var("MULTICALL3_TIMEOUT_MS").ok().and_then(|s| s.parse().ok()).unwrap_or(4000),
    );

    // A "run" = one (cycle, size) chain in flight at a given leg.
    struct Run { cyc: usize, size_amt: U256, leg: usize, amt: U256 }
    let mut runs: Vec<Run> = Vec::new();
    let mut fallback: Vec<usize> = Vec::new(); // cycle idxs needing sequential path

    for (ci, cycle) in cycles.iter().enumerate() {
        if cycle.is_empty() { continue; }
        // Batch-quotable only if every leg's pool supports quote_call.
        let batchable = cycle.iter().all(|l| {
            pool_idx.get(&l.pool_id)
                .and_then(|p| {
                    // EVM-only consumer: a non-EVM leg is not batch-quotable here.
                    let ti = l.token_in.as_evm().ok()?;
                    let to = l.token_out.as_evm().ok()?;
                    Some(p.quote_call(ti, to, U256::from(1u64)).is_some())
                })
                .unwrap_or(false)
        });
        if !batchable {
            fallback.push(ci);
            continue;
        }
        let seed = analytic_optimal_input(cycle, pools)
            .map(|(x, _)| x)
            .unwrap_or(cycle[0].amount_in);
        if seed.is_zero() { fallback.push(ci); continue; }
        let mut k = lo;
        while k <= hi {
            let amt = if k < 0 { seed >> ((-k) as usize) } else { seed << (k as usize) };
            k += step;
            if !amt.is_zero() {
                runs.push(Run { cyc: ci, size_amt: amt, leg: 0, amt });
            }
        }
    }

    // (cyc, size_amt) -> final output, accumulated as runs finish.
    let mut finals: HashMap<(usize, U256), U256> = HashMap::new();

    // Hop layers: each round batches all live runs' next-leg quotes.
    while !runs.is_empty() {
        // Build calls; remember (run index, pool) to decode + advance.
        let mut calls: Vec<IMulticall3::Call3> = Vec::with_capacity(runs.len());
        let mut owners: Vec<usize> = Vec::with_capacity(runs.len());
        for (ri, run) in runs.iter().enumerate() {
            let leg = &cycles[run.cyc][run.leg];
            let Some(pool) = pool_idx.get(&leg.pool_id) else { continue };
            // EVM-only consumer: recover raw token addresses, skip a non-EVM leg.
            let (Ok(ti), Ok(to)) = (leg.token_in.as_evm(), leg.token_out.as_evm()) else { continue };
            let Some((target, data)) = pool.quote_call(ti, to, run.amt) else { continue };
            calls.push(IMulticall3::Call3 { target, allowFailure: true, callData: data.into() });
            owners.push(ri);
        }
        if calls.is_empty() { break; }

        // aggregate3 in bounded chunks, concurrently. Track each chunk's length so
        // a wholesale-failed chunk pads with Nones and keeps `flat` aligned to
        // `owners`.
        let chunk_vecs: Vec<Vec<IMulticall3::Call3>> = calls.chunks(chunk).map(|c| c.to_vec()).collect();
        let chunk_lens: Vec<usize> = chunk_vecs.iter().map(|c| c.len()).collect();
        // Run chunks in bounded waves so no more than `wave` heavy aggregate3
        // eth_calls are in flight at once.
        let mut results_per_chunk = Vec::with_capacity(chunk_vecs.len());
        let mut iter = chunk_vecs.into_iter().peekable();
        while iter.peek().is_some() {
            let batch: Vec<_> = iter.by_ref().take(wave).collect();
            let part = futures::future::join_all(batch.into_iter().map(|c| {
                let mc = IMulticall3::new(MULTICALL3, provider);
                async move {
                    match tokio::time::timeout(batch_timeout, mc.aggregate3(c).call()).await {
                        Ok(Ok(v)) => Some(v),
                        _ => None, // timeout or rpc error → drop this batch's runs
                    }
                }
            })).await;
            results_per_chunk.extend(part);
        }
        let mut flat: Vec<Option<(bool, Vec<u8>)>> = Vec::with_capacity(owners.len());
        for (ci, r) in results_per_chunk.into_iter().enumerate() {
            let expected = chunk_lens[ci];
            match r {
                Some(v) => {
                    let got = v.len();
                    for item in v { flat.push(Some((item.success, item.returnData.to_vec()))); }
                    for _ in got..expected { flat.push(None); } // short response → pad
                }
                None => for _ in 0..expected { flat.push(None); }, // chunk failed
            }
        }

        let mut next: Vec<Run> = Vec::new();
        for (k, &ri) in owners.iter().enumerate() {
            let run = &runs[ri];
            let leg = &cycles[run.cyc][run.leg];
            let pool = match pool_idx.get(&leg.pool_id) { Some(p) => p, None => continue };
            let out = flat.get(k).and_then(|o| o.as_ref())
                .filter(|(ok, _)| *ok)
                .and_then(|(_, bytes)| pool.decode_quote(bytes));
            match out {
                Some(amt) if !amt.is_zero() => {
                    if run.leg + 1 >= cycles[run.cyc].len() {
                        finals.insert((run.cyc, run.size_amt), amt); // chain complete
                    } else {
                        next.push(Run { cyc: run.cyc, size_amt: run.size_amt, leg: run.leg + 1, amt });
                    }
                }
                _ => { /* revert / 0 / decode fail → run dies */ }
            }
        }
        runs = next;
    }

    // Pick the best size per cycle (max gross out>in) and rebuild sized legs.
    let mut out: Vec<Option<(U256, U256, Vec<TradeInstruction>)>> = vec![None; cycles.len()];
    for ((cyc, size_in), final_out) in finals {
        if final_out <= size_in { continue; }
        let profit = final_out - size_in;
        let better = match &out[cyc] {
            Some((bi, bo, _)) => profit > bo.saturating_sub(*bi),
            None => true,
        };
        if better {
            // Re-derive per-leg amounts at this winning size (one cheap sequential
            // pass) so the returned legs carry exact amounts for the executor.
            if let Ok((real_out, legs)) = simulate_cycle_amount_onchain(size_in, &cycles[cyc], pools, provider).await
                && real_out > size_in {
                    out[cyc] = Some((size_in, real_out, legs));
                }
        }
    }

    // Sequential fallback for non-batchable cycles.
    for ci in fallback {
        let seed = cycles[ci][0].amount_in;
        out[ci] = optimize_cycle_size_onchain(seed, &cycles[ci], pools, provider).await;
    }

    out
}

/// Simulate a cycle by propagating `initial_amount_in` through each leg using
/// on-chain `eth_call` via `AnyPool::eth_call_quote`.
pub async fn simulate_cycle_amount_onchain<P: Provider>(
    initial_amount_in: U256,
    cycle: &[TradeInstruction],
    pools: &[AnyPool],
    provider: &P,
) -> Result<(U256, Vec<TradeInstruction>), ArlandaError> {
    let mut current_in = initial_amount_in;
    let mut simulated_legs = Vec::with_capacity(cycle.len());

    for leg in cycle {
        let mut maybe_pool: Option<&AnyPool> = None;
        for p in pools {
            if p.metadata().id == leg.pool_id {
                maybe_pool = Some(p);
                break;
            }
        }
        let pool = match maybe_pool {
            Some(p) => p,
            None => return Err(ArlandaError::Internal("pool missing for onchain cycle simulation".to_string())),
        };

        // EVM-only consumer: recover raw token addresses, fail closed on Cosmos.
        let leg_token_in = leg.token_in.as_evm()?;
        let leg_token_out = leg.token_out.as_evm()?;
        let q = pool
            .eth_call_quote(provider, leg_token_in, leg_token_out, current_in)
            .await
            .map_err(|e| {
                ArlandaError::RpcError(format!(
                    "pool eth_call failed: pool={:?} token_in={:?} token_out={:?} amount_in={} error={}",
                    leg.pool_id,
                    leg.token_in,
                    leg.token_out,
                    current_in,
                    e
                ))
            })?;

        simulated_legs.push(TradeInstruction {
            pool_id: leg.pool_id,
            token_in: leg.token_in,
            token_out: leg.token_out,
            amount_in: current_in,
            amount_out: q.amount_out,
        });

        current_in = q.amount_out;
        if current_in.is_zero() { break; }
    }
    Ok((current_in, simulated_legs))
}

/// Find the input size that maximizes on-chain cycle profit, evaluated against
/// the real Quoter/eth_call via `simulate_cycle_amount_onchain`.
///
/// The in-memory solver sizes cycles using a single-range closed form that
/// assumes unbounded liquidity, so on thin pools it badly over-sizes (the leg
/// then reverts `NotEnoughLiquidity` and the cycle looks unprofitable). Profit
/// vs input is unimodal with a revert cliff at the liquidity bound, so we ladder
/// geometrically around the solver's seed and keep the best *feasible* point.
///
/// Returns `(best_in, best_out, legs)` for the most profitable feasible size, or
/// `None` if no sampled size returns more than it spends.
pub async fn optimize_cycle_size_onchain<P: Provider>(
    seed_amount: U256,
    cycle: &[TradeInstruction],
    pools: &[AnyPool],
    provider: &P,
) -> Option<(U256, U256, Vec<TradeInstruction>)> {
    if seed_amount.is_zero() {
        return None;
    }
    // GEOMETRIC size ladder around the seed: profit(x) is unimodal with a revert
    // cliff at the liquidity bound, so probe seed×2^k over a WIDE range to bracket
    // the true optimum — the old seed/256..seed×2 window capped at 2× and badly
    // undersized when the real optimum is much larger than the (heuristic) seed.
    // Over-sized probes self-prune (loss or NotEnoughLiquidity). Tunable:
    //   SIZE_ONCHAIN_MIN_SHIFT (default -8 ≈ seed/256)
    //   SIZE_ONCHAIN_MAX_SHIFT (default 14 ≈ seed×16384)
    //   SIZE_ONCHAIN_STEP      (default 1; 2 = coarser 4× spacing, fewer RPC)
    let lo: i32 = std::env::var("SIZE_ONCHAIN_MIN_SHIFT").ok()
        .and_then(|s| s.parse().ok()).unwrap_or(-8);
    let hi: i32 = std::env::var("SIZE_ONCHAIN_MAX_SHIFT").ok()
        .and_then(|s| s.parse().ok()).unwrap_or(14);
    let step: i32 = std::env::var("SIZE_ONCHAIN_STEP").ok()
        .and_then(|s| s.parse().ok()).filter(|&s| s >= 1).unwrap_or(1);
    let debug = std::env::var("DEBUG_CYCLES").is_ok();
    let mut best: Option<(U256, U256, Vec<TradeInstruction>)> = None;
    let mut best_profit = U256::ZERO;
    let mut k = lo;
    while k <= hi {
        let amt = if k < 0 { seed_amount >> ((-k) as usize) } else { seed_amount << (k as usize) };
        k += step;
        if amt.is_zero() {
            continue;
        }
        match simulate_cycle_amount_onchain(amt, cycle, pools, provider).await {
            Ok((out, legs)) => {
                if debug {
                    let path: Vec<String> = cycle.iter().map(|l| format!("{:?}", l.pool_id)[..10].to_string()).collect();
                    tracing::info!("sim amt={} path={:?} -> out={} {}", amt, path, out, if out > amt { "PROFIT" } else { "loss" });
                }
                if out > amt {
                    let profit = out - amt;
                    if best.is_none() || profit > best_profit {
                        best_profit = profit;
                        best = Some((amt, out, legs));
                    }
                }
            }
            Err(e) => {
                if debug {
                    tracing::warn!("sim amt={} ERR {}", amt, e);
                }
            }
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pools::UniswapV2Pool;
    use crate::engine::Chain;
    use alloy::primitives::Address;

    fn v2(id: u8, t0: u8, t1: u8, r0: u128, r1: u128) -> AnyPool {
        AnyPool::UniswapV2(UniswapV2Pool::new(
            Chain::Ethereum,
            Address::repeat_byte(id),
            Address::repeat_byte(t0),
            Address::repeat_byte(t1),
            18, 18,
            U256::from(r0), U256::from(r1),
        ))
    }

    fn leg(pool: u8, t_in: u8, t_out: u8) -> TradeInstruction {
        TradeInstruction {
            pool_id: Address::repeat_byte(pool),
            token_in: crate::token_id::TokenId::evm(Address::repeat_byte(t_in)),
            token_out: crate::token_id::TokenId::evm(Address::repeat_byte(t_out)),
            amount_in: U256::ZERO,
            amount_out: U256::ZERO,
        }
    }

    /// Closed-form x* must be the argmax of the (constant-product) cycle profit:
    /// verify p(x*) ≥ p(0.8·x*) and p(x*) ≥ p(1.25·x*) using the exact CP math.
    #[test]
    fn test_analytic_optimum_is_argmax() {
        // A→B (balanced) then B→A (2:1 imbalanced → arb exists). Fee-free.
        let r: u128 = 1_000_000_000_000_000_000_000; // 1e21
        let pools = vec![
            v2(1, 10, 11, r, r),        // pool1: A,B = (r, r)
            v2(2, 11, 10, r, 2 * r),    // pool2: B,A = (r, 2r) → A cheap, profit
        ];
        let cycle = vec![leg(1, 10, 11), leg(2, 11, 10)]; // A→B→A

        let (x_star, pred_profit) = analytic_optimal_input(&cycle, &pools)
            .expect("profitable cycle must yield an optimum");
        assert!(x_star > U256::ZERO);

        // Exact constant-product cycle output for a given input, using each
        // pool's real fee (γ = 1 − fee_ppm/1e6) — must mirror analytic math.
        let cp = |x: f64| -> f64 {
            let mut amt = x;
            for l in &cycle {
                let p = pools.iter().find(|p| p.metadata().id == l.pool_id).unwrap();
                let m = p.metadata();
                let gamma = 1.0 - m.fee_ppm as f64 / 1_000_000.0;
                let (r0, r1) = p.reserves();
                let (rin, rout) = if l.token_in == crate::token_id::TokenId::evm(m.tokens[0]) {
                    (u256_to_f64(r0), u256_to_f64(r1))
                } else {
                    (u256_to_f64(r1), u256_to_f64(r0))
                };
                amt = gamma * rout * amt / (rin + gamma * amt);
            }
            amt
        };
        let xs = u256_to_f64(x_star);
        let p_star = cp(xs) - xs;
        assert!(p_star > 0.0, "profit at x* must be positive");
        // Predicted profit matches the exact CP profit at x* (within fp tol).
        assert!((p_star - pred_profit).abs() <= pred_profit.abs() * 1e-6 + 1.0,
            "pred={pred_profit} actual={p_star}");
        // x* is the argmax: ±20% moves don't improve profit (tol 1 wei for fp).
        assert!(p_star >= (cp(0.8 * xs) - 0.8 * xs) - 1.0, "x* not >= 0.8x*");
        assert!(p_star >= (cp(1.25 * xs) - 1.25 * xs) - 1.0, "x* not >= 1.25x*");
    }

    #[test]
    fn test_analytic_no_optimum_when_balanced() {
        // Both pools balanced → no arb (A == C at the margin) → None.
        let r: u128 = 1_000_000_000_000_000_000_000;
        let pools = vec![v2(1, 10, 11, r, r), v2(2, 11, 10, r, r)];
        let cycle = vec![leg(1, 10, 11), leg(2, 11, 10)];
        // Fee-free balanced round-trip: out(x) < x for x>0, A==C → not profitable.
        assert!(analytic_optimal_input(&cycle, &pools).is_none());
    }

    // --- Osmosis GAMM (weighted-product) analytic-optimum tests ---

    use crate::cosmos::osmosis::gamm::{GammAsset, OsmosisGammPool};
    use crate::pool::CosmosPool;
    use crate::token_id::TokenId;

    /// Build a 2-asset GAMM pool with explicit numeric `pool_id`, denoms, weights,
    /// reserves, and swap fee. `pool_id` drives the synthesized `metadata().id`.
    #[allow(clippy::too_many_arguments)] // test factory needs all GAMM parameters to cover both asset slots
    fn gamm(
        pool_id: u64,
        d_in: &str,
        w_in: u64,
        r_in: u128,
        d_out: &str,
        w_out: u64,
        r_out: u128,
        fee_bps: u32,
    ) -> AnyPool {
        AnyPool::Cosmos(CosmosPool::OsmosisGamm(OsmosisGammPool {
            pool_id,
            assets: vec![
                GammAsset { token: TokenId::cosmos(d_in), weight: w_in, reserve: r_in, exponent: 6 },
                GammAsset { token: TokenId::cosmos(d_out), weight: w_out, reserve: r_out, exponent: 6 },
            ],
            swap_fee_bps: fee_bps,
        }))
    }

    /// metadata().id Address synthesized from a numeric Osmosis pool id (matches
    /// AnyPool::metadata for Cosmos).
    fn gamm_pool_addr(pool_id: u64) -> Address {
        let mut id = [0u8; 20];
        id[12..].copy_from_slice(&pool_id.to_be_bytes());
        Address::from(id)
    }

    fn gamm_leg(pool_id: u64, d_in: &str, d_out: &str) -> TradeInstruction {
        TradeInstruction {
            pool_id: gamm_pool_addr(pool_id),
            token_in: TokenId::cosmos(d_in),
            token_out: TokenId::cosmos(d_out),
            amount_in: U256::ZERO,
            amount_out: U256::ZERO,
        }
    }

    /// Exact cycle output for a GAMM cycle at input `x` (base units), composing
    /// each leg's `quote_out`. Mirrors what an on-chain probe would compute.
    fn gamm_cycle_out(cycle: &[TradeInstruction], pools: &[AnyPool], x: f64) -> f64 {
        let mut amt = x.max(0.0) as u128;
        for l in cycle {
            let pool = pools.iter().find(|p| p.metadata().id == l.pool_id).unwrap();
            let AnyPool::Cosmos(CosmosPool::OsmosisGamm(g)) = pool else { panic!() };
            let in_idx = if g.assets[0].token == l.token_in { 0 } else { 1 };
            amt = g.quote_out(in_idx, amt);
        }
        amt as f64
    }

    /// 50/50 GAMM cycle reduces to constant product: the analytic Möbius optimum
    /// must be the argmax of the exact GAMM cycle profit (matches a numeric sweep).
    #[test]
    fn test_gamm_50_50_optimum_matches_sweep() {
        // A→B (balanced) then B→A (imbalanced 1:2 → arb). 20 bps swap fee each.
        let r: u128 = 1_000_000_000_000; // 1e12 base units
        let pools = vec![
            gamm(101, "uA", 1, r, "uB", 1, r, 20),
            gamm(102, "uB", 1, r, "uA", 1, 2 * r, 20),
        ];
        let cycle = vec![gamm_leg(101, "uA", "uB"), gamm_leg(102, "uB", "uA")];

        let (x_star, pred) = analytic_optimal_input(&cycle, &pools)
            .expect("profitable 50/50 GAMM cycle must yield an optimum");
        let xs = u256_to_f64(x_star);
        assert!(xs > 0.0);

        // Numeric sweep: x* must beat a wide geometric ladder around it.
        let p_star = gamm_cycle_out(&cycle, &pools, xs) - xs;
        assert!(p_star > 0.0, "profit at x* must be positive (got {p_star})");
        for f in [0.5f64, 0.8, 0.9, 1.1, 1.25, 1.5, 2.0] {
            let pf = gamm_cycle_out(&cycle, &pools, f * xs) - f * xs;
            assert!(p_star >= pf - 2.0, "x* not argmax: f={f} p_star={p_star} pf={pf}");
        }
        // Predicted profit (Möbius) tracks the exact GAMM profit at x* (rounding tol).
        assert!((p_star - pred).abs() <= pred.abs() * 1e-3 + 4.0,
            "pred={pred} actual={p_star}");
    }

    /// General-weight (80/20 & 20/80) GAMM cycle is NOT a clean Möbius; the
    /// numeric fallback optimum must match a brute-force numeric sweep maximum.
    #[test]
    fn test_gamm_weighted_optimum_matches_sweep() {
        let r: u128 = 1_000_000_000_000;
        let pools = vec![
            // uA(w=8) / uB(w=2), balanced reserves.
            gamm(201, "uA", 8, r, "uB", 2, r, 20),
            // uB(w=2) / uA(w=8), uA side richer → round-trip arb.
            gamm(202, "uB", 2, r, "uA", 8, 3 * r, 20),
        ];
        let cycle = vec![gamm_leg(201, "uA", "uB"), gamm_leg(202, "uB", "uA")];

        let (x_star, pred) = analytic_optimal_input(&cycle, &pools)
            .expect("profitable weighted GAMM cycle must yield an optimum");
        let xs = u256_to_f64(x_star);
        assert!(xs > 0.0);
        let p_star = gamm_cycle_out(&cycle, &pools, xs) - xs;
        assert!(p_star > 0.0, "profit at x* must be positive (got {p_star})");

        // Brute-force numeric sweep over a wide geometric ladder; x* must be
        // within a small tolerance of the true sweep maximum.
        let mut best = f64::NEG_INFINITY;
        let mut best_x = 0.0;
        let lo = (xs / 16.0).max(1.0);
        let n = 4000usize;
        for k in 0..=n {
            let t = k as f64 / n as f64;
            // geometric grid from lo to 16*xs
            let x = lo * (16.0 * xs / lo).powf(t);
            let p = gamm_cycle_out(&cycle, &pools, x) - x;
            if p > best {
                best = p;
                best_x = x;
            }
        }
        assert!(best > 0.0, "sweep found no profit");
        // Analytic optimum profit within 0.5% of the sweep best.
        assert!(p_star >= best - best.abs() * 5e-3 - 4.0,
            "analytic p_star={p_star} below sweep best={best} (best_x={best_x}, x*={xs})");
        // And the predicted profit is in the same ballpark as realized.
        assert!((p_star - pred).abs() <= pred.abs() * 1e-2 + 8.0,
            "pred={pred} actual={p_star}");
    }

    // --- Osmosis concentrated-liquidity (V3-style) analytic-optimum tests ---

    use crate::cosmos::osmosis::cl::OsmosisClPool;

    /// Build a CL pool with explicit numeric `pool_id`, token0/token1 denoms,
    /// `sqrt_price`, `liquidity`, and swap fee. `pool_id` drives `metadata().id`.
    fn cl(
        pool_id: u64,
        d0: &str,
        d1: &str,
        sqrt_price: f64,
        liquidity: f64,
        fee_bps: u32,
    ) -> AnyPool {
        AnyPool::Cosmos(CosmosPool::OsmosisCl(OsmosisClPool {
            pool_id,
            token0: TokenId::cosmos(d0),
            token1: TokenId::cosmos(d1),
            sqrt_price,
            liquidity,
            tick_spacing: 100,
            swap_fee_bps: fee_bps,
            decimals: (6, 6),
        }))
    }

    /// Exact cycle output for a CL cycle at input `x` (base units), composing each
    /// leg's `quote_out`. Mirrors what an on-chain probe would compute.
    fn cl_cycle_out(cycle: &[TradeInstruction], pools: &[AnyPool], x: f64) -> f64 {
        let mut amt = x.max(0.0) as u128;
        for l in cycle {
            let pool = pools.iter().find(|p| p.metadata().id == l.pool_id).unwrap();
            let AnyPool::Cosmos(CosmosPool::OsmosisCl(c)) = pool else { panic!() };
            let in_idx = if c.token0 == l.token_in { 0 } else { 1 };
            amt = c.quote_out(in_idx, amt);
        }
        amt as f64
    }

    /// A 2-leg CL cycle. CL's single-tick virtual reserves make each leg an EXACT
    /// constant-product Möbius, so the analytic optimum must be the argmax of the
    /// exact CL cycle profit (matches a numeric sweep, no fallback needed).
    #[test]
    fn test_cl_optimum_matches_sweep() {
        // Pool A: uA(token0) -> uB(token1) at P=1 (sqrtP=1), deep liquidity.
        // Pool B: uB(token0) -> uA(token1) at P=1.1 (uA cheaper here) -> round-trip arb.
        let liq = 1.0e15_f64;
        let pools = vec![
            cl(301, "uA", "uB", 1.0, liq, 20),
            cl(302, "uB", "uA", 1.1f64.sqrt(), liq, 20),
        ];
        let cycle = vec![gamm_leg(301, "uA", "uB"), gamm_leg(302, "uB", "uA")];

        let (x_star, pred) = analytic_optimal_input(&cycle, &pools)
            .expect("profitable CL cycle must yield an optimum");
        let xs = u256_to_f64(x_star);
        assert!(xs > 0.0);

        let p_star = cl_cycle_out(&cycle, &pools, xs) - xs;
        assert!(p_star > 0.0, "profit at x* must be positive (got {p_star})");

        // Brute-force numeric sweep over a wide geometric ladder; the analytic x*
        // must be within a small tolerance of the true sweep maximum.
        let mut best = f64::NEG_INFINITY;
        let mut best_x = 0.0;
        let lo = (xs / 16.0).max(1.0);
        let n = 4000usize;
        for k in 0..=n {
            let t = k as f64 / n as f64;
            let x = lo * (16.0 * xs / lo).powf(t);
            let p = cl_cycle_out(&cycle, &pools, x) - x;
            if p > best {
                best = p;
                best_x = x;
            }
        }
        assert!(best > 0.0, "sweep found no profit");
        assert!(p_star >= best - best.abs() * 5e-3 - 4.0,
            "analytic p_star={p_star} below sweep best={best} (best_x={best_x}, x*={xs})");
        // Möbius predicted profit tracks the exact CL profit at x* (rounding tol).
        assert!((p_star - pred).abs() <= pred.abs() * 1e-3 + 4.0,
            "pred={pred} actual={p_star}");
    }

    // --- Osmosis stableswap (Solidly scaled-invariant) analytic-optimum tests ---

    use crate::cosmos::osmosis::stableswap::{OsmosisStablePool, StableAsset};

    /// Build a 2-asset stableswap pool with explicit numeric `pool_id`, denoms,
    /// reserves, scaling factors, and swap fee. `pool_id` drives `metadata().id`.
    #[allow(clippy::too_many_arguments)] // test factory needs all stable params for both asset slots
    fn stable(
        pool_id: u64,
        d_in: &str,
        r_in: u128,
        sf_in: u64,
        d_out: &str,
        r_out: u128,
        sf_out: u64,
        fee_bps: u32,
    ) -> AnyPool {
        AnyPool::Cosmos(CosmosPool::OsmosisStable(OsmosisStablePool {
            pool_id,
            assets: vec![
                StableAsset { token: TokenId::cosmos(d_in), reserve: r_in, scaling_factor: sf_in, exponent: 6 },
                StableAsset { token: TokenId::cosmos(d_out), reserve: r_out, scaling_factor: sf_out, exponent: 6 },
            ],
            swap_fee_bps: fee_bps,
        }))
    }

    /// Exact cycle output for a stableswap cycle at input `x` (base units),
    /// composing each leg's `quote_out`. Mirrors an on-chain probe.
    fn stable_cycle_out(cycle: &[TradeInstruction], pools: &[AnyPool], x: f64) -> f64 {
        let mut amt = x.max(0.0) as u128;
        for l in cycle {
            let pool = pools.iter().find(|p| p.metadata().id == l.pool_id).unwrap();
            let AnyPool::Cosmos(CosmosPool::OsmosisStable(s)) = pool else { panic!() };
            let in_idx = if s.assets[0].token == l.token_in { 0 } else { 1 };
            amt = s.quote_out(in_idx, amt);
        }
        amt as f64
    }

    /// A 2-leg stableswap cycle. The Solidly invariant is NOT a clean Möbius, so
    /// the numeric fallback optimum must match a brute-force numeric sweep maximum.
    #[test]
    fn test_stable_optimum_matches_sweep() {
        // Pool A: uA balanced with uB (symmetric, ~1:1). Pool B: uB->uA where the
        // uA side is richer, so the round trip uA->uB->uA clears an arb.
        let r: u128 = 1_000_000_000_000; // 1e12 base units
        let pools = vec![
            stable(401, "uA", r, 1, "uB", r, 1, 5),
            stable(402, "uB", r, 1, "uA", 12 * r / 10, 1, 5),
        ];
        let cycle = vec![gamm_leg(401, "uA", "uB"), gamm_leg(402, "uB", "uA")];

        let (x_star, pred) = analytic_optimal_input(&cycle, &pools)
            .expect("profitable stableswap cycle must yield an optimum");
        let xs = u256_to_f64(x_star);
        assert!(xs > 0.0);
        let p_star = stable_cycle_out(&cycle, &pools, xs) - xs;
        assert!(p_star > 0.0, "profit at x* must be positive (got {p_star})");

        // Brute-force numeric sweep over a wide geometric ladder; x* must be within
        // a small tolerance of the true sweep maximum.
        let mut best = f64::NEG_INFINITY;
        let mut best_x = 0.0;
        let lo = (xs / 16.0).max(1.0);
        let n = 4000usize;
        for k in 0..=n {
            let t = k as f64 / n as f64;
            let x = lo * (16.0 * xs / lo).powf(t);
            let p = stable_cycle_out(&cycle, &pools, x) - x;
            if p > best {
                best = p;
                best_x = x;
            }
        }
        assert!(best > 0.0, "sweep found no profit");
        // Analytic optimum profit within 0.5% of the sweep best.
        assert!(p_star >= best - best.abs() * 5e-3 - 4.0,
            "analytic p_star={p_star} below sweep best={best} (best_x={best_x}, x*={xs})");
        // Predicted profit in the same ballpark as realized.
        assert!((p_star - pred).abs() <= pred.abs() * 1e-2 + 8.0,
            "pred={pred} actual={p_star}");
    }

    // --- Astroport xyk (constant-product, fee-on-output) analytic-optimum tests ---

    use crate::cosmos::astroport::stable::{AstroStableAsset, AstroportStablePool};
    use crate::cosmos::astroport::xyk::{AstroAsset, AstroportXykPool};

    /// metadata().id for an Astroport pair is keccak(contract)[12..]. Mirror it so
    /// test legs reference the right pool.
    fn astro_addr(contract: &str) -> Address {
        Address::from_slice(&alloy::primitives::keccak256(contract.as_bytes())[12..])
    }

    /// Build an Astroport xyk pair from a contract string, denoms, reserves, fee.
    fn astro_xyk(contract: &str, d_in: &str, r_in: u128, d_out: &str, r_out: u128, fee_bps: u32) -> AnyPool {
        AnyPool::Cosmos(CosmosPool::AstroportXyk(AstroportXykPool {
            contract: contract.to_string(),
            assets: vec![
                AstroAsset { token: TokenId::cosmos(d_in), reserve: r_in, exponent: 6 },
                AstroAsset { token: TokenId::cosmos(d_out), reserve: r_out, exponent: 6 },
            ],
            fee_bps,
        }))
    }

    /// Build an Astroport stable pair from a contract string, denoms, reserves,
    /// amp, fee.
    #[allow(clippy::too_many_arguments)] // test factory needs all stable params for both asset slots
    fn astro_stable(
        contract: &str,
        d_in: &str,
        r_in: u128,
        d_out: &str,
        r_out: u128,
        amp: f64,
        fee_bps: u32,
    ) -> AnyPool {
        AnyPool::Cosmos(CosmosPool::AstroportStable(AstroportStablePool {
            contract: contract.to_string(),
            assets: vec![
                AstroStableAsset { token: TokenId::cosmos(d_in), reserve: r_in, exponent: 6 },
                AstroStableAsset { token: TokenId::cosmos(d_out), reserve: r_out, exponent: 6 },
            ],
            amp,
            fee_bps,
        }))
    }

    /// A trade-instruction leg keyed on an Astroport pair contract string.
    fn astro_leg(contract: &str, d_in: &str, d_out: &str) -> TradeInstruction {
        TradeInstruction {
            pool_id: astro_addr(contract),
            token_in: TokenId::cosmos(d_in),
            token_out: TokenId::cosmos(d_out),
            amount_in: U256::ZERO,
            amount_out: U256::ZERO,
        }
    }

    /// Exact cycle output for an Astroport cycle at input `x`, composing each
    /// leg's `quote_out` (works across mixed xyk / stable legs). Mirrors a probe.
    fn astro_cycle_out(cycle: &[TradeInstruction], pools: &[AnyPool], x: f64) -> f64 {
        let mut amt = x.max(0.0) as u128;
        for l in cycle {
            let pool = pools.iter().find(|p| p.metadata().id == l.pool_id).unwrap();
            amt = match pool {
                AnyPool::Cosmos(CosmosPool::AstroportXyk(p)) => {
                    let in_idx = if p.assets[0].token == l.token_in { 0 } else { 1 };
                    p.quote_out(in_idx, amt)
                }
                AnyPool::Cosmos(CosmosPool::AstroportStable(p)) => {
                    let in_idx = if p.assets[0].token == l.token_in { 0 } else { 1 };
                    p.quote_out(in_idx, amt)
                }
                _ => panic!("non-Astroport leg in astro_cycle_out"),
            };
        }
        amt as f64
    }

    /// Astroport xyk is a clean Möbius (fee on output), so the analytic optimum is
    /// EXACT — it must be the argmax of the composed-cycle profit (a numeric sweep
    /// finds no better point).
    #[test]
    fn test_astro_xyk_optimum_matches_sweep() {
        // uA→uB (balanced) then uB→uA (uA side richer → round-trip arb). 30 bps each.
        let r: u128 = 1_000_000_000_000; // 1e12 base units
        let pools = vec![
            astro_xyk("pairAB", "uA", r, "uB", r, 30),
            astro_xyk("pairBA", "uB", r, "uA", 2 * r, 30),
        ];
        let cycle = vec![astro_leg("pairAB", "uA", "uB"), astro_leg("pairBA", "uB", "uA")];

        let (x_star, pred) = analytic_optimal_input(&cycle, &pools)
            .expect("profitable Astroport xyk cycle must yield an optimum");
        let xs = u256_to_f64(x_star);
        assert!(xs > 0.0);

        let p_star = astro_cycle_out(&cycle, &pools, xs) - xs;
        assert!(p_star > 0.0, "profit at x* must be positive (got {p_star})");

        // x* must be the argmax: a wide geometric ladder finds nothing better.
        for f in [0.5f64, 0.8, 0.9, 1.1, 1.25, 1.5, 2.0] {
            let pf = astro_cycle_out(&cycle, &pools, f * xs) - f * xs;
            assert!(p_star >= pf - 2.0, "x* not argmax: f={f} p_star={p_star} pf={pf}");
        }
        // Möbius predicted profit tracks the exact xyk profit at x* (rounding tol).
        assert!((p_star - pred).abs() <= pred.abs() * 1e-3 + 4.0,
            "pred={pred} actual={p_star}");
    }

    /// Astroport stable uses the Curve invariant (NOT a Möbius), so the numeric
    /// fallback optimum must match a brute-force numeric sweep maximum.
    #[test]
    fn test_astro_stable_optimum_matches_sweep() {
        // Pool A: uA balanced with uB (symmetric ~1:1). Pool B: uB→uA where the uA
        // side is richer, so uA→uB→uA clears an arb. amp=20, 5 bps fee each (a
        // higher amp flattens the curve enough that a 1.2× imbalance no longer
        // clears the fees — see the amp/imbalance sweep in the design notes).
        let r: u128 = 1_000_000_000_000; // 1e12 base units
        let pools = vec![
            astro_stable("stabAB", "uA", r, "uB", r, 20.0, 5),
            astro_stable("stabBA", "uB", r, "uA", 12 * r / 10, 20.0, 5),
        ];
        let cycle = vec![astro_leg("stabAB", "uA", "uB"), astro_leg("stabBA", "uB", "uA")];

        let (x_star, pred) = analytic_optimal_input(&cycle, &pools)
            .expect("profitable Astroport stable cycle must yield an optimum");
        let xs = u256_to_f64(x_star);
        assert!(xs > 0.0);
        let p_star = astro_cycle_out(&cycle, &pools, xs) - xs;
        assert!(p_star > 0.0, "profit at x* must be positive (got {p_star})");

        // Brute-force numeric sweep; x* must be within a small tolerance of the
        // true sweep maximum.
        let mut best = f64::NEG_INFINITY;
        let mut best_x = 0.0;
        let lo = (xs / 16.0).max(1.0);
        let n = 4000usize;
        for k in 0..=n {
            let t = k as f64 / n as f64;
            let x = lo * (16.0 * xs / lo).powf(t);
            let p = astro_cycle_out(&cycle, &pools, x) - x;
            if p > best {
                best = p;
                best_x = x;
            }
        }
        assert!(best > 0.0, "sweep found no profit");
        assert!(p_star >= best - best.abs() * 5e-3 - 4.0,
            "analytic p_star={p_star} below sweep best={best} (best_x={best_x}, x*={xs})");
        assert!((p_star - pred).abs() <= pred.abs() * 1e-2 + 8.0,
            "pred={pred} actual={p_star}");
    }
    // --- Capped linear (mint/redeem) leg analytic tests ---

    use crate::pools::linear::{LinearKind, LinearPool, LinearRateSource};

    fn linear(id: u8, t0: u8, t1: u8, rate01: f64, cap01: Option<u128>) -> AnyPool {
        let mut p = LinearPool::new(
            Chain::Ethereum,
            Address::repeat_byte(id),
            LinearKind::Erc4626,
            LinearRateSource::Erc4626Preview,
            Address::repeat_byte(t0),
            Address::repeat_byte(t1),
            18, 18,
            [true, true],
        );
        p.rate01_e18 = U256::from((rate01 * 1e18) as u128);
        p.rate10_e18 = U256::from((1e18 / rate01) as u128);
        p.cap_in[0] = cap01.map(U256::from).unwrap_or(U256::MAX);
        p.stale = false;
        AnyPool::Linear(p)
    }

    /// Linear leg first, cap binds: optimum is exactly the cap boundary, not
    /// the (much larger) interior stationary point.
    #[test]
    fn test_linear_cap_boundary_optimum() {
        let r: u128 = 1_000_000_000_000_000_000_000; // 1e21
        let cap: u128 = 4_000_000_000_000_000_000; // 4e18
        let pools = vec![
            linear(1, 10, 11, 1.25, Some(cap)), // A→B at 1.25, capped
            v2(2, 11, 10, r, r),                // B→A balanced CP
        ];
        let cycle = vec![leg(1, 10, 11), leg(2, 11, 10)];
        let (x_star, profit) = analytic_optimal_input(&cycle, &pools)
            .expect("capped linear cycle must yield an optimum");
        assert_eq!(x_star, U256::from(cap), "optimum must sit on the cap boundary");
        // Exact profit at the boundary: CP out of 1.25·cap into balanced pool.
        let amt = 1.25 * cap as f64;
        let gamma = 1.0 - pools[1].metadata().fee_ppm as f64 / 1e6;
        let expect = gamma * r as f64 * amt / (r as f64 + gamma * amt) - cap as f64;
        assert!((profit - expect).abs() <= expect.abs() * 1e-9 + 1.0,
            "profit={profit} expect={expect}");
        assert!(profit > 0.0);
    }

    /// Linear leg second: boundary is solved through the CP prefix composite
    /// (leg input = cap), not equated with the cycle input.
    #[test]
    fn test_linear_second_leg_boundary() {
        let r: u128 = 1_000_000_000_000_000_000_000; // 1e21
        let cap: u128 = 1_000_000_000_000_000_000; // 1e18 of B
        let pools = vec![
            v2(1, 10, 11, r, r),                // A→B balanced CP
            linear(2, 11, 10, 1.10, Some(cap)), // B→A at 1.10, capped
        ];
        let cycle = vec![leg(1, 10, 11), leg(2, 11, 10)];
        let (x_star, profit) = analytic_optimal_input(&cycle, &pools)
            .expect("capped linear cycle must yield an optimum");
        // Prefix: in2(x) = γ·r·x/(r+γ·x) = cap ⇒ x = cap·r/(γ·(r−cap)).
        let gamma = 1.0 - pools[0].metadata().fee_ppm as f64 / 1e6;
        let x_boundary = cap as f64 * r as f64 / (gamma * (r as f64 - cap as f64));
        let xs = u256_to_f64(x_star);
        assert!((xs - x_boundary).abs() <= x_boundary * 1e-9 + 1.0,
            "x*={xs} boundary={x_boundary}");
        assert!(profit > 0.0);
        // Sizing past the boundary cannot help (saturated leg, CP slippage).
        let p_beyond = cycle_out_exact(&cycle, &pools, 2.0 * xs) - 2.0 * xs;
        assert!(profit >= p_beyond, "profit={profit} beyond={p_beyond}");
    }

    /// All-linear cycle (B=0): optimum is the binding cap; without a cap the
    /// cycle is unbounded and must be rejected.
    #[test]
    fn test_all_linear_cycle_cap_optimum() {
        let cap: u128 = 3_000_000_000_000_000_000;
        let pools = vec![
            linear(1, 10, 11, 1.10, Some(cap)),
            linear(2, 11, 10, 1.0, None),
        ];
        let cycle = vec![leg(1, 10, 11), leg(2, 11, 10)];
        let (x_star, profit) = analytic_optimal_input(&cycle, &pools).unwrap();
        assert_eq!(x_star, U256::from(cap));
        assert!((profit - 0.1 * cap as f64).abs() <= cap as f64 * 1e-9 + 1.0);

        let pools_uncapped = vec![
            linear(1, 10, 11, 1.10, None),
            linear(2, 11, 10, 1.0, None),
        ];
        assert!(analytic_optimal_input(&cycle, &pools_uncapped).is_none(),
            "uncapped all-linear arb is unbounded → None");
    }

    /// Cap far above the interior optimum: interior stationary point wins.
    #[test]
    fn test_linear_interior_optimum_below_cap() {
        let r: u128 = 1_000_000_000_000_000_000; // 1e18, shallow CP leg
        let pools = vec![
            linear(1, 10, 11, 1.25, Some(10u128.pow(24))),
            v2(2, 11, 10, r, r),
        ];
        let cycle = vec![leg(1, 10, 11), leg(2, 11, 10)];
        let (x_star, profit) = analytic_optimal_input(&cycle, &pools).unwrap();
        let xs = u256_to_f64(x_star);
        assert!(xs < 1e24, "interior optimum below cap, got {xs}");
        for f in [0.8f64, 1.25] {
            let pf = cycle_out_exact(&cycle, &pools, f * xs) - f * xs;
            assert!(profit >= pf - 1.0, "x* not argmax: f={f} profit={profit} pf={pf}");
        }
    }

}
