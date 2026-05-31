use std::collections::{HashMap, HashSet};

use alloy::primitives::Address;
use serde::Serialize;

use crate::pool::{u256_to_f64, AnyPool};
use crate::constants::default_ethereum_token_set;

#[derive(Debug, Clone)]
pub struct TopologyConfig {
    pub max_candidates: usize,
    pub max_hops: usize,
    pub search_budget: usize,
    pub allowed_tokens: Option<HashSet<Address>>,
}

impl TopologyConfig {
    pub fn unfiltered() -> Self {
        Self {
            max_candidates: 16,
            max_hops: 8,
            search_budget: 10_000,
            allowed_tokens: None,
        }
    }
}

impl Default for TopologyConfig {
    fn default() -> Self {
        Self {
            max_candidates: 16,
            max_hops: 8,
            search_budget: 10_000,
            allowed_tokens: Some(default_ethereum_token_set()),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct GraphEdge {
    pub from: Address,
    pub to: Address,
    pub pool_id: Address,
    pub weight: f64,
    pub raw_rate: f64,
    pub effective_rate: f64,
    pub fee_ppm: u32,
}

#[derive(Debug, Clone, Serialize)]
pub struct PoolGraph {
    pub tokens: Vec<Address>,
    pub edges: Vec<GraphEdge>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CandidateCycle {
    pub token_path: Vec<Address>,
    pub pool_path: Vec<Address>,
    pub total_weight: f64,
    pub estimated_multiplier: f64,
    pub hop_count: usize,
}

pub fn marginal_weight(rate: f64, fee_ppm: u32) -> Option<(f64, f64)> {
    if fee_ppm > 1_000_000 {
        return None;
    }
    if !rate.is_finite() || rate <= 0.0 {
        return None;
    }
    let fee_factor = (1.0 - fee_ppm as f64 / 1_000_000.0).max(0.0);
    let effective_rate = rate * fee_factor;
    if !effective_rate.is_finite() || effective_rate <= 0.0 {
        return None;
    }
    let w = -effective_rate.ln();
    if !w.is_finite() {
        return None;
    }
    Some((w, effective_rate))
}

pub fn build_graph(
    pools: &[AnyPool],
    config: &TopologyConfig,
    spot_overrides: &HashMap<Address, (f64, f64)>,
) -> PoolGraph {
    let mut edges = Vec::new();
    let mut token_set = HashSet::new();

    for pool in pools {
        if let Some(allowed) = &config.allowed_tokens {
            if !pool.tokens().iter().all(|t| allowed.contains(t)) {
                continue;
            }
        }
        if pool.is_stale() {
            continue;
        }
        let meta = pool.metadata();
        let (r0, r1) = pool.reserves();
        if r0.is_zero() || r1.is_zero() {
            continue;
        }

        token_set.insert(meta.tokens[0]);
        token_set.insert(meta.tokens[1]);

        // Edge rate = the MARGINAL (spot) price, not a probe-swap average.
        // `reserves()` returns the curve's local virtual reserves, so r1/r0 is
        // the exact marginal price for constant-product AND concentrated
        // liquidity (V3/V4: r1/r0 = (sqrtP/2^96)^2), and a near-balance
        // approximation for stable curves. A probe-swap rate folds in price
        // impact, which on thin pools swamps the true cross-pool gap and makes
        // the solver miss real arbs (and double-counts the fee, since the probe
        // quote is already net-of-fee yet marginal_weight applies the fee too).
        // The fee is applied exactly once, here, via marginal_weight.
        let r0f = u256_to_f64(r0);
        let r1f = u256_to_f64(r1);
        if r0f <= 0.0 || r1f <= 0.0 {
            continue;
        }
        let dec0 = meta.token0_decimals as i32;
        let dec1 = meta.token1_decimals as i32;

        // Exact spot overrides the reserves approximation when present (e.g. hooked
        // V4 pools whose real rate differs from the sqrtPrice spot). An override is
        // a NET (after-fee) quoted rate, so `marginal_weight` must NOT re-apply the
        // fee for it — we pass fee_ppm 0 in that case.
        let (rate_0_to_1, rate_1_to_0, fee_for_weight) = match spot_overrides.get(&meta.id) {
            Some(&(r01, r10)) => (r01, r10, 0u32),
            None => (
                (r1f / r0f) * 10.0f64.powi(dec0 - dec1),
                (r0f / r1f) * 10.0f64.powi(dec1 - dec0),
                meta.fee_ppm,
            ),
        };
        if let Some((weight, effective_rate)) = marginal_weight(rate_0_to_1, fee_for_weight) {
            edges.push(GraphEdge {
                from: meta.tokens[0],
                to: meta.tokens[1],
                pool_id: meta.id,
                weight,
                raw_rate: rate_0_to_1,
                effective_rate,
                fee_ppm: meta.fee_ppm,
            });
        }

        if let Some((weight, effective_rate)) = marginal_weight(rate_1_to_0, fee_for_weight) {
            edges.push(GraphEdge {
                from: meta.tokens[1],
                to: meta.tokens[0],
                pool_id: meta.id,
                weight,
                raw_rate: rate_1_to_0,
                effective_rate,
                fee_ppm: meta.fee_ppm,
            });
        }
    }

    PoolGraph {
        tokens: token_set.into_iter().collect(),
        edges,
    }
}

/// Enumerate negative-weight cycles that pass through `source` via budgeted DFS
/// anchored at `source`: every cycle returned starts and ends at `source`, so a
/// profit-token-anchored caller (the loop solver) can size all of them. Results
/// are deduped (rotation-invariant), sorted by profitability, and capped at
/// `config.max_candidates`, bounded by `config.search_budget` / `max_hops`.
pub fn discover_candidates_from(
    graph: &PoolGraph,
    config: &TopologyConfig,
    source: Address,
) -> Vec<CandidateCycle> {
    if graph.edges.is_empty() {
        return vec![];
    }
    let mut by_from: HashMap<Address, Vec<usize>> = HashMap::new();
    for (i, e) in graph.edges.iter().enumerate() {
        by_from.entry(e.from).or_default().push(i);
    }

    let mut out = Vec::new();
    let mut remaining_budget = config.search_budget;
    let mut iterations = 0usize;
    // Iterative deepening: enumerate the shortest cycles first. A plain
    // depth-first pass to max_hops sinks its whole budget into the first few
    // deep branches and can exhaust it before ever reaching the edges that form
    // a short, high-value loop (e.g. a 2-hop WETH→USDC→WETH arb). Short cycles
    // are the most capital-efficient and most likely to clear fees, so we find
    // them first by capping depth at 2, then 3, ... up to max_hops, spending
    // whatever budget remains on longer loops. Duplicates across passes are
    // removed by dedup_cycles.
    for depth in 2..=config.max_hops {
        if remaining_budget == 0 {
            break;
        }
        let mut visited = HashSet::new();
        visited.insert(source);
        let mut path_edges: Vec<usize> = Vec::new();
        dfs_cycles(
            graph,
            &by_from,
            source,
            source,
            &mut visited,
            &mut path_edges,
            0.0,
            depth,
            &mut remaining_budget,
            &mut iterations,
            &mut out,
        );
    }

    // Dedup (rotation-invariant), then keep the most profitable (most negative
    // weight) up to max_candidates. No diversity/overlap filtering: it discards
    // genuine arbs that happen to share a pool with an already-kept cycle (e.g.
    // two 2-hop loops through the same hot pool). The engine's on-chain Quoter
    // validates each cycle independently anyway.
    let mut deduped = dedup_cycles(out);
    deduped.sort_by(|a, b| {
        a.total_weight.partial_cmp(&b.total_weight).unwrap_or(std::cmp::Ordering::Equal)
    });
    deduped.truncate(config.max_candidates);
    deduped
}

#[allow(clippy::too_many_arguments)]
fn dfs_cycles(
    graph: &PoolGraph,
    by_from: &HashMap<Address, Vec<usize>>,
    start: Address,
    current: Address,
    visited: &mut HashSet<Address>,
    path_edges: &mut Vec<usize>,
    total_weight: f64,
    max_hops: usize,
    remaining_budget: &mut usize,
    iterations: &mut usize,
    out: &mut Vec<CandidateCycle>,
) {
    if *remaining_budget == 0 || path_edges.len() >= max_hops {
        return;
    }
    let Some(next_edges) = by_from.get(&current) else { return };

    for &ei in next_edges {
        if *remaining_budget == 0 {
            return;
        }
        *remaining_budget -= 1;
        *iterations += 1;
        let e = &graph.edges[ei];
        let next_weight = total_weight + e.weight;

        if e.to == start && !path_edges.is_empty() {
            let mut token_path = Vec::with_capacity(path_edges.len() + 2);
            let mut pool_path = Vec::with_capacity(path_edges.len() + 1);
            token_path.push(start);
            for &pei in path_edges.iter() {
                let pe = &graph.edges[pei];
                pool_path.push(pe.pool_id);
                token_path.push(pe.to);
            }
            pool_path.push(e.pool_id);
            token_path.push(start);

            if next_weight < 0.0 {
                out.push(CandidateCycle {
                    token_path,
                    pool_path,
                    total_weight: next_weight,
                    estimated_multiplier: (-next_weight).exp(),
                    hop_count: path_edges.len() + 1,
                });
            }
            continue;
        }

        if visited.contains(&e.to) {
            continue;
        }

        visited.insert(e.to);
        path_edges.push(ei);
        dfs_cycles(
            graph,
            by_from,
            start,
            e.to,
            visited,
            path_edges,
            next_weight,
            max_hops,
            remaining_budget,
            iterations,
            out,
        );
        path_edges.pop();
        visited.remove(&e.to);
    }
}

fn dedup_cycles(cycles: Vec<CandidateCycle>) -> Vec<CandidateCycle> {
    let mut best_by_key: HashMap<Vec<Address>, CandidateCycle> = HashMap::new();
    for c in cycles {
        let key = canonical_pool_cycle(&c.pool_path);
        match best_by_key.get(&key) {
            Some(existing) if existing.total_weight <= c.total_weight => {}
            _ => {
                best_by_key.insert(key, c);
            }
        }
    }
    best_by_key.into_values().collect()
}

fn canonical_pool_cycle(pool_path: &[Address]) -> Vec<Address> {
    if pool_path.is_empty() {
        return vec![];
    }
    let len = pool_path.len();
    let mut best = pool_path.to_vec();
    for i in 1..len {
        let mut candidate = pool_path.to_vec();
        candidate.rotate_left(i);
        if candidate < best {
            best = candidate;
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_marginal_weight() {
        let (w, eff) = marginal_weight(1.01, 3000).unwrap();
        assert!(w < 0.0);
        assert!(eff > 1.0);
    }

    use crate::pool::AnyPool;
    use crate::pools::UniswapV2Pool;
    use crate::engine::Chain;
    use alloy::primitives::{Address, U256};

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

    #[test]
    fn test_discovers_triangle_arbitrage() {
        // Each leg has a 2:1 reserve imbalance. Reserves are large (1e18 scale) so
        // the probe (reserve/1_000_000) is large enough that integer division in the
        // AMM quote does not truncate the fractional rate to 1.0. With raw_rate ≈ 2.0
        // per hop and fee_factor = 0.997, effective_rate ≈ 1.994, weight ≈ -0.69 < 0,
        // so the three-hop product >> 1 and a negative cycle must be found.
        let r: u128 = 1_000_000_000_000_000_000; // 1e18
        let pools = vec![
            v2(1, 1, 2, r, 2 * r),
            v2(2, 2, 3, r, 2 * r),
            v2(3, 3, 1, r, 2 * r),
        ];
        let cfg = TopologyConfig::unfiltered();
        let graph = build_graph(&pools, &cfg, &std::collections::HashMap::new());
        let cycles = discover_candidates_from(&graph, &cfg, Address::repeat_byte(1));
        assert!(!cycles.is_empty(), "expected at least one negative cycle");
        assert!(cycles.iter().all(|c| c.total_weight < 0.0));
    }
}
