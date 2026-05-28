# Loop Solver (negative-cycle enumeration + input optimization) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Replace the LM/MPO solver stage with a loop solver that enumerates negative-weight cycles and optimizes the input amount per cycle, switchable back to the original LM logic by commenting one line.

**Architecture:** Reuse the existing (currently dead) `topology.rs` budgeted negative-cycle search to produce candidate cycles, then for each cycle anchored at `profit_token` run a numeric input-size optimization via the in-memory cycle simulator. The engine's `route_from_topology` is split into a swappable *strategy* step (loop vs MPO, toggled by one commented line) and a *shared downstream* (on-chain simulation + `RouteReport`). CPU-only first; GPU sizing and analytic `Pool::spot_rate` are explicit follow-ups (see spec `docs/superpowers/specs/2026-05-28-loop-solver-log-price-design.md`).

**Tech Stack:** Rust, alloy, tokio. Reuses `src/topology.rs` (Bellman-Ford negative cycles), `src/tx_decomposer.rs::simulate_cycle_amount_indexed`.

---

## File Structure

| File | Responsibility | Change |
|------|----------------|--------|
| `src/topology.rs` | Build swap graph + enumerate negative cycles | Modify: wire into crate, fix `fee_bps`→`fee_ppm` so it compiles |
| `src/lib.rs` | Crate module list + re-exports | Modify: add `pub mod topology;` and `pub mod loop_solver;` |
| `src/loop_solver.rs` | `LoopSolver`: candidates → profit_token-anchored routing → input optimization → sized cycles | Create |
| `src/engine.rs` | Split `route_from_topology` into strategy (toggle) + shared downstream | Modify |

Out of scope (follow-ups, do NOT implement here): `Pool::spot_rate` analytic rates, GPU/wgpu sizing, auto pool-count threshold.

---

## Task 1: Compile and reuse `topology.rs`

`topology.rs` exists but is not in the module tree and references the old `fee_bps` field (the codebase migrated to `fee_ppm`). Wire it in and fix the unit so it compiles, then prove the negative-cycle search works.

**Files:**
- Modify: `src/lib.rs` (module list)
- Modify: `src/topology.rs:52,81-88,127,135,146,154,517`
- Test: `src/topology.rs` (existing `#[cfg(test)] mod tests`)

- [ ] **Step 1: Add the module to the crate**

In `src/lib.rs`, add after `pub mod engine;`:

```rust
pub mod topology;
```

- [ ] **Step 2: Run build to see the stale-field errors**

Run: `cargo build --lib 2>&1 | grep -E "fee_bps|error" | head`
Expected: errors like ``no field `fee_bps` on type `PoolMetadata` `` at the `meta.fee_bps` sites.

- [ ] **Step 3: Rename the `GraphEdge` field**

In `src/topology.rs`, change line ~52:

```rust
    pub fee_ppm: u32,
```

- [ ] **Step 4: Convert `marginal_weight` to ppm**

Replace the `marginal_weight` function (lines ~81-98):

```rust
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
```

- [ ] **Step 5: Fix the four call/assign sites in `build_graph`**

In `src/topology.rs`, change both `marginal_weight(rate, meta.fee_bps)` calls (lines ~127, ~146) to `marginal_weight(rate, meta.fee_ppm)`, and both `fee_bps: meta.fee_bps,` struct assignments (lines ~135, ~154) to `fee_ppm: meta.fee_ppm,`.

- [ ] **Step 6: Fix the existing unit test for ppm**

In `src/topology.rs` `mod tests`, change `marginal_weight(1.01, 30)` to `marginal_weight(1.01, 3000)` (3000 ppm = 0.3%).

- [ ] **Step 7: Add a negative-cycle detection test**

Append to `src/topology.rs` `mod tests` (uses the project's `AnyPool::UniswapV2` constructor; adjust field names if the constructor differs):

```rust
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
            3000, // fee_ppm
        ))
    }

    #[test]
    fn test_discovers_triangle_arbitrage() {
        // 3 tokens A,B,C with reserves arranged so the A->B->C->A product > 1.
        let pools = vec![
            v2(1, 1, 2, 1_000_000, 1_050_000), // A->B favorable
            v2(2, 2, 3, 1_000_000, 1_050_000), // B->C favorable
            v2(3, 3, 1, 1_000_000, 1_050_000), // C->A favorable
        ];
        let cfg = TopologyConfig::unfiltered();
        let graph = build_graph(&pools, &cfg);
        let (cycles, _report) = discover_candidates(&graph, &cfg);
        assert!(!cycles.is_empty(), "expected at least one negative cycle");
        assert!(cycles.iter().all(|c| c.total_weight < 0.0));
    }
```

- [ ] **Step 8: Run tests**

Run: `cargo test --lib topology 2>&1 | tail -20`
Expected: PASS (both `test_marginal_weight` and `test_discovers_triangle_arbitrage`).

> If `UniswapV2Pool::new`'s argument order/names differ, open `src/pools/uniswap_v2.rs`, read the `new`/struct, and adjust the `v2` helper to match. Do not invent fields.

- [ ] **Step 9: Commit**

```bash
git add src/lib.rs src/topology.rs
git commit -m "feat: wire topology.rs into crate, migrate fee_bps->fee_ppm"
```

---

## Task 2: `loop_solver` module

`LoopSolver::solve()` turns negative-cycle candidates into sized, `profit_token`-anchored `Vec<TradeInstruction>` cycles via input-amount optimization.

**Files:**
- Create: `src/loop_solver.rs`
- Modify: `src/lib.rs` (add `pub mod loop_solver;` and re-export)
- Test: `src/loop_solver.rs` (`#[cfg(test)] mod tests`)

- [ ] **Step 1: Write the failing test**

Create `src/loop_solver.rs` with ONLY the tests first:

```rust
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
            3000,
        ))
    }

    #[test]
    fn test_sizes_profitable_triangle() {
        let profit_token = Address::repeat_byte(1); // token A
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
        // input optimization produced a positive amount
        assert!(cyc[0].amount_in > U256::ZERO);
    }

    #[test]
    fn test_no_arbitrage_returns_empty() {
        let profit_token = Address::repeat_byte(1);
        // balanced reserves -> product == 1, fees make every cycle unprofitable
        let pools = vec![
            v2(1, 1, 2, 1_000_000_000_000_000_000_000u128, 1_000_000_000_000_000_000_000u128),
            v2(2, 2, 1, 1_000_000_000_000_000_000_000u128, 1_000_000_000_000_000_000_000u128),
        ];
        let solver = LoopSolver::new(&pools, profit_token, LoopSolverConfig::default());
        assert!(solver.solve().cycles.is_empty());
    }
}
```

- [ ] **Step 2: Run test to verify it fails to compile**

Run: `cargo test --lib loop_solver 2>&1 | tail -10`
Expected: FAIL — `cannot find ... LoopSolver`.

- [ ] **Step 3: Implement the module**

Prepend to `src/loop_solver.rs` (above the test module):

```rust
//! Loop solver: enumerate negative-weight cycles and optimize the input amount
//! per cycle. A swappable alternative to the LM/MPO marginal-price solver.

use alloy::primitives::{Address, U256};
use std::collections::HashMap;
use crate::pool::{AnyPool, u256_to_f64};
use crate::solver::TradeInstruction;
use crate::topology::{self, CandidateCycle, TopologyConfig};
use crate::tx_decomposer;

#[derive(Debug, Clone)]
pub struct LoopSolverConfig {
    pub max_hops: usize,
    pub max_candidates: usize,
    pub search_budget: usize,
    /// Ternary-search iterations for the input-amount optimization.
    pub size_search_iters: usize,
}

impl Default for LoopSolverConfig {
    fn default() -> Self {
        Self { max_hops: 8, max_candidates: 64, search_budget: 50_000, size_search_iters: 60 }
    }
}

#[derive(Debug, Clone, Default)]
pub struct LoopSolution {
    /// Sized, atomic profit_token -> ... -> profit_token cycles.
    pub cycles: Vec<Vec<TradeInstruction>>,
    /// Flattened legs (for RouteReport.raw_mpo_instructions parity).
    pub raw_instructions: Vec<TradeInstruction>,
}

pub struct LoopSolver<'a> {
    pools: &'a [AnyPool],
    profit_token: Address,
    cfg: LoopSolverConfig,
}

impl<'a> LoopSolver<'a> {
    pub fn new(pools: &'a [AnyPool], profit_token: Address, cfg: LoopSolverConfig) -> Self {
        Self { pools, profit_token, cfg }
    }

    pub fn solve(&self) -> LoopSolution {
        let topo_cfg = TopologyConfig {
            max_candidates: self.cfg.max_candidates,
            max_hops: self.cfg.max_hops,
            search_budget: self.cfg.search_budget,
            overlap_threshold: 0.7,
            allowed_tokens: None,
        };
        let graph = topology::build_graph(self.pools, &topo_cfg);
        let (candidates, _report) = topology::discover_candidates(&graph, &topo_cfg);

        let pool_idx = tx_decomposer::build_pool_index(self.pools);
        let mut out = LoopSolution::default();
        for cand in &candidates {
            let Some(routing) = self.build_routing(cand) else { continue; };
            let Some(sized) = self.optimize_size(&routing, &pool_idx) else { continue; };
            out.raw_instructions.extend(sized.iter().cloned());
            out.cycles.push(sized);
        }
        out
    }

    /// Rotate the (closed) candidate cycle so it starts and ends at profit_token,
    /// and build placeholder TradeInstruction legs (amounts filled by sizing).
    fn build_routing(&self, cand: &CandidateCycle) -> Option<Vec<TradeInstruction>> {
        let tp = &cand.token_path; // closed: tp.first() == tp.last()
        let pp = &cand.pool_path;
        let n = pp.len();
        if n == 0 || tp.len() != n + 1 {
            return None;
        }
        let nodes = &tp[..n]; // distinct nodes; edge i: nodes[i] -> nodes[(i+1)%n] via pp[i]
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
            if m.tokens[0] == self.profit_token { return m.token0_decimals; }
            if m.tokens[1] == self.profit_token { return m.token1_decimals; }
        }
        18
    }

    /// Find the input amount maximizing in-memory profit (out - in) for the
    /// cycle, via a coarse geometric scan to bracket the unimodal max, then a
    /// ternary search. Returns the simulated legs at the optimum if profit > 0.
    fn optimize_size(
        &self,
        routing: &[TradeInstruction],
        pool_idx: &HashMap<Address, &AnyPool>,
    ) -> Option<Vec<TradeInstruction>> {
        let profit = |x: U256| -> f64 {
            match tx_decomposer::simulate_cycle_amount_indexed(x, routing, pool_idx) {
                Ok((out, _)) => u256_to_f64(out) - u256_to_f64(x),
                Err(_) => f64::NEG_INFINITY,
            }
        };

        let dec = self.profit_token_decimals();
        // Base probe ~ 1e-6 of a whole token (>= 1 wei).
        let base = U256::from(10u64).pow(U256::from((dec as u32).saturating_sub(6))).max(U256::from(1u64));

        const MAX_K: usize = 60;
        let mut best_k = 0usize;
        let mut best_p = f64::NEG_INFINITY;
        for k in 0..MAX_K {
            let x = base << k;
            let p = profit(x);
            if p > best_p {
                best_p = p;
                best_k = k;
            }
        }
        if best_p <= 0.0 {
            return None;
        }

        let mut lo = base << best_k.saturating_sub(1);
        let mut hi = base << (best_k + 1).min(MAX_K);
        let three = U256::from(3u64);
        for _ in 0..self.cfg.size_search_iters {
            if hi <= lo { break; }
            let span = hi - lo;
            let m1 = lo + span / three;
            let m2 = hi - span / three;
            if profit(m1) < profit(m2) { lo = m1; } else { hi = m2; }
        }
        let x_star = lo + (hi - lo) / U256::from(2u64);

        let (out, legs) = tx_decomposer::simulate_cycle_amount_indexed(x_star, routing, pool_idx).ok()?;
        if out <= x_star {
            return None;
        }
        Some(legs)
    }
}
```

- [ ] **Step 4: Register the module + re-export**

In `src/lib.rs` add `pub mod loop_solver;` (after `pub mod solver;`) and add to the existing re-export line: `pub use loop_solver::{LoopSolver, LoopSolverConfig, LoopSolution};`

- [ ] **Step 5: Run tests**

Run: `cargo test --lib loop_solver 2>&1 | tail -20`
Expected: PASS (`test_sizes_profitable_triangle`, `test_no_arbitrage_returns_empty`).

> If a test fails because `simulate_cycle_amount_indexed` rejects a leg, read `src/tx_decomposer.rs:282` and confirm the leg field names/quote path; adjust the routing construction, not the test's intent.

- [ ] **Step 6: Commit**

```bash
git add src/loop_solver.rs src/lib.rs
git commit -m "feat: add loop_solver (negative-cycle enumeration + input optimization)"
```

---

## Task 3: Engine strategy split + one-line toggle

Split `route_from_topology` into (a) refresh/filter (unchanged), (b) a swappable **strategy** that returns a common `StrategyOutput`, toggled by commenting one line, and (c) a shared **downstream** that runs on-chain simulation and builds `RouteReport`.

**Files:**
- Modify: `src/engine.rs` (`route_from_topology` ~lines 501-818)

- [ ] **Step 1: Add the `StrategyOutput` struct**

In `src/engine.rs`, above `impl<P: Provider ...> Engine<P>`:

```rust
/// Output of a routing strategy (loop solver or MPO), consumed by the shared
/// downstream (on-chain simulation + RouteReport build).
struct StrategyOutput {
    /// Candidate cycles to validate on-chain.
    cycles: Vec<Vec<TradeInstruction>>,
    /// Flattened legs (RouteReport.raw_mpo_instructions).
    raw_instructions: Vec<TradeInstruction>,
    /// Pool set the cycles were produced against (MPO may have filtered it).
    pools: Vec<AnyPool>,
    /// Warm-start log-prices by token (empty for the loop path).
    solution_map: HashMap<Address, f64>,
}
```

- [ ] **Step 2: Add `route_via_loop_solver`**

Add a method on the `Engine` impl. It needs no oracle/RPC:

```rust
fn route_via_loop_solver(
    &self,
    pools: Vec<AnyPool>,
    profit_token: Address,
) -> StrategyOutput {
    use crate::loop_solver::{LoopSolver, LoopSolverConfig};
    let sol = LoopSolver::new(&pools, profit_token, LoopSolverConfig::default()).solve();
    tracing::info!("loop solver produced {} candidate cycles", sol.cycles.len());
    StrategyOutput {
        cycles: sol.cycles,
        raw_instructions: sol.raw_instructions,
        pools,
        solution_map: HashMap::new(),
    }
}
```

- [ ] **Step 3: Extract the existing MPO path into `route_via_mpo`**

Move the existing body of `route_from_topology` that runs the solver — from `let mut solver = Solver::new(...)` (~line 528) through the production of `reconstructed_cycles` (the `decompose_flow_with_pools` call, ~line 630) and `instructions` and `solution_map` — into a new async method:

```rust
async fn route_via_mpo<C: Provider>(
    &self,
    pools: Vec<AnyPool>,
    profit_token: Address,
    config: &SolverConfig,
    chainlink_provider: &C,
    warm_start: Option<&HashMap<Address, f64>>,
) -> Result<StrategyOutput, ArlandaError> {
    // ... existing Solver::new + fetch_initial_log_prices_with_fallback +
    // solve_marginal_prices + extract_arbitrage + decompose_flow_with_pools ...
    // (relocate the current code verbatim; it already computes `instructions`,
    //  `reconstructed_cycles`, `solution_map`, and the filtered `solver.pools`.)
    Ok(StrategyOutput {
        cycles: reconstructed_cycles,
        raw_instructions: instructions,
        pools: solver.pools.clone(),
        solution_map,
    })
}
```

Keep the existing diagnostics/JSON dumps inside this method.

- [ ] **Step 4: Extract the shared downstream into `finalize_route`**

Move the per-cycle on-chain simulation + profitability filter + `RouteReport` build (current ~lines 634-817) into:

```rust
async fn finalize_route(
    &self,
    out: StrategyOutput,
    profit_token: Address,
) -> Result<(RouteReport, HashMap<Address, f64>), ArlandaError> {
    let provider = &self.enumerator.provider;
    let pool_idx = tx_decomposer::build_pool_index(&out.pools);
    let mut final_reconstructed_cycles = Vec::new();
    let mut estimated_net_profit_u256 = U256::ZERO;

    for cycle in out.cycles.iter() {
        let valid = !cycle.is_empty()
            && cycle[0].token_in == profit_token
            && cycle.last().map(|l| l.token_out) == Some(profit_token)
            && cycle.windows(2).all(|w| w[0].token_out == w[1].token_in);
        if !valid { continue; }
        if tx_decomposer::simulate_cycle_amount_indexed(cycle[0].amount_in, cycle, &pool_idx).is_err() { continue; }
        let (final_out, simulated_legs) =
            match tx_decomposer::simulate_cycle_amount_onchain(cycle[0].amount_in, cycle, &out.pools, provider).await {
                Ok(v) => v,
                Err(_) => continue,
            };
        if final_out <= cycle[0].amount_in { continue; }
        let profit = final_out - cycle[0].amount_in;
        estimated_net_profit_u256 = estimated_net_profit_u256.saturating_add(profit);
        final_reconstructed_cycles.push(simulated_legs);
    }

    if final_reconstructed_cycles.is_empty() {
        return Err(ArlandaError::NoArbitrageFound);
    }

    let pool_info: HashMap<Address, (DexType, u32)> = out.pools.iter().map(|p| {
        let meta = p.metadata();
        let fee = if let AnyPool::UniswapV3(v3) = p { v3.fee_ppm } else { 0 };
        (meta.id, (meta.dex_type, fee))
    }).collect();

    let report = RouteReport {
        instructions: final_reconstructed_cycles,
        raw_mpo_instructions: out.raw_instructions,
        profit_token,
        estimated_net_profit: estimated_net_profit_u256,
        pool_info,
        pools: out.pools,
    };
    Ok((report, out.solution_map))
}
```

> This drops the price-normalized profit weighting from the MPO path. Profit is now in raw `profit_token` wei (profit_token price = 1.0 by definition), which matches the previous behavior for the profit token. Keep any tracing you want; remove the now-unused `prices_for_extract` references from the downstream.

- [ ] **Step 5: Rewrite `route_from_topology` body to wire the toggle**

Replace the body after the dust-liquidity filter with:

```rust
    // === Strategy selection — comment ONE line to switch ===
    let out = self.route_via_loop_solver(pools, profit_token);
    // let out = self.route_via_mpo(pools, profit_token, &config, chainlink_provider, warm_start).await?;

    self.finalize_route(out, profit_token).await
```

Keep the `SolverConfig` setup above it so the MPO line compiles when uncommented. The loop line ignores `chainlink_provider`/`warm_start`/`config`; silence unused warnings with `let _ = (&config, chainlink_provider, warm_start);` when the loop path is active.

- [ ] **Step 6: Build**

Run: `cargo build --bin arlanda 2>&1 | grep -E "^error" | head; echo done`
Expected: `done` with no `error` lines. Fix any moved-code reference errors (types/vars) until it builds.

- [ ] **Step 7: Commit**

```bash
git add src/engine.rs
git commit -m "feat: swappable loop/MPO strategy in route_from_topology (one-line toggle)"
```

---

## Task 4: End-to-end verification (manual)

- [ ] **Step 1: Run with the loop solver (default)**

Run (mainnet fork must be reachable, or set CHAIN/RPC accordingly):
```bash
RUST_LOG=info CHAIN=optimism cargo run --bin arlanda 2>&1 | grep -E "loop solver produced|pools after liquidity filter|cycle simulation|estimated profit|no arbitrage|Engine flow failed" | head
```
Expected: see `loop solver produced N candidate cycles`, refresh completes, downstream runs (either profitable cycles or a clean `no arbitrage route found` — not a panic/Multicall error).

- [ ] **Step 2: Toggle back to MPO and confirm parity**

In `src/engine.rs`, comment the loop line and uncomment the MPO line (Step 5). Rebuild and run the same command. Expected: the original LM path runs (`LM Iter 0 ...`) end-to-end. Then revert to the loop line as the default.

- [ ] **Step 3: Commit any toggle-default decision**

```bash
git add src/engine.rs
git commit -m "chore: default route_from_topology to loop solver"
```

---

## Self-Review Notes

- **Spec coverage:** This plan implements the spec's core (negative-cycle enumeration + input optimization + swappable strategy + shared downstream). Deferred by design: `Pool::spot_rate` analytic rates (Task 1 keeps topology's probe-based rate; candidates are only ranked — sizing + on-chain sim determine actual profit), GPU/wgpu sizing, and auto pool-count threshold (replaced by the one-line toggle per user request). These are follow-up plans.
- **Type consistency:** `StrategyOutput` fields are produced identically by both `route_via_loop_solver` and `route_via_mpo` and consumed by `finalize_route`. `LoopSolution` → `StrategyOutput` mapping is 1:1.
- **Placeholder check:** `route_via_mpo` Step 3 relocates existing code rather than reproducing ~300 lines; the engineer moves the current `route_from_topology` body verbatim. All NEW code (loop_solver, finalize_route, toggle) is shown in full.
