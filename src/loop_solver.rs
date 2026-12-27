//! Loop solver: enumerate negative-weight cycles and optimize the input amount
//! per cycle. A swappable alternative to the LM/MPO marginal-price solver.

use std::collections::{HashMap, HashSet};
use std::time::Instant;

use alloy::primitives::{Address, U256};
use crate::pool::AnyPool;
use crate::solver::TradeInstruction;
use crate::token_id::TokenId;
use crate::topology::{self, CandidateCycle, TopologyConfig};

#[derive(Debug, Clone)]
pub struct LoopSolverConfig {
    pub max_hops: usize,
    pub max_candidates: usize,
    pub search_budget: usize,
}

impl Default for LoopSolverConfig {
    fn default() -> Self {
        Self { max_hops: 8, max_candidates: 256, search_budget: 50_000 }
    }
}

impl LoopSolverConfig {
    /// Build from env, falling back to the defaults. Lets a run widen/deepen the
    /// cycle search without a rebuild:
    ///   MAX_HOPS         longest cycle to enumerate (default 8)
    ///   MAX_CANDIDATES   cycles forwarded to on-chain validation (default 256)
    ///   SEARCH_BUDGET    DFS step budget — higher explores more paths (default 50000)
    /// Bigger values find more/longer cycles but cost CPU per solve (and more revm
    /// validation calls); on fast chains keep the solve under the block time.
    pub fn from_env() -> Self {
        let d = Self::default();
        let get = |k: &str, def: usize| std::env::var(k).ok().and_then(|s| s.parse().ok()).unwrap_or(def);
        Self {
            max_hops: get("MAX_HOPS", d.max_hops).clamp(2, 12),
            max_candidates: get("MAX_CANDIDATES", d.max_candidates).max(1),
            search_budget: get("SEARCH_BUDGET", d.search_budget).max(1_000),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct LoopSolution {
    pub cycles: Vec<Vec<TradeInstruction>>,
    /// Anchor (profit token) per cycle, parallel to `cycles`. With a
    /// single profit token every entry equals it; multi-anchor solves
    /// carry each cycle's own anchor so validation/encoding/gas
    /// conversion use the right token.
    pub anchors: Vec<TokenId>,
    pub raw_instructions: Vec<TradeInstruction>,
}

/// Extract proper subcycles from a candidate whose token path revisits a
/// token: A->B->C->D->E->B->A yields B->C->D->E->B. The outer cycle
/// wastes two legs (and flash size) reaching B; the subcycle is the
/// executable core. Returns subcycles anchored at the repeated token,
/// shortest first, deduped. Weight/multiplier are recomputed as the
/// product over the subcycle legs is unknown here (no edge weights), so
/// they are left at 0/1 and analytic scoring ranks them.
pub fn extract_subcycles(cand: &CandidateCycle) -> Vec<CandidateCycle> {
    let tp=&cand.token_path; let pp=&cand.pool_path; let n=pp.len();
    if n<3 || tp.len()!=n+1 { return Vec::new(); }
    let mut out=Vec::new(); let mut seen=HashSet::new();
    for i in 0..n { for j in i+2..n {
        if tp[i]==tp[j] {
            let key:Vec<Address>=pp[i..j].to_vec();
            if !seen.insert(topology::canonical_pool_cycle(&key)) { continue; }
            let mut token_path=tp[i..=j].to_vec();
            if token_path.first()!=token_path.last() { token_path.push(tp[i]); }
            out.push(CandidateCycle{ token_path, pool_path:key, total_weight:0.0,
                estimated_multiplier:1.0, hop_count:j-i, all_atomic:cand.all_atomic,
                depth_capacity:0.0, depth_score_log:f64::NEG_INFINITY, analytic_profit:None });
        }
    }}
    out.sort_by_key(|c|c.hop_count); out
}

/// Candidate ranking mode. The log total_weight is only the enumeration
/// filter (negative-weight cycles survive); ordering of the survivors:
/// - `Analytic` (default): analytic optimal predicted gross profit.
/// - `Depth`: previous `depth_score_log` order.
/// - `Weight`: legacy spot-multiplier order (also `DEPTH_RANK=0`, the
///   pre-existing A/B switch, when `RANK_MODE` is unset).
/// Set via `RANK_MODE=analytic|depth|weight`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RankMode {
    Analytic,
    Depth,
    Weight,
}

impl RankMode {
    fn from_env() -> Self {
        match std::env::var("RANK_MODE").ok().as_deref() {
            Some("depth") => Self::Depth,
            Some("weight") => Self::Weight,
            Some("analytic") => Self::Analytic,
            _ if std::env::var("DEPTH_RANK").map(|v| v == "0").unwrap_or(false) => Self::Weight,
            _ => Self::Analytic,
        }
    }
}

pub struct LoopSolver<'a> {
    pools: &'a [AnyPool],
    profit_token: TokenId,
    extra_profit_tokens: Vec<TokenId>,
    cfg: LoopSolverConfig,
    /// Exact spot rates (pool id → (rate_0→1, rate_1→0)) that override the
    /// reserves-based approximation for specific pools (e.g. hooked V4 pools whose
    /// real swap rate differs from the sqrtPrice spot). Empty = approximate all.
    spot_overrides: std::collections::HashMap<Address, (f64, f64)>,
}

impl<'a> LoopSolver<'a> {
    pub fn new(pools: &'a [AnyPool], profit_token: TokenId, cfg: LoopSolverConfig) -> Self {
        Self { pools, profit_token, extra_profit_tokens: Vec::new(), cfg, spot_overrides: std::collections::HashMap::new() }
    }

    /// Supply exact per-pool spot rate overrides (see [`spot_overrides`]).
    /// Additional profit tokens to anchor cycles at. A cycle
    /// A->B->C->D->E->B->A is found directly as the B-anchored
    /// subcycle B->C->D->E->B (the DFS forbids token revisits, so the
    /// repeated-B form is never enumerated from A). Each anchor gets
    /// its own enumeration over the shared graph; results are deduped
    /// rotation-invariantly and capped per anchor.
    pub fn with_additional_profit_tokens(mut self, tokens: Vec<TokenId>) -> Self {
        self.extra_profit_tokens = tokens.into_iter().filter(|t| *t != self.profit_token).collect();
        self.extra_profit_tokens.sort_by_key(|t| format!("{t:?}"));
        self.extra_profit_tokens.dedup();
        self
    }

    pub fn with_spot_overrides(mut self, overrides: std::collections::HashMap<Address, (f64, f64)>) -> Self {
        self.spot_overrides = overrides;
        self
    }

    pub fn solve(&self) -> LoopSolution {
        let rank_mode = RankMode::from_env();
        // Analytic ranking needs pool data topology does not have, so
        // enumeration returns a generous depth-ranked prefilter (16× the
        // cap) and the final order + truncation happen here after scoring.
        // The prefilter bound is the remaining burial risk: a cycle ranked
        // below 16×cap by depth_score_log never gets scored. Depth score
        // is a profit proxy, so 16× headroom makes that unlikely, not
        // impossible — the overlap log below measures how much the final
        // kept set actually moved.
        let prefilter_cap = match rank_mode {
            RankMode::Analytic => self.cfg.max_candidates.saturating_mul(16),
            _ => self.cfg.max_candidates,
        };
        let topo_cfg = TopologyConfig {
            max_candidates: prefilter_cap,
            max_hops: self.cfg.max_hops,
            search_budget: self.cfg.search_budget,
            allowed_tokens: None,
            depth_rank: rank_mode != RankMode::Weight,
        };
        let graph = topology::build_graph(self.pools, &topo_cfg, &self.spot_overrides);
        tracing::info!(
            "loop_solver: graph {} nodes / {} edges (from {} pools)",
            graph.tokens.len(), graph.edges.len(), self.pools.len()
        );
        let anchors: Vec<TokenId> = std::iter::once(self.profit_token)
            .chain(self.extra_profit_tokens.iter().copied()).collect();
        let mut out = LoopSolution::default();
        let mut no_profit_token = 0usize;
        let mut seen_cycles: HashSet<Vec<Address>> = HashSet::new();
        for anchor in &anchors {
        let mut candidates = topology::discover_candidates_from(&graph, &topo_cfg, *anchor);
        // Proper subcycles (repeated-token paths) join the candidate
        // set anchored at the repeated token; normally empty because
        // the DFS forbids revisits, but keeps the invariant if
        // enumeration ever relaxes.
        let subs: Vec<CandidateCycle> = candidates.iter()
            .flat_map(extract_subcycles)
            .filter(|c| c.token_path.first() == Some(anchor))
            .collect();
        candidates.extend(subs);
        if rank_mode == RankMode::Analytic {
            self.rank_by_analytic_profit(&mut candidates, *anchor);
        } else {
            candidates.truncate(self.cfg.max_candidates);
        }
        tracing::info!(
            "loop_solver: {} candidate cycles anchored at {:?}",
            candidates.len(), anchor
        );
        for cand in &candidates {
            if !seen_cycles.insert(topology::canonical_pool_cycle(&cand.pool_path)) { continue; }
            let Some(routing) = self.build_routing(cand, *anchor) else { no_profit_token += 1; continue; };
            // Flash-source check for non-primary anchors: an unlisted
            // token can only be flash-sourced from a DEX pool holding
            // >=2x the seed outside the cycle (Aave/Balancer cover
            // majors, which are primary anchors in practice).
            if *anchor != self.profit_token && !self.has_flash_source(*anchor, cand) {
                tracing::debug!("loop_solver: subcycle anchored {:?} skipped: no flash source", anchor);
                continue;
            }
            // Forward every routable candidate with a seed size; do NOT gate on
            // in-memory profitability (the in-memory single-range quote misprices
            // thin/hooked pools). The engine's on-chain Quoter size search is the
            // authoritative profit check.
            let sized = self.seed_size(&routing, *anchor);
            out.raw_instructions.extend(sized.iter().cloned());
            out.cycles.push(sized);
            out.anchors.push(*anchor);
        }
        }
        tracing::info!(
            "loop_solver: {} candidate cycles forwarded ({} skipped: no profit_token)",
            out.cycles.len(), no_profit_token
        );
        out
    }

    /// Score every prefiltered candidate with the analytic optimal gross
    /// profit and re-rank + truncate to the cap. No RPC: the Möbius model
    /// is closed-form over in-memory reserves (numeric fallback only for
    /// general-weight GAMM / stableswap legs). Unroutable candidates and
    /// analytic-`None` cycles keep `analytic_profit = None` and sink below
    /// scored ones (depth/weight order among themselves).
    fn rank_by_analytic_profit(&self, candidates: &mut Vec<CandidateCycle>, anchor: TokenId) {
        let started = Instant::now();
        // Depth-ranked kept set BEFORE re-ranking (topology returns depth
        // order in analytic mode), for the overlap measurement.
        let depth_kept: HashSet<Vec<Address>> = candidates
            .iter()
            .take(self.cfg.max_candidates)
            .map(|c| topology::canonical_pool_cycle(&c.pool_path))
            .collect();
        let mut pools_by_id: HashMap<Address, &AnyPool> = HashMap::with_capacity(self.pools.len());
        for pool in self.pools {
            pools_by_id.entry(pool.metadata().id).or_insert(pool);
        }
        let mut n_scored = 0usize;
        for cand in candidates.iter_mut() {
            cand.analytic_profit = self
                .build_routing(cand, anchor)
                .and_then(|routing| {
                    crate::tx_decomposer::analytic_optimal_input_indexed(&routing, &pools_by_id)
                })
                .map(|(_, profit)| profit);
            if cand.analytic_profit.is_some() {
                n_scored += 1;
            }
        }
        let n_prefilter = candidates.len();
        topology::rank_candidates_analytic(candidates);
        candidates.truncate(self.cfg.max_candidates);
        let overlap = candidates
            .iter()
            .filter(|c| depth_kept.contains(&topology::canonical_pool_cycle(&c.pool_path)))
            .count();
        tracing::info!(
            "loop_solver: analytic-rank scored {}/{} prefiltered candidates in {:?} (cap {}, kept-set overlap with depth-rank {}/{} , {} swapped in by analytic profit)",
            n_scored,
            n_prefilter,
            started.elapsed(),
            self.cfg.max_candidates,
            overlap,
            candidates.len(),
            candidates.len().saturating_sub(overlap)
        );
    }

    fn build_routing(&self, cand: &CandidateCycle, anchor: TokenId) -> Option<Vec<TradeInstruction>> {
        let tp = &cand.token_path; // closed: tp.first() == tp.last()
        let pp = &cand.pool_path;
        let n = pp.len();
        if n == 0 || tp.len() != n + 1 {
            return None;
        }
        let nodes = &tp[..n];
        let start = (0..n).find(|&i| nodes[i] == anchor)?;
        let mut legs = Vec::with_capacity(n);
        for k in 0..n {
            let i = (start + k) % n;
            let j = (start + k + 1) % n;
            legs.push(TradeInstruction {
                pool_id: pp[i],
                token_in: nodes[i],
                token_out: nodes[j],
                amount_in: U256::ZERO,
                amount_out: U256::ZERO,
            });
        }
        Some(legs)
    }

    fn token_decimals(&self, token: TokenId) -> u8 {
        // TokenId space (not metadata().tokens, which is an EVM placeholder
        // for Cosmos/Solana pools) so non-EVM anchors seed at the right scale.
        for p in self.pools {
            let m = p.metadata();
            let toks = p.tokens();
            if toks.first() == Some(&token) { return m.token0_decimals; }
            if toks.get(1) == Some(&token) { return m.token1_decimals; }
        }
        18
    }

    /// DEX flash source for `anchor`: a V2/V3 pool outside the cycle
    /// holding >= 2x the seed size of the anchor.
    fn has_flash_source(&self, anchor: TokenId, cand: &CandidateCycle) -> bool {
        // Solana has no flash leg in this adapter: cycles are own-capital
        // sized, so there is no flash source to require.
        if anchor.as_solana().is_some() {
            return true;
        }
        let dec = self.token_decimals(anchor);
        let seed: U256 = (U256::from(10u64).pow(U256::from((dec as u32).saturating_sub(6))).max(U256::from(1u64))) << 13;
        let need2 = seed.saturating_mul(U256::from(2u64));
        self.pools.iter().any(|p| {
            let m = p.metadata();
            if cand.pool_path.contains(&m.id) { return false; }
            if !matches!(p, AnyPool::UniswapV2(_) | AnyPool::UniswapV3(_)) { return false; }
            let (r0, r1) = p.reserves();
            let side = if TokenId::evm(m.tokens[0]) == anchor { Some(r0) }
                else if TokenId::evm(m.tokens[1]) == anchor { Some(r1) } else { None };
            side.map(|r| r >= need2).unwrap_or(false)
        })
    }

    /// Attach a starting input size (seed) to the cycle. This is ONLY a seed for
    /// the engine's on-chain Quoter size search, which probes seed/256 .. seed*2;
    /// it never accepts or rejects the cycle. We use a fixed, decimal-scaled seed
    /// (~0.008 profit-token) rather than an in-memory optimum, because the
    /// in-memory single-range quote misprices thin/hooked pools (it returned a
    /// 1e-6-token seed, far below any feasible size). The on-chain search around
    /// this seed spans ~3e-5 .. 1.6e-2 profit-token, covering realistic arb sizes.
    fn seed_size(&self, routing: &[TradeInstruction], anchor: TokenId) -> Vec<TradeInstruction> {
        let dec = self.token_decimals(anchor);
        let base = U256::from(10u64).pow(U256::from((dec as u32).saturating_sub(6))).max(U256::from(1u64));
        let seed = base << 13; // ≈ 0.008 profit-token

        let mut legs = routing.to_vec();
        if let Some(l0) = legs.first_mut() {
            l0.amount_in = seed;
        }
        legs
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
    fn test_sizes_profitable_triangle() {
        let profit_token = TokenId::evm(Address::repeat_byte(1)); // token A
        let pools = vec![
            v2(1, 1, 2, 1_000_000_000_000_000_000_000u128, 1_050_000_000_000_000_000_000u128),
            v2(2, 2, 3, 1_000_000_000_000_000_000_000u128, 1_050_000_000_000_000_000_000u128),
            v2(3, 3, 1, 1_000_000_000_000_000_000_000u128, 1_050_000_000_000_000_000_000u128),
        ];
        let solver = LoopSolver::new(&pools, profit_token, LoopSolverConfig::default());
        let sol = solver.solve();
        assert!(!sol.cycles.is_empty(), "expected a sized cycle");
        let cyc = &sol.cycles[0];
        assert_eq!(cyc.first().unwrap().token_in, profit_token);
        assert_eq!(cyc.last().unwrap().token_out, profit_token);
        assert!(cyc[0].amount_in > U256::ZERO);
    }

    /// Cap=1 with two competing triangles: the forwarded cycle must be
    /// the analytic-profit winner, scored through the full solve path.
    #[test]
    fn test_analytic_ranking_forwards_profit_winner() {
        let profit_token = TokenId::evm(Address::repeat_byte(1));
        let deep: u128 = 1_000_000_000_000_000_000_000; // 1e21
        let pools = vec![
            // Triangle A (pools 1-3): deep, ~1.05/hop.
            v2(1, 1, 2, deep, deep * 105 / 100),
            v2(2, 2, 3, deep, deep * 105 / 100),
            v2(3, 3, 1, deep, deep * 105 / 100),
            // Triangle B (pools 4-6): 100x thinner, ~1.5/hop spot.
            v2(4, 1, 4, deep / 100, deep / 100 * 150 / 100),
            v2(5, 4, 5, deep / 100, deep / 100 * 150 / 100),
            v2(6, 5, 1, deep / 100, deep / 100 * 150 / 100),
        ];
        // Expected winner by analytic profit, computed independently.
        let routing = |ids: [u8; 3], toks: [u8; 3]| -> Vec<TradeInstruction> {
            (0..3)
                .map(|i| TradeInstruction {
                    pool_id: Address::repeat_byte(ids[i]),
                    token_in: TokenId::evm(Address::repeat_byte(toks[i])),
                    token_out: TokenId::evm(Address::repeat_byte(toks[(i + 1) % 3])),
                    amount_in: U256::ZERO,
                    amount_out: U256::ZERO,
                })
                .collect()
        };
        let pa = crate::tx_decomposer::analytic_optimal_input(&routing([1, 2, 3], [1, 2, 3]), &pools)
            .map(|(_, p)| p)
            .unwrap_or(0.0);
        let pb = crate::tx_decomposer::analytic_optimal_input(&routing([4, 5, 6], [1, 4, 5]), &pools)
            .map(|(_, p)| p)
            .unwrap_or(0.0);
        assert!(pa > 0.0 && pb > 0.0 && pa != pb, "pa={pa:e} pb={pb:e}");
        let winner_pool = if pa > pb { 1u8 } else { 4u8 };

        let cfg = LoopSolverConfig { max_candidates: 1, ..LoopSolverConfig::default() };
        let sol = LoopSolver::new(&pools, profit_token, cfg).solve();
        assert_eq!(sol.cycles.len(), 1);
        assert!(
            sol.cycles[0].iter().any(|l| l.pool_id == Address::repeat_byte(winner_pool)),
            "forwarded {:?}, analytic winner pool {winner_pool} (pa={pa:e} pb={pb:e})",
            sol.cycles[0].iter().map(|l| l.pool_id).collect::<Vec<_>>()
        );
    }

    /// Timing probe (ignored): analytic scoring cost for 1,000 candidates.
    /// Run: cargo test --lib analytic_scoring_timing -- --ignored --nocapture
    #[test]
    #[ignore]
    fn analytic_scoring_timing_1000() {
        let deep: u128 = 1_000_000_000_000_000_000_000;
        let pools: Vec<AnyPool> = (0..300u16)
            .map(|i| {
                v2(
                    (i % 250 + 1) as u8,
                    1,
                    2,
                    deep + i as u128,
                    deep * 105 / 100,
                )
            })
            .collect();
        let mut by_id: HashMap<Address, &AnyPool> = HashMap::new();
        for pool in &pools {
            by_id.entry(pool.metadata().id).or_insert(pool);
        }
        let routing: Vec<TradeInstruction> = (0..3)
            .map(|i| TradeInstruction {
                pool_id: Address::repeat_byte((i + 1) as u8),
                token_in: TokenId::evm(Address::repeat_byte(1)),
                token_out: TokenId::evm(Address::repeat_byte(2)),
                amount_in: U256::ZERO,
                amount_out: U256::ZERO,
            })
            .collect();
        let started = Instant::now();
        let mut scored = 0usize;
        for _ in 0..1000 {
            if crate::tx_decomposer::analytic_optimal_input_indexed(&routing, &by_id).is_some() {
                scored += 1;
            }
        }
        println!("analytic scoring 1000 candidates: {:?} (scored {scored})", started.elapsed());
    }

    #[test]
    fn test_no_arbitrage_returns_empty() {
        let profit_token = TokenId::evm(Address::repeat_byte(1));
        let pools = vec![
            v2(1, 1, 2, 1_000_000_000_000_000_000_000u128, 1_000_000_000_000_000_000_000u128),
            v2(2, 2, 1, 1_000_000_000_000_000_000_000u128, 1_000_000_000_000_000_000_000u128),
        ];
        let solver = LoopSolver::new(&pools, profit_token, LoopSolverConfig::default());
        assert!(solver.solve().cycles.is_empty());
    }

    #[test]
    fn test_extract_subcycle_repeated_token() {
        // A->B->C->D->E->B->A extracts B->C->D->E->B.
        let tok=|i:u8|TokenId::evm(Address::repeat_byte(i));
        let cand=CandidateCycle{ token_path:vec![tok(1),tok(2),tok(3),tok(4),tok(5),tok(2),tok(1)],
            pool_path:(1..=6u8).map(Address::repeat_byte).collect(), total_weight:-0.1,
            estimated_multiplier:1.1, hop_count:6, all_atomic:true, depth_capacity:0.0,
            depth_score_log:0.0, analytic_profit:None };
        let subs=extract_subcycles(&cand);
        assert_eq!(subs.len(),1);
        assert_eq!(subs[0].token_path, vec![tok(2),tok(3),tok(4),tok(5),tok(2)]);
        assert_eq!(subs[0].pool_path.len(),4);
    }

    #[test]
    fn test_multi_anchor_finds_subcycle() {
        // Profitable B->C->D->B triangle; A only connects via a flat pool.
        // Anchored at A alone it is invisible; with B as extra anchor the
        // subcycle is forwarded anchored at B (flash pool B/A outside cycle).
        let deep:u128=1_000_000_000_000_000_000_000;
        let pools=vec![
            v2(1,1,2,deep,deep),
            v2(2,2,3,deep,deep*105/100),
            v2(3,3,4,deep,deep*105/100),
            v2(4,4,2,deep,deep*105/100),
            v2(5,2,1,deep,deep), // flash source for B
        ];
        let a=TokenId::evm(Address::repeat_byte(1));
        let b=TokenId::evm(Address::repeat_byte(2));
        let sol=LoopSolver::new(&pools,a,LoopSolverConfig::default())
            .with_additional_profit_tokens(vec![b]).solve();
        assert!(sol.cycles.iter().zip(&sol.anchors).any(|(c,an)|
            *an==b && c.first().unwrap().token_in==b && c.last().unwrap().token_out==b),
            "anchors={:?}", sol.anchors);
    }
}
