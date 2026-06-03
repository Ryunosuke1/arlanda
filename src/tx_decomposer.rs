use alloy::primitives::{Address, U256};
use alloy::providers::Provider;
use std::collections::HashMap;

use crate::errors::ArlandaError;
use crate::pool::{u256_to_f64, AnyPool, DexType};
use crate::solver::TradeInstruction;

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
/// Returns `(x_star_wei, predicted_max_profit_wei)` in profit-token units, or
/// `None` if the cycle isn't profitable at the margin or a leg lacks usable
/// constant-product reserves (Curve/Sky/Balancer — fall back to a probe ladder).
pub fn analytic_optimal_input(
    cycle: &[TradeInstruction],
    pools: &[AnyPool],
) -> Option<(U256, f64)> {
    // Composite Möbius coefficients for out(x) = A·x / (B·x + C); identity start.
    let (mut a, mut b, mut c) = (1.0f64, 0.0f64, 1.0f64);
    for leg in cycle {
        let pool = pools.iter().find(|p| p.metadata().id == leg.pool_id)?;
        // Only constant-product / concentrated-liquidity legs are Möbius.
        let meta = pool.metadata();
        if !matches!(meta.dex_type, DexType::UniswapV2 | DexType::UniswapV3 | DexType::UniswapV4) {
            return None;
        }
        let (r0, r1) = pool.reserves();
        let (r_in, r_out) = if leg.token_in == meta.tokens[0] {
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
        c = rr * c;
        if !(a.is_finite() && b.is_finite() && c.is_finite()) {
            return None;
        }
    }
    // Profitable at the margin requires A > C (out'(0) = A/C > 1); B>0 for a
    // finite optimum.
    if !(a > c && b > 0.0 && c > 0.0) {
        return None;
    }
    let x_star = (( a * c ).sqrt() - c) / b;
    if !(x_star.is_finite() && x_star > 0.0) {
        return None;
    }
    let out_star = a * x_star / (b * x_star + c);
    let profit = out_star - x_star;
    if !(profit.is_finite() && profit > 0.0) {
        return None;
    }
    // f64 → U256 (wei). Clamp tiny/huge to a sane range.
    if x_star >= 1.79e308 {
        return None;
    }
    let x_wei = U256::from(x_star.max(1.0) as u128);
    Some((x_wei, profit))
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
    let mut gas = base;
    for leg in legs {
        let dex = pool_info.get(&leg.pool_id).map(|&(d, _)| d).unwrap_or(DexType::UniswapV2);
        gas += match dex {
            DexType::UniswapV2 => g_v2,
            DexType::UniswapV3 => g_v3,
            DexType::UniswapV4 => g_v4,
            _ => g_other,
        };
    }
    gas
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

        let q = pool
            .eth_call_quote(provider, leg.token_in, leg.token_out, current_in)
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
                    let path: Vec<String> = cycle.iter().map(|l| format!("{}", &format!("{:?}", l.pool_id)[..10])).collect();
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
            token_in: Address::repeat_byte(t_in),
            token_out: Address::repeat_byte(t_out),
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
                let (rin, rout) = if l.token_in == m.tokens[0] {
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
}
