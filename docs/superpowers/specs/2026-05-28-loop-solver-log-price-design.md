# Design: Loop Solver (log-price-sum cycle routing) as a swappable alternative to MPO

**Date**: 2026-05-28
**Branch target**: `feature/pool-trait-phase-1a`
**Scope**: New routing strategy + `Pool::spot_rate` + engine integration

---

## Problem

The engine currently has exactly one routing strategy: Marginal Price
Optimization (MPO). `route_from_topology` always fetches oracle prices, runs
the Levenberg–Marquardt solver (`solve_marginal_prices`) to find equilibrium
marginal prices over **all** tokens, extracts per-pool deltas
(`extract_arbitrage`), decomposes the aggregate flow into atomic cycles, and
finally validates each cycle on-chain.

MPO is powerful (it co-optimizes flow across overlapping routes) but it is:
- **Heavy** — iterative non-linear solve, oracle dependency, USD-price
  fetching, warm-start bookkeeping.
- **Fragile on small/odd pool sets** — extreme price ratios, 1:1 wrappers, and
  ill-conditioned Jacobians can stall convergence.

For the common case (a bounded pool set), a classic graph approach is simpler
and more robust: model each directed swap as an edge with weight
`w = -ln(rate)`, then a cyclic arbitrage exists iff a cycle has `Σw < 0` (the
product of post-fee rates exceeds 1). The profitability of a loop is computed
by **summing log-prices around it** — no oracle prices, no global non-linear
solve.

The repo already contains the seed of this in `src/topology.rs`
(`build_graph` + `discover_candidates`: Bellman–Ford negative-cycle detection
with budgeted DFS, dedup, and top-k diverse selection) — but it is **dead
code**: never called by the engine, uses small *probe swaps* to estimate edge
rates (size-dependent approximation), still references the old `fee_bps` unit,
and produces only un-sized `CandidateCycle`s.

## Goal

Add a **Loop Solver** as a swappable alternative to MPO, selected
automatically when `pools.len() <= loop_solver_max_pools`. It:
1. Builds the swap graph using **analytic spot (marginal) rates including
   fees** — not probe swaps.
2. Finds profitable cycles via the existing budgeted negative-cycle search
   (reused from `topology.rs`), scoring each by its log-price sum.
3. **Sizes** each profitable cycle with a numerical search for the
   profit-maximizing input amount.
4. Emits sized `Vec<TradeInstruction>` cycles into the **same downstream**
   (on-chain simulation + profit filter + `RouteReport`) that MPO feeds.

### Non-goals / accepted trade-offs

- The Loop Solver sizes each cycle **independently**. It does **not**
  co-optimize the interaction of multiple cycles that share a pool (that is
  MPO's strength). This is the accepted trade-off for choosing the loop path.
- Cycle enumeration is **budget-bounded**, not exhaustive. With
  `loop_solver_max_pools = 1024`, full simple-cycle enumeration would be
  exponential; we reuse the `search_budget` / `max_hops` / top-k machinery
  from `topology.rs` to keep it bounded.
- **GPU is used for the sizing landscape only, not for negative-cycle
  detection.** A GPU multi-source Bellman-Ford kernel is out of scope for now
  (detection is cheap at this scale; float-atomic relaxation in WGSL is a larger
  lift). Revisit only if profiling shows discovery is the bottleneck on very
  large graphs.

---

## Configuration

Add to `SolverConfig` (in `src/solver.rs`):

| Field | Default | Meaning |
|-------|---------|---------|
| `loop_solver_max_pools` | `1024` | If `pools.len() <= this`, use the Loop Solver; otherwise MPO. |
| `loop_max_hops` | `8` | Max edges per cycle (matches `TopologyConfig::max_hops`). |
| `loop_max_candidates` | `64` | Max distinct cycles to size per solve (caps the sizing cost). |
| `loop_search_budget` | `50_000` | DFS/relaxation iteration budget for cycle discovery. |
| `loop_size_grid` | `256` | Coarse x-grid resolution for the (GPU-batched) sizing landscape. |
| `loop_size_refine_iters` | `40` | CPU f64 ternary-refine iterations within the winning bracket. |

`min_profit_token_value` (existing) is reused as the profitability floor for an
accepted cycle.

---

## Component 1: `Pool::spot_rate`

Add to the `Pool` trait (`src/pool.rs`) and the `AnyPool` dispatch enum:

```rust
/// Instantaneous (infinitesimal-swap) marginal exchange rate for `token_in → token_out`,
/// **including the pool fee**, expressed in decimals-adjusted human units:
/// "human-units of token_out received per 1 human-unit of token_in".
///
/// Returns `None` if the pair is unsupported, the pool is stale, or there is
/// no usable liquidity / a non-finite result.
fn spot_rate(&self, token_in: Address, token_out: Address) -> Option<f64>;
```

**Convention** (matches `topology.rs`'s existing rate adjustment): the returned
value already includes the `10^(d_in - d_out)` decimals factor and the post-fee
multiplier `(1 - fee_ppm / 1_000_000)`.

Per-pool-type formulas (`r_in`/`r_out` = reserves on the in/out side):

| Pool type | Raw marginal rate (token_out/token_in) | Notes |
|-----------|----------------------------------------|-------|
| UniswapV2, Velodrome V1/V2 Volatile | `(r_out / r_in)` | constant-product limit |
| UniswapV3, Velodrome Slipstream | `(sqrt_price_x96 / 2^96)^2` for 0→1, reciprocal for 1→0 | from current sqrt price |
| Curve, Velodrome V1/V2 Stable | `dy/dx` of the stableswap invariant at current reserves | analytic derivative |
| Identity, Sky, Aave | peg / fixed rate (often `1`) | wrapper / fixed-rate |

Final returned value = `raw_rate * (1 - fee_ppm / 1_000_000) * 10^(d_in - d_out)`.

**Sanity invariant (testable):** `spot_rate` must approximately equal the
effective rate of a *very small* `quote_swap` (`amount_out / amount_in`,
decimals-adjusted) — they converge as probe size → 0.

> Around a closed cycle the decimals factors telescope to 1 (each token appears
> once as numerator and once as denominator), so the decimals convention does
> not affect cycle detection — but it is kept for human-readable per-edge rates
> and to match `topology.rs`.

---

## Component 2: `src/loop_solver.rs`

```rust
pub struct LoopSolver<'a> {
    pools: &'a [AnyPool],
    profit_token: Address,
    cfg: LoopSolverConfig,   // derived from SolverConfig fields above
}

pub struct LoopSolution {
    /// Sized, atomic, profit_token → … → profit_token cycles.
    pub cycles: Vec<Vec<TradeInstruction>>,
    /// Flattened legs (for RouteReport.raw_mpo_instructions parity).
    pub raw_instructions: Vec<TradeInstruction>,
}

impl<'a> LoopSolver<'a> {
    pub fn new(pools: &'a [AnyPool], profit_token: Address, cfg: LoopSolverConfig) -> Self;
    pub fn solve(&self) -> LoopSolution;
}
```

### 2a. Graph construction (adapt `topology.rs::build_graph`)

Build a `PoolGraph` where each directed edge weight is `w = -ln(spot_rate)`:
- For each pool, query `spot_rate(t0, t1)` and `spot_rate(t1, t0)`; skip an edge
  whose rate is `None`, non-finite, or `<= 0`.
- This **replaces** the probe-quote logic and the separate `fee_bps` parameter
  in `marginal_weight` — `spot_rate` already folds in the fee. (`build_graph`
  is updated to take `spot_rate`; the stale `fee_bps` field on `GraphEdge` /
  `marginal_weight`'s fee arg are removed or set from `fee_ppm`.)

### 2b. Cycle discovery (reuse `topology.rs::discover_candidates`)

Run the existing budgeted Bellman–Ford negative-cycle search + DFS fallback +
`dedup_cycles` (canonical rotation) + `select_topk_diverse`. Filter to cycles
that **pass through `profit_token`** (the bot enters and exits in
`profit_token`); rotate each kept cycle so it starts at `profit_token`. A cycle
is a candidate iff `total_weight < 0` (i.e. `Σ ln(rate) > 0`). Cap to
`loop_max_candidates`.

### 2c. Sizing (two-stage: coarse landscape → f64 refine)

Each candidate is a routing cycle: `Vec<TradeInstruction>` with `pool_id` /
`token_in` / `token_out` set and amounts as placeholders.
(`simulate_cycle_amount_indexed` re-quotes each leg from `amount_in`, using only
the routing — confirmed in `tx_decomposer.rs:282`.) Objective:
`profit(x) = f64(out) - f64(x)`, where `out` is the result of walking the cycle
from input `x`. Bracket: log-spaced `x ∈ [x_min, x_max]`, where `x_max` ≈ a small
fraction of the binding (smallest) input-side reserve along the path and `x_min`
is a dust floor.

**Stage 1 — coarse landscape (batched, GPU when available):** evaluate
`profit(x)` over a grid of `loop_size_grid` log-spaced `x` values for **all**
candidate cycles at once, and take the per-cycle argmax `x*` and its neighbors
as the refine bracket. This stage is the GPU target (see Component 4); on the
CPU fallback it is a plain parallel grid evaluation.

**Stage 2 — f64 refine (CPU):** within `[x*_left, x*_right]`, run a
`loop_size_refine_iters` ternary search in **f64** using
`simulate_cycle_amount_indexed` (full-precision pool math) to land the final
size and obtain the exact `simulated_legs`.

Accept the cycle iff best `profit > 0` and `>= min_profit_token_value`
(profit_token-denominated, since the loop opens and closes in `profit_token`).
Emit the refined `x`'s `simulated_legs` as the sized cycle.

`profit(x)` is unimodal for standard AMM cycles, so the grid-then-ternary scheme
is valid. The GPU stage is f32 and only narrows the bracket; the f64 refine and
the downstream on-chain simulation give the authoritative numbers — consistent
with the repo's existing "GPU coarse → on-chain refine" philosophy. A failing
`quote_swap` at some `x` ⇒ `profit(x) = -∞`.

---

## Component 3: Engine integration (`src/engine.rs`)

Refactor `route_from_topology` into three stages:

1. **Pre (shared, unchanged):** `refresh_pools` (per `RefreshMode`) + dust
   liquidity filter.

2. **Strategy (swappable):** each strategy returns a common struct so the
   downstream is identical regardless of which ran:
   ```rust
   struct StrategyOutput {
       cycles: Vec<Vec<TradeInstruction>>,   // candidate cycles to validate
       raw_instructions: Vec<TradeInstruction>,
       pools: Vec<AnyPool>,                  // effective pool set used (see below)
       solution_map: HashMap<Address, f64>,  // warm-start data; empty for loop path
   }

   let out = if pools.len() <= config.loop_solver_max_pools {
       self.route_via_loop_solver(pools, profit_token, &config)             // NEW
   } else {
       self.route_via_mpo(pools, profit_token, &config,
                          chainlink_provider, warm_start).await?            // existing path, extracted
   };
   ```
   - **Loop path:** `LoopSolver::new(&out.pools, profit_token, cfg).solve()`.
     **No oracle fetch / no warm-start.** `pools` = the input set (no oracle
     filtering); `solution_map` = empty.
   - **MPO path:** existing oracle fetch → `solve_marginal_prices` →
     `extract_arbitrage` → `decompose_flow_with_pools`. `pools` = `solver.pools`
     (which MPO may have **filtered**, dropping tokens with no oracle price);
     `solution_map` = the solved per-token log-prices for the next warm-start.

   Returning `pools` in the struct is required because the MPO path mutates /
   filters its pool set, and the downstream (`simulate_cycle_amount_onchain`,
   `pool_info`, `RouteReport.pools`) must operate on the exact set the strategy
   produced cycles against.

3. **Downstream (shared, extracted to a helper):** given `out`, for each
   candidate cycle validate via `simulate_cycle_amount_onchain` (against
   `out.pools`), filter by profitability, accumulate `estimated_net_profit`,
   build `RouteReport`. For the loop path the profit is already
   profit_token-denominated (price factor = 1.0), consistent with the existing
   accumulation. Empty `cycles` ⇒ `NoArbitrageFound`, same as today.

The engine caches `out.solution_map` for the next warm-start (empty for the loop
path simply means the next call also cold-starts its strategy — harmless, since
the loop path needs no warm-start).

The replaceability seam is two private methods (`route_via_loop_solver`,
`route_via_mpo`) behind a pool-count branch, plus a shared downstream helper.
A `RouteStrategy` trait is intentionally **not** introduced yet (YAGNI — extract
one only if a third strategy appears).

---

## Component 4: GPU acceleration of the sizing landscape

Cycle **discovery stays on CPU** (negative-cycle search on ~2k edges is already
sub-millisecond; GPU launch/transfer overhead would dominate). The GPU target is
**Stage 1 of sizing** — the batched coarse `profit(x)` landscape — which is
embarrassingly parallel (`candidates × loop_size_grid` independent cycle walks)
and maps directly onto the existing `WgpuAccelerator` / `GpuPool` design.

### New kernel: `shaders/cycle.wgsl` + `WgpuAccelerator::batch_simulate_cycles`

- **Thread = `(cycle_idx, x_idx)`.** Each thread loads the candidate `x` and
  walks the cycle's legs, applying the per-pool-type swap function. The existing
  WGSL swap math (`uniswap_v2.wgsl`, `uniswap_v3.wgsl`, `curve.wgsl`) is reused;
  the new kernel adds only the *leg-chaining* loop.
- **Inputs:** the existing `GpuPool[]`, a flattened **leg table**
  (`per cycle: [(pool_idx, direction)]` + offsets), and the `x`-grid. **Output:**
  `out` (→ `profit`) per `(cycle, x)`. Workgroup layout mirrors
  `batch_compute_residuals` (x over legs/grid, y over cycles).
- **Precision:** f32, like the existing accelerator. The GPU result only selects
  the refine bracket; Stage 2 (f64) and on-chain sim are authoritative.

### GPU-eligibility (correctness boundary)

`GpuPool` only encodes pool types with WGSL kernels — today `UniswapV2` (0),
`Curve` (1), `UniswapV3` (2); everything else maps to `99` (unknown). A cycle is
**GPU-eligible only if every leg's pool type has a kernel.** The loop solver
partitions candidates:
- **GPU-eligible cycles** → Stage 1 on GPU (if an accelerator is present).
- **Ineligible cycles** (any Velodrome / Sky / Aave / Identity / V4 leg) **or no
  accelerator** → Stage 1 on CPU (parallel grid eval).

Both partitions share the identical Stage 2 (f64 CPU refine), so results are
consistent regardless of which path computed the coarse landscape.

`WgpuAccelerator` is created lazily/optionally exactly as today
(`Solver::enable_acceleration`); absence is a clean CPU fallback, never an error.

---

## Error handling & edge cases

- `spot_rate` `None`/non-finite/≤0 ⇒ edge skipped during graph build.
- Empty graph or no negative cycle ⇒ empty `LoopSolution` ⇒ `NoArbitrageFound`.
- Sizing: clamp `x` to `[x_min, x_max]`; `quote_swap` errors map to `-∞`
  profit; reject cycles whose optimum is ≤ 0 or below `min_profit_token_value`.
- Duplicate cycles (rotations / direction) collapsed by `canonical_pool_cycle`
  before sizing, so each distinct loop is sized once.
- Candidate count capped by `loop_max_candidates`; discovery capped by
  `loop_search_budget` / `loop_max_hops`.

---

## Testing

**Unit — `spot_rate`:** for each pool type, assert `spot_rate(in,out)` ≈
effective rate of a tiny `quote_swap` (decimals-adjusted) within tolerance;
assert `None` on stale / unsupported pair / zero reserve.

**Unit — discovery:** hand-built 2–3 pool triangle with a known cyclic arb ⇒
`LoopSolver` finds the cycle with `Σ ln(rate) > 0`; a balanced (no-arb) triangle
⇒ no candidate.

**Unit — sizing:** a V2×V2 two-pool arb with a closed-form optimal input ⇒
the grid-then-f64-refine result matches the analytic optimum within tolerance;
profit at optimum > profit at bracket ends.

**Unit — GPU/CPU sizing parity:** for a GPU-eligible cycle, the GPU coarse
landscape + f64 refine lands the same bracket/size as the pure-CPU path within
tolerance. Skips gracefully when no accelerator is present. Assert that a cycle
containing a non-kernel pool type is routed to the CPU partition.

**Integration — strategy selection:** `route_from_topology` with
`pools.len() <= loop_solver_max_pools` exercises the loop path and produces
on-chain-validated cycles **without** issuing oracle RPCs; with a forced low
threshold and a larger pool set, the MPO path is selected. Existing MPO tests
must remain green (no regression).

---

## File-level change summary

| File | Change |
|------|--------|
| `src/pool.rs` | Add `spot_rate` to `Pool` trait + `AnyPool` dispatch. |
| `src/pools/*.rs` | Implement `spot_rate` per pool type. |
| `src/loop_solver.rs` | **New** — `LoopSolver`, `LoopSolution`, `LoopSolverConfig`, two-stage sizing (GPU-eligible partition + CPU refine). |
| `src/pools/*.rs` | Implement `spot_rate` per pool type. |
| `src/topology.rs` | Generalize `build_graph` to take `spot_rate`; drop/repair stale `fee_bps` usage; expose discovery for reuse. |
| `src/solver.rs` | Add `loop_*` fields to `SolverConfig`. |
| `src/accelerator/wgpu_backend.rs` | **New** `batch_simulate_cycles` (coarse `profit(x)` landscape). |
| `src/accelerator/shaders/cycle.wgsl` | **New** — leg-chaining kernel reusing v2/v3/curve swap fns. |
| `src/engine.rs` | Split `route_from_topology` into pre / strategy / downstream; add `route_via_loop_solver`, extract `route_via_mpo`, share downstream helper. |
| `src/lib.rs` | Register `loop_solver` module. |
