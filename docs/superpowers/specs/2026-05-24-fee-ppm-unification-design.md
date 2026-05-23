# Design: Fee Rate Unification (bps → ppm) + Solver Correctness Fixes

**Date**: 2026-05-24  
**Branch target**: `feature/pool-trait-phase-1a`  
**Scope**: Correctness Phase A

---

## Problem

Two bugs were identified in the solver correctness layer:

1. **`fee_bps` unit mismatch** — Pool structs and `PoolMetadata` use a field named `fee_bps`, but the actual unit varies by pool type. V2-style pools store basis points (10000 = 100%), while V3-style pools (UniswapV3, VelodromeSlipstream) store parts-per-million (1,000,000 = 100%). This is not enforced by the type system and has already caused a real bug (see #2).

2. **`VelodromeSlipstream::compute_delta` ignores fee** — All other pool types (`UniswapV2`, `VelodromeV1/V2 Volatile/Stable`, `Curve`, `Aave`) apply a dead zone in `compute_delta`: if the market price difference is smaller than the fee, no trade is emitted. `VelodromeSlipstream` always returns a non-zero delta even for sub-fee price differences. This causes phantom arbitrage in the solver, making it converge to incorrect equilibria when Slipstream pools are present.

3. **Dead code** — `Solver::compute_jacobian` (global numerical finite-difference, 2n full residual evaluations) is never called by the active `levenberg_marquardt` path (which uses `compute_jacobian_analytic` instead). It creates maintenance confusion.

---

## Solution

### Fee Unification: rename to `fee_ppm`, store as parts-per-million throughout

All pool structs and `PoolMetadata` rename `fee_bps: u32` to `fee_ppm: u32`. The internal unit is always ppm (1,000,000 = 100%).

**Conversion at construction time:**

| Pool type | On-chain / discovery unit | Stored as |
|-----------|--------------------------|-----------|
| UniswapV2 | hardcoded 30 bps | `3000` ppm |
| UniswapV3 | ppm (500 / 3000 / 10000) | unchanged |
| VelodromeV1 Volatile/Stable | bps from contract | `fee_bps * 100` |
| VelodromeV2 Volatile/Stable | bps from contract `fee()` | `fee_bps * 100` |
| VelodromeSlipstream | ppm from contract `fee()` | unchanged |
| Curve | bps from discovery | `fee_bps * 100` |
| Aave | bps from discovery | `fee_bps * 100` |
| Sky | bps (always 0) | `0` ppm |

**All internal arithmetic** changes from the 10000-basis form to the 1,000,000-basis form:

```rust
// Before (bps):
let gamma = (10000 - self.fee_bps) as f64 / 10000.0;
let fee_multiplier = 10000 - self.fee_bps;

// After (ppm):
let gamma = (1_000_000 - self.fee_ppm) as f64 / 1_000_000.0;
let fee_multiplier = 1_000_000 - self.fee_ppm;
```

Discovery code converts at the point of pool construction:
- `velodrome_v2.rs`: `fee_bps * 100` before passing to pool constructor
- `uniswap_v3.rs`, `velodrome_slipstream.rs`: pass directly (already ppm)
- Other discovery modules: `fee_bps * 100`

---

### Fix: `VelodromeSlipstream::compute_delta` dead zone

Add the same fee dead-zone pattern used by all other pool types. For V3-style pools the dead zone is expressed in price space (not sqrt-price space):

```rust
fn compute_delta(&self, p0: f64, p1: f64) -> (f64, f64) {
    if !p0.is_finite() || !p1.is_finite() || p1 <= 0.0 { return (0.0, 0.0); }
    let target_price = (p0 / p1) * 10.0f64.powi(self.token1_decimals as i32 - self.token0_decimals as i32);
    if !target_price.is_finite() || target_price <= 0.0 { return (0.0, 0.0); }
    let current_sqrt_p = crate::pool::u256_to_f64(self.sqrt_price_x96) / (2.0f64.powi(96));
    let liq = self.liquidity as f64;
    if liq == 0.0 || current_sqrt_p == 0.0 { return (0.0, 0.0); }

    // Dead zone: no trade if price difference is smaller than the fee
    let gamma = (1_000_000 - self.fee_ppm) as f64 / 1_000_000.0;
    let current_price = current_sqrt_p * current_sqrt_p;
    if target_price > gamma * current_price && target_price < current_price / gamma {
        return (0.0, 0.0);
    }

    let target_sqrt_p = target_price.sqrt();
    let delta_x = liq * (1.0 / target_sqrt_p - 1.0 / current_sqrt_p);
    let delta_y = liq * (target_sqrt_p - current_sqrt_p);
    (delta_x, delta_y)
}
```

Note: The delta magnitudes themselves use the single-tick approximation (same as before). The fee dead zone is the critical correctness fix. Exact gross-amount adjustment (dividing by gamma) is deferred to a later phase since it is a smaller effect and requires careful testing against the paper's formulation.

---

### Remove: `Solver::compute_jacobian`

Delete the `compute_jacobian` method (`src/solver.rs` lines ~337–403) and the associated `log_price_fd_step` helper (line ~400–403). These are not called by any active code path. The active paths use `compute_jacobian_analytic` (sparse, per-pool FD) and `compute_jacobian_dense` (used by `newton_raphson`).

---

## Files Changed

| File | Change |
|------|--------|
| `src/pool.rs` | `PoolMetadata::fee_bps` → `fee_ppm` |
| `src/pools/uniswap_v2.rs` | field rename, hardcode 3000, arithmetic |
| `src/pools/uniswap_v3.rs` | field rename only (already ppm) |
| `src/pools/curve.rs` | field rename, arithmetic |
| `src/pools/aave.rs` | field rename, arithmetic |
| `src/pools/sky.rs` | field rename, arithmetic |
| `src/pools/velodrome_v1_volatile.rs` | field rename, arithmetic |
| `src/pools/velodrome_v1_stable.rs` | field rename, arithmetic |
| `src/pools/velodrome_v2_volatile.rs` | field rename, arithmetic |
| `src/pools/velodrome_v2_stable.rs` | field rename, arithmetic |
| `src/pools/velodrome_slipstream.rs` | field rename, compute_delta fix |
| `src/discovery/velodrome_v2.rs` | `* 100` when constructing pools |
| `src/discovery/velodrome_slipstream.rs` | no change (already ppm) |
| `src/discovery/uniswap_v3.rs` | no change (already ppm) |
| `src/discovery/curve.rs` | `* 100` when constructing pools |
| `src/discovery/aave.rs` | `* 100` when constructing pools |
| `src/discovery/uniswap_v2.rs` | `* 100` when constructing pools |
| `src/engine.rs` | `fee_bps` → `fee_ppm` at reference sites |
| `src/main.rs` | `fee_bps` → `fee_ppm` at reference sites |
| `src/solver.rs` | remove `compute_jacobian` + `log_price_fd_step` |

---

## Testing

- All existing pool-level unit tests must continue to pass (quote amounts unchanged — the fee value is the same, just stored differently).
- Add test for `VelodromeSlipstream::compute_delta` dead zone:
  - Pool with 500 ppm fee (0.05%), current price = 1.0
  - Perturb target by 0.04% → expect `(0.0, 0.0)`
  - Perturb target by 0.06% → expect non-zero delta
- Verify `PoolMetadata::fee_ppm` values are consistent: e.g. UniswapV2 pool should report `3000`.

---

## Non-Goals

- Changing the delta formula for V3-style pools beyond the dead zone (deferred).
- GPU-accelerating Slipstream pools (Correctness Phase B).
- LM sparse solver (Correctness Phase B).
