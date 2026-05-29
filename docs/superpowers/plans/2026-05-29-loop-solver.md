# Loop Solver (negative-cycle enumeration + input optimization) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Add a loop solver that enumerates negative-weight cycles and optimizes the input amount per cycle, shipped as a **separate `loopbot` binary** that reuses the arlanda library — leaving the existing MPO/LM `arlanda` binary untouched.

**Architecture:** Reuse the existing (currently dead) `topology.rs` budgeted negative-cycle search to produce candidate cycles, then for each cycle anchored at `profit_token` run a numeric input-size optimization via the in-memory cycle simulator. Orchestration lives in a dedicated binary `src/bin/loopbot.rs` (discover → refresh → loop solve → on-chain sim), reusing shared discovery wiring and a thin `Engine::discover_and_refresh`. `engine.rs`'s MPO route is **not modified**, so the two solvers run as independent binaries (`arlanda` = MPO/LM, `loopbot` = loop). Worked on branch `feature/loop-solver` in an isolated worktree. CPU-only first; GPU sizing and analytic `Pool::spot_rate` are explicit follow-ups (see spec `docs/superpowers/specs/2026-05-28-loop-solver-log-price-design.md`).

**Tech Stack:** Rust, alloy, tokio. Reuses `src/topology.rs` (Bellman-Ford negative cycles), `src/tx_decomposer.rs` (`simulate_cycle_amount_indexed` / `_onchain`), discovery + `PoolEnumerator` refresh.

---

## File Structure

| File | Responsibility | Change |
|------|----------------|--------|
| `src/topology.rs` | Build swap graph + enumerate negative cycles | Modify: wire into crate, fix `fee_bps`→`fee_ppm` so it compiles |
| `src/lib.rs` | Crate module list + re-exports | Modify: add `pub mod topology;`, `pub mod loop_solver;`, `pub mod discovery_setup;` |
| `src/loop_solver.rs` | `LoopSolver`: candidates → profit_token-anchored routing → input optimization → sized cycles | Create |
| `src/discovery_setup.rs` | `configure_discoveries(engine, chain)` — discovery wiring shared by both binaries (extracted from `main.rs`) | Create |
| `src/engine.rs` | Thin public `discover_and_refresh` (additive; MPO route untouched) | Modify (additive only) |
| `src/main.rs` | Call `configure_discoveries` instead of inline block | Modify |
| `src/bin/loopbot.rs` | Loop-solver binary: discover → refresh → solve → on-chain sim | Create |

Out of scope (follow-ups, do NOT implement here): `Pool::spot_rate` analytic rates, GPU/wgpu sizing, auto pool-count threshold, in-engine toggle (superseded by the separate binary).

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

## Task 3: `loopbot` binary (separate entry point; engine untouched)

Build the loop solver as its **own binary** that reuses the arlanda library for discovery, pool refresh, and on-chain simulation. The MPO `route_from_topology` in `engine.rs` is **left untouched** — the two solvers are independent binaries: `arlanda` (MPO/LM, existing) and `loopbot` (loop). No toggle needed; run whichever binary.

**Files:**
- Create: `src/discovery_setup.rs` (discovery wiring shared by both binaries)
- Modify: `src/lib.rs` (add `pub mod discovery_setup;`)
- Modify: `src/main.rs` (call the shared helper instead of its inline block)
- Modify: `src/engine.rs` (add a thin public `discover_and_refresh` — additive only)
- Create: `src/bin/loopbot.rs`

- [ ] **Step 1: Extract discovery wiring into `src/discovery_setup.rs`**

Create `src/discovery_setup.rs` and **relocate** `main.rs`'s discovery-setup block into it, parameterized on `(engine, chain)`. That block is the subgraph-URL building (`subgraph_url`, `v3_subgraph_url`, `v4_subgraph_url`, `velodrome_subgraph_url`, `velodrome_slipstream_subgraph_url`, `velodrome_v2_subgraph_url`) plus all the `engine.add_discovery(...)` calls and the `chain_uses_slipstream` routing. Move it **verbatim** (preserving the OP/Base Slipstream routing) into:

```rust
use alloy::providers::Provider;
use crate::engine::{Chain, Engine};
use crate::constants;

/// Register all configured pool-discovery sources for `chain` on `engine`.
/// Shared by the `arlanda` (MPO) and `loopbot` (loop) binaries so both solvers
/// see an identical pool set.
pub fn configure_discoveries<P: Provider + Clone + 'static>(engine: &mut Engine<P>, chain: Chain) {
    let config = constants::get_config(chain);
    // <relocated main.rs discovery block: build the *_subgraph_url values from
    //  env overrides / config ids via constants::build_subgraph_url(id, KEY),
    //  then engine.add_discovery(...) for V2/V3/V4 + Velodrome Slipstream +
    //  VelodromeV2Messari, preserving the `chain_uses_slipstream` routing.>
    let _ = config; // referenced by the relocated block
}
```

Then add `pub mod discovery_setup;` to `src/lib.rs` and re-export: `pub use discovery_setup::configure_discoveries;`.

- [ ] **Step 2: Make `main.rs` call the shared helper, then build**

In `src/main.rs`, delete the inline discovery-setup block (the one you relocated) and replace it with:

```rust
    arlanda::discovery_setup::configure_discoveries(&mut engine, chain);
```

Run: `cargo build --bin arlanda 2>&1 | grep -E "^error" | head; echo done`
Expected: `done`, no `error` lines (the existing `arlanda` binary still wires the same discoveries).

- [ ] **Step 3: Add `Engine::discover_and_refresh` (thin, additive)**

In `src/engine.rs`, add a public method on the `Engine` impl (it reuses the existing private `discover_topology` + the enumerator refresh; the dust filter mirrors `route_from_topology`):

```rust
/// Discover the pool topology, refresh reserves, and drop dust V3 pools.
/// Used by the loop-solver binary; leaves the MPO route path untouched.
pub async fn discover_and_refresh(
    &self,
    chain: Chain,
    profit_token: Address,
) -> Result<Vec<AnyPool>, ArlandaError> {
    let mut pools = self.discover_topology(chain, profit_token).await;
    if pools.is_empty() {
        return Ok(pools);
    }
    self.enumerator.refresh_pools(&mut pools).await?;
    let min_v3_liquidity: u128 = 1_000_000_000_000u128;
    pools.retain(|p| match p {
        AnyPool::UniswapV3(v3) => v3.liquidity >= min_v3_liquidity,
        _ => true,
    });
    Ok(pools)
}
```

- [ ] **Step 4: Create the `loopbot` binary**

Create `src/bin/loopbot.rs` (Cargo auto-discovers `src/bin/*.rs`; no Cargo.toml change needed):

```rust
//! `loopbot`: standalone loop-solver entry point. Reuses the arlanda library for
//! discovery, pool refresh, and on-chain simulation. The MPO `arlanda` binary is
//! left untouched — run `cargo run --bin loopbot` to use the loop solver.

use alloy::primitives::{Address, U256};
use alloy::providers::ProviderBuilder;
use url::Url;
use arlanda::{Chain, Engine, constants};
use arlanda::loop_solver::{LoopSolver, LoopSolverConfig};
use arlanda::discovery_setup::configure_discoveries;
use arlanda::tx_decomposer;

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt::init();

    let chain = std::env::var("CHAIN").ok().map(|s| match s.to_lowercase().as_str() {
        "arbitrum" => Chain::Arbitrum,
        "optimism" => Chain::Optimism,
        "base" => Chain::Base,
        "polygon" => Chain::Polygon,
        _ => Chain::Ethereum,
    }).unwrap_or(Chain::Ethereum);
    let config = constants::get_config(chain);

    let rpc_url = std::env::var("RPC_URL")
        .unwrap_or_else(|_| config.default_rpc_endpoints[0].to_string());
    let provider = ProviderBuilder::new()
        .connect_http(Url::parse(&rpc_url).expect("invalid RPC_URL"));

    let profit_token: Address = std::env::var("PROFIT_TOKEN").ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(config.weth);

    let mut engine = Engine::new(provider.clone());
    configure_discoveries(&mut engine, chain);

    let pools = match engine.discover_and_refresh(chain, profit_token).await {
        Ok(p) => p,
        Err(e) => { eprintln!("discover/refresh failed: {e}"); return; }
    };
    println!("loopbot: {} pools after refresh (chain={:?}, profit_token={:?})",
        pools.len(), chain, profit_token);

    let sol = LoopSolver::new(&pools, profit_token, LoopSolverConfig::default()).solve();
    println!("loopbot: {} candidate cycles from loop solver", sol.cycles.len());

    let mut ok = 0usize;
    let mut profit_total = U256::ZERO;
    for cycle in &sol.cycles {
        match tx_decomposer::simulate_cycle_amount_onchain(cycle[0].amount_in, cycle, &pools, &provider).await {
            Ok((out, _)) if out > cycle[0].amount_in => {
                let p = out - cycle[0].amount_in;
                profit_total = profit_total.saturating_add(p);
                ok += 1;
                println!("  profitable: hops={}, in={}, out={}, profit={}",
                    cycle.len(), cycle[0].amount_in, out, p);
            }
            _ => {}
        }
    }
    println!("loopbot: {ok} on-chain-profitable cycles; total profit {profit_total} (profit_token wei)");
}
```

- [ ] **Step 5: Build both binaries**

Run: `cargo build 2>&1 | grep -E "^error" | head; echo done`
Expected: `done`, no `error` lines (both `arlanda` and `loopbot` compile).

- [ ] **Step 6: Commit**

```bash
git add src/discovery_setup.rs src/lib.rs src/main.rs src/engine.rs src/bin/loopbot.rs
git commit -m "feat: loopbot binary (loop solver) reusing discovery/refresh/sim; extract discovery_setup"
```

---

## Task 4: End-to-end verification (manual)

- [ ] **Step 1: Run the loop solver**

```bash
RUST_LOG=info CHAIN=optimism cargo run --bin loopbot 2>&1 | grep -E "loopbot:|profitable:|discover/refresh failed|panicked" | head -20
```
Expected: `loopbot: N pools after refresh`, `loopbot: M candidate cycles`, then either `profitable:` lines or `0 on-chain-profitable cycles` — not a panic. (On a quiet block, 0 profitable is a legitimate result.)

- [ ] **Step 2: Sanity-check against the MPO binary**

```bash
RUST_LOG=info CHAIN=optimism cargo run --bin arlanda 2>&1 | grep -E "extracted|cycle simulation|no arbitrage|Engine flow failed" | head
```
Expected: the original MPO/LM path still runs (untouched). The two binaries are independent; differing cycle counts are expected (loop enumerates cycles directly; MPO solves marginal prices).

- [ ] **Step 3: Finish the branch**

Use `superpowers:finishing-a-development-branch` to decide merge/PR/keep for `feature/loop-solver`.

---

## Self-Review Notes

- **Spec coverage:** Implements the spec's core (negative-cycle enumeration + input optimization) as an isolated binary. Deferred by design: `Pool::spot_rate` analytic rates (Task 1 keeps topology's probe-based rate; candidates are only ranked — sizing + on-chain sim determine actual profit), GPU/wgpu sizing, auto pool-count threshold. The one-line in-engine toggle was dropped in favor of a **separate binary** (`loopbot`) per the user's "separate files / separate branch" decision — the MPO `engine.rs` route is untouched.
- **Type consistency:** `loopbot` consumes `LoopSolver::solve() -> LoopSolution { cycles, raw_instructions }` (Task 2) and `tx_decomposer::simulate_cycle_amount_onchain` (existing, public). `Engine::discover_and_refresh` returns `Vec<AnyPool>` consumed directly by `LoopSolver::new`.
- **Placeholder check:** `configure_discoveries` Step 1 relocates the existing main.rs discovery block (large, existing) rather than reproducing it; its signature + call site are shown. All other NEW code (`discover_and_refresh`, `loopbot.rs`) is shown in full.
