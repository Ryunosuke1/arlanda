use alloy::primitives::{Address, U256};
use alloy::providers::Provider;
use std::collections::HashMap;

use crate::errors::ArlandaError;
use crate::pool::{AnyPool, DexType};
use crate::solver::TradeInstruction;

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
    // Fractions of the seed: span seed/256 .. seed*2 so we bracket optima well
    // below an over-sized seed as well as modestly above it.
    const FACTORS: [(u64, u64); 13] = [
        (1, 256), (1, 128), (1, 64), (1, 32), (1, 16), (1, 8), (1, 4),
        (1, 2), (2, 3), (1, 1), (4, 3), (3, 2), (2, 1),
    ];
    let mut best: Option<(U256, U256, Vec<TradeInstruction>)> = None;
    let mut best_profit = U256::ZERO;
    for (num, den) in FACTORS {
        let amt = seed_amount.saturating_mul(U256::from(num)) / U256::from(den);
        if amt.is_zero() {
            continue;
        }
        match simulate_cycle_amount_onchain(amt, cycle, pools, provider).await {
            Ok((out, legs)) => {
                if std::env::var("DEBUG_CYCLES").is_ok() {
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
                if std::env::var("DEBUG_CYCLES").is_ok() {
                    tracing::warn!("sim amt={} ERR {}", amt, e);
                }
            }
        }
    }
    best
}
