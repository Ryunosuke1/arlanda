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

/// Build an `Address → &AnyPool` index for O(1) pool lookup during simulation.
/// Use this when simulating many cycles against the same pool set — the
/// per-leg cost drops from O(n_pools) to O(1).
pub fn build_pool_index(pools: &[AnyPool]) -> HashMap<Address, &AnyPool> {
    let mut idx = HashMap::with_capacity(pools.len());
    for p in pools {
        idx.insert(p.metadata().id, p);
    }
    idx
}

/// Simulate a cycle by propagating `initial_amount_in` through each leg using
/// the in-memory `Pool::quote_swap` implementation. Returns final amount_out and simulated legs.
pub fn simulate_cycle_amount(
    initial_amount_in: U256,
    cycle: &[TradeInstruction],
    pools: &[AnyPool],
) -> Result<(U256, Vec<TradeInstruction>), ArlandaError> {
    let pool_idx = build_pool_index(pools);
    simulate_cycle_amount_indexed(initial_amount_in, cycle, &pool_idx)
}

/// Same as `simulate_cycle_amount` but takes a prebuilt pool index for
/// O(1) lookup. Use this when simulating many cycles against the same pool set.
pub fn simulate_cycle_amount_indexed(
    initial_amount_in: U256,
    cycle: &[TradeInstruction],
    pool_idx: &HashMap<Address, &AnyPool>,
) -> Result<(U256, Vec<TradeInstruction>), ArlandaError> {
    let mut current_in = initial_amount_in;
    let mut simulated_legs = Vec::with_capacity(cycle.len());

    for leg in cycle {
        let pool = pool_idx
            .get(&leg.pool_id)
            .ok_or_else(|| ArlandaError::Internal("pool missing for cycle simulation".to_string()))?;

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
        if let Ok((out, legs)) = simulate_cycle_amount_onchain(amt, cycle, pools, provider).await {
            if out > amt {
                let profit = out - amt;
                if best.is_none() || profit > best_profit {
                    best_profit = profit;
                    best = Some((amt, out, legs));
                }
            }
        }
    }
    best
}

/// Attempt to reconstruct a single instruction as a non-negative combination of cycles.
/// Greedy algorithm: probe each cycle efficiency and allocate input from the instruction
/// starting with most efficient cycles until target amount_out is met or input exhausted.
pub fn reconstruct_instruction_from_cycles(
    instruction: &TradeInstruction,
    cycles: &[Vec<TradeInstruction>],
    pools: &[AnyPool],
) -> Result<Vec<Vec<TradeInstruction>>, ArlandaError> {
    let pool_idx = build_pool_index(pools);

    // compute efficiency (multiplier) per cycle by probing with a small amount
    let probe = if instruction.amount_in > U256::from(100u64) {
        instruction.amount_in / U256::from(100u64)
    } else {
        U256::from(1u64)
    };

    let mut cycle_infos: Vec<(usize, f64, U256)> = Vec::new(); // (idx, multiplier, probe)
    for (i, cycle) in cycles.iter().enumerate() {
        match simulate_cycle_amount_indexed(probe, cycle, &pool_idx) {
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

        let (out, legs) = simulate_cycle_amount_indexed(needed_in, &cycles[idx], &pool_idx)?;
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
///
/// Edge sources, in priority order:
/// 1. **Active flow edges** — instructions with residual flow above dust. These consume
///    capacity when used; the bottleneck calculation later limits how much flows through.
/// 2. **Transit pool edges** — pools from `pool_adj` whose marginal δ was zero at
///    equilibrium (so they had no extracted instruction) but which can still physically
///    route a swap. These don't constrain flow capacity; they expand the reachable cycle
///    space so e.g. `WETH → USDC → DAI → WETH` can close even when USDC↔DAI is at parity.
///
/// `visited_pools` prevents reusing the same pool twice within a single cycle.
/// `max_depth` caps how long a cycle may be (slippage compounds with length).
fn find_cycle_dfs(
    current: Address,
    profit_token: Address,
    residual_flow: &HashMap<(Address, Address, Address), f64>,
    pool_adj: Option<&HashMap<Address, Vec<(Address, Address)>>>,
    token_decimals: &HashMap<Address, u8>,
    visited: &mut HashSet<Address>,
    visited_pools: &mut HashSet<Address>,
    path: &mut Vec<(Address, Address, Address)>,
    max_depth: usize,
) -> bool {
    if path.len() >= max_depth {
        return false;
    }

    let get_dust_threshold = |token: Address| -> f64 {
        if let Some(&dec) = token_decimals.get(&token) {
            10.0f64.powi(dec as i32 - 6).max(1.0)
        } else {
            1000.0 // fallback
        }
    };

    // 1. Active flow edges, sorted by flow magnitude (largest first).
    let mut active_edges: Vec<(Address, Address, Address)> = residual_flow
        .iter()
        .filter(|&(&(_pid, tin, _tout), &f)| tin == current && f > get_dust_threshold(tin))
        .map(|(&edge, _)| edge)
        .collect();
    active_edges.sort_by(|a, b| {
        let fa = residual_flow.get(a).copied().unwrap_or(0.0);
        let fb = residual_flow.get(b).copied().unwrap_or(0.0);
        fb.partial_cmp(&fa)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.0.cmp(&b.0))
            .then_with(|| a.2.cmp(&b.2))
    });

    // 2. Transit edges from the full pool graph that don't duplicate active edges
    //    (same pool_id, same direction).
    let active_dirs: HashSet<(Address, Address)> =
        active_edges.iter().map(|e| (e.0, e.2)).collect();
    let mut transit_edges: Vec<(Address, Address, Address)> = pool_adj
        .and_then(|adj| adj.get(&current))
        .map(|edges| {
            edges
                .iter()
                .filter(|(pid, tout)| !active_dirs.contains(&(*pid, *tout)))
                .map(|(pid, tout)| (*pid, current, *tout))
                .collect()
        })
        .unwrap_or_default();
    // Deterministic ordering for transit edges (no flow magnitude to sort by).
    transit_edges.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.2.cmp(&b.2)));

    for edge in active_edges.into_iter().chain(transit_edges.into_iter()) {
        let (pid, _tin, tout) = edge;

        // A pool can only appear once per cycle (no using the same pool twice).
        if visited_pools.contains(&pid) {
            continue;
        }

        if tout == profit_token {
            path.push(edge);
            return true;
        }

        if visited.contains(&tout) {
            // Avoid internal loops that do not contain profit_token.
            continue;
        }

        visited.insert(tout);
        visited_pools.insert(pid);
        path.push(edge);
        if find_cycle_dfs(
            tout,
            profit_token,
            residual_flow,
            pool_adj,
            token_decimals,
            visited,
            visited_pools,
            path,
            max_depth,
        ) {
            return true;
        }
        path.pop();
        visited.remove(&tout);
        visited_pools.remove(&pid);
    }

    false
}

/// Decompose a set of trade instructions into atomic cycles using the peeling method.
///
/// # Invariant
///
/// Every returned cycle is a closed loop **from `profit_token` back to `profit_token`**:
/// - `cycle[0].token_in == profit_token`
/// - `cycle[last].token_out == profit_token`
/// - `cycle[i].token_out == cycle[i+1].token_in` for all `i`
///
/// Callers may rely on this — no rotation or closure check is needed downstream.
/// Any cycle violating the invariant is filtered out before return.
pub fn decompose_flow(
    instructions: &[TradeInstruction],
    profit_token: Address,
) -> Vec<Vec<TradeInstruction>> {
    decompose_flow_inner(instructions, None, profit_token)
}

/// Like `decompose_flow` but uses the full pool graph to bridge disconnected paths.
/// Same invariant: every returned cycle is a `profit_token`→…→`profit_token` loop.
pub fn decompose_flow_with_pools(
    instructions: &[TradeInstruction],
    pools: &[AnyPool],
    profit_token: Address,
) -> Vec<Vec<TradeInstruction>> {
    decompose_flow_inner(instructions, Some(pools), profit_token)
}

/// BFS shortest path through the pool graph from `src` to `dst`, returning the
/// edge sequence `(pool_id, t_in, t_out)`. `excluded_pools` is honoured so the
/// caller can prevent reusing pools already consumed by the cycle being built.
/// Returns `None` if no path exists within `max_hops`.
fn bfs_path_pool_graph(
    src: Address,
    dst: Address,
    pool_adj: &HashMap<Address, Vec<(Address, Address)>>,
    excluded_pools: &HashSet<Address>,
    max_hops: usize,
) -> Option<Vec<(Address, Address, Address)>> {
    if src == dst {
        return Some(Vec::new());
    }
    // BFS with parent pointers. parents[node] = (prev_token, edge_used_to_reach_node)
    let mut parents: HashMap<Address, (Address, (Address, Address, Address))> = HashMap::new();
    let mut queue: std::collections::VecDeque<(Address, usize)> = std::collections::VecDeque::new();
    queue.push_back((src, 0));
    let mut visited: HashSet<Address> = HashSet::new();
    visited.insert(src);

    while let Some((node, depth)) = queue.pop_front() {
        if depth >= max_hops {
            continue;
        }
        if let Some(neighbors) = pool_adj.get(&node) {
            for &(pid, next) in neighbors {
                if excluded_pools.contains(&pid) || visited.contains(&next) {
                    continue;
                }
                visited.insert(next);
                parents.insert(next, (node, (pid, node, next)));
                if next == dst {
                    // Reconstruct path
                    let mut path = Vec::new();
                    let mut cursor = next;
                    while cursor != src {
                        let (prev, edge) = parents[&cursor];
                        path.push(edge);
                        cursor = prev;
                    }
                    path.reverse();
                    return Some(path);
                }
                queue.push_back((next, depth + 1));
            }
        }
    }
    None
}

/// Attempt to build a profit_token loop that **must** include the given active edge.
/// Uses pool-graph BFS to bridge `profit_token → t_in(edge)` and `t_out(edge) → profit_token`
/// via transit hops. Avoids reusing pools across the forward bridge, the edge itself,
/// and the backward bridge.
fn find_bridging_cycle(
    forced_edge: (Address, Address, Address),
    profit_token: Address,
    pool_adj: &HashMap<Address, Vec<(Address, Address)>>,
    max_total_hops: usize,
) -> Option<Vec<(Address, Address, Address)>> {
    let (pid, t_in, t_out) = forced_edge;

    let mut excluded: HashSet<Address> = HashSet::new();
    excluded.insert(pid);

    // Budget the hop count between the two bridges. Forced edge itself counts as 1.
    let bridge_budget = max_total_hops.saturating_sub(1);
    let half = (bridge_budget + 1) / 2;

    let fwd = bfs_path_pool_graph(profit_token, t_in, pool_adj, &excluded, half)?;

    // Forward bridge consumes its pools — block them from the backward bridge.
    for e in &fwd {
        excluded.insert(e.0);
    }

    let remaining_hops = bridge_budget.saturating_sub(fwd.len());
    let bwd = bfs_path_pool_graph(t_out, profit_token, pool_adj, &excluded, remaining_hops)?;

    let mut cycle = fwd;
    cycle.push(forced_edge);
    cycle.extend(bwd);
    Some(cycle)
}

/// Verify a cycle is a closed loop starting and ending at `profit_token`,
/// with each leg's `token_out` matching the next leg's `token_in`.
fn is_profit_token_loop(cycle: &[TradeInstruction], profit_token: Address) -> bool {
    if cycle.is_empty() {
        return false;
    }
    if cycle[0].token_in != profit_token {
        return false;
    }
    if cycle.last().unwrap().token_out != profit_token {
        return false;
    }
    for w in cycle.windows(2) {
        if w[0].token_out != w[1].token_in {
            return false;
        }
    }
    true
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
    let mut transit_cycles_extracted = 0usize;

    // Build pool index once and reuse across all per-cycle simulations.
    let pool_idx = pools.map(build_pool_index);

    // Build pool adjacency (token_in → [(pool_id, token_out)]) for transit routing.
    // Every pool is bidirectional, so each pool contributes two adjacency entries.
    // Used by `find_cycle_dfs` to bridge cycles through pools that had no extracted
    // instruction (i.e. zero marginal delta at equilibrium).
    let pool_adj: Option<HashMap<Address, Vec<(Address, Address)>>> = pools.map(|p_list| {
        let mut adj: HashMap<Address, Vec<(Address, Address)>> = HashMap::new();
        for p in p_list {
            let meta = p.metadata();
            adj.entry(meta.tokens[0]).or_default().push((meta.id, meta.tokens[1]));
            adj.entry(meta.tokens[1]).or_default().push((meta.id, meta.tokens[0]));
        }
        adj
    });

    // Cycles longer than this rarely close profitably because slippage compounds
    // and each fee hop chips away at the margin.
    let max_cycle_depth: usize = 8;

    // -------- Diagnostics: which instructions can possibly contribute to a profit_token cycle? --------
    // Reachability is computed two ways for comparison:
    //   • flow-only: BFS using just instruction edges (residual_flow).
    //   • pool-graph: BFS over the full bidirectional pool graph (includes transit pools).
    // An instruction contributes to a profit_token cycle iff its source is fwd-reachable
    // from profit_token AND its sink is bwd-reachable to profit_token.
    {
        let unique_edges = residual_flow.len();
        let mut tokens_with_flow: HashSet<Address> = HashSet::new();
        for &(_pid, tin, tout) in residual_flow.keys() {
            tokens_with_flow.insert(tin);
            tokens_with_flow.insert(tout);
        }

        // Helper: BFS over a directed edge predicate.
        let bfs = |edges_from: &dyn Fn(Address) -> Vec<Address>| -> HashSet<Address> {
            let mut seen = HashSet::new();
            seen.insert(profit_token);
            let mut frontier = vec![profit_token];
            while let Some(node) = frontier.pop() {
                for next in edges_from(node) {
                    if seen.insert(next) {
                        frontier.push(next);
                    }
                }
            }
            seen
        };

        // Flow-only forward/backward reachability
        let fwd_flow = bfs(&|node| {
            residual_flow
                .keys()
                .filter(|&&(_pid, tin, _tout)| tin == node)
                .map(|&(_pid, _tin, tout)| tout)
                .collect()
        });
        let bwd_flow = bfs(&|node| {
            residual_flow
                .keys()
                .filter(|&&(_pid, _tin, tout)| tout == node)
                .map(|&(_pid, tin, _tout)| tin)
                .collect()
        });
        let contributing_flow = residual_flow
            .keys()
            .filter(|(_pid, tin, tout)| fwd_flow.contains(tin) && bwd_flow.contains(tout))
            .count();

        // Pool-graph reachability (transit pools count too). Bidirectional → fwd == bwd.
        let (fwd_pool_size, bwd_pool_size, contributing_pool) = if let Some(adj) = pool_adj.as_ref() {
            let fwd_p = bfs(&|node| {
                adj.get(&node)
                    .map(|v| v.iter().map(|(_pid, tout)| *tout).collect())
                    .unwrap_or_default()
            });
            // Pool graph is undirected, so bwd via adj works the same way (each pool is symmetric).
            let bwd_p = fwd_p.clone();
            let contributing = residual_flow
                .keys()
                .filter(|(_pid, tin, tout)| fwd_p.contains(tin) && bwd_p.contains(tout))
                .count();
            (fwd_p.len(), bwd_p.len(), contributing)
        } else {
            (0, 0, 0)
        };

        tracing::info!(
            "decompose_flow_inner DIAG: instructions={}, unique_edges={}, tokens_with_flow={}, \
            FLOW-ONLY: fwd={}, bwd={}, edges_in_loop={} ({:.0}%), \
            POOL-GRAPH: fwd=bwd={}, edges_in_loop={} ({:.0}%)",
            instructions.len(),
            unique_edges,
            tokens_with_flow.len(),
            fwd_flow.len(),
            bwd_flow.len(),
            contributing_flow,
            contributing_flow as f64 / unique_edges.max(1) as f64 * 100.0,
            fwd_pool_size,
            contributing_pool,
            contributing_pool as f64 / unique_edges.max(1) as f64 * 100.0
        );
    }

    tracing::debug!("decompose_flow_inner: starting with {} instructions, pools={}", instructions.len(), pools.is_some());

    // Safety cap to prevent timeout/infinite loops
    let max_outer_iterations = 5000;

    for outer_iter in 0..max_outer_iterations {
        let mut path = Vec::new();
        let mut visited = HashSet::new();
        let mut visited_pools = HashSet::new();
        visited.insert(profit_token);

        if !find_cycle_dfs(
            profit_token,
            profit_token,
            &residual_flow,
            pool_adj.as_ref(),
            &token_decimals,
            &mut visited,
            &mut visited_pools,
            &mut path,
            max_cycle_depth,
        ) {
            // No more cycles starting/ending at profit_token can be traced.
            break;
        }

        // We found a cycle path!
        // Compute path scaling factors (X_j) starting with X_0 = 1.0.
        // For flow edges we use the observed total_out/total_in rate.
        // For transit edges (no instruction) we probe the pool with a small amount
        // to estimate the marginal rate — without this, x_factors would be 0
        // and the bottleneck calculation would mis-size downstream flow constraints.
        let mut x_factors = Vec::with_capacity(path.len());
        let mut current_x = 1.0f64;
        x_factors.push(current_x);

        // Identify which edges are transit (i.e. not in the original total_in map).
        // We need this both for x_factor estimation and to skip residual_flow updates later.
        let is_transit_edge: Vec<bool> =
            path.iter().map(|e| !total_in.contains_key(e)).collect();

        for i in 0..path.len() - 1 {
            let edge = path[i];
            let rate = if is_transit_edge[i] {
                // Probe the pool for a marginal rate estimate. Use a small fixed probe
                // (1e15 raw units ≈ 1e-3 of an 18-decimals token, 1e9 of a 6-decimals one)
                // — small enough to avoid significant slippage, large enough to give
                // a meaningful quote on most production pools.
                let probe_amount = U256::from(1_000_000_000_000_000u128);
                pool_idx
                    .as_ref()
                    .and_then(|idx| idx.get(&edge.0))
                    .and_then(|pool| pool.quote_swap(edge.1, edge.2, probe_amount).ok())
                    .filter(|q| q.amount_out > U256::ZERO)
                    .map(|q| crate::pool::u256_to_f64(q.amount_out) / crate::pool::u256_to_f64(probe_amount))
                    .unwrap_or(1.0)
            } else if pools.is_some() {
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

        // If the cycle is fully transit (no flow-bearing edge), bottleneck stays at INF.
        // Drop the "safety fallback prune" path that previously discarded these
        // — instead, fall through to simulation with a fixed small probe, the same
        // way Phase 2 handles forced-edge cycles. If the cycle is genuinely
        // profitable at small size, we want to keep it. To prevent infinite loops
        // we still seed the residual_flow with 0.0 entries for the visited transit
        // edges (so they aren't picked again).
        if !bottleneck_profit_token.is_finite() {
            for edge in &path {
                residual_flow.entry(*edge).or_insert(0.0);
            }
            // Use a fixed probe (0.001 WETH equivalent) — the simulation below
            // will determine actual profitability.
            bottleneck_profit_token = 1_000_000_000_000_000.0;
        } else if bottleneck_profit_token <= profit_token_dust {
            // Dust-level flow on every active edge in the path; pruning is correct here.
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
        if let Some(idx) = pool_idx.as_ref() {
            let initial_in_u256 = U256::from(bottleneck_profit_token as u128);
            match simulate_cycle_amount_indexed(initial_in_u256, &cycle_instructions, idx) {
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

    // -------- Phase 2: forced-edge pass --------
    // The main DFS only starts at profit_token, so it can miss cycles whose
    // active flow edges sit deep in the pool graph behind several transit hops.
    // For every still-active flow edge, attempt to bridge profit_token → t_in
    // and t_out → profit_token via the pool graph and simulate the resulting
    // cycle. Keeps cycles whose simulation is profitable; this guarantees we
    // try to utilise every emitted instruction at least once.
    if let (Some(adj), Some(idx)) = (pool_adj.as_ref(), pool_idx.as_ref()) {
        let mut phase2_extracted = 0usize;
        // Collect candidates so we can iterate without holding a borrow on residual_flow
        let candidates: Vec<(Address, Address, Address, f64)> = residual_flow
            .iter()
            .filter(|(k, f)| **f > get_dust_threshold(k.1))
            .map(|(&(pid, tin, tout), &f)| (pid, tin, tout, f))
            .collect();
        for (pid, tin, tout, flow) in candidates {
            // Skip if drained meanwhile (a previous phase-2 cycle may have consumed it).
            if residual_flow.get(&(pid, tin, tout)).copied().unwrap_or(0.0)
                <= get_dust_threshold(tin)
            {
                continue;
            }

            let edge = (pid, tin, tout);
            let _ = flow; // not used for sizing — see comment below
            let Some(bridged_path) =
                find_bridging_cycle(edge, profit_token, adj, max_cycle_depth)
            else {
                continue;
            };

            let edge_pos = bridged_path
                .iter()
                .position(|e| *e == edge)
                .expect("forced edge must appear in bridged path");

            // Size the cycle with a small fixed probe in profit_token units.
            // We deliberately don't scale by the forced edge's `flow` because flow
            // is in source-token raw units (e.g. 1e26 USDC raw = $1e20 — absurd),
            // and scaling the probe by it explodes the cycle into nonsense sizes.
            // 1e15 wei ≈ 0.001 WETH is small enough to avoid slippage at any
            // mainnet pool while still giving a meaningful arb signal: if the
            // price discrepancy exists at this size it generally exists at scale.
            // Optimal sizing (golden-section search etc.) is a future improvement.
            let probe_amount = U256::from(1_000_000_000_000_000u128);

            // Build cycle instructions (amounts are placeholders; simulation rewrites them).
            let cycle_instructions: Vec<TradeInstruction> = bridged_path
                .iter()
                .map(|(p, ti, to)| TradeInstruction {
                    pool_id: *p,
                    token_in: *ti,
                    token_out: *to,
                    amount_in: U256::ZERO,
                    amount_out: U256::ZERO,
                })
                .collect();

            match simulate_cycle_amount_indexed(probe_amount, &cycle_instructions, idx) {
                Ok((sim_out, simulated_legs)) if sim_out > probe_amount => {
                    tracing::debug!(
                        "[decompose phase2] bridged cycle for active edge {:?}→{:?} (pool {:?}): \
                         in={} out={} hops={}",
                        tin, tout, pid, probe_amount, sim_out, simulated_legs.len()
                    );
                    // Decrement residual flow on the forced edge (transit hops are free).
                    if let Some(f) = residual_flow.get_mut(&edge) {
                        let consumed = simulated_legs[edge_pos].amount_in;
                        let consumed_f = crate::pool::u256_to_f64(consumed);
                        *f = (*f - consumed_f).max(0.0);
                    }
                    decomposed_cycles.push(simulated_legs);
                    phase2_extracted += 1;
                }
                Ok((sim_out, _)) => {
                    tracing::debug!(
                        "[decompose phase2] bridged cycle not profitable for edge {:?}→{:?}: \
                         in={} out={}",
                        tin, tout, probe_amount, sim_out
                    );
                }
                Err(_) => { /* simulation failed; skip */ }
            }
        }
        if phase2_extracted > 0 {
            tracing::info!(
                "decompose_flow_inner: phase2 (forced-edge bridging) added {} cycles",
                phase2_extracted
            );
        }
    }

    // Enforce the documented invariant: every returned cycle is a
    // profit_token→…→profit_token loop with token-matched adjacent legs.
    // find_cycle_dfs constructs cycles this way by design, but we re-verify
    // here so downstream callers can trust the invariant unconditionally.
    let before = decomposed_cycles.len();
    decomposed_cycles.retain(|c| is_profit_token_loop(c, profit_token));
    let dropped = before - decomposed_cycles.len();
    if dropped > 0 {
        tracing::warn!(
            "decompose_flow_inner: dropped {} cycles violating profit_token invariant",
            dropped
        );
    }

    // -------- Diagnostics: how much flow is left unused, and why? --------
    {
        let total_initial: f64 = total_in.values().sum();
        let total_remaining: f64 = residual_flow.values().sum();
        let drained_below_dust = residual_flow
            .iter()
            .filter(|(k, f)| **f > 0.0 && **f <= get_dust_threshold(k.1))
            .count();
        let still_active = residual_flow
            .iter()
            .filter(|(k, f)| **f > get_dust_threshold(k.1))
            .count();

        // Of the still-active edges, how many connect to profit_token at all (forward+backward)?
        let mut fwd: HashSet<Address> = HashSet::new();
        fwd.insert(profit_token);
        let mut frontier = vec![profit_token];
        while let Some(node) = frontier.pop() {
            for (&(_pid, tin, tout), &f) in residual_flow.iter() {
                if tin == node && f > get_dust_threshold(tin) && !fwd.contains(&tout) {
                    fwd.insert(tout);
                    frontier.push(tout);
                }
            }
        }
        let mut bwd: HashSet<Address> = HashSet::new();
        bwd.insert(profit_token);
        let mut frontier = vec![profit_token];
        while let Some(node) = frontier.pop() {
            for (&(_pid, tin, tout), &f) in residual_flow.iter() {
                if tout == node && f > get_dust_threshold(tin) && !bwd.contains(&tin) {
                    bwd.insert(tin);
                    frontier.push(tin);
                }
            }
        }
        let stranded_orphan = residual_flow
            .iter()
            .filter(|(k, f)| {
                **f > get_dust_threshold(k.1) && !(fwd.contains(&k.1) && bwd.contains(&k.2))
            })
            .count();
        let stranded_in_loop = still_active - stranded_orphan;

        tracing::info!(
            "decompose_flow_inner POST: total_in_sum={:.3e}, residual_sum={:.3e} ({:.1}% used), \
            edges_drained_to_dust={}, edges_still_active={} \
            (orphan_from_profit={}, in_profit_loop_but_no_cycle_found={})",
            total_initial,
            total_remaining,
            (1.0 - total_remaining / total_initial.max(1.0)) * 100.0,
            drained_below_dust,
            still_active,
            stranded_orphan,
            stranded_in_loop,
        );
    }

    tracing::info!(
        "decompose_flow_inner: extracted {} cycles in {:?}, instructions={}",
        decomposed_cycles.len(),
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

    let pool_idx = build_pool_index(pools);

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

        match simulate_cycle_amount_indexed(probe_units, &rotated, &pool_idx) {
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
        match simulate_cycle_amount_indexed(input_u, &rotated_cycles[j], &pool_idx) {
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

    #[test]
    fn test_is_profit_token_loop_helper() {
        let t1 = addr(1);
        let t2 = addr(2);
        let t3 = addr(3);

        // Valid: t1 → t2 → t1
        let good = vec![
            TradeInstruction { pool_id: addr(101), token_in: t1, token_out: t2, amount_in: U256::from(100), amount_out: U256::from(99) },
            TradeInstruction { pool_id: addr(102), token_in: t2, token_out: t1, amount_in: U256::from(99), amount_out: U256::from(101) },
        ];
        assert!(is_profit_token_loop(&good, t1));
        assert!(!is_profit_token_loop(&good, t3), "wrong profit_token must be rejected");

        // Invalid: doesn't end at profit_token (t1 → t2)
        let open = vec![
            TradeInstruction { pool_id: addr(101), token_in: t1, token_out: t2, amount_in: U256::from(100), amount_out: U256::from(99) },
        ];
        assert!(!is_profit_token_loop(&open, t1));

        // Invalid: closes at t1 but adjacent tokens don't match (t1→t2, then t3→t1)
        let broken_chain = vec![
            TradeInstruction { pool_id: addr(101), token_in: t1, token_out: t2, amount_in: U256::from(100), amount_out: U256::from(99) },
            TradeInstruction { pool_id: addr(102), token_in: t3, token_out: t1, amount_in: U256::from(99), amount_out: U256::from(101) },
        ];
        assert!(!is_profit_token_loop(&broken_chain, t1));

        // Invalid: empty
        assert!(!is_profit_token_loop(&[], t1));

        // Invalid: closed loop but doesn't pass through profit_token at all
        let not_profit_loop = vec![
            TradeInstruction { pool_id: addr(101), token_in: t2, token_out: t3, amount_in: U256::from(100), amount_out: U256::from(99) },
            TradeInstruction { pool_id: addr(102), token_in: t3, token_out: t2, amount_in: U256::from(99), amount_out: U256::from(101) },
        ];
        assert!(!is_profit_token_loop(&not_profit_loop, t1));
    }

    #[test]
    fn test_decompose_flow_only_emits_profit_token_loops() {
        // Set up two disjoint cycles in the flow:
        //   1 → 2 → 1   (profit_token loop when profit_token = 1)
        //   3 → 4 → 3   (closed but not a profit_token loop)
        let instr = vec![
            TradeInstruction { pool_id: addr(101), token_in: addr(1), token_out: addr(2), amount_in: U256::from(1_000_000), amount_out: U256::ZERO },
            TradeInstruction { pool_id: addr(102), token_in: addr(2), token_out: addr(1), amount_in: U256::from(1_000_000), amount_out: U256::ZERO },
            TradeInstruction { pool_id: addr(103), token_in: addr(3), token_out: addr(4), amount_in: U256::from(500_000), amount_out: U256::ZERO },
            TradeInstruction { pool_id: addr(104), token_in: addr(4), token_out: addr(3), amount_in: U256::from(500_000), amount_out: U256::ZERO },
        ];

        let cycles = decompose_flow(&instr, addr(1));

        // Only the 1↔2 cycle should appear; the disjoint 3↔4 loop must not.
        assert_eq!(cycles.len(), 1, "decomposer must only emit profit_token loops");
        for c in &cycles {
            assert!(
                is_profit_token_loop(c, addr(1)),
                "every emitted cycle must satisfy the profit_token loop invariant"
            );
        }
    }

    #[test]
    fn test_decompose_flow_all_cycles_satisfy_invariant() {
        // Triangle + 2-cycle, both passing through profit_token = addr(1)
        let instr = vec![
            TradeInstruction { pool_id: addr(101), token_in: addr(1), token_out: addr(2), amount_in: U256::from(10_000), amount_out: U256::ZERO },
            TradeInstruction { pool_id: addr(102), token_in: addr(2), token_out: addr(3), amount_in: U256::from(10_000), amount_out: U256::ZERO },
            TradeInstruction { pool_id: addr(103), token_in: addr(3), token_out: addr(1), amount_in: U256::from(10_000), amount_out: U256::ZERO },
            TradeInstruction { pool_id: addr(104), token_in: addr(1), token_out: addr(4), amount_in: U256::from(5_000), amount_out: U256::ZERO },
            TradeInstruction { pool_id: addr(105), token_in: addr(4), token_out: addr(1), amount_in: U256::from(5_000), amount_out: U256::ZERO },
        ];

        let cycles = decompose_flow(&instr, addr(1));
        assert!(!cycles.is_empty());
        for (i, c) in cycles.iter().enumerate() {
            assert!(
                is_profit_token_loop(c, addr(1)),
                "cycle {} violates profit_token loop invariant: {:?}",
                i,
                c
            );
        }
    }

    #[test]
    fn test_decompose_flow_bridges_through_transit_pool() {
        // User-described scenario:
        //   Instructions emitted by extract_arbitrage: WETH → USDC and DAI → WETH.
        //   The USDC → DAI hop has no instruction (solver's marginal δ was zero
        //   for that pool at equilibrium) but the pool exists physically.
        //   The decomposer must bridge the gap and emit WETH → USDC → DAI → WETH.
        use crate::engine::Chain;
        use crate::pools::UniswapV2Pool;

        let weth = addr(1);
        let usdc = addr(2);
        let dai = addr(3);
        let ten_pow_18 = U256::from(10).pow(U256::from(18));
        let ten_pow_6 = U256::from(10).pow(U256::from(6));

        // 1 WETH ≈ 3000 USDC
        let pool_weth_usdc = AnyPool::UniswapV2(UniswapV2Pool::new(
            Chain::Ethereum, addr(101), weth, usdc, 18, 6,
            U256::from(1000) * ten_pow_18,
            U256::from(3_000_000) * ten_pow_6,
        ));
        // 1 USDC ≈ 1 DAI (parity stable pair — likely zero δ at equilibrium → no instruction)
        let pool_usdc_dai = AnyPool::UniswapV2(UniswapV2Pool::new(
            Chain::Ethereum, addr(102), usdc, dai, 6, 18,
            U256::from(1_000_000) * ten_pow_6,
            U256::from(1_000_000) * ten_pow_18,
        ));
        // 1 DAI ≈ 1/2900 WETH (slight WETH premium — arb leg)
        let pool_dai_weth = AnyPool::UniswapV2(UniswapV2Pool::new(
            Chain::Ethereum, addr(103), dai, weth, 18, 18,
            U256::from(2_900_000) * ten_pow_18,
            U256::from(1000) * ten_pow_18,
        ));

        let pools = vec![pool_weth_usdc, pool_usdc_dai, pool_dai_weth];

        // Only WETH→USDC and DAI→WETH are emitted as instructions.
        // USDC→DAI is intentionally missing — it must come from the pool graph as transit.
        let instructions = vec![
            TradeInstruction {
                pool_id: addr(101),
                token_in: weth,
                token_out: usdc,
                amount_in: ten_pow_18,                       // 1 WETH
                amount_out: U256::from(2_990) * ten_pow_6,    // ≈2990 USDC
            },
            TradeInstruction {
                pool_id: addr(103),
                token_in: dai,
                token_out: weth,
                amount_in: U256::from(2_990) * ten_pow_18,    // ≈2990 DAI
                amount_out: U256::from(103) * U256::from(10).pow(U256::from(16)), // ≈1.03 WETH
            },
        ];

        let cycles = decompose_flow_with_pools(&instructions, &pools, weth);

        assert!(
            !cycles.is_empty(),
            "decomposer must bridge transit pool to close WETH→USDC→DAI→WETH cycle"
        );

        // The bridged cycle must satisfy the profit_token loop invariant
        // and include all three legs in the correct order.
        let bridged = cycles
            .iter()
            .find(|c| c.len() == 3)
            .expect("expected a 3-leg bridged cycle");
        assert!(is_profit_token_loop(bridged, weth));
        assert_eq!(bridged[0].pool_id, addr(101)); // WETH → USDC
        assert_eq!(bridged[0].token_in, weth);
        assert_eq!(bridged[0].token_out, usdc);
        assert_eq!(bridged[1].pool_id, addr(102)); // USDC → DAI (transit)
        assert_eq!(bridged[1].token_in, usdc);
        assert_eq!(bridged[1].token_out, dai);
        assert_eq!(bridged[2].pool_id, addr(103)); // DAI → WETH
        assert_eq!(bridged[2].token_in, dai);
        assert_eq!(bridged[2].token_out, weth);
    }

    #[test]
    fn test_decompose_flow_no_transit_without_pools() {
        // Without `pools`, the no-flow USDC→DAI hop cannot be inferred and the cycle
        // must NOT be discovered. This guards against transit logic accidentally
        // firing when no pool graph is available.
        let weth = addr(1);
        let usdc = addr(2);
        let dai = addr(3);

        let instructions = vec![
            TradeInstruction { pool_id: addr(101), token_in: weth, token_out: usdc, amount_in: U256::from(1_000_000), amount_out: U256::ZERO },
            TradeInstruction { pool_id: addr(103), token_in: dai,  token_out: weth, amount_in: U256::from(1_000_000), amount_out: U256::ZERO },
        ];

        let cycles = decompose_flow(&instructions, weth);
        assert!(cycles.is_empty(), "without pools, transit hops are not available");
    }

    #[test]
    fn test_simulate_cycle_amount_indexed_matches_linear() {
        use crate::pools::UniswapV2Pool;
        use crate::engine::Chain;

        let t1 = addr(1);
        let t2 = addr(2);

        let p1 = AnyPool::UniswapV2(UniswapV2Pool::new(
            Chain::Ethereum, addr(101), t1, t2, 18, 18,
            U256::from(1_000_000_u64), U256::from(1_000_000_u64)
        ));
        let p2 = AnyPool::UniswapV2(UniswapV2Pool::new(
            Chain::Ethereum, addr(102), t2, t1, 18, 18,
            U256::from(1_000_000_u64), U256::from(1_000_000_u64)
        ));
        let pools = vec![p1, p2];

        let cycle = vec![
            TradeInstruction { pool_id: addr(101), token_in: t1, token_out: t2, amount_in: U256::ZERO, amount_out: U256::ZERO },
            TradeInstruction { pool_id: addr(102), token_in: t2, token_out: t1, amount_in: U256::ZERO, amount_out: U256::ZERO },
        ];

        // Linear and indexed must produce identical results.
        let (out_linear, legs_linear) = simulate_cycle_amount(U256::from(1000), &cycle, &pools).unwrap();
        let idx = build_pool_index(&pools);
        let (out_indexed, legs_indexed) = simulate_cycle_amount_indexed(U256::from(1000), &cycle, &idx).unwrap();

        assert_eq!(out_linear, out_indexed);
        assert_eq!(legs_linear.len(), legs_indexed.len());
        for (a, b) in legs_linear.iter().zip(legs_indexed.iter()) {
            assert_eq!(a.amount_in, b.amount_in);
            assert_eq!(a.amount_out, b.amount_out);
        }
    }
}
