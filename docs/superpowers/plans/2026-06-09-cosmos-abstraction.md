# Cosmos Abstraction Layer + Osmosis GAMM — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Generalize the engine's token identity to `TokenId` (EVM or Cosmos) and add a detection-only Osmosis GAMM path through the shared loop-solver/analytic.

**Architecture:** Approach B — replace `Address` with a `Copy` `TokenId{Evm(Address),Cosmos(DenomId)}` at token-identity sites (pool ids stay `Address`); `ChainKind`/`Chain::kind()` classifies ecosystems; a `src/cosmos/` subsystem (LCD REST + Osmosis GAMM closed-form) feeds `AnyPool::Cosmos` legs into the unchanged TokenId-keyed core. The risky type-cutover lands first with the full EVM suite green; Cosmos code is purely additive after.

**Tech Stack:** Rust, alloy (EVM), reqwest (LCD REST), the existing loop-solver/analytic/discovery/registry.

**Spec:** `docs/superpowers/specs/2026-06-09-cosmos-abstraction-design.md` (commit 92ea161).

---

## File Structure

**Phase 0–1 (foundation + cutover):**
- Create `src/token_id.rs` — `TokenId`, `DenomId`, global denom interner, `as_evm()`.
- Modify `src/engine.rs` — `ChainKind`, `Chain::kind()`; `profit_token`/`allowed_tokens` → `TokenId`.
- Modify `src/solver.rs` — `TradeInstruction.token_in/token_out` → `TokenId` (pool_id stays `Address`).
- Modify `src/pool.rs` — `tokens()` returns `Vec<TokenId>`; pool dispatch unchanged (pools keep `Address` token fields, wrap at the `tokens()` boundary).
- Modify `src/topology.rs` — graph adjacency (`by_from`), `token_path`, `allowed_tokens`, `tokens` field → `TokenId`; `pool_path` stays `Address`.
- Modify `src/loop_solver.rs`, `src/tx_decomposer.rs` — token comparisons/keys → `TokenId`.
- Modify `src/executor.rs`, `src/revm_sim.rs`, `src/eravm_client.rs` — EVM exec sites unwrap via `TokenId::as_evm()`.
- Modify `src/discovery/*`, `src/constants.rs` — EVM token literals wrapped via `TokenId::evm(addr)`.

**Phase 2–3 (Cosmos, additive):**
- Create `src/cosmos/mod.rs`, `src/cosmos/client.rs` (LCD), `src/cosmos/osmosis/mod.rs`, `osmosis/gamm.rs` (pool+math), `osmosis/discovery.rs`.
- Modify `src/pool.rs` — add `AnyPool::Cosmos(CosmosPool)` + dispatch arms.
- Modify `src/tx_decomposer.rs` — GAMM coefficients in `analytic_optimal_input`.
- Modify `src/engine.rs`/`src/constants.rs`/`src/registry.rs`/`src/main.rs` — `Chain::Osmosis`, `OSMOSIS_CONFIG`, wiring.

---

## Phase 0 — TokenId foundation (additive, breaks nothing)

### Task 1: `TokenId` + denom interner

**Files:**
- Create: `src/token_id.rs`
- Modify: `src/lib.rs` (add `pub mod token_id;`)

- [ ] **Step 1: Write the failing tests** (`src/token_id.rs` bottom)

```rust
#[cfg(test)]
mod tests {
    use super::*;
    use alloy::primitives::address;

    #[test]
    fn evm_roundtrip_and_as_evm() {
        let a = address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");
        let t = TokenId::evm(a);
        assert_eq!(t.as_evm().unwrap(), a);
        assert!(matches!(t, TokenId::Evm(_)));
    }

    #[test]
    fn cosmos_intern_roundtrip_and_dedup() {
        let a = TokenId::cosmos("uosmo");
        let b = TokenId::cosmos("uosmo");
        let c = TokenId::cosmos("uatom");
        assert_eq!(a, b);            // same denom → same id
        assert_ne!(a, c);
        assert_eq!(a.denom().unwrap(), "uosmo");
        assert!(a.as_evm().is_err()); // cosmos has no evm address
    }

    #[test]
    fn is_copy_hash_ord() {
        let t = TokenId::cosmos("uosmo");
        let _copy = t;                 // Copy
        let _again = t;                // still usable → Copy proven
        let mut s = std::collections::HashSet::new();
        s.insert(t);
        assert!(s.contains(&t));
        let mut v = vec![TokenId::cosmos("b"), TokenId::cosmos("a")];
        v.sort();                      // Ord
    }
}
```

- [ ] **Step 2: Run to verify fail**

Run: `cargo test --lib token_id`
Expected: FAIL (module not found / types undefined).

- [ ] **Step 3: Implement `src/token_id.rs`**

```rust
//! Ecosystem-agnostic token identity. `Copy` so the loop-solver hot loop keeps
//! stack-only keys (see spec §3.1). EVM tokens carry their 20-byte address
//! verbatim; Cosmos tokens carry a small interned id for their denom string.

use std::collections::HashMap;
use std::sync::{OnceLock, RwLock};
use alloy::primitives::Address;
use crate::errors::ArlandaError;

/// Interned index into the global denom table.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug)]
pub struct DenomId(u32);

#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug)]
pub enum TokenId {
    Evm(Address),
    Cosmos(DenomId),
}

struct Interner {
    by_str: HashMap<String, u32>,
    by_id: Vec<String>,
}

fn interner() -> &'static RwLock<Interner> {
    static I: OnceLock<RwLock<Interner>> = OnceLock::new();
    I.get_or_init(|| RwLock::new(Interner { by_str: HashMap::new(), by_id: Vec::new() }))
}

impl TokenId {
    pub fn evm(a: Address) -> Self { TokenId::Evm(a) }

    /// Intern a Cosmos denom string and return its stable `TokenId`.
    pub fn cosmos(denom: &str) -> Self {
        {
            let r = interner().read().unwrap();
            if let Some(&id) = r.by_str.get(denom) { return TokenId::Cosmos(DenomId(id)); }
        }
        let mut w = interner().write().unwrap();
        // Re-check under the write lock (another thread may have interned it).
        if let Some(&id) = w.by_str.get(denom) { return TokenId::Cosmos(DenomId(id)); }
        let id = w.by_id.len() as u32;
        w.by_id.push(denom.to_string());
        w.by_str.insert(denom.to_string(), id);
        TokenId::Cosmos(DenomId(id))
    }

    /// The EVM address, or an error for a Cosmos token (EVM money-path guard).
    pub fn as_evm(&self) -> Result<Address, ArlandaError> {
        match self {
            TokenId::Evm(a) => Ok(*a),
            TokenId::Cosmos(_) => Err(ArlandaError::Other(
                "TokenId::as_evm() on a Cosmos token — EVM-only path".into())),
        }
    }

    /// The denom string for a Cosmos token (resolves the interned id).
    pub fn denom(&self) -> Option<String> {
        match self {
            TokenId::Cosmos(DenomId(id)) => interner().read().unwrap().by_id.get(*id as usize).cloned(),
            TokenId::Evm(_) => None,
        }
    }
}

impl std::fmt::Display for TokenId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TokenId::Evm(a) => write!(f, "{a:?}"),
            TokenId::Cosmos(_) => write!(f, "{}", self.denom().unwrap_or_default()),
        }
    }
}
```

> NOTE: if `ArlandaError::Other(String)` does not exist, use the nearest existing variant (check `src/errors.rs`) — e.g. add `Other(String)` or reuse `RpcError`. Pick one and use it consistently.

- [ ] **Step 4: Run to verify pass**

Run: `cargo test --lib token_id`
Expected: PASS (3 tests).

- [ ] **Step 5: Commit**

```bash
git add src/token_id.rs src/lib.rs src/errors.rs
git commit -m "feat: TokenId (Copy, EVM|Cosmos) + denom interner"
```

---

## Phase 1 — ChainKind + the type cutover (SAFETY-GATED)

> **GATE:** Phase 1 must end with the ENTIRE existing test suite green and the ZKsync + Arc smokes still working. Do NOT start Phase 2 until then. The cutover touches the real-money EVM execution path.

### Task 2: `ChainKind` + `Chain::kind()`

**Files:** Modify `src/engine.rs` (the `Chain` enum block).

- [ ] **Step 1: Write the failing test** (`src/engine.rs` tests mod)

```rust
#[test]
fn chain_kind_classifies() {
    assert_eq!(Chain::Ethereum.kind(), ChainKind::Evm);
    assert_eq!(Chain::Zksync.kind(), ChainKind::Evm);
    // Osmosis is added in Task 9; until then assert only the EVM default holds.
}
```

- [ ] **Step 2: Run to verify fail** — `cargo test --lib chain_kind_classifies` → FAIL (ChainKind undefined).

- [ ] **Step 3: Implement** (near the `Chain` enum in `src/engine.rs`)

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChainKind { Evm, Cosmos }

impl Chain {
    /// The single ecosystem-classification point. New Cosmos chains add one arm.
    pub fn kind(&self) -> ChainKind {
        match self {
            // Chain::Osmosis => ChainKind::Cosmos,  // uncommented in Task 9
            _ => ChainKind::Evm,
        }
    }
}
```

- [ ] **Step 4: Run to verify pass** — `cargo test --lib chain_kind_classifies` → PASS.

- [ ] **Step 5: Commit** — `git commit -am "feat: ChainKind + Chain::kind() ecosystem tag"`

### Task 3: Cut `Address` → `TokenId` at token-identity sites

**Files (token-identity sites — pool ids stay `Address`):**
- `src/solver.rs:7-8` — `TradeInstruction.token_in`, `token_out`.
- `src/pool.rs:72,252` — `fn tokens(&self) -> Vec<TokenId>` (was `&[Address]`); construct `TokenId::Evm` from each pool's stored `Address` tokens.
- `src/topology.rs` — `allowed_tokens: Option<HashSet<TokenId>>` (:16), `tokens: Vec<TokenId>` (:54), `token_path: Vec<TokenId>` (:60); `pool_path` (:61) stays `Address`; graph adjacency `by_from: HashMap<TokenId, Vec<usize>>` (:266).
- `src/engine.rs`, `src/loop_solver.rs`, `src/tx_decomposer.rs`, `src/discovery.rs`, `src/mempool.rs`, `src/main.rs` — every `profit_token: Address` → `profit_token: TokenId`; token comparisons/keys → `TokenId`.
- `src/executor.rs`, `src/revm_sim.rs`, `src/eravm_client.rs` — EVM exec sites unwrap with `tokenid.as_evm()?` before building calldata / revm txs.
- `src/constants.rs`, `src/discovery/*` — wrap EVM token-address literals as `TokenId::evm(addr)` (base/profit token, allowed-token sets, per-pool token construction).

**This is a compiler-driven cutover. The pattern at every site:**
- A value that is a TOKEN identity: `Address` → `TokenId`; construct EVM ones with `TokenId::evm(addr)`.
- A value that is a POOL id / contract / calldata target: leave as `Address`.
- An EVM-only consumer of a token (executor calldata, revm/EraVM): call `.as_evm()?` to recover the `Address`, propagating the error (fail-closed).

- [ ] **Step 1: Change the source types** — edit `TradeInstruction` (solver.rs), `tokens()` (pool.rs, return `Vec<TokenId>` built from the pool's `Address` fields via `TokenId::evm`), the `topology.rs` fields above, and every `profit_token: Address` → `TokenId`.

- [ ] **Step 2: Compile and fix every error** — Run `cargo build 2>&1 | grep -E '^error' | head -50`. For each error: apply the pattern above (token → `TokenId::evm`/`as_evm()`; pool-id → stays). Repeat until `cargo build` is clean. (Expect dozens of sites — the compiler lists them all; none are silent.)

- [ ] **Step 3: EVM exec guard** — at each executor/revm/eravm token-consumption site, ensure the `Address` is obtained via `.as_evm()?` (not a new field), so a Cosmos token fails closed. Add at the EVM validation entry in `engine.rs` (route_from_topology / the revm branch): `debug_assert_eq!(chain.kind(), ChainKind::Evm);`.

- [ ] **Step 4: Run the FULL suite** — Run `cargo test` (all tests). Expected: PASS, same count as before the cutover (no test deleted). Fix any breakage before proceeding.

- [ ] **Step 5: Smoke the real-money EVM path unchanged** —
  Run ZKsync DEX smoke:
  `RUST_LOG=info CHAIN=zksync DEX_ONLY=koi RPC_URLS=https://mainnet.era.zksync.io ./target/debug/arlanda 2>&1 | grep -E 'produced|loop solver produced|panic'`
  Expected: discovery + "loop solver produced K cycles", no panic.
  Run Arc smoke:
  `RUST_LOG=info CHAIN=arc DEX_ONLY=arc_v2 RPC_URLS=https://rpc.testnet.arc.network ./target/debug/arlanda 2>&1 | grep -E 'produced|loop solver produced|panic'`
  Expected: 647 pools → "loop solver produced K cycles", no panic.

- [ ] **Step 6: Commit (the isolated cutover)** —
```bash
git add -A
git commit -m "refactor: token identity Address -> TokenId (EVM path unchanged, suite green)"
```

---

## Phase 2 — Cosmos subsystem (additive — cannot break EVM)

### Task 4: LCD REST client

**Files:** Create `src/cosmos/mod.rs` (`pub mod client; pub mod osmosis;`), `src/cosmos/client.rs`; Modify `src/lib.rs` (`pub mod cosmos;`).

- [ ] **Step 1: Failing test** (`src/cosmos/client.rs`, gated live test)

```rust
#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn lcd_node_info_live() {
        if std::env::var("COSMOS_LIVE").is_err() { return; } // gated
        let c = CosmosLcdClient::new("https://lcd.osmosis.zone");
        let h = c.latest_height().await.unwrap();
        assert!(h > 0);
    }
}
```

- [ ] **Step 2: Run** — `COSMOS_LIVE=1 cargo test --lib cosmos::client` → FAIL (undefined).

- [ ] **Step 3: Implement `CosmosLcdClient`** — thin reqwest GET wrapper reusing the existing retry/backoff if it is transport-agnostic; else a plain `reqwest::Client` with a small retry loop. Methods needed now: `latest_height()` (`GET /cosmos/base/tendermint/v1beta1/blocks/latest`) and a generic `get_json<T: DeserializeOwned>(path, query) -> Result<T>`. Store `base_url: String`.

```rust
use serde::de::DeserializeOwned;
use crate::errors::ArlandaError;

#[derive(Clone)]
pub struct CosmosLcdClient { base: String, http: reqwest::Client }

impl CosmosLcdClient {
    pub fn new(base: &str) -> Self {
        Self { base: base.trim_end_matches('/').to_string(), http: reqwest::Client::new() }
    }
    pub async fn get_json<T: DeserializeOwned>(&self, path: &str) -> Result<T, ArlandaError> {
        let url = format!("{}{}", self.base, path);
        let resp = self.http.get(&url).send().await
            .map_err(|e| ArlandaError::RpcError(format!("lcd get {url}: {e}")))?;
        resp.json::<T>().await
            .map_err(|e| ArlandaError::RpcError(format!("lcd decode {url}: {e}")))
    }
    pub async fn latest_height(&self) -> Result<u64, ArlandaError> {
        #[derive(serde::Deserialize)] struct H { block: B }
        #[derive(serde::Deserialize)] struct B { header: Hd }
        #[derive(serde::Deserialize)] struct Hd { height: String }
        let h: H = self.get_json("/cosmos/base/tendermint/v1beta1/blocks/latest").await?;
        h.block.header.height.parse().map_err(|_| ArlandaError::RpcError("bad height".into()))
    }
}
```

- [ ] **Step 4: Run** — `COSMOS_LIVE=1 cargo test --lib cosmos::client -- --nocapture` → PASS. Also `cargo build` clean.
- [ ] **Step 5: Commit** — `git commit -am "feat: Cosmos LCD REST client"`

### Task 5: Osmosis GAMM pool + closed-form quote

**Files:** Create `src/cosmos/osmosis/mod.rs` (`pub mod gamm; pub mod discovery;`), `src/cosmos/osmosis/gamm.rs`.

- [ ] **Step 1: Failing test** — golden value from the live LCD `EstimateSwapExactAmountIn` for one known pool (capture the expected `amount_out` during implementation; hardcode it).

```rust
#[test]
fn gamm_out_given_in_50_50() {
    // 50/50 pool reduces to constant-product: out = r_out * dx*(1-fee) / (r_in + dx*(1-fee))
    let p = OsmosisGammPool::new_test(/*r_in*/ 1_000_000, 1, /*r_out*/ 2_000_000, 1, /*fee_bps*/ 30);
    let out = p.quote_out(/*token_in idx*/ 0, /*dx*/ 10_000);
    // expected computed by hand / matched to live estimate (fill real number)
    assert_eq!(out, 19_762); // EXAMPLE — replace with the verified golden value
}
```

- [ ] **Step 2: Run** — `cargo test --lib osmosis::gamm` → FAIL.

- [ ] **Step 3: Implement `OsmosisGammPool`** — fields `{ pool_id: u64, assets: Vec<GammAsset> }`, `GammAsset{ token: TokenId, weight: u64, reserve: u128, exponent: u8 }`, `swap_fee_bps: u32`. `quote_out(in_idx, dx)` = Balancer `calcOutGivenIn` with weights; for `w_in==w_out` it collapses to CP. Use `f64` (consistent with the analytic) or u256 fixed-point; match the existing pool quote style. Provide `new_test(...)` for the unit test.

- [ ] **Step 4: Run** — `cargo test --lib osmosis::gamm` → PASS (after filling the verified golden value). **Add a second test for a non-50/50 (e.g. 80/20) pool.**
- [ ] **Step 5: Commit** — `git commit -am "feat: Osmosis GAMM pool + closed-form quote"`

### Task 6: `AnyPool::Cosmos` variant + dispatch arms

**Files:** Modify `src/pool.rs`.

- [ ] **Step 1:** Add `Cosmos(CosmosPool)` to `enum AnyPool` and `pub enum CosmosPool { OsmosisGamm(OsmosisGammPool) }`. Add the arm to EVERY `AnyPool` match method (~18 methods): `tokens()` → the pool's `TokenId`s; `quote_swap()` → `OsmosisGammPool::quote_out`; `metadata()`/`reserves()`/`pool_type()`/`is_stale()`/`refresh*()` → Cosmos-appropriate; EVM-only dispatchers (`eth_call_quote`, `quote_call`, `decode_quote`, `balance_of`, any revm path) → `None`/`Err`/unreachable for Cosmos (it is never called under a Cosmos chain).
- [ ] **Step 2:** Run `cargo build` → fix until the match arms are exhaustive. Expected: clean.
- [ ] **Step 3:** Commit — `git commit -am "feat: AnyPool::Cosmos dispatch arms"`

### Task 7: Osmosis GAMM discovery

**Files:** Create `src/cosmos/osmosis/discovery.rs`.

- [ ] **Step 1: Failing live test** (gated `COSMOS_LIVE=1`): discover Osmosis GAMM pools, assert `> 0` and that a known denom (`uosmo`) interns and appears.
- [ ] **Step 2: Run** → FAIL.
- [ ] **Step 3: Implement** — `GET /osmosis/gamm/v1beta1/pools?pagination.limit=...` (paginate via `pagination.next_key`), deserialize each pool's `pool_assets` (denom, amount, weight) + `pool_params.swap_fee`, intern denoms → `TokenId::cosmos(denom)`, build `AnyPool::Cosmos(CosmosPool::OsmosisGamm(...))`. Filter dust by a min-reserve floor (env `OSMOSIS_MIN_LIQUIDITY`). Return `Vec<AnyPool>`.
- [ ] **Step 4: Run** — `COSMOS_LIVE=1 cargo test --lib osmosis::discovery -- --nocapture` → PASS.
- [ ] **Step 5: Commit** — `git commit -am "feat: Osmosis GAMM discovery (LCD)"`

### Task 8: GAMM coefficients in `analytic_optimal_input`

**Files:** Modify `src/tx_decomposer.rs`.

- [ ] **Step 1: Failing test** — a 2-leg GAMM cycle; assert the analytic optimum matches a numeric sweep maximum within tolerance.
- [ ] **Step 2: Run** → FAIL.
- [ ] **Step 3: Implement** — in the per-leg Möbius accumulation, add a branch for `AnyPool::Cosmos(CosmosPool::OsmosisGamm(p))`: compute the weighted-product leg's `out(x)=A·x/(B·x+C)` coefficients (for 50/50, identical to the existing CP branch; for general weights, derive A/B/C from `calcOutGivenIn` linearized form, or fall back to a tolerance-bounded numeric optimize if the closed form is not a Möbius). Keep CP/V3/linear branches unchanged.
- [ ] **Step 4: Run** → PASS.
- [ ] **Step 5: Commit** — `git commit -am "feat: analytic GAMM coefficients"`

---

## Phase 3 — Wiring + live smoke

### Task 9: `Chain::Osmosis` + config + registry

**Files:** Modify `src/engine.rs` (Chain variant + `kind()` arm), `src/constants.rs` (`OSMOSIS_CONFIG`), `src/registry.rs` (Osmosis discovery wiring), `src/main.rs` (`parse_chain`).

- [ ] **Step 1:** Add `Chain::Osmosis`; uncomment `Chain::Osmosis => ChainKind::Cosmos` in `kind()`; add `"osmosis" | "osmosis-1" => Chain::Osmosis` to `parse_chain`; update the now-failing `chain_kind_classifies` test to assert `Chain::Osmosis.kind() == ChainKind::Cosmos`.
- [ ] **Step 2:** Add `OSMOSIS_CONFIG: ChainConfig` — LCD endpoint(s) (`https://lcd.osmosis.zone`), base/profit token `TokenId::cosmos("uosmo")` (or an env-overridable USDC denom), no router/quoter/Multicall3. Add `Chain::Osmosis => &OSMOSIS_CONFIG` to `get_config`.
- [ ] **Step 3:** In the engine's discovery dispatch, branch on `chain.kind()`: `Cosmos` → run the Osmosis discovery (Task 7) via the LCD client; `Evm` → existing path. (Find where `build_discoveries`/discovery is invoked; add the Cosmos branch there.)
- [ ] **Step 4:** Run `cargo build` + `cargo test` → clean + green.
- [ ] **Step 5:** Commit — `git commit -am "feat: wire Chain::Osmosis (LCD discovery + config)"`

### Task 10: Live Osmosis detection smoke

- [ ] **Step 1:** Run:
`RUST_LOG=info CHAIN=osmosis ./target/debug/arlanda 2>&1 | grep -iE 'osmosis|discovered pools|pools after BFS|loop solver produced|panic'`
- [ ] **Step 2:** Expected: Osmosis GAMM pools discovered (`> 0`), graph built, "loop solver produced K candidate cycles", **no panic**. `$0`/equilibrium is acceptable — the goal is the Cosmos path running through the shared TokenId-keyed core.
- [ ] **Step 3:** Re-run the ZKsync + Arc smokes (Task 3 Step 5) once more to confirm no regression from the wiring. Commit nothing (verification only) unless a fix is needed.

---

## Self-Review

**Spec coverage:** TokenId (T1) ✓ · interner (T1) ✓ · ChainKind/kind() (T2,T9) ✓ · cutover + EVM guards + green-suite gate (T3) ✓ · LCD client (T4) ✓ · Osmosis GAMM pool+math (T5) ✓ · AnyPool::Cosmos dispatch (T6) ✓ · discovery (T7) ✓ · analytic GAMM (T8) ✓ · wiring (T9) ✓ · live smoke (T10) ✓ · out-of-scope (CL/stable/Astroport/exec) not planned ✓.

**Placeholder scan:** The GAMM golden value (T5) and the non-Möbius general-weight fallback (T8) are flagged to be filled/decided during implementation against the live LCD — these are data/derivation captures, not skipped work; each has a concrete acceptance test. `ArlandaError::Other` existence is flagged in T1.

**Type consistency:** `TokenId::evm`/`cosmos`/`as_evm`/`denom` used consistently across T1, T3, T6, T7, T9. `OsmosisGammPool::quote_out`/`new_test` consistent T5↔T6↔T8. Pool ids stay `Address` everywhere; only token-identity sites move to `TokenId`.
