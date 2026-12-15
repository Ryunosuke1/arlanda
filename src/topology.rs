use std::collections::{HashMap, HashSet};

use alloy::primitives::Address;
use rayon::prelude::*;
use serde::Serialize;
use wide::f64x4;

use crate::pool::{u256_to_f64, AnyPool};
use crate::constants::default_ethereum_token_set;
use crate::token_id::TokenId;

#[derive(Debug, Clone)]
pub struct TopologyConfig {
    pub max_candidates: usize,
    pub max_hops: usize,
    pub search_budget: usize,
    pub allowed_tokens: Option<HashSet<TokenId>>,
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
    pub from: TokenId,
    pub to: TokenId,
    pub pool_id: Address,
    pub weight: f64,
    pub raw_rate: f64,
    pub effective_rate: f64,
    pub fee_ppm: u32,
    /// Whether this directed leg settles atomically in one tx. Non-atomic
    /// legs (cooldown redeem, off-chain mint) still surface for detection
    /// but cannot close a flash-funded cycle.
    pub atomic: bool,
    /// Max input for capped linear legs, in input-token base units.
    /// `None` = uncapped (AMM curve or unbounded mint).
    pub cap_in: Option<f64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PoolGraph {
    pub tokens: Vec<TokenId>,
    pub edges: Vec<GraphEdge>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CandidateCycle {
    pub token_path: Vec<TokenId>,
    pub pool_path: Vec<Address>,
    pub total_weight: f64,
    pub estimated_multiplier: f64,
    pub hop_count: usize,
    /// True iff every leg settles atomically (flash-executable as one cycle).
    pub all_atomic: bool,
}

/// Effective (after-fee) rate for a directed edge, or `None` if the rate/fee is
/// invalid. The log-weight `-ln(effective_rate)` is computed separately (in a
/// vectorized batch by [`build_graph`]); this keeps the cheap, branchy fee math
/// scalar and reserves SIMD for the expensive transcendental.
#[inline]
fn effective_rate(rate: f64, fee_ppm: u32) -> Option<f64> {
    if fee_ppm > 1_000_000 || !rate.is_finite() || rate <= 0.0 {
        return None;
    }
    let fee_factor = (1.0 - fee_ppm as f64 / 1_000_000.0).max(0.0);
    let eff = rate * fee_factor;
    if !eff.is_finite() || eff <= 0.0 {
        return None;
    }
    Some(eff)
}

/// Marginal log-weight of an edge: `-ln(rate · (1 - fee))`. Scalar reference
/// implementation — kept for callers/tests; [`build_graph`] uses the SIMD batch
/// path ([`neg_ln_into`]) which is numerically identical to `-eff.ln()`.
pub fn marginal_weight(rate: f64, fee_ppm: u32) -> Option<(f64, f64)> {
    let eff = effective_rate(rate, fee_ppm)?;
    let w = -eff.ln();
    if !w.is_finite() {
        return None;
    }
    Some((w, eff))
}

/// Vectorized `weights[i] = -ln(values[i])` over four lanes at a time via
/// `wide::f64x4`, scalar remainder for the tail. Bit-for-bit close to the scalar
/// `-x.ln()` (the `wide` polynomial matches libm to <1 ULP across our domain;
/// see `test_neg_ln_simd_matches_scalar`). `values` and `weights` must be the
/// same length.
fn neg_ln_into(values: &[f64], weights: &mut Vec<f64>) {
    weights.clear();
    weights.reserve(values.len());
    let chunks = values.chunks_exact(4);
    let tail = chunks.remainder();
    for c in chunks {
        let v = f64x4::new([c[0], c[1], c[2], c[3]]);
        let neg_ln = f64x4::splat(0.0) - v.ln();
        weights.extend_from_slice(&neg_ln.to_array());
    }
    for &x in tail {
        weights.push(-x.ln());
    }
}

/// Proto-edge: everything an edge needs except its log-weight, which is filled
/// in by the SIMD `-ln` pass. `effective_rate` is the value to be log-weighted.
struct ProtoEdge {
    from: TokenId,
    to: TokenId,
    pool_id: Address,
    raw_rate: f64,
    effective_rate: f64,
    fee_ppm: u32,
    atomic: bool,
    cap_in: Option<f64>,
}

pub fn build_graph(
    pools: &[AnyPool],
    config: &TopologyConfig,
    spot_overrides: &HashMap<Address, (f64, f64)>,
) -> PoolGraph {
    // Phase A (rayon, per-pool, pure): gather the token endpoints and up to two
    // proto-edges per pool. The per-pool work — allowed-token filter, staleness,
    // reserve→marginal-rate, fee application — is branchy and embarrassingly
    // parallel across pools, so it fans out across cores; the expensive `ln` is
    // deferred to a single vectorized pass (Phase B).
    #[allow(clippy::type_complexity)] // inline type is clearer than a one-off type alias here
    let per_pool: Vec<(Option<(TokenId, TokenId)>, Vec<ProtoEdge>)> = pools
        .par_iter()
        .map(|pool| {
            if let Some(allowed) = &config.allowed_tokens
                && !pool.tokens().iter().all(|t| allowed.contains(t)) {
                    return (None, Vec::new());
                }
            if pool.is_stale() {
                return (None, Vec::new());
            }
            let meta = pool.metadata();
            let (r0, r1) = pool.reserves();
            if r0.is_zero() || r1.is_zero() {
                return (None, Vec::new());
            }

            // Token identity comes from `pool.tokens()` (the ecosystem-agnostic
            // `TokenId` accessor), NOT `meta.tokens` (raw `Address`): Cosmos pools
            // key on interned denoms (`TokenId::Cosmos`) and carry only an EVM
            // placeholder address in `meta.tokens`, so keying off `meta` would
            // collapse every Cosmos pool onto a single zero-address node. The
            // accessor preserves the same index order as `meta.tokens`, so the
            // decimals/rate math below (which reads `meta`) stays aligned.
            let tk = pool.tokens();
            if tk.len() != 2 {
                return (None, Vec::new());
            }
            let (tok0, tok1) = (tk[0], tk[1]);

            // Token endpoints are recorded as soon as the pool clears the
            // reserves check (matching the original ordering), independent of
            // whether either directed edge survives the fee/finite checks.
            let tokens = Some((tok0, tok1));

            // Edge rate = the MARGINAL (spot) price, not a probe-swap average.
            // `reserves()` returns the curve's local virtual reserves, so r1/r0
            // is the exact marginal price for constant-product AND concentrated
            // liquidity (V3/V4: r1/r0 = (sqrtP/2^96)^2), and a near-balance
            // approximation for stable curves. A probe-swap rate folds in price
            // impact, which on thin pools swamps the true cross-pool gap and
            // makes the solver miss real arbs (and double-counts the fee, since
            // the probe quote is already net-of-fee yet the fee is applied here).
            // The fee is applied exactly once, via `effective_rate`.
            let r0f = u256_to_f64(r0);
            let r1f = u256_to_f64(r1);
            if r0f <= 0.0 || r1f <= 0.0 {
                return (tokens, Vec::new());
            }
            let dec0 = meta.token0_decimals as i32;
            let dec1 = meta.token1_decimals as i32;

            // Exact spot overrides the reserves approximation when present (e.g.
            // hooked V4 pools whose real rate differs from the sqrtPrice spot). An
            // override is a NET (after-fee) quoted rate, so the fee must NOT be
            // re-applied — fee_ppm 0 in that case.
            let (rate_0_to_1, rate_1_to_0, fee_for_weight) = match spot_overrides.get(&meta.id) {
                Some(&(r01, r10)) => (r01, r10, 0u32),
                // Linear legs carry measured per-direction rates (net of
                // fees); reserves only encode the 0→1 rate, so deriving the
                // reverse as its reciprocal would erase fee asymmetry
                // (PSM tin/tout, vault deposit/redeem fees).
                None if matches!(pool, AnyPool::Linear(_)) => {
                    let (t0a, t1a) = (meta.tokens[0], meta.tokens[1]);
                    let r01 = pool.linear_leg(t0a, t1a).map(|(r, _)| r * 10.0f64.powi(dec0 - dec1));
                    let r10 = pool.linear_leg(t1a, t0a).map(|(r, _)| r * 10.0f64.powi(dec1 - dec0));
                    match (r01, r10) {
                        (Some(r01), Some(r10)) => (r01, r10, 0u32),
                        _ => return (tokens, Vec::new()),
                    }
                }
                None => (
                    (r1f / r0f) * 10.0f64.powi(dec0 - dec1),
                    (r0f / r1f) * 10.0f64.powi(dec1 - dec0),
                    meta.fee_ppm,
                ),
            };

            // Capped linear legs: a zero cap suppresses that direction
            // (paused deposit / empty PSM pocket / frozen reserve) while the
            // reverse edge stays alive; finite caps ride along for sizing.
            let caps = pool.edge_caps();
            let atomics = pool.edge_atomic();
            let cap_f = |c: alloy::primitives::U256| -> Option<f64> {
                if c == alloy::primitives::U256::MAX { None } else { Some(u256_to_f64(c)) }
            };
            let (cap01, cap10) = match caps {
                Some((c0, c1)) => (cap_f(c0), cap_f(c1)),
                None => (None, None),
            };
            let dead01 = caps.is_some_and(|(c0, _)| c0.is_zero());
            let dead10 = caps.is_some_and(|(_, c1)| c1.is_zero());

            let mut protos = Vec::with_capacity(2);
            if !dead01 && let Some(eff) = effective_rate(rate_0_to_1, fee_for_weight) {
                protos.push(ProtoEdge {
                    from: tok0,
                    to: tok1,
                    pool_id: meta.id,
                    raw_rate: rate_0_to_1,
                    effective_rate: eff,
                    fee_ppm: meta.fee_ppm,
                    atomic: atomics.0,
                    cap_in: cap01,
                });
            }
            if !dead10 && let Some(eff) = effective_rate(rate_1_to_0, fee_for_weight) {
                protos.push(ProtoEdge {
                    from: tok1,
                    to: tok0,
                    pool_id: meta.id,
                    raw_rate: rate_1_to_0,
                    effective_rate: eff,
                    fee_ppm: meta.fee_ppm,
                    atomic: atomics.1,
                    cap_in: cap10,
                });
            }
            (tokens, protos)
        })
        .collect();

    let mut token_set = HashSet::new();
    let mut protos: Vec<ProtoEdge> = Vec::new();
    for (tokens, pe) in per_pool {
        if let Some((t0, t1)) = tokens {
            token_set.insert(t0);
            token_set.insert(t1);
        }
        protos.extend(pe);
    }

    // Phase B (SIMD): vectorized `-ln(effective_rate)` for every proto-edge.
    let rates: Vec<f64> = protos.iter().map(|p| p.effective_rate).collect();
    let mut weights: Vec<f64> = Vec::new();
    neg_ln_into(&rates, &mut weights);

    // Phase C: assemble edges, dropping any with a non-finite log-weight (e.g.
    // ln of a subnormal/overflowed rate) — the scalar `marginal_weight` rejected
    // these via its final `w.is_finite()` guard.
    let edges: Vec<GraphEdge> = protos
        .into_iter()
        .zip(weights)
        .filter(|(_, w)| w.is_finite())
        .map(|(p, w)| GraphEdge {
            from: p.from,
            to: p.to,
            pool_id: p.pool_id,
            weight: w,
            raw_rate: p.raw_rate,
            effective_rate: p.effective_rate,
            fee_ppm: p.fee_ppm,
            atomic: p.atomic,
            cap_in: p.cap_in,
        })
        .collect();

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
    source: TokenId,
) -> Vec<CandidateCycle> {
    if graph.edges.is_empty() {
        return vec![];
    }
    let mut by_from: HashMap<TokenId, Vec<usize>> = HashMap::new();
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
    let pre_truncation = deduped.len();
    tracing::info!(
        "topology: {} candidate cycles before max_candidates truncation (cap {}, dropping {})",
        pre_truncation,
        config.max_candidates,
        pre_truncation.saturating_sub(config.max_candidates)
    );
    deduped.sort_by(|a, b| {
        a.total_weight.partial_cmp(&b.total_weight).unwrap_or(std::cmp::Ordering::Equal)
    });
    deduped.truncate(config.max_candidates);
    deduped
}

#[allow(clippy::too_many_arguments)]
fn dfs_cycles(
    graph: &PoolGraph,
    by_from: &HashMap<TokenId, Vec<usize>>,
    start: TokenId,
    current: TokenId,
    visited: &mut HashSet<TokenId>,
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
                let all_atomic = e.atomic
                    && path_edges.iter().all(|&pei| graph.edges[pei].atomic);
                out.push(CandidateCycle {
                    token_path,
                    pool_path,
                    total_weight: next_weight,
                    estimated_multiplier: (-next_weight).exp(),
                    hop_count: path_edges.len() + 1,
                    all_atomic,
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

    #[test]
    fn test_neg_ln_simd_matches_scalar() {
        // Cover the exact-multiple-of-4 path AND the 1/2/3-element remainder.
        for n in [0usize, 1, 2, 3, 4, 7, 8, 9, 31, 100] {
            // Rates spanning realistic effective-rate magnitudes: deep arb (>1),
            // near-parity, and lossy (<1), plus very small/large extremes.
            let values: Vec<f64> = (0..n)
                .map(|i| {
                    let t = i as f64;
                    [1.994, 1.0001, 0.997, 1e-9, 1.0e9, 0.5, 2.0][i % 7] * (1.0 + t * 1e-6)
                })
                .collect();
            let mut simd = Vec::new();
            neg_ln_into(&values, &mut simd);
            assert_eq!(simd.len(), n);
            for (i, (&v, &got)) in values.iter().zip(simd.iter()).enumerate() {
                let want = -v.ln();
                // wide's polynomial ln is within a few ULP of libm; assert a tight
                // relative bound so a real divergence (wrong lane order, missing
                // negation) is still caught.
                let tol = want.abs() * 1e-12 + 1e-12;
                assert!(
                    (got - want).abs() <= tol,
                    "n={n} i={i} v={v} simd={got} scalar={want}"
                );
            }
        }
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
        let cycles = discover_candidates_from(&graph, &cfg, TokenId::evm(Address::repeat_byte(1)));
        assert!(!cycles.is_empty(), "expected at least one negative cycle");
        assert!(cycles.iter().all(|c| c.total_weight < 0.0));
    }
    /// Linear leg: spot rate comes from rate-encoding reserves (not 1:1),
    /// a zero cap suppresses only that direction, atomic flags ride along.
    #[test]
    fn test_linear_edge_rate_cap_atomic() {
        use crate::pools::linear::{LinearKind, LinearPool, LinearRateSource};
        let mut lp = LinearPool::new(
            Chain::Ethereum,
            Address::repeat_byte(9),
            LinearKind::Erc4626,
            LinearRateSource::Erc4626Preview,
            Address::repeat_byte(1),
            Address::repeat_byte(2),
            18, 18,
            [false, true], // redeem non-atomic, deposit atomic
        );
        // 1 share = 1.25 asset; deposit capped, redeem uncapped.
        lp.rate01_e18 = U256::from(125u128) * U256::from(10u128.pow(16));
        lp.rate10_e18 = U256::from(80u128) * U256::from(10u128.pow(16));
        lp.cap_in = [U256::MAX, U256::from(5u128) * U256::from(10u128.pow(18))];
        lp.stale = false;
        let cfg = TopologyConfig::unfiltered();
        let graph = build_graph(&[AnyPool::Linear(lp.clone())], &cfg, &std::collections::HashMap::new());
        assert_eq!(graph.edges.len(), 2);
        let e01 = graph.edges.iter().find(|e| e.from == TokenId::evm(Address::repeat_byte(1))).unwrap();
        assert!((e01.raw_rate - 1.25).abs() < 1e-9, "rate01={}", e01.raw_rate);
        assert!(!e01.atomic);
        assert_eq!(e01.cap_in, None);
        let e10 = graph.edges.iter().find(|e| e.from == TokenId::evm(Address::repeat_byte(2))).unwrap();
        assert!((e10.raw_rate - 0.8).abs() < 1e-9, "rate10={}", e10.raw_rate);
        assert!(e10.atomic);
        assert_eq!(e10.cap_in, Some(5e18));

        // Zero deposit cap (paused): only the redeem (share→asset) edge survives.
        lp.cap_in[1] = U256::ZERO;
        let graph = build_graph(&[AnyPool::Linear(lp)], &cfg, &std::collections::HashMap::new());
        assert_eq!(graph.edges.len(), 1);
        assert_eq!(graph.edges[0].from, TokenId::evm(Address::repeat_byte(1)));
    }

}
