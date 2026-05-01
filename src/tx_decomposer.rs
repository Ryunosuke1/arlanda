use ethers::prelude::*;
use std::sync::Arc;

use crate::errors::ArlandaError;
use crate::pool::Pool;
use crate::solver::TradeInstruction;
// std::cmp not required

const BPS_SCALE: u32 = 10_000;

/// Lightweight simulation result for a single instruction.
#[derive(Debug, Clone)]
pub struct SimulationResult {
    pub pool_id: Address,
    pub success: bool,
    pub amount_out: Option<U256>,
    pub fee: Option<U256>,
    pub error: Option<String>,
}

/// A split target for routing a portion of one instruction to a specific pool.
#[derive(Debug, Clone)]
pub struct SplitTarget {
    pub pool_id: Address,
    /// Allocation in basis points. Must sum to 10_000 across all targets.
    pub bps: u16,
}

/// Aggregated simulation outcome for a split route.
#[derive(Debug, Clone)]
pub struct SplitSimulationSummary {
    pub legs: Vec<TradeInstruction>,
    pub leg_results: Vec<SimulationResult>,
    pub total_amount_in: U256,
    pub total_amount_out: U256,
    pub target_amount_out: U256,
    pub meets_target: bool,
}

/// Decompose high-level `TradeInstruction`s into call-specs.
/// ABI encoding / call construction is intentionally omitted from this module.
/// This file focuses on split-route decomposition and eth_call-style simulation
/// using local `Pool` quote logic; constructing raw call data belongs in a
/// separate router/adapter layer.

/// Split one instruction across multiple pools using basis-point allocation.
///
/// Rounding policy:
/// - Every leg except the final one uses floor division.
/// - The final leg receives the remainder so that total equals original amount.
pub fn split_instruction(
    instruction: &TradeInstruction,
    targets: &[SplitTarget],
) -> Result<Vec<TradeInstruction>, ArlandaError> {
    if targets.is_empty() {
        return Err(ArlandaError::InvalidState("split targets cannot be empty".to_string()));
    }

    let total_bps: u32 = targets.iter().map(|t| t.bps as u32).sum();
    if total_bps != BPS_SCALE {
        return Err(ArlandaError::InvalidState(format!(
            "split bps must sum to {}, got {}",
            BPS_SCALE, total_bps
        )));
    }

    let mut legs = Vec::with_capacity(targets.len());
    let mut allocated_in = U256::zero();
    let mut allocated_out = U256::zero();

    for (i, target) in targets.iter().enumerate() {
        let is_last = i + 1 == targets.len();

        let amount_in = if is_last {
            instruction.amount_in.saturating_sub(allocated_in)
        } else {
            instruction.amount_in
                .saturating_mul(U256::from(target.bps))
                / U256::from(BPS_SCALE)
        };

        let amount_out = if is_last {
            instruction.amount_out.saturating_sub(allocated_out)
        } else {
            instruction.amount_out
                .saturating_mul(U256::from(target.bps))
                / U256::from(BPS_SCALE)
        };

        allocated_in = allocated_in.saturating_add(amount_in);
        allocated_out = allocated_out.saturating_add(amount_out);

        legs.push(TradeInstruction {
            pool_id: target.pool_id,
            token_in: instruction.token_in,
            token_out: instruction.token_out,
            amount_in,
            amount_out,
        });
    }

    Ok(legs)
}

/// Simulate the given instructions using `eth_call` semantics.
///
/// Implementation strategy:
/// - If a matching `Pool` object is supplied (same `pool_id`), call its
///   `quote_swap` implementation to deterministically compute the expected
///   `amount_out` (no on-chain submission required).
/// - If no local pool object exists, this function currently returns an error
///   entry for that instruction. Future work can try to ABI-encode a view
///   call and use `provider.call`.
pub async fn simulate_calls(
    _provider: Arc<Provider<Http>>,
    instructions: &[TradeInstruction],
    pools: &[Box<dyn Pool>],
) -> Result<Vec<SimulationResult>, ArlandaError> {
    let mut results = Vec::with_capacity(instructions.len());

    for instr in instructions {
        // find pool by id
        let mut maybe_pool: Option<&Box<dyn Pool>> = None;
        for p in pools {
            let meta = p.metadata();
            if meta.id == instr.pool_id {
                maybe_pool = Some(p);
                break;
            }
        }

        if let Some(pool) = maybe_pool {
            match pool.quote_swap(instr.token_in, instr.token_out, instr.amount_in) {
                Ok(q) => {
                    results.push(SimulationResult {
                        pool_id: instr.pool_id,
                        success: true,
                        amount_out: Some(q.amount_out),
                        fee: Some(q.fee),
                        error: None,
                    });
                }
                Err(e) => {
                    results.push(SimulationResult {
                        pool_id: instr.pool_id,
                        success: false,
                        amount_out: None,
                        fee: None,
                        error: Some(format!("quote_swap error: {}", e)),
                    });
                }
            }
        } else {
            results.push(SimulationResult {
                pool_id: instr.pool_id,
                success: false,
                amount_out: None,
                fee: None,
                error: Some("pool object not available for simulation".to_string()),
            });
        }
    }

    Ok(results)
}

/// Split-route decomposition + simulation + aggregate consistency check.
///
/// This performs `eth_call`-style evaluation only and never broadcasts a tx.
pub async fn simulate_split_route(
    provider: Arc<Provider<Http>>,
    instruction: &TradeInstruction,
    targets: &[SplitTarget],
    pools: &[Box<dyn Pool>],
) -> Result<SplitSimulationSummary, ArlandaError> {
    let legs = split_instruction(instruction, targets)?;
    let leg_results = simulate_calls(provider, &legs, pools).await?;

    let mut total_out = U256::zero();
    for r in &leg_results {
        if r.success {
            total_out = total_out.saturating_add(r.amount_out.unwrap_or_default());
        }
    }

    let total_in = legs.iter().fold(U256::zero(), |acc, leg| acc.saturating_add(leg.amount_in));
    let meets_target = total_out >= instruction.amount_out;

    Ok(SplitSimulationSummary {
        legs,
        leg_results,
        total_amount_in: total_in,
        total_amount_out: total_out,
        target_amount_out: instruction.amount_out,
        meets_target,
    })
}

/// Find simple cycles in the instruction graph.
/// Returns cycles as vectors of TradeInstruction templates (amounts zeroed).
pub fn find_cycles_from_instructions(instructions: &[TradeInstruction], max_len: usize) -> Vec<Vec<TradeInstruction>> {
    use std::collections::HashMap;

    // Build adjacency: token_in -> list of (pool_id, token_out)
    let mut adj: HashMap<Address, Vec<(Address, Address)>> = HashMap::new();
    for instr in instructions {
        adj.entry(instr.token_in).or_default().push((instr.pool_id, instr.token_out));
    }

    let mut cycles: Vec<Vec<TradeInstruction>> = Vec::new();

    fn dfs(
        start: Address,
        current: Address,
        adj: &std::collections::HashMap<Address, Vec<(Address, Address)>>,
        path: &mut Vec<(Address, Address, Address)>,
        cycles: &mut Vec<Vec<TradeInstruction>>,
        max_len: usize,
    ) {
        if path.len() > max_len { return; }
        if let Some(edges) = adj.get(&current) {
            for (pool_id, next) in edges {
                // avoid immediate back-edge duplicates
                if path.iter().any(|(_, pid, _)| pid == pool_id) { continue; }
                path.push((current, *pool_id, *next));
                if *next == start {
                    // build TradeInstruction cycle (amounts set to zero)
                    let cycle = path.iter().map(|(t_in, pid, t_out)| TradeInstruction {
                        pool_id: *pid,
                        token_in: *t_in,
                        token_out: *t_out,
                        amount_in: U256::zero(),
                        amount_out: U256::zero(),
                    }).collect();
                    cycles.push(cycle);
                    path.pop();
                    continue;
                }
                // avoid repeating tokens in path
                if path.iter().any(|(t, _, _)| *t == *next) {
                    path.pop();
                    continue;
                }
                dfs(start, *next, adj, path, cycles, max_len);
                path.pop();
            }
        }
    }

    let keys: Vec<Address> = adj.keys().cloned().collect();
    for start in keys {
        let mut path: Vec<(Address, Address, Address)> = Vec::new();
        dfs(start, start, &adj, &mut path, &mut cycles, max_len);
    }

    cycles
}

/// Simulate a cycle by propagating `initial_amount_in` through each leg using
/// the in-memory `Pool::quote_swap` implementation. Returns final amount_out.
pub fn simulate_cycle_amount(
    initial_amount_in: U256,
    cycle: &[TradeInstruction],
    pools: &[Box<dyn Pool>],
) -> Result<U256, ArlandaError> {
    let mut current_in = initial_amount_in;
    for leg in cycle {
        // find pool
        let mut maybe_pool: Option<&Box<dyn Pool>> = None;
        for p in pools {
            if p.metadata().id == leg.pool_id {
                maybe_pool = Some(p);
                break;
            }
        }
        let pool = match maybe_pool {
            Some(p) => p,
            None => return Err(ArlandaError::Internal("pool missing for cycle simulation".to_string())),
        };

        let q = pool.quote_swap(leg.token_in, leg.token_out, current_in)?;
        current_in = q.amount_out;
        if current_in.is_zero() { break; }
    }
    Ok(current_in)
}

/// Attempt to reconstruct a single instruction as a non-negative combination of cycles.
/// Greedy algorithm: probe each cycle efficiency and allocate input from the instruction
/// starting with most efficient cycles until target amount_out is met or input exhausted.
pub fn reconstruct_instruction_from_cycles(
    instruction: &TradeInstruction,
    cycles: &[Vec<TradeInstruction>],
    pools: &[Box<dyn Pool>],
) -> Result<Vec<TradeInstruction>, ArlandaError> {
    // compute efficiency (multiplier) per cycle by probing with a small amount
    let probe = if instruction.amount_in > U256::from(100u64) {
        instruction.amount_in / U256::from(100u64)
    } else {
        U256::from(1u64)
    };

    let mut cycle_infos: Vec<(usize, f64, U256)> = Vec::new(); // (idx, multiplier, probe)
    for (i, cycle) in cycles.iter().enumerate() {
        match simulate_cycle_amount(probe, cycle, pools) {
            Ok(out) if out > U256::zero() => {
                // multiplier as f64 (may lose precision for very large values)
                let m = out.as_u128() as f64 / probe.as_u128() as f64;
                cycle_infos.push((i, m, probe));
            }
            _ => {}
        }
    }

    // sort by multiplier desc
    cycle_infos.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap());

    let mut remaining_in = instruction.amount_in;
    let mut remaining_out_target = instruction.amount_out;
    let mut result_legs: Vec<TradeInstruction> = Vec::new();

    for (idx, m, _) in cycle_infos {
        if remaining_in.is_zero() || remaining_out_target.is_zero() { break; }
        // estimate needed input to meet remaining_out_target: needed_in = remaining_out_target / m
        let needed_in_f = (remaining_out_target.as_u128() as f64) / m;
        let mut needed_in = U256::from(needed_in_f.max(1.0) as u128);
        if needed_in > remaining_in { needed_in = remaining_in; }

        // simulate cycle with needed_in
        let out = simulate_cycle_amount(needed_in, &cycles[idx], pools)?;
        if out.is_zero() { continue; }

        // distribute needed_in equally among legs proportionally to 1 (simple split)
        let legs = cycles[idx].iter().map(|tmpl| TradeInstruction {
            pool_id: tmpl.pool_id,
            token_in: tmpl.token_in,
            token_out: tmpl.token_out,
            amount_in: needed_in / U256::from(cycles[idx].len() as u64),
            amount_out: out / U256::from(cycles[idx].len() as u64),
        });
        result_legs.extend(legs);

        remaining_in = remaining_in.saturating_sub(needed_in);
        if remaining_out_target > out {
            remaining_out_target = remaining_out_target.saturating_sub(out);
        } else {
            remaining_out_target = U256::zero();
        }
    }

    // If still some remaining_in and remaining_out_target but no cycles left, return what we have.
    Ok(result_legs)
}

/// Project vector `v` onto the simplex { x >= 0, sum(x) <= s } using
/// the algorithm that projects onto the simplex with equality then scales if needed.
fn project_onto_nonneg_simplex(mut v: Vec<f64>, s: f64) -> Vec<f64> {
    // First set negatives to zero
    for x in v.iter_mut() { if *x < 0.0 { *x = 0.0; } }
    let sum: f64 = v.iter().sum();
    if sum <= s { return v; }

    // Project onto sum == s simplex (standard algorithm)
    let mut u = v.clone();
    u.sort_by(|a, b| b.partial_cmp(a).unwrap());
    let mut cssv = 0.0;
    let mut rho = 0usize;
    for (i, val) in u.iter().enumerate() {
        cssv += *val;
        let t = (cssv - s) / (i as f64 + 1.0);
        if *val > t {
            rho = i;
        } else {
            break;
        }
    }
    // compute theta
    cssv = 0.0;
    for i in 0..=rho { cssv += u[i]; }
    let theta = (cssv - s) / (rho as f64 + 1.0);
    for x in v.iter_mut() { *x = (*x - theta).max(0.0); }
    v
}

/// Reconstruct instruction using NNLS (projected gradient on non-neg orthant
/// with sum constraint <= amount_in). Returns expanded TradeInstruction legs.
pub fn reconstruct_instruction_nnls(
    instruction: &TradeInstruction,
    cycles: &[Vec<TradeInstruction>],
    pools: &[Box<dyn Pool>],
    max_iters: usize,
) -> Result<Vec<TradeInstruction>, ArlandaError> {
    if cycles.is_empty() { return Ok(vec![]); }

    // build multiplier vector c_j = out_per_unit_input for cycle j
    let mut c: Vec<f64> = Vec::with_capacity(cycles.len());
    for cycle in cycles {
        // choose a probe proportional to instruction size to avoid rounding-to-zero
        let probe_units = if instruction.amount_in > U256::from(100u64) {
            // use 1% of available input as probe, minimum 1
            let p = instruction.amount_in / U256::from(100u64);
            if p.is_zero() { U256::from(1u64) } else { p }
        } else {
            U256::from(1u64)
        };
        match simulate_cycle_amount(probe_units, cycle, pools) {
            Ok(out) if out > U256::zero() => {
                let mult = out.as_u128() as f64 / probe_units.as_u128() as f64;
                c.push(mult);
            }
            _ => { c.push(0.0); }
        }
    }

    let b = instruction.amount_out.as_u128() as f64;
    let s = instruction.amount_in.as_u128() as f64;

    // initialize x = zeros
    let mut x = vec![0.0f64; c.len()];

    // precompute C^T C and C^T b for gradients
    // Here C is (1 x n) effectively since we use scalar outputs per unit input.
    // Objective: 0.5 * (sum_j c_j x_j - b)^2

    let mut step = 1e-3f64;
    for iter in 0..max_iters {
        // compute residual r = (C x - b)
        let cx: f64 = c.iter().zip(x.iter()).map(|(cj, xj)| cj * xj).sum();
        let r = cx - b;

        // gradient: grad_j = c_j * r
        let mut grad = vec![0.0f64; x.len()];
        for j in 0..x.len() { grad[j] = c[j] * r; }

        // gradient step
        for j in 0..x.len() { x[j] -= step * grad[j]; }

        // project onto nonneg simplex with sum <= s
        x = project_onto_nonneg_simplex(x, s);

        // adaptive step size (simple): decrease if overshoot
        if iter % 100 == 0 && iter > 0 { step *= 0.9; }
    }

    // convert x to U256 inputs and build legs by distributing each cycle's input
    let mut result_legs: Vec<TradeInstruction> = Vec::new();
    for (j, &xj) in x.iter().enumerate() {
        if xj <= 0.0 { continue; }
        let input_u = if xj.is_finite() && xj >= 1.0 {
            U256::from(xj as u128)
        } else {
            U256::from(1u64)
        };
        // simulate to get output
        let out = simulate_cycle_amount(input_u, &cycles[j], pools)?;
        // split across legs equally
        let parts = cycles[j].len() as u64;
        for tmpl in &cycles[j] {
            let leg_in = input_u / U256::from(parts);
            let leg_out = out / U256::from(parts);
            result_legs.push(TradeInstruction {
                pool_id: tmpl.pool_id,
                token_in: tmpl.token_in,
                token_out: tmpl.token_out,
                amount_in: leg_in,
                amount_out: leg_out,
            });
        }
    }

    Ok(result_legs)
}
