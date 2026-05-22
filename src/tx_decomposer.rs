use std::collections::{HashMap, HashSet};

use alloy::primitives::{Address, U256};
use alloy::providers::Provider;

use crate::errors::ArlandaError;
use crate::pool::AnyPool;
use crate::solver::TradeInstruction;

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
    let mut allocated_in = U256::ZERO;
    let mut allocated_out = U256::ZERO;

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

/// Simulate the given instructions using local `quote_swap`.
pub async fn simulate_calls<P: Provider>(
    _provider: &P,
    instructions: &[TradeInstruction],
    pools: &[AnyPool],
) -> Result<Vec<SimulationResult>, ArlandaError> {
    let mut results = Vec::with_capacity(instructions.len());

    for instr in instructions {
        let mut maybe_pool: Option<&AnyPool> = None;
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
pub async fn simulate_split_route<P: Provider>(
    provider: &P,
    instruction: &TradeInstruction,
    targets: &[SplitTarget],
    pools: &[AnyPool],
) -> Result<SplitSimulationSummary, ArlandaError> {
    let legs = split_instruction(instruction, targets)?;
    let leg_results = simulate_calls(provider, &legs, pools).await?;

    let mut total_out = U256::ZERO;
    for r in &leg_results {
        if r.success {
            total_out = total_out.saturating_add(r.amount_out.unwrap_or_default());
        }
    }

    let total_in = legs.iter().fold(U256::ZERO, |acc, leg| acc.saturating_add(leg.amount_in));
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
        seen_cycles: &mut std::collections::HashSet<Vec<(Address, Address, Address)>>,
        max_len: usize,
    ) {
        if path.len() > max_len || cycles.len() > 1000 { return; }
        if let Some(edges) = adj.get(&current) {
            for (pool_id, next) in edges {
                // avoid immediate back-edge duplicates
                if path.iter().any(|(_, pid, _)| pid == pool_id) { continue; }
                path.push((current, *pool_id, *next));
                if *next == start {
                    // Normalize cycle to avoid permutations using the full edge identity
                    let mut edge_path = path.clone();
                    let min_idx = edge_path.iter().enumerate().min_by_key(|&(_, e)| e).unwrap().0;
                    edge_path.rotate_left(min_idx);

                    if seen_cycles.insert(edge_path) {
                        // build TradeInstruction cycle (amounts set to zero)
                        let cycle = path.iter().map(|(t_in, pid, t_out)| TradeInstruction {
                            pool_id: *pid,
                            token_in: *t_in,
                            token_out: *t_out,
                            amount_in: U256::ZERO,
                            amount_out: U256::ZERO,
                        }).collect();
                        cycles.push(cycle);
                    }
                    path.pop();
                    continue;
                }
                // avoid repeating tokens in path
                if path.iter().any(|(t, _, _)| *t == *next) {
                    path.pop();
                    continue;
                }
                dfs(start, *next, adj, path, cycles, seen_cycles, max_len);
                path.pop();
            }
        }
    }

    let mut seen_cycles = std::collections::HashSet::new();
    let keys: Vec<Address> = adj.keys().cloned().collect();
    for start in keys {
        let mut path: Vec<(Address, Address, Address)> = Vec::new();
        dfs(start, start, &adj, &mut path, &mut cycles, &mut seen_cycles, max_len);
    }

    cycles
}

/// Simulate a cycle by propagating `initial_amount_in` through each leg using
/// the in-memory `Pool::quote_swap` implementation. Returns final amount_out and simulated legs.
pub fn simulate_cycle_amount(
    initial_amount_in: U256,
    cycle: &[TradeInstruction],
    pools: &[AnyPool],
) -> Result<(U256, Vec<TradeInstruction>), ArlandaError> {
    let mut current_in = initial_amount_in;
    let mut simulated_legs = Vec::with_capacity(cycle.len());

    for leg in cycle {
        // find pool
        let mut maybe_pool: Option<&AnyPool> = None;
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

/// Simulate a cycle by propagating `initial_amount_in` through each leg using
/// on-chain `eth_call` via `AnyPool::eth_call_quote`. Debug-build only.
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

/// Attempt to reconstruct a single instruction as a non-negative combination of cycles.
/// Greedy algorithm: probe each cycle efficiency and allocate input from the instruction
/// starting with most efficient cycles until target amount_out is met or input exhausted.
pub fn reconstruct_instruction_from_cycles(
    instruction: &TradeInstruction,
    cycles: &[Vec<TradeInstruction>],
    pools: &[AnyPool],
) -> Result<Vec<Vec<TradeInstruction>>, ArlandaError> {
    // compute efficiency (multiplier) per cycle by probing with a small amount
    let probe = if instruction.amount_in > U256::from(100u64) {
        instruction.amount_in / U256::from(100u64)
    } else {
        U256::from(1u64)
    };

    let mut cycle_infos: Vec<(usize, f64, U256)> = Vec::new(); // (idx, multiplier, probe)
    for (i, cycle) in cycles.iter().enumerate() {
        match simulate_cycle_amount(probe, cycle, pools) {
            Ok((out, _)) if out > U256::ZERO => {
                let m = crate::pool::u256_to_f64(out) / crate::pool::u256_to_f64(probe);
                cycle_infos.push((i, m, probe));
            }
            _ => {}
        }
    }

    cycle_infos.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap());

    let mut remaining_in = instruction.amount_in;
    let mut remaining_out_target = instruction.amount_out;
    let mut result_cycles: Vec<Vec<TradeInstruction>> = Vec::new();

    for (idx, m, _) in cycle_infos {
        if remaining_in.is_zero() || remaining_out_target.is_zero() { break; }
        let needed_in_f = crate::pool::u256_to_f64(remaining_out_target) / m;
        let mut needed_in = U256::from(needed_in_f.max(1.0) as u128);
        if needed_in > remaining_in { needed_in = remaining_in; }

        let (out, legs) = simulate_cycle_amount(needed_in, &cycles[idx], pools)?;
        if out.is_zero() || legs.is_empty() { continue; }

        result_cycles.push(legs);

        remaining_in = remaining_in.saturating_sub(needed_in);
        if remaining_out_target > out {
            remaining_out_target = remaining_out_target.saturating_sub(out);
        } else {
            remaining_out_target = U256::ZERO;
        }
    }

    Ok(result_cycles)
}

/// Project vector `v` onto the simplex { x >= 0, sum(x) <= s } using
/// the algorithm that projects onto the simplex with equality then scales if needed.
/// In-place version using a scratch buffer `u` to avoid allocation.
fn project_onto_nonneg_simplex_inplace(v: &mut [f64], s: f64, u: &mut [f64]) {
    // First set negatives to zero
    for x in v.iter_mut() { if *x < 0.0 { *x = 0.0; } }
    let sum: f64 = v.iter().sum();
    if sum <= s { return; }

    // Project onto sum == s simplex (standard algorithm)
    u.copy_from_slice(v);
    u.sort_unstable_by(|a, b| b.partial_cmp(a).unwrap());
    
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
}

/// Recursive DFS helper to find a simple cycle starting at `current` and ending at `profit_token`.
fn find_cycle_dfs(
    current: Address,
    profit_token: Address,
    residual_flow: &HashMap<(Address, Address, Address), f64>,
    token_decimals: &HashMap<Address, u8>,
    visited: &mut HashSet<Address>,
    path: &mut Vec<(Address, Address, Address)>,
) -> bool {
    let get_dust_threshold = |token: Address| -> f64 {
        if let Some(&dec) = token_decimals.get(&token) {
            10.0f64.powi(dec as i32 - 6).max(1.0)
        } else {
            1000.0 // fallback
        }
    };

    // Find outgoing active edges
    let mut outgoing: Vec<(&(Address, Address, Address), &f64)> = residual_flow
        .iter()
        .filter(|&(&(_pid, tin, _tout), &f)| tin == current && f > get_dust_threshold(tin))
        .collect();

    // Sort by flow descending, then by pool_id and token_out to ensure determinism
    outgoing.sort_by(|a, b| {
        b.1.partial_cmp(a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.0.0.cmp(&b.0.0))
            .then_with(|| a.0.2.cmp(&b.0.2))
    });

    for (&edge, _) in outgoing {
        let (_pid, _tin, tout) = edge;
        if tout == profit_token {
            // We successfully closed the cycle!
            path.push(edge);
            return true;
        }

        if visited.contains(&tout) {
            // Avoid internal loops that do not contain profit_token.
            continue;
        }

        visited.insert(tout);
        path.push(edge);
        if find_cycle_dfs(tout, profit_token, residual_flow, token_decimals, visited, path) {
            return true;
        }
        // Backtrack
        path.pop();
        visited.remove(&tout);
    }

    false
}

/// Decompose a set of trade instructions into atomic cycles using the peeling method.
pub fn decompose_flow(
    instructions: &[TradeInstruction],
    profit_token: Address,
) -> Vec<Vec<TradeInstruction>> {
    decompose_flow_inner(instructions, None, profit_token)
}

/// Like `decompose_flow` but uses the full pool graph to bridge disconnected paths.
pub fn decompose_flow_with_pools(
    instructions: &[TradeInstruction],
    pools: &[AnyPool],
    profit_token: Address,
) -> Vec<Vec<TradeInstruction>> {
    decompose_flow_inner(instructions, Some(pools), profit_token)
}

fn decompose_flow_inner(
    instructions: &[TradeInstruction],
    pools: Option<&[AnyPool]>,
    profit_token: Address,
) -> Vec<Vec<TradeInstruction>> {
    // 1. Build token decimals map from pools
    let mut token_decimals = HashMap::new();
    if let Some(p_list) = pools {
        for p in p_list {
            let meta = p.metadata();
            token_decimals.insert(meta.tokens[0], meta.token0_decimals);
            token_decimals.insert(meta.tokens[1], meta.token1_decimals);
        }
    }

    let get_dust_threshold = |token: Address| -> f64 {
        if let Some(&dec) = token_decimals.get(&token) {
            10.0f64.powi(dec as i32 - 6).max(1.0)
        } else {
            1000.0 // fallback
        }
    };

    // 2. Aggregate total amount_in and amount_out by key (pool_id, token_in, token_out)
    // to correctly compute the swap rate.
    let mut total_in: HashMap<(Address, Address, Address), f64> = HashMap::new();
    let mut total_out: HashMap<(Address, Address, Address), f64> = HashMap::new();
    for i in instructions {
        let key = (i.pool_id, i.token_in, i.token_out);
        *total_in.entry(key).or_default() += crate::pool::u256_to_f64(i.amount_in);
        *total_out.entry(key).or_default() += crate::pool::u256_to_f64(i.amount_out);
    }

    let mut residual_flow = total_in.clone();

    let mut decomposed_cycles = Vec::new();
    let start_time = std::time::Instant::now();
    let mut cycles_extracted = 0usize;

    tracing::debug!("decompose_flow_inner: starting with {} instructions, pools={}", instructions.len(), pools.is_some());

    // Safety cap to prevent timeout/infinite loops
    let max_outer_iterations = 5000;

    for outer_iter in 0..max_outer_iterations {
        let mut path = Vec::new();
        let mut visited = HashSet::new();
        visited.insert(profit_token);

        if !find_cycle_dfs(
            profit_token,
            profit_token,
            &residual_flow,
            &token_decimals,
            &mut visited,
            &mut path,
        ) {
            // No more cycles starting/ending at profit_token can be traced.
            break;
        }

        // We found a cycle path!
        // Compute path scaling factors (X_j) starting with X_0 = 1.0.
        let mut x_factors = Vec::with_capacity(path.len());
        let mut current_x = 1.0f64;
        x_factors.push(current_x);
        
        for i in 0..path.len() - 1 {
            let edge = path[i];
            let rate = if pools.is_some() {
                total_out.get(&edge).copied().unwrap_or(0.0)
                    / total_in.get(&edge).copied().unwrap_or(1.0).max(1e-18)
            } else {
                1.0
            };
            current_x *= rate;
            x_factors.push(current_x);
        }

        // Calculate starting bottleneck capacity in profit_token units.
        let mut bottleneck_profit_token = f64::INFINITY;
        for (i, &edge) in path.iter().enumerate() {
            if let Some(&flow) = residual_flow.get(&edge) {
                let limit = flow / x_factors[i].max(1e-18);
                bottleneck_profit_token = bottleneck_profit_token.min(limit);
            }
        }

        let profit_token_dust = get_dust_threshold(profit_token);
        if bottleneck_profit_token <= profit_token_dust || !bottleneck_profit_token.is_finite() {
            // Safety fallback: prune the path edges to 0 to prevent infinite loops.
            for edge in &path {
                residual_flow.insert(*edge, 0.0);
            }
            continue;
        }

        // Construct cycle instructions with proportional amounts.
        let mut cycle_instructions = Vec::with_capacity(path.len());
        for (i, &edge) in path.iter().enumerate() {
            let (pid, tin, tout) = edge;
            let leg_in = bottleneck_profit_token * x_factors[i];
            let rate = if pools.is_some() {
                total_out.get(&edge).copied().unwrap_or(0.0)
                    / total_in.get(&edge).copied().unwrap_or(1.0).max(1e-18)
            } else {
                1.0
            };
            let leg_out = leg_in * rate;
            cycle_instructions.push(TradeInstruction {
                pool_id: pid,
                token_in: tin,
                token_out: tout,
                amount_in: U256::from(leg_in as u128),
                amount_out: U256::from(leg_out as u128),
            });
        }

        // Subtract bottleneck capacity from all edges in the path proportionally
        for (i, &edge) in path.iter().enumerate() {
            if let Some(flow) = residual_flow.get_mut(&edge) {
                let subtracted = bottleneck_profit_token * x_factors[i];
                *flow -= subtracted;
                if *flow < 0.0 {
                    *flow = 0.0;
                }
            }
        }

        // Simulate if pools are provided
        if let Some(p) = pools {
            let initial_in_u256 = U256::from(bottleneck_profit_token as u128);
            match simulate_cycle_amount(initial_in_u256, &cycle_instructions, p) {
                Ok((sim_out, simulated_legs)) => {
                    let profitable = sim_out > initial_in_u256;
                    tracing::debug!(
                        "[decompose] outer={} EXTRACT cycle edges={} bottleneck_profit_token={:.1} sim_out={} profitable={}",
                        outer_iter,
                        path.len(),
                        bottleneck_profit_token,
                        sim_out,
                        profitable
                    );
                    decomposed_cycles.push(simulated_legs);
                    cycles_extracted += 1;
                }
                Err(e) => {
                    tracing::debug!(
                        "[decompose] outer={} SIM_FAILED cycle_edges={} bottleneck_profit_token={:.1} error={}",
                        outer_iter,
                        path.len(),
                        bottleneck_profit_token,
                        e
                    );
                }
            }
        } else {
            // Fallback (no pools or simulation not requested): keep the bottleneck-based cycle instructions
            tracing::debug!(
                "[decompose] outer={} extract_cycle edges={} bottleneck_profit_token={:.1} (no_pools/fallback)",
                outer_iter,
                path.len(),
                bottleneck_profit_token
            );
            decomposed_cycles.push(cycle_instructions);
            cycles_extracted += 1;
        }
    }

    tracing::info!(
        "decompose_flow_inner: extracted {} cycles in {:?}, instructions={}",
        cycles_extracted,
        start_time.elapsed(),
        instructions.len()
    );

    decomposed_cycles
}

/// Decompose a set of trade instructions into atomic cycles using the peeling method,
/// but also considering the full pool graph to bridge disconnected instructions into complete cycles.


/// Reconstruct instruction using NNLS (projected gradient on non-neg orthant
/// with sum constraint <= amount_in). Returns expanded TradeInstruction legs.
pub fn reconstruct_instruction_nnls(
    instruction: &TradeInstruction,
    cycles: &[Vec<TradeInstruction>],
    pools: &[AnyPool],
    max_iters: usize,
) -> Result<Vec<Vec<TradeInstruction>>, ArlandaError> {
    if cycles.is_empty() {
        tracing::debug!("reconstruct_instruction_nnls: cycles is empty");
        return Ok(vec![]);
    }

    // build multiplier vector c_j = out_per_unit_input for cycle j
    let mut c: Vec<f64> = Vec::with_capacity(cycles.len());
    let mut rotated_cycles: Vec<Vec<TradeInstruction>> = Vec::with_capacity(cycles.len());
    let mut valid_cycles = 0;

    for cycle in cycles {
        // Find if this cycle contains instruction.token_in and rotate it to start there
        let mut rotated = cycle.clone();
        let maybe_idx = cycle.iter().position(|leg| leg.token_in == instruction.token_in);

        if let Some(idx) = maybe_idx {
            rotated.rotate_left(idx);
        }
        // If not found, we still keep it and probe it (it might still be useful via NNLS if it's a closed cycle)

        // Choose a probe that is large enough to avoid being eaten by fees/dust,
        // but small enough to avoid extreme slippage in low-liquidity pools.
        // We use min(1% of amount_in, 10^15) as a heuristic.
        let probe_units = if instruction.amount_in > U256::from(100u64) {
            let p = instruction.amount_in / U256::from(100u64);
            let limit = U256::from(1_000_000_000_000_000u128); // 10^15
            if p > limit { limit } else if p.is_zero() { U256::from(1u64) } else { p }
        } else {
            U256::from(1u64)
        };

        match simulate_cycle_amount(probe_units, &rotated, pools) {
            Ok((out, _)) if out > U256::ZERO => {
                let mult = crate::pool::u256_to_f64(out) / crate::pool::u256_to_f64(probe_units);
                c.push(mult);
                valid_cycles += 1;
            }
            Ok(_) => { c.push(0.0); }
            Err(e) => {
                tracing::debug!("Cycle simulation failed during probe: {}", e);
                c.push(0.0);
            }
        }
        rotated_cycles.push(rotated);
    }

    tracing::debug!("NNLS: valid_cycles={}/{}", valid_cycles, cycles.len());

    let b = crate::pool::u256_to_f64(instruction.amount_out);
    let s = crate::pool::u256_to_f64(instruction.amount_in);

    // initialize x = zeros
    let mut x = vec![0.0f64; c.len()];
    let mut u_scratch = vec![0.0f64; c.len()]; // zero-allocation inside loop

    // precompute Lipschitz constant L = ||c||^2
    let l_sq: f64 = c.iter().map(|&cj| cj * cj).sum();
    // optimal step size is 1.0 / L
    let step = if l_sq > 1e-12 { 1.0 / l_sq } else { 0.0 };

    if step > 0.0 {
        for _iter in 0..max_iters {
            // compute residual r = (C x - b)
            let cx: f64 = c.iter().zip(x.iter()).map(|(&cj, &xj)| cj * xj).sum();
            let r = cx - b;

            // Early stopping check
            if r.abs() < 1e-6 {
                break;
            }

            // gradient step (grad_j = c_j * r)
            for j in 0..x.len() { 
                x[j] -= step * c[j] * r; 
            }

            // project onto nonneg simplex with sum <= s (inplace, no allocations)
            project_onto_nonneg_simplex_inplace(&mut x, s, &mut u_scratch);
        }
    }

    // convert x to U256 inputs and build legs by running a true simulation trace
    let mut result_cycles: Vec<Vec<TradeInstruction>> = Vec::new();
    for (j, &xj) in x.iter().enumerate() {
        if xj <= 1e-6 { continue; } // ignore tiny allocations

        let input_u = if xj.is_finite() && xj > 0.0 {
            if xj >= (u128::MAX as f64) {
                U256::from(u128::MAX)
            } else if xj >= 1.0 {
                U256::from(xj as u128)
            } else {
                U256::from(1u64)
            }
        } else {
            continue;
        };

        // simulate to get exact chained amounts
        match simulate_cycle_amount(input_u, &rotated_cycles[j], pools) {
            Ok((out, legs)) if out > U256::ZERO => {
                result_cycles.push(legs);
            }
            _ => {
                tracing::debug!("NNLS: skipping cycle {} due to zero output in simulation", j);
            }
        }
    }

    Ok(result_cycles)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn addr(n: u8) -> Address {
        let mut bytes = [0u8; 20];
        bytes[19] = n;
        Address::from(bytes)
    }

    #[test]
    fn test_find_cycles() {
        let instr = vec![
            TradeInstruction {
                pool_id: addr(101),
                token_in: addr(1),
                token_out: addr(2),
                amount_in: U256::from(100),
                amount_out: U256::from(90),
            },
            TradeInstruction {
                pool_id: addr(102),
                token_in: addr(2),
                token_out: addr(1),
                amount_in: U256::from(90),
                amount_out: U256::from(110),
            },
        ];

        let cycles = find_cycles_from_instructions(&instr, 10);
        assert_eq!(cycles.len(), 1);
        assert_eq!(cycles[0].len(), 2);
    }

    #[test]
    fn test_split_instruction() {
        let instr = TradeInstruction {
            pool_id: Address::ZERO,
            token_in: addr(1),
            token_out: addr(2),
            amount_in: U256::from(1000),
            amount_out: U256::from(900),
        };

        let targets = vec![
            SplitTarget { pool_id: addr(101), bps: 3000 },
            SplitTarget { pool_id: addr(102), bps: 7000 },
        ];

        let legs = split_instruction(&instr, &targets).unwrap();
        assert_eq!(legs.len(), 2);
        assert_eq!(legs[0].amount_in, U256::from(300));
        assert_eq!(legs[0].amount_out, U256::from(270));
        assert_eq!(legs[1].amount_in, U256::from(700));
        assert_eq!(legs[1].amount_out, U256::from(630));

        // Test rounding
        let targets2 = vec![
            SplitTarget { pool_id: addr(101), bps: 3333 },
            SplitTarget { pool_id: addr(102), bps: 6667 },
        ];
        let legs2 = split_instruction(&instr, &targets2).unwrap();
        assert_eq!(legs2[0].amount_in, U256::from(333));
        assert_eq!(legs2[1].amount_in, U256::from(667));
        assert_eq!(legs2[0].amount_in + legs2[1].amount_in, U256::from(1000));
    }

    #[test]
    fn test_decompose_flow_simple() {
        let instr = vec![
            TradeInstruction {
                pool_id: addr(101),
                token_in: addr(1),
                token_out: addr(2),
                amount_in: U256::from(1000000),
                amount_out: U256::ZERO,
            },
            TradeInstruction {
                pool_id: addr(102),
                token_in: addr(2),
                token_out: addr(1),
                amount_in: U256::from(1000000),
                amount_out: U256::ZERO,
            },
        ];

        let cycles = decompose_flow(&instr, addr(1));
        assert_eq!(cycles.len(), 1);
        assert_eq!(cycles[0].len(), 2);
        assert_eq!(cycles[0][0].amount_in, U256::from(1000000));
        assert_eq!(cycles[0][1].amount_in, U256::from(1000000));
    }

    #[test]
    fn test_decompose_flow_complex() {
        // 1 -> 2 -> 3 -> 1 (10000)
        // 1 -> 4 -> 1 (5000)
        let instr = vec![
            TradeInstruction { pool_id: addr(101), token_in: addr(1), token_out: addr(2), amount_in: U256::from(10000), amount_out: U256::ZERO },
            TradeInstruction { pool_id: addr(102), token_in: addr(2), token_out: addr(3), amount_in: U256::from(10000), amount_out: U256::ZERO },
            TradeInstruction { pool_id: addr(103), token_in: addr(3), token_out: addr(1), amount_in: U256::from(10000), amount_out: U256::ZERO },
            TradeInstruction { pool_id: addr(104), token_in: addr(1), token_out: addr(4), amount_in: U256::from(5000), amount_out: U256::ZERO },
            TradeInstruction { pool_id: addr(105), token_in: addr(4), token_out: addr(1), amount_in: U256::from(5000), amount_out: U256::ZERO },
        ];

        let cycles = decompose_flow(&instr, addr(1));
        assert_eq!(cycles.len(), 2);

        let total_legs: usize = cycles.iter().map(|c| c.len()).sum();
        assert_eq!(total_legs, 5);
    }

    #[test]
    fn test_decompose_flow_horizontal_slicing() {
        // Let's create a branching flow starting from addr(1)
        // Flow 1: 1 -> 2 -> 1 (capacity 10000)
        // Flow 2: 1 -> 3 -> 1 (capacity 5000)
        // Flow 3 (branching): 1 -> 4 -> 5 -> 1 (capacity 3000)
        let instr = vec![
            TradeInstruction { pool_id: addr(101), token_in: addr(1), token_out: addr(2), amount_in: U256::from(10000), amount_out: U256::ZERO },
            TradeInstruction { pool_id: addr(102), token_in: addr(2), token_out: addr(1), amount_in: U256::from(10000), amount_out: U256::ZERO },
            TradeInstruction { pool_id: addr(103), token_in: addr(1), token_out: addr(3), amount_in: U256::from(5000), amount_out: U256::ZERO },
            TradeInstruction { pool_id: addr(104), token_in: addr(3), token_out: addr(1), amount_in: U256::from(5000), amount_out: U256::ZERO },
            TradeInstruction { pool_id: addr(105), token_in: addr(1), token_out: addr(4), amount_in: U256::from(3000), amount_out: U256::ZERO },
            TradeInstruction { pool_id: addr(106), token_in: addr(4), token_out: addr(5), amount_in: U256::from(3000), amount_out: U256::ZERO },
            TradeInstruction { pool_id: addr(107), token_in: addr(5), token_out: addr(1), amount_in: U256::from(3000), amount_out: U256::ZERO },
        ];

        let cycles = decompose_flow(&instr, addr(1));
        
        // Should find exactly 3 cycles
        assert_eq!(cycles.len(), 3);

        // All cycles must start and end with addr(1)
        for cycle in &cycles {
            assert_eq!(cycle.first().unwrap().token_in, addr(1));
            assert_eq!(cycle.last().unwrap().token_out, addr(1));
        }

        // The first cycle traced should be the one with the largest capacity: 1 -> 2 -> 1 (capacity 10000)
        assert_eq!(cycles[0].len(), 2);
        assert_eq!(cycles[0][0].pool_id, addr(101));
        assert_eq!(cycles[0][0].amount_in, U256::from(10000));

        // The second cycle: 1 -> 3 -> 1 (capacity 5000)
        assert_eq!(cycles[1].len(), 2);
        assert_eq!(cycles[1][0].pool_id, addr(103));
        assert_eq!(cycles[1][0].amount_in, U256::from(5000));

        // The third cycle: 1 -> 4 -> 5 -> 1 (capacity 3000)
        assert_eq!(cycles[2].len(), 3);
        assert_eq!(cycles[2][0].pool_id, addr(105));
        assert_eq!(cycles[2][0].amount_in, U256::from(3000));
    }

    #[test]
    fn test_simulate_cycle_amount() {
        use crate::pools::UniswapV2Pool;
        use crate::engine::Chain;

        let token1 = addr(1);
        let token2 = addr(2);

        // Mock pools: 1:1 ratio
        let pool1 = AnyPool::UniswapV2(UniswapV2Pool::new(
            Chain::Ethereum, addr(101), token1, token2, 18, 18,
            U256::from(1000000), U256::from(1000000)
        ));
        let pool2 = AnyPool::UniswapV2(UniswapV2Pool::new(
            Chain::Ethereum, addr(102), token2, token1, 18, 18,
            U256::from(1000000), U256::from(1000000)
        ));

        let cycle = vec![
            TradeInstruction { pool_id: addr(101), token_in: token1, token_out: token2, amount_in: U256::ZERO, amount_out: U256::ZERO },
            TradeInstruction { pool_id: addr(102), token_in: token2, token_out: token1, amount_in: U256::ZERO, amount_out: U256::ZERO },
        ];

        let (out, simulated) = simulate_cycle_amount(U256::from(1000), &cycle, &[pool1, pool2]).unwrap();
        assert!(out < U256::from(1000)); // Due to fees
        assert_eq!(simulated.len(), 2);
        assert_eq!(simulated[0].amount_in, U256::from(1000));
        assert!(simulated[0].amount_out > U256::ZERO);
        assert_eq!(simulated[1].amount_in, simulated[0].amount_out);
    }

    #[test]
    fn test_reconstruct_nnls() {
        use crate::pools::UniswapV2Pool;
        use crate::engine::Chain;

        let t1 = addr(1);
        let t2 = addr(2);

        // Cycle 1: 1 -> 2 -> 1 (Very efficient)
        let p1 = AnyPool::UniswapV2(UniswapV2Pool::new(Chain::Ethereum, addr(101), t1, t2, 18, 18, U256::from(10000000), U256::from(10000000)));
        let p2 = AnyPool::UniswapV2(UniswapV2Pool::new(Chain::Ethereum, addr(102), t2, t1, 18, 18, U256::from(10000000), U256::from(10000000)));

        let cycle1 = vec![
            TradeInstruction { pool_id: addr(101), token_in: t1, token_out: t2, amount_in: U256::ZERO, amount_out: U256::ZERO },
            TradeInstruction { pool_id: addr(102), token_in: t2, token_out: t1, amount_in: U256::ZERO, amount_out: U256::ZERO },
        ];

        let instr = TradeInstruction {
            pool_id: Address::ZERO,
            token_in: t1,
            token_out: t1,
            amount_in: U256::from(1000),
            amount_out: U256::from(500), // Want 500 profit
        };

        let result = reconstruct_instruction_nnls(&instr, &[cycle1], &[p1, p2], 100).unwrap();
        assert!(!result.is_empty());
        assert!(result[0][0].amount_in > U256::ZERO);
    }

    #[test]
    fn test_decompose_flow_mixed_decimals() {
        use crate::pools::UniswapV2Pool;
        use crate::engine::Chain;

        let weth = addr(1);
        let usdc = addr(2);
        let dai = addr(3);

        let ten_pow_18 = U256::from(10).pow(U256::from(18));
        let ten_pow_17 = U256::from(10).pow(U256::from(17));
        let ten_pow_6 = U256::from(10).pow(U256::from(6));

        // Mock pools:
        // pool 1: WETH/USDC (18 dec, 6 dec). reserve0 = 100 WETH, reserve1 = 300,000 USDC
        let pool1 = AnyPool::UniswapV2(UniswapV2Pool::new(
            Chain::Ethereum, addr(101), weth, usdc, 18, 6,
            U256::from(100) * ten_pow_18, U256::from(300_000) * ten_pow_6
        ));

        // pool 2: USDC/DAI (6 dec, 18 dec). reserve0 = 300,000 USDC, reserve1 = 300,000 DAI
        let pool2 = AnyPool::UniswapV2(UniswapV2Pool::new(
            Chain::Ethereum, addr(102), usdc, dai, 6, 18,
            U256::from(300_000) * ten_pow_6, U256::from(300_000) * ten_pow_18
        ));

        // pool 3: DAI/WETH (18 dec, 18 dec). reserve0 = 300,000 DAI, reserve1 = 105 WETH (slight WETH premium/profit)
        let pool3 = AnyPool::UniswapV2(UniswapV2Pool::new(
            Chain::Ethereum, addr(103), dai, weth, 18, 18,
            U256::from(300_000) * ten_pow_18, U256::from(105) * ten_pow_18
        ));

        let pools = vec![pool1, pool2, pool3];

        // Let's create trade instructions:
        // WETH -> USDC (amount_in = 1 WETH)
        // USDC -> DAI (amount_in = 2970 USDC)
        // DAI -> WETH (amount_in = 2960 DAI)
        let instr = vec![
            TradeInstruction {
                pool_id: addr(101),
                token_in: weth,
                token_out: usdc,
                amount_in: ten_pow_18, // 1 WETH
                amount_out: U256::from(2970) * ten_pow_6,
            },
            TradeInstruction {
                pool_id: addr(102),
                token_in: usdc,
                token_out: dai,
                amount_in: U256::from(2970) * ten_pow_6,
                amount_out: U256::from(2960) * ten_pow_18,
            },
            TradeInstruction {
                pool_id: addr(103),
                token_in: dai,
                token_out: weth,
                amount_in: U256::from(2960) * ten_pow_18,
                amount_out: U256::from(103) * ten_pow_17, // 1.03 WETH
            },
        ];

        let cycles = decompose_flow_with_pools(&instr, &pools, weth);
        
        // Should find exactly 1 cycle
        assert_eq!(cycles.len(), 1);
        assert_eq!(cycles[0].len(), 3);

        // Verify the cycle details:
        // The first leg should be WETH -> USDC
        assert_eq!(cycles[0][0].pool_id, addr(101));
        assert_eq!(cycles[0][0].token_in, weth);
        assert_eq!(cycles[0][0].token_out, usdc);
        // amount_in of the first leg should be close to 1 WETH (since it's peeled)
        assert!(cycles[0][0].amount_in > U256::from(9) * ten_pow_17); // > 0.9 WETH
        
        // Second leg should be USDC -> DAI
        assert_eq!(cycles[0][1].pool_id, addr(102));
        assert_eq!(cycles[0][1].token_in, usdc);
        assert_eq!(cycles[0][1].token_out, dai);
        // amount_in of second leg should be around 2970 USDC (which is ~2.97 * 10^9 raw units)
        assert!(cycles[0][1].amount_in > U256::from(2900) * ten_pow_6);

        // Third leg should be DAI -> WETH
        assert_eq!(cycles[0][2].pool_id, addr(103));
        assert_eq!(cycles[0][2].token_in, dai);
        assert_eq!(cycles[0][2].token_out, weth);
    }
}
