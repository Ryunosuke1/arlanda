# Fee-ppm Unification + Solver Correctness Fixes Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Unify all pool fee storage to parts-per-million (`fee_ppm`), fix `VelodromeSlipstream::compute_delta` to apply a fee dead zone, and remove the dead `compute_jacobian` method.

**Architecture:** Every pool struct's internal `fee_bps: u32` field is renamed to `fee_ppm: u32`; bps-based pools multiply by 100 at construction/refresh; `PoolMetadata::fee_bps` becomes `fee_ppm`. The Slipstream `compute_delta` gains a dead-zone guard identical in structure to V2 pools. The unused numerical Jacobian method is deleted.

**Tech Stack:** Rust, alloy, `cargo test`

---

## File Map

| File | What changes |
|------|-------------|
| `src/pool.rs` | `PoolMetadata::fee_bps` → `fee_ppm` |
| `src/pools/uniswap_v2.rs` | `metadata()` hardcode 30 → 3000 ppm |
| `src/pools/uniswap_v3.rs` | struct field rename; `metadata()` field name; no arithmetic change (already ppm) |
| `src/pools/curve.rs` | struct field rename; constructor multiply by 100; `/10000` → `/1_000_000`; `metadata()` |
| `src/pools/aave.rs` | struct field rename; constructor multiply by 100; `/10000` → `/1_000_000`; `metadata()` |
| `src/pools/sky.rs` | struct field rename; `metadata()` |
| `src/pools/velodrome_v1_volatile.rs` | struct field rename; constructor multiply by 100; arithmetic; `metadata()` |
| `src/pools/velodrome_v1_stable.rs` | struct field rename; constructor multiply by 100; arithmetic; `metadata()` |
| `src/pools/velodrome_v2_volatile.rs` | struct field rename; constructor multiply by 100; refresh multiply by 100; arithmetic; `metadata()` |
| `src/pools/velodrome_v2_stable.rs` | struct field rename; constructor multiply by 100; refresh multiply by 100; arithmetic; `metadata()` |
| `src/pools/velodrome_slipstream.rs` | struct field rename; `compute_delta` dead zone; `metadata()` |
| `src/discovery/curve.rs` | `fee_bps: 4` → `fee_ppm: 400` |
| `src/discovery/aave.rs` | `fee_bps: 25` → `fee_ppm: 2500` |
| `src/discovery/velodrome_v2.rs` | parse `fee_tier` as bps then multiply by 100 |
| `src/engine.rs` | `v3.fee_bps` → `v3.fee_ppm`; `meta.fee_bps` → `meta.fee_ppm` |
| `src/main.rs` | local variable rename; format string |
| `src/solver.rs` | delete `compute_jacobian` + `log_price_fd_step` |

`src/discovery/uniswap_v3.rs` and `src/discovery/velodrome_slipstream.rs` need **no changes** (already pass ppm values from subgraph).

---

## Task 1: Rename `PoolMetadata::fee_bps` → `fee_ppm` (PoolMetadata struct + all metadata() sites)

This is the only task that touches many files at once. It must be done atomically because renaming the struct field breaks every `metadata()` that constructs `PoolMetadata { ..., fee_bps: ... }`.

**Strategy for intermediate state:** pool struct fields are still called `fee_bps` after this task. The `metadata()` methods bridge the gap by writing `fee_ppm: self.fee_bps * 100` (bps pools) or `fee_ppm: self.fee_bps` (ppm pools). Later tasks rename the struct field and simplify back to `fee_ppm: self.fee_ppm`.

**Files:**
- Modify: `src/pool.rs:45`
- Modify: `src/pools/uniswap_v2.rs:112`
- Modify: `src/pools/uniswap_v3.rs:132`
- Modify: `src/pools/curve.rs:218`
- Modify: `src/pools/aave.rs:142`
- Modify: `src/pools/sky.rs:239`
- Modify: `src/pools/velodrome_v1_volatile.rs:93`
- Modify: `src/pools/velodrome_v1_stable.rs:102`
- Modify: `src/pools/velodrome_v2_volatile.rs:97`
- Modify: `src/pools/velodrome_v2_stable.rs:101`
- Modify: `src/pools/velodrome_slipstream.rs:111`
- Modify: `src/engine.rs:358,387,391`
- Modify: `src/main.rs:158,391,398`

- [ ] **Step 1: Rename field in `src/pool.rs`**

In `src/pool.rs` line 45, change:
```rust
    pub fee_bps: u32,
```
to:
```rust
    pub fee_ppm: u32,
```

- [ ] **Step 2: Fix `metadata()` in `src/pools/uniswap_v2.rs`**

Line 112 — change `fee_bps: 30` to `fee_ppm: 3000`:
```rust
    fn metadata(&self) -> PoolMetadata { PoolMetadata { id: self.id, dex_type: DexType::UniswapV2, tokens: [self.tokens[0], self.tokens[1]], token0_decimals: self.token0_decimals, token1_decimals: self.token1_decimals, fee_ppm: 3000 } }
```

- [ ] **Step 3: Fix `metadata()` in `src/pools/uniswap_v3.rs`**

Line 132 — change `fee_bps: self.fee_bps` to `fee_ppm: self.fee_bps` (struct field still named fee_bps, already ppm value):
```rust
        PoolMetadata { id: self.id, dex_type: DexType::UniswapV3, tokens: [self.tokens[0], self.tokens[1]], token0_decimals: self.token0_decimals, token1_decimals: self.token1_decimals, fee_ppm: self.fee_bps }
```

- [ ] **Step 4: Fix `metadata()` in `src/pools/curve.rs`**

Line 218 — change to `fee_ppm: self.fee_bps * 100`:
```rust
            fee_ppm: self.fee_bps * 100,
```

- [ ] **Step 5: Fix `metadata()` in `src/pools/aave.rs`**

Line 142 — change `fee_bps: self.fee_bps` to `fee_ppm: self.fee_bps * 100`:
```rust
            fee_ppm: self.fee_bps * 100,
```

- [ ] **Step 6: Fix `metadata()` in `src/pools/sky.rs`**

Line 239 — change `fee_bps: self.fee_bps` to `fee_ppm: self.fee_bps` (always 0, * 100 = 0, skip multiply):
```rust
            fee_ppm: self.fee_bps,
```

- [ ] **Step 7: Fix `metadata()` in `src/pools/velodrome_v1_volatile.rs`**

Line 93:
```rust
    fn metadata(&self) -> PoolMetadata { PoolMetadata { id: self.id, dex_type: DexType::VelodromeV1Volatile, tokens: [self.tokens[0], self.tokens[1]], token0_decimals: self.token0_decimals, token1_decimals: self.token1_decimals, fee_ppm: self.fee_bps * 100 } }
```

- [ ] **Step 8: Fix `metadata()` in `src/pools/velodrome_v1_stable.rs`**

Line 102:
```rust
    fn metadata(&self) -> PoolMetadata { PoolMetadata { id: self.id, dex_type: DexType::VelodromeV1Stable, tokens: [self.tokens[0], self.tokens[1]], token0_decimals: self.token0_decimals, token1_decimals: self.token1_decimals, fee_ppm: self.fee_bps * 100 } }
```

- [ ] **Step 9: Fix `metadata()` in `src/pools/velodrome_v2_volatile.rs`**

Line 97:
```rust
    fn metadata(&self) -> PoolMetadata { PoolMetadata { id: self.id, dex_type: DexType::VelodromeV2Volatile, tokens: [self.tokens[0], self.tokens[1]], token0_decimals: self.token0_decimals, token1_decimals: self.token1_decimals, fee_ppm: self.fee_bps * 100 } }
```

- [ ] **Step 10: Fix `metadata()` in `src/pools/velodrome_v2_stable.rs`**

Line 101:
```rust
    fn metadata(&self) -> PoolMetadata { PoolMetadata { id: self.id, dex_type: DexType::VelodromeV2Stable, tokens: [self.tokens[0], self.tokens[1]], token0_decimals: self.token0_decimals, token1_decimals: self.token1_decimals, fee_ppm: self.fee_bps * 100 } }
```

- [ ] **Step 11: Fix `metadata()` in `src/pools/velodrome_slipstream.rs`**

Line 111 — Slipstream already stores ppm:
```rust
    fn metadata(&self) -> PoolMetadata { PoolMetadata { id: self.id, dex_type: DexType::VelodromeSlipstream, tokens: [self.tokens[0], self.tokens[1]], token0_decimals: self.token0_decimals, token1_decimals: self.token1_decimals, fee_ppm: self.fee_bps } }
```

- [ ] **Step 12: Fix `engine.rs` consumers of `PoolMetadata::fee_bps`**

In `src/engine.rs`, line 358: `fee: Some(v3.fee_bps)` — this accesses the UniswapV3Pool struct field directly, not PoolMetadata, so leave it for Task 3. 

Line 387: `if let AnyPool::UniswapV3(v3) = p { v3.fee_bps } else { 0 }` — also struct field, leave for Task 3.

No `meta.fee_bps` references exist in engine.rs (confirmed by grep). ✓

- [ ] **Step 13: Fix `main.rs` local variable names**

In `src/main.rs`, rename local variables from `fee_bps` to `fee_ppm` for clarity (these are not struct fields):

Line 158:
```rust
        let (dex_type, fee_ppm) = match pool_info.get(&leg.pool_id) {
            Some(&v) => v,
            None => {
                eprintln!("WARN: pool {:?} not in pool_info — defaulting to V2", leg.pool_id);
                (DexType::UniswapV2, 0)
            }
        };
```

Line 209 (inside `DexType::UniswapV3` match arm):
```rust
                    fee: alloy::primitives::Uint::<24, 1>::from(fee_ppm),
```

Line 391:
```rust
                    let (dex_type, fee_ppm) = report.pool_info
```

Line 398:
```rust
                    println!("  Step {}: pool={:?} dex_type={:?} fee_ppm={} tokens={}→{}", j, step.pool_id, dex_type, fee_ppm, step.token_in, step.token_out);
```

- [ ] **Step 14: Verify it compiles**

```bash
cargo build 2>&1 | head -40
```

Expected: no errors. If errors appear, they will point to remaining `fee_bps` references in `PoolMetadata` struct literal positions — fix them before proceeding.

- [ ] **Step 15: Run existing tests**

```bash
cargo test 2>&1 | tail -20
```

Expected: all tests pass (quote amounts are numerically unchanged).

- [ ] **Step 16: Commit**

```bash
git add src/pool.rs src/pools/uniswap_v2.rs src/pools/uniswap_v3.rs src/pools/curve.rs src/pools/aave.rs src/pools/sky.rs src/pools/velodrome_v1_volatile.rs src/pools/velodrome_v1_stable.rs src/pools/velodrome_v2_volatile.rs src/pools/velodrome_v2_stable.rs src/pools/velodrome_slipstream.rs src/engine.rs src/main.rs
git commit -m "refactor: rename PoolMetadata::fee_bps to fee_ppm"
```

---

## Task 2: UniswapV3Pool — rename struct field

UniswapV3 already stores ppm internally (`/1_000_000` in `quote_swap`). This task is a pure rename.

**Files:**
- Modify: `src/pools/uniswap_v3.rs`
- Modify: `src/engine.rs:358,387`

- [ ] **Step 1: Rename struct field and all usages in `src/pools/uniswap_v3.rs`**

Line 28: `pub fee_bps: u32,` → `pub fee_ppm: u32,`

Line 33 (`new` constructor body): `fee_bps,` → `fee_ppm,`  
(The constructor parameter stays as `fee_bps: u32` for now — callers don't change since the value is already ppm.)  
Actually rename the parameter too for clarity: `fee_ppm: u32` and update the constructor signature:
```rust
    pub fn new(chain: Chain, id: Address, token0: Address, token1: Address, token0_decimals: u8, token1_decimals: u8, sqrt_price_x96: U256, liquidity: u128, tick: i32, fee_ppm: u32) -> Self {
        Self { chain, id, tokens: [token0, token1], token0_decimals, token1_decimals, sqrt_price_x96, liquidity, tick, fee_ppm, stale: false }
    }
```

Line 105: `self.fee_bps` → `self.fee_ppm` (already `/1_000_000`, no arithmetic change):
```rust
        let fee_factor = 1.0 - (self.fee_ppm as f64 / 1_000_000.0);
```

Line 132 (`metadata()`): already updated in Task 1 to `fee_ppm: self.fee_bps` — change to `fee_ppm: self.fee_ppm`.

- [ ] **Step 2: Fix `engine.rs` direct struct accesses**

Line 358:
```rust
                        fee: Some(v3.fee_ppm),
```

Line 387:
```rust
                    if let AnyPool::UniswapV3(v3) = p { v3.fee_ppm } else { 0 }
```

- [ ] **Step 3: Compile and test**

```bash
cargo test 2>&1 | tail -20
```

Expected: all pass.

- [ ] **Step 4: Commit**

```bash
git add src/pools/uniswap_v3.rs src/engine.rs
git commit -m "refactor: rename UniswapV3Pool::fee_bps to fee_ppm (ppm, no arithmetic change)"
```

---

## Task 3: CurvePool — rename field + fix arithmetic

Curve stores bps. Constructor now receives bps and converts to ppm internally.

**Files:**
- Modify: `src/pools/curve.rs`
- Modify: `src/discovery/curve.rs`

- [ ] **Step 1: Update struct and constructor in `src/pools/curve.rs`**

Line 26: `pub fee_bps: u32,` → `pub fee_ppm: u32,`

Line 31-32 (constructor) — accept bps parameter, store ppm:
```rust
    pub fn new(chain: Chain, id: Address, token0: Address, token1: Address, token0_decimals: u8, token1_decimals: u8, reserve0: U256, reserve1: U256, amp: u64, fee_bps: u32) -> Self {
        Self { chain, id, tokens: [token0, token1], token0_decimals, token1_decimals, reserve0, reserve1, amp, fee_ppm: fee_bps * 100, stale: false }
    }
```

- [ ] **Step 2: Fix `quote_swap` arithmetic in `src/pools/curve.rs`**

Line 183 — change `/10000` to `/1_000_000`:
```rust
        let fee_factor = 1.0 - (self.fee_ppm as f64 / 1_000_000.0);
```

- [ ] **Step 3: Fix `metadata()` in `src/pools/curve.rs`**

Line 218 — change from `fee_ppm: self.fee_bps * 100` (Task 1 interim) to `fee_ppm: self.fee_ppm`:
```rust
            fee_ppm: self.fee_ppm,
```

- [ ] **Step 4: Fix discovery in `src/discovery/curve.rs`**

Line 100 — the hardcoded fee is `4` bps = 0.04% = `400` ppm. `CurvePool::new` now multiplies by 100 internally, so this value stays as bps (the constructor converts it):
```rust
                let fee_bps = 4; // Curve typically charges 0.04% fee (400 ppm)
```
No change needed — the constructor handles the conversion.

- [ ] **Step 5: Compile and test**

```bash
cargo test 2>&1 | tail -20
```

Expected: all pass.

- [ ] **Step 6: Commit**

```bash
git add src/pools/curve.rs src/discovery/curve.rs
git commit -m "refactor: rename CurvePool::fee_bps to fee_ppm, store ppm internally"
```

---

## Task 4: AavePool — rename field + fix arithmetic

**Files:**
- Modify: `src/pools/aave.rs`
- Modify: `src/discovery/aave.rs`

- [ ] **Step 1: Update struct and constructor in `src/pools/aave.rs`**

Line 37: `pub fee_bps: u32,` → `pub fee_ppm: u32,`

Line 42-43 (constructor):
```rust
    pub fn new(chain: Chain, id: Address, token0: Address, token1: Address, token0_decimals: u8, token1_decimals: u8, reserve0: U256, reserve1: U256, fee_bps: u32) -> Self {
        Self { chain, id, tokens: [token0, token1], token0_decimals, token1_decimals, reserve0, reserve1, fee_ppm: fee_bps * 100, stale: false }
    }
```

- [ ] **Step 2: Fix `quote_swap` fee arithmetic (lines 84, 101)**

Line 84:
```rust
        let fee = (amount_in * U256::from(self.fee_ppm)) / U256::from(1_000_000u32);
```

Line 101:
```rust
        let fee = (amount_in * U256::from(self.fee_ppm)) / U256::from(1_000_000u32);
```

- [ ] **Step 3: Fix `compute_delta` arithmetic (line 166)**

```rust
        let gamma = 1.0 - (self.fee_ppm as f64 / 1_000_000.0);
```

- [ ] **Step 4: Fix `metadata()` (line 142)**

```rust
            fee_ppm: self.fee_ppm,
```

- [ ] **Step 5: Check `src/discovery/aave.rs`**

Line 89 has `fee_bps: 25`. The constructor now multiplies by 100 internally, so the call site passes `25` (bps) and gets `2500` ppm stored. No change needed at the call site.

- [ ] **Step 6: Compile and test**

```bash
cargo test 2>&1 | tail -20
```

- [ ] **Step 7: Commit**

```bash
git add src/pools/aave.rs
git commit -m "refactor: rename AavePool::fee_bps to fee_ppm, store ppm internally"
```

---

## Task 5: SkyPool — rename field only

Sky's fee is always 0, so arithmetic is trivial. Constructor still accepts `fee_bps` (callers pass 0).

**Files:**
- Modify: `src/pools/sky.rs`

- [ ] **Step 1: Rename field**

Line 24: `pub fee_bps: u32,` → `pub fee_ppm: u32,`

Line 34-35 (constructor) — accept bps, store ppm (0 * 100 = 0):
```rust
    pub fn new(chain: Chain, id: Address, token0: Address, token1: Address, token0_decimals: u8, token1_decimals: u8, reserve0: U256, reserve1: U256, fee_bps: u32) -> Self {
        Self { chain, id, tokens: [token0, token1], token0_decimals, token1_decimals, reserve0, reserve1, fee_ppm: fee_bps * 100, stale: false, rate: None }
    }
```

Lines 45, 61 (`fee_bps: 0` in struct literals inside impl blocks if any):
Search for `fee_bps: 0` in sky.rs and rename to `fee_ppm: 0`.

Line 239 (`metadata()`): change from `fee_ppm: self.fee_bps` (Task 1 interim) to:
```rust
            fee_ppm: self.fee_ppm,
```

- [ ] **Step 2: Compile and test**

```bash
cargo test 2>&1 | tail -20
```

- [ ] **Step 3: Commit**

```bash
git add src/pools/sky.rs
git commit -m "refactor: rename SkyPool::fee_bps to fee_ppm"
```

---

## Task 6: VelodromeV1VolatilePool — rename field + fix arithmetic

V1 has no on-chain fee refresh (no `fee()` getter in ABI). Fee comes from constructor only.

**Files:**
- Modify: `src/pools/velodrome_v1_volatile.rs`

- [ ] **Step 1: Rename struct field**

Line 26: `pub fee_bps: u32,` → `pub fee_ppm: u32,`

Line 31-32 (constructor) — accept bps, store ppm:
```rust
    pub fn new(chain: Chain, id: Address, token0: Address, token1: Address, token0_decimals: u8, token1_decimals: u8, reserve0: U256, reserve1: U256, fee_bps: u32) -> Self {
        Self { chain, id, tokens: [token0, token1], token0_decimals, token1_decimals, reserve0, reserve1, fee_ppm: fee_bps * 100, stale: false }
    }
```

- [ ] **Step 2: Fix `quote_swap` arithmetic**

Line 83 — `fee_multiplier` used in `U256` integer math:
```rust
        let fee_multiplier = 1_000_000u32 - self.fee_ppm;
        let amount_in_with_fee = amount_in.checked_mul(U256::from(fee_multiplier)).ok_or(ArlandaError::InsufficientLiquidity)?;
        let numerator = amount_in_with_fee.checked_mul(r_out).ok_or(ArlandaError::InsufficientLiquidity)?;
        let denominator = r_in.checked_mul(U256::from(1_000_000u32)).and_then(|v| v.checked_add(amount_in_with_fee)).ok_or(ArlandaError::InsufficientLiquidity)?;
        let amount_out = numerator / denominator;
        let fee = amount_in.checked_mul(U256::from(self.fee_ppm)).map(|v| v / U256::from(1_000_000u32)).unwrap_or(U256::ZERO);
```

- [ ] **Step 3: Fix `compute_delta` gamma**

Line 105:
```rust
        let gamma = (1_000_000 - self.fee_ppm) as f64 / 1_000_000.0;
```

- [ ] **Step 4: Fix `metadata()`**

Line 93:
```rust
    fn metadata(&self) -> PoolMetadata { PoolMetadata { id: self.id, dex_type: DexType::VelodromeV1Volatile, tokens: [self.tokens[0], self.tokens[1]], token0_decimals: self.token0_decimals, token1_decimals: self.token1_decimals, fee_ppm: self.fee_ppm } }
```

- [ ] **Step 5: Compile and test**

```bash
cargo test 2>&1 | tail -20
```

- [ ] **Step 6: Commit**

```bash
git add src/pools/velodrome_v1_volatile.rs
git commit -m "refactor: rename VelodromeV1VolatilePool::fee_bps to fee_ppm, store ppm internally"
```

---

## Task 7: VelodromeV1StablePool — rename field + fix arithmetic

Same pattern as V1Volatile. No on-chain fee refresh.

**Files:**
- Modify: `src/pools/velodrome_v1_stable.rs`

- [ ] **Step 1: Rename struct field**

Line 26: `pub fee_bps: u32,` → `pub fee_ppm: u32,`

Line 31-32 (constructor):
```rust
    pub fn new(chain: Chain, id: Address, token0: Address, token1: Address, token0_decimals: u8, token1_decimals: u8, reserve0: U256, reserve1: U256, fee_bps: u32) -> Self {
        Self { chain, id, tokens: [token0, token1], token0_decimals, token1_decimals, reserve0, reserve1, fee_ppm: fee_bps * 100, stale: false }
    }
```

- [ ] **Step 2: Fix `quote_swap` arithmetic**

Line 90 (`fee_multiplier` as f64):
```rust
        let fee_multiplier = (1_000_000 - self.fee_ppm) as f64 / 1_000_000.0;
```

Line 97 (`fee` calculation):
```rust
        let fee = U256::from((amount_in_f * (self.fee_ppm as f64 / 1_000_000.0)) as u128);
```

- [ ] **Step 3: Fix `compute_delta` gamma**

Line 114:
```rust
        let gamma = (1_000_000 - self.fee_ppm) as f64 / 1_000_000.0;
```

- [ ] **Step 4: Fix `metadata()`**

Line 102:
```rust
    fn metadata(&self) -> PoolMetadata { PoolMetadata { id: self.id, dex_type: DexType::VelodromeV1Stable, tokens: [self.tokens[0], self.tokens[1]], token0_decimals: self.token0_decimals, token1_decimals: self.token1_decimals, fee_ppm: self.fee_ppm } }
```

- [ ] **Step 5: Compile and test**

```bash
cargo test 2>&1 | tail -20
```

- [ ] **Step 6: Commit**

```bash
git add src/pools/velodrome_v1_stable.rs
git commit -m "refactor: rename VelodromeV1StablePool::fee_bps to fee_ppm, store ppm internally"
```

---

## Task 8: VelodromeV2VolatilePool — rename field + fix arithmetic + fix refresh

V2 has an on-chain `fee()` getter that returns bps. `refresh` and `refresh_many` must multiply by 100.

**Files:**
- Modify: `src/pools/velodrome_v2_volatile.rs`
- Modify: `src/discovery/velodrome_v2.rs`

- [ ] **Step 1: Rename struct field**

Line 27: `pub fee_bps: u32,` → `pub fee_ppm: u32,`

Line 32-33 (constructor):
```rust
    pub fn new(chain: Chain, id: Address, token0: Address, token1: Address, token0_decimals: u8, token1_decimals: u8, reserve0: U256, reserve1: U256, fee_bps: u32) -> Self {
        Self { chain, id, tokens: [token0, token1], token0_decimals, token1_decimals, reserve0, reserve1, fee_ppm: fee_bps * 100, stale: false }
    }
```

- [ ] **Step 2: Fix `refresh` (line 42) — contract returns bps**

```rust
        self.fee_ppm = fee.to::<u32>() * 100;
```

- [ ] **Step 3: Fix `refresh_many` (line 62)**

```rust
                pool.fee_ppm = fee_results[i].to::<u32>() * 100;
```

- [ ] **Step 4: Fix `quote_swap` arithmetic**

Lines 87-92:
```rust
        let fee_multiplier = 1_000_000u32 - self.fee_ppm;
        let amount_in_with_fee = amount_in.checked_mul(U256::from(fee_multiplier)).ok_or(ArlandaError::InsufficientLiquidity)?;
        let numerator = amount_in_with_fee.checked_mul(r_out).ok_or(ArlandaError::InsufficientLiquidity)?;
        let denominator = r_in.checked_mul(U256::from(1_000_000u32)).and_then(|v| v.checked_add(amount_in_with_fee)).ok_or(ArlandaError::InsufficientLiquidity)?;
        let amount_out = numerator / denominator;
        let fee = amount_in.checked_mul(U256::from(self.fee_ppm)).map(|v| v / U256::from(1_000_000u32)).unwrap_or(U256::ZERO);
```

- [ ] **Step 5: Fix `compute_delta` gamma**

Line 109:
```rust
        let gamma = (1_000_000 - self.fee_ppm) as f64 / 1_000_000.0;
```

- [ ] **Step 6: Fix `metadata()`**

Line 97:
```rust
    fn metadata(&self) -> PoolMetadata { PoolMetadata { id: self.id, dex_type: DexType::VelodromeV2Volatile, tokens: [self.tokens[0], self.tokens[1]], token0_decimals: self.token0_decimals, token1_decimals: self.token1_decimals, fee_ppm: self.fee_ppm } }
```

- [ ] **Step 7: Fix `src/discovery/velodrome_v2.rs`**

Line 115 — the subgraph `feeTier` for Velodrome V2 is bps. The constructor now multiplies by 100 internally, so **no change needed at the call site** (fee_bps is passed to `new()` which applies `* 100`). Verify the existing call:
```rust
                let fee_bps = pool.fee_tier
                    .and_then(|f| f.parse::<u32>().ok())
                    .unwrap_or(1u32);
// ... then:
                let pool = AnyPool::VelodromeV2Volatile(VelodromeV2VolatilePool { ... fee_ppm: fee_bps * 100, ... });
```

Wait — the discovery code uses struct literal syntax (not `::new()`). Update the struct literal directly:

Lines 121-131 (stable branch) and 134-148 (volatile branch): change `fee_bps,` to `fee_ppm: fee_bps * 100,` in both struct literals.

- [ ] **Step 8: Compile and test**

```bash
cargo test 2>&1 | tail -20
```

- [ ] **Step 9: Commit**

```bash
git add src/pools/velodrome_v2_volatile.rs src/discovery/velodrome_v2.rs
git commit -m "refactor: rename VelodromeV2VolatilePool::fee_bps to fee_ppm, multiply by 100 on refresh"
```

---

## Task 9: VelodromeV2StablePool — rename field + fix arithmetic + fix refresh

Same pattern as V2Volatile.

**Files:**
- Modify: `src/pools/velodrome_v2_stable.rs`

- [ ] **Step 1: Rename struct field**

Line 27: `pub fee_bps: u32,` → `pub fee_ppm: u32,`

Constructor (line 32-33):
```rust
    pub fn new(chain: Chain, id: Address, token0: Address, token1: Address, token0_decimals: u8, token1_decimals: u8, reserve0: U256, reserve1: U256, fee_bps: u32) -> Self {
        Self { chain, id, tokens: [token0, token1], token0_decimals, token1_decimals, reserve0, reserve1, fee_ppm: fee_bps * 100, stale: false }
    }
```

- [ ] **Step 2: Fix `refresh` (line 60)**

```rust
        self.fee_ppm = fee.to::<u32>() * 100;
```

- [ ] **Step 3: Fix `refresh_many` (line 156)**

```rust
                pool.fee_ppm = fee_results[i].to::<u32>() * 100;
```

- [ ] **Step 4: Fix `quote_swap` arithmetic**

Line 89 (`fee_multiplier` as f64):
```rust
        let fee_multiplier = (1_000_000 - self.fee_ppm) as f64 / 1_000_000.0;
```

Line 96 (`fee` calculation):
```rust
        let fee = U256::from((amount_in_f * (self.fee_ppm as f64 / 1_000_000.0)) as u128);
```

- [ ] **Step 5: Fix `compute_delta` gamma**

Line 113:
```rust
        let gamma = (1_000_000 - self.fee_ppm) as f64 / 1_000_000.0;
```

- [ ] **Step 6: Fix `metadata()`**

Line 101:
```rust
    fn metadata(&self) -> PoolMetadata { PoolMetadata { id: self.id, dex_type: DexType::VelodromeV2Stable, tokens: [self.tokens[0], self.tokens[1]], token0_decimals: self.token0_decimals, token1_decimals: self.token1_decimals, fee_ppm: self.fee_ppm } }
```

Note: `velodrome_v2.rs` discovery also constructs `VelodromeV2StablePool` — this was fixed in Task 8, Step 7 (both stable and volatile struct literals updated together).

- [ ] **Step 7: Compile and test**

```bash
cargo test 2>&1 | tail -20
```

- [ ] **Step 8: Commit**

```bash
git add src/pools/velodrome_v2_stable.rs
git commit -m "refactor: rename VelodromeV2StablePool::fee_bps to fee_ppm, multiply by 100 on refresh"
```

---

## Task 10: VelodromeSlipstreamPool — rename field + fix `compute_delta` dead zone

Slipstream already stores ppm. No arithmetic change needed. The new change is adding the fee dead zone to `compute_delta`.

**Files:**
- Modify: `src/pools/velodrome_slipstream.rs`

- [ ] **Step 1: Write the failing test first**

Add to the `#[cfg(test)]` block in `src/pools/velodrome_slipstream.rs`:

```rust
    #[test]
    fn test_slipstream_compute_delta_dead_zone() {
        let t0 = Address::repeat_byte(1);
        let t1 = Address::repeat_byte(2);
        // sqrt(1.0) * 2^96 = 2^96
        let sqrt_p_96 = U256::from(1u128) << 96;
        // fee_ppm = 500 (0.05%). After Task 10 rename the constructor will take fee_ppm directly.
        // For now, fee_bps field: 500 (ppm, same as fee_ppm).
        let pool = VelodromeSlipstreamPool {
            chain: Chain::Optimism,
            id: Address::ZERO,
            tokens: [t0, t1],
            token0_decimals: 18,
            token1_decimals: 18,
            sqrt_price_x96: sqrt_p_96,
            liquidity: 1000 * 10u128.pow(18),
            tick: 0,
            fee_bps: 500, // will become fee_ppm after rename
            stale: false,
        };

        // Current price = 1.0. gamma = 1 - 500/1_000_000 = 0.9995.
        // Dead zone: prices in [gamma * 1.0, 1.0/gamma] = [0.9995, 1.0005].
        // p0/p1 = 1.0004 → inside dead zone → expect (0.0, 0.0)
        let (dx, dy) = pool.compute_delta(1.0004, 1.0);
        assert_eq!(dx, 0.0, "expected no trade inside fee dead zone");
        assert_eq!(dy, 0.0, "expected no trade inside fee dead zone");

        // p0/p1 = 1.001 → outside dead zone → expect non-zero delta
        let (dx2, dy2) = pool.compute_delta(1.001, 1.0);
        assert!(dx2.abs() > 0.0 || dy2.abs() > 0.0, "expected trade outside fee dead zone");
    }
```

- [ ] **Step 2: Run the test to see it fail**

```bash
cargo test test_slipstream_compute_delta_dead_zone 2>&1
```

Expected: FAIL — delta is non-zero even inside the dead zone (the bug).

- [ ] **Step 3: Rename struct field in `src/pools/velodrome_slipstream.rs`**

Line 29: `pub fee_bps: u32,` → `pub fee_ppm: u32,`

Constructor (line 34-35):
```rust
    pub fn new(chain: Chain, id: Address, token0: Address, token1: Address, token0_decimals: u8, token1_decimals: u8, sqrt_price_x96: U256, liquidity: u128, tick: i32, fee_ppm: u32) -> Self {
        Self { chain, id, tokens: [token0, token1], token0_decimals, token1_decimals, sqrt_price_x96, liquidity, tick, fee_ppm, stale: false }
    }
```

Line 46 (`refresh` — contract returns ppm, no multiply):
```rust
        self.fee_ppm = fee.to::<u32>();
```

Line 70 (`refresh_many`):
```rust
                pool.fee_ppm = fee_results[i].to::<u32>();
```

Line 96 (`quote_swap`):
```rust
        let fee_factor = 1.0 - (self.fee_ppm as f64 / 1_000_000.0);
```

Line 111 (`metadata()`):
```rust
    fn metadata(&self) -> PoolMetadata { PoolMetadata { id: self.id, dex_type: DexType::VelodromeSlipstream, tokens: [self.tokens[0], self.tokens[1]], token0_decimals: self.token0_decimals, token1_decimals: self.token1_decimals, fee_ppm: self.fee_ppm } }
```

- [ ] **Step 4: Add the dead zone to `compute_delta`**

Replace the existing `compute_delta` (lines 122-133):

```rust
    fn compute_delta(&self, p0: f64, p1: f64) -> (f64, f64) {
        if !p0.is_finite() || !p1.is_finite() || p1 <= 0.0 { return (0.0, 0.0); }
        let target_price = (p0 / p1) * 10.0f64.powi(self.token1_decimals as i32 - self.token0_decimals as i32);
        if !target_price.is_finite() || target_price <= 0.0 { return (0.0, 0.0); }
        let current_sqrt_p = crate::pool::u256_to_f64(self.sqrt_price_x96) / (2.0f64.powi(96));
        let liq = self.liquidity as f64;
        if liq == 0.0 || current_sqrt_p == 0.0 { return (0.0, 0.0); }

        // Dead zone: no trade when price difference is within the fee band.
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

- [ ] **Step 5: Update the failing test to use the new field name**

In the test added in Step 1, change `fee_bps: 500` to `fee_ppm: 500`.

- [ ] **Step 6: Run the test — expect pass**

```bash
cargo test test_slipstream_compute_delta_dead_zone 2>&1
```

Expected: PASS.

- [ ] **Step 7: Run all tests**

```bash
cargo test 2>&1 | tail -20
```

Expected: all pass.

- [ ] **Step 8: Commit**

```bash
git add src/pools/velodrome_slipstream.rs
git commit -m "fix: add fee dead zone to VelodromeSlipstreamPool::compute_delta, rename fee_bps to fee_ppm"
```

---

## Task 11: Delete dead `compute_jacobian` method from `src/solver.rs`

**Files:**
- Modify: `src/solver.rs`

- [ ] **Step 1: Identify the exact lines to delete**

```bash
grep -n "pub async fn compute_jacobian\b\|fn log_price_fd_step" src/solver.rs
```

The output will show the start lines. The methods to delete are:
- `pub async fn compute_jacobian(...)` — the global numerical FD Jacobian (2n full residual evaluations)
- `fn log_price_fd_step(...)` — helper only used by `compute_jacobian`

Do NOT delete:
- `compute_jacobian_analytic` (used by LM solver)
- `compute_jacobian_dense` (used by `newton_raphson`)

- [ ] **Step 2: Delete `fn log_price_fd_step` and `pub async fn compute_jacobian`**

Delete the following from `src/solver.rs` (approximately lines 337–403):

The `log_price_fd_step` function:
```rust
    /// Finite-difference step for log-price Jacobian columns (`compute_jacobian` style).
    fn log_price_fd_step(log_v: f64) -> f64 {
        1e-7 * (1.0 + log_v.abs())
    }
```

The `pub async fn compute_jacobian` function in its entirety (from its doc comment through the closing `}`).

- [ ] **Step 3: Compile**

```bash
cargo build 2>&1 | grep "^error" | head -10
```

Expected: no errors. If `log_price_fd_step` is referenced elsewhere, the error will tell you where — fix those references.

- [ ] **Step 4: Run all tests**

```bash
cargo test 2>&1 | tail -20
```

Expected: all pass (the deleted method had no callers).

- [ ] **Step 5: Commit**

```bash
git add src/solver.rs
git commit -m "refactor: remove dead compute_jacobian method (superseded by compute_jacobian_analytic)"
```

---

## Task 12: Add `fee_ppm` value assertion tests

Verify that the stored ppm values are correct end-to-end for representative pools.

**Files:**
- Modify: `src/pools/uniswap_v2.rs` (add test)
- Modify: `src/pools/velodrome_v2_volatile.rs` (add test)

- [ ] **Step 1: Add metadata fee_ppm test to `src/pools/uniswap_v2.rs`**

In the `#[cfg(test)]` block:

```rust
    #[test]
    fn test_uniswap_v2_metadata_fee_ppm() {
        let t0 = crate::constants::WETH_ADDRESS;
        let t1 = crate::constants::USDC_ADDRESS;
        let pool = UniswapV2Pool::new(
            Chain::Ethereum, Address::ZERO, t0, t1, 18, 6,
            U256::from(1000u128) * U256::from(10u128.pow(18)),
            U256::from(1000u128) * U256::from(10u128.pow(18)),
        );
        assert_eq!(pool.metadata().fee_ppm, 3000, "UniswapV2 fee should be 3000 ppm (0.3%)");
    }
```

- [ ] **Step 2: Add metadata fee_ppm test to `src/pools/velodrome_v2_volatile.rs`**

In the `#[cfg(test)]` block:

```rust
    #[test]
    fn test_velodrome_v2_volatile_metadata_fee_ppm() {
        let t0 = Address::repeat_byte(1);
        let t1 = Address::repeat_byte(2);
        // Constructor accepts fee in bps; 30 bps = 3000 ppm
        let pool = VelodromeV2VolatilePool::new(
            Chain::Optimism, Address::ZERO, t0, t1, 18, 18,
            U256::ZERO, U256::ZERO, 30,
        );
        assert_eq!(pool.fee_ppm, 3000, "VelodromeV2Volatile::new(fee_bps=30) should store 3000 ppm");
        assert_eq!(pool.metadata().fee_ppm, 3000);
    }
```

- [ ] **Step 3: Run all tests**

```bash
cargo test 2>&1 | tail -20
```

Expected: all pass including the two new tests.

- [ ] **Step 4: Commit**

```bash
git add src/pools/uniswap_v2.rs src/pools/velodrome_v2_volatile.rs
git commit -m "test: add fee_ppm value assertions for UniswapV2 and VelodromeV2Volatile"
```

---

## Self-Review Checklist

- [x] **Spec coverage**: PoolMetadata rename ✓ | All pool structs ✓ | Slipstream dead zone ✓ | Discovery callers ✓ | engine.rs/main.rs ✓ | compute_jacobian deleted ✓
- [x] **No placeholders**: all steps contain exact code
- [x] **Type consistency**: `fee_ppm: u32` used consistently; constructor parameter named `fee_bps` where callers pass bps (Curve, Aave, V1, V2), `fee_ppm` where callers pass ppm (V3, Slipstream)
- [x] **Arithmetic**: bps pools: `/1_000_000`, `1_000_000 -`; ppm pools: same (unchanged)
- [x] **Velodrome V2 discovery struct literal**: updated in Task 8 Step 7 for both stable and volatile
- [x] **Velodrome V2 refresh multiply**: `* 100` in both `refresh` and `refresh_many` (Tasks 8+9)
