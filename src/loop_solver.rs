//! Loop solver: enumerate negative-weight cycles and optimize the input amount
//! per cycle. A swappable alternative to the LM/MPO marginal-price solver.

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
    pub raw_instructions: Vec<TradeInstruction>,
}

pub struct LoopSolver<'a> {
    pools: &'a [AnyPool],
    profit_token: TokenId,
    cfg: LoopSolverConfig,
    /// Exact spot rates (pool id → (rate_0→1, rate_1→0)) that override the
    /// reserves-based approximation for specific pools (e.g. hooked V4 pools whose
    /// real swap rate differs from the sqrtPrice spot). Empty = approximate all.
    spot_overrides: std::collections::HashMap<Address, (f64, f64)>,
}

impl<'a> LoopSolver<'a> {
    pub fn new(pools: &'a [AnyPool], profit_token: TokenId, cfg: LoopSolverConfig) -> Self {
        Self { pools, profit_token, cfg, spot_overrides: std::collections::HashMap::new() }
    }

    /// Supply exact per-pool spot rate overrides (see [`spot_overrides`]).
    pub fn with_spot_overrides(mut self, overrides: std::collections::HashMap<Address, (f64, f64)>) -> Self {
        self.spot_overrides = overrides;
        self
    }

    pub fn solve(&self) -> LoopSolution {
        let topo_cfg = TopologyConfig {
            max_candidates: self.cfg.max_candidates,
            max_hops: self.cfg.max_hops,
            search_budget: self.cfg.search_budget,
            allowed_tokens: None,
        };
        let graph = topology::build_graph(self.pools, &topo_cfg, &self.spot_overrides);
        tracing::info!(
            "loop_solver: graph {} nodes / {} edges (from {} pools)",
            graph.tokens.len(), graph.edges.len(), self.pools.len()
        );
        let candidates = topology::discover_candidates_from(&graph, &topo_cfg, self.profit_token);
        tracing::info!(
            "loop_solver: {} profit_token-anchored candidate cycles",
            candidates.len()
        );

        let mut out = LoopSolution::default();
        let mut no_profit_token = 0usize;
        for cand in &candidates {
            let Some(routing) = self.build_routing(cand) else { no_profit_token += 1; continue; };
            // Forward every routable candidate with a seed size; do NOT gate on
            // in-memory profitability (the in-memory single-range quote misprices
            // thin/hooked pools). The engine's on-chain Quoter size search is the
            // authoritative profit check.
            let sized = self.seed_size(&routing);
            out.raw_instructions.extend(sized.iter().cloned());
            out.cycles.push(sized);
        }
        tracing::info!(
            "loop_solver: {} candidate cycles forwarded ({} skipped: no profit_token)",
            out.cycles.len(), no_profit_token
        );
        out
    }

    fn build_routing(&self, cand: &CandidateCycle) -> Option<Vec<TradeInstruction>> {
        let tp = &cand.token_path; // closed: tp.first() == tp.last()
        let pp = &cand.pool_path;
        let n = pp.len();
        if n == 0 || tp.len() != n + 1 {
            return None;
        }
        let nodes = &tp[..n];
        let start = (0..n).find(|&i| nodes[i] == self.profit_token)?;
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

    fn profit_token_decimals(&self) -> u8 {
        for p in self.pools {
            let m = p.metadata();
            if TokenId::evm(m.tokens[0]) == self.profit_token { return m.token0_decimals; }
            if TokenId::evm(m.tokens[1]) == self.profit_token { return m.token1_decimals; }
        }
        18
    }

    /// Attach a starting input size (seed) to the cycle. This is ONLY a seed for
    /// the engine's on-chain Quoter size search, which probes seed/256 .. seed*2;
    /// it never accepts or rejects the cycle. We use a fixed, decimal-scaled seed
    /// (~0.008 profit-token) rather than an in-memory optimum, because the
    /// in-memory single-range quote misprices thin/hooked pools (it returned a
    /// 1e-6-token seed, far below any feasible size). The on-chain search around
    /// this seed spans ~3e-5 .. 1.6e-2 profit-token, covering realistic arb sizes.
    fn seed_size(&self, routing: &[TradeInstruction]) -> Vec<TradeInstruction> {
        let dec = self.profit_token_decimals();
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
}
