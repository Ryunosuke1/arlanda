# Cosmos abstraction layer + Osmosis GAMM pilot — design

- **Date:** 2026-06-09
- **Status:** Approved (brainstorming) → pending implementation plan
- **Scope:** First sub-project of broader "Cosmos support". Detection-only.

## 1. Goal & scope

Extend the Arlanda arbitrage engine to support **non-EVM (Cosmos) chains**, reusing the
chain-agnostic core (loop-solver + analytic Möbius optimizer + topology graph) while adding
a parallel Cosmos discovery / RPC / pool / quoting subsystem.

This first sub-project delivers the **abstraction layer** plus a minimal **Osmosis GAMM**
(weighted-product / Balancer-style) detection path that *proves* the abstraction end-to-end.

**In scope**
- Generalize the engine's token identity from `Address` to a `TokenId` that can be either EVM
  or Cosmos (approach **B**), keeping it `Copy` via interned Cosmos denom ids.
- `ChainKind { Evm, Cosmos }` + `Chain::kind()` as the single ecosystem-classification point.
- A Cosmos subsystem: LCD (REST) client, Osmosis pool discovery, an `AnyPool::Cosmos` pool
  type with closed-form GAMM `quote_swap`.
- `analytic_optimal_input` extended with GAMM (weighted-product) Möbius coefficients.
- Wiring: `Chain::Osmosis`, an Osmosis `ChainConfig`, registry entry, `CHAIN=osmosis`.
- Detection only: discovery → graph → loop-solver → analytic. No execution.

**Out of scope (follow-on sub-projects, each its own spec)**
- Osmosis concentrated-liquidity (V3-like) and stableswap pool types.
- Astroport / other CosmWasm DEXs (smart-query discovery).
- Any execution path (atomic multi-msg tx build/sign/broadcast, flash atomicity).
- gRPC transport (LCD REST is sufficient for read-only detection).

## 2. Key decisions (with rationale)

| Decision | Choice | Why |
|---|---|---|
| Token identity | **B: generalize `Address` → `TokenId`** | First-class denom tokens; correct for a multi-ecosystem engine (user-chosen over the synthetic-address workaround A). |
| `TokenId` representation | **`Copy`, interned Cosmos ids** | Keeping `TokenId: Copy` means existing token-site code compiles after a type swap (no `Address`→non-`Copy` ownership rewrite), and the loop-solver hot loop keeps stack-only key compares — avoids B's two biggest costs (perf regression + borrow-checker churn). |
| Ecosystem tag | **`ChainKind { Evm, Cosmos }` + `Chain::kind()`** | One classification point; new Cosmos chains add one match arm. Avoids scattered `match chain { Osmosis => …, _ => … }` (miss-one-site bugs). |
| `Chain` enum shape | **Flat enum + `kind()` method** (not nested `Chain::Evm(..)`) | Existing `Chain::Ethereum` references stay unchanged; nesting is extra churn on top of the B refactor. |
| Cosmos RPC | **LCD REST (reuse `reqwest`)** | Read-only detection needs no proto codegen; matches the "prefer simple HTTP/subgraph" precedent. |
| Cosmos quoting | **Closed-form GAMM math** | GAMM (weighted-product) has no ticks, so the closed-form is *exact* — analytic == reality, no revm/simulate confirm needed for GAMM. |
| Validation | **Detection-only** | Matches the bot's monitor-only / no-PRIVATE_KEY constraint; execution is a separate future artifact. |

## 3. Architecture

### 3.1 `TokenId` (the seam)

```rust
/// Ecosystem-agnostic token identity. Copy so the hot loop keeps stack-only keys.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum TokenId {
    Evm(Address),       // [u8;20] — unchanged for EVM chains
    Cosmos(DenomId),    // interned index into the global denom table
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
struct DenomId(u32);
```

- A process-global **denom interner** (`OnceLock<RwLock<…>>`): `intern(&str) -> DenomId` and
  `resolve(DenomId) -> &str` (denoms are immutable once interned; resolution is read-mostly).
- **Replace `Address` with `TokenId` only at TOKEN-identity sites:** pool `token0`/`token1`
  (and `tokens()`), graph nodes, cycle leg `token_in`/`token_out`, `profit_token`, the BFS
  reachable set, `allowed_tokens`.
- **Leave `Address` as-is** for: pool ids, contract addresses, calldata targets, router/quoter
  addresses, revm/EraVM. These are EVM-specific; the Cosmos pool type carries its own pool
  identity (Osmosis numeric pool id) internally.
- The compiler enforces the cutover: every token-site that still passes an `Address` becomes a
  build error (no silent misses).

### 3.2 `ChainKind` + `Chain::kind()`

```rust
enum ChainKind { Evm, Cosmos }
impl Chain {
    fn kind(&self) -> ChainKind {
        match self { Chain::Osmosis => ChainKind::Cosmos, _ => ChainKind::Evm }
    }
}
```
- Top-level pipeline branches once: `match chain.kind() { Evm => evm discovery/RPC/revm path,
  Cosmos => cosmos LCD/closed-form path }`.
- The **shared** core (loop-solver, analytic, topology graph — all `TokenId`-keyed) does NOT
  branch on `kind` — it is ecosystem-agnostic.

### 3.3 Cosmos subsystem (`src/cosmos/`)

- `cosmos/client.rs` — `CosmosLcdClient` over `reqwest`: typed GET helpers for the LCD REST
  endpoints used by discovery + refresh. Owns base URL + retry/backoff (reuse existing layer).
- `cosmos/osmosis/discovery.rs` — query the GAMM pool list (`/osmosis/gamm/v1beta1/pools`,
  paginated), build `AnyPool::Cosmos` legs; intern each pool's denoms → `TokenId::Cosmos`.
- `cosmos/osmosis/gamm.rs` — `OsmosisGammPool { pool_id: u64, assets: Vec<(DenomId, weight,
  reserve, exponent)>, swap_fee }`; closed-form weighted-product `quote_swap` + `reserves()`
  exposed as `TokenId`-keyed metadata.

### 3.4 `AnyPool::Cosmos` + dispatch

- Add `AnyPool::Cosmos(CosmosPool)` (an enum over the Cosmos pool kinds; GAMM only for now).
- Add the ~13 dispatch arms (`quote_swap`, `tokens`, `metadata`, `reserves`, `refresh*`,
  `pool_type`, `is_stale`, …), mechanical like the IziSwap/Maverick additions. EVM-only
  dispatchers (`eth_call_quote`, `quote_call`, `balance_of`, revm paths) return `None`/error
  for Cosmos and are never reached under a Cosmos chain.

### 3.5 `analytic_optimal_input` GAMM extension

- The optimizer already composes per-leg Möbius `out(x)=A·x/(B·x+C)` for CP, V3, and linear
  legs. Add the **weighted-product (GAMM)** per-leg coefficients (Balancer `calcOutGivenIn`
  with weights `w_in`,`w_out`). For the common 50/50 GAMM pool this reduces to the CP case;
  the general weighted case gets its own coefficient derivation. Because GAMM is tick-free, the
  closed-form optimum is exact.

### 3.6 Detection-only validation

- No revm / EraVM for Cosmos. The loop-solver + analytic produce candidates; for GAMM the
  closed-form is exact, so the analytic profit IS the validated profit. (An optional LCD swap
  `EstimateSwapExactAmountIn` cross-check can be added later, not in this sub-project.)

### 3.7 Wiring

- `Chain::Osmosis` variant + `kind()` arm + `parse_chain("osmosis"|"osmosis-1")`.
- `OSMOSIS_CONFIG: ChainConfig` — LCD endpoint(s), base/profit token (`TokenId::Cosmos` for
  e.g. `uosmo` or `ibc/...USDC`), no Multicall3/router/quoter (Cosmos has none).
- Registry: an Osmosis discovery entry (its own family/driver, not a `DexEntry` factory).

### 3.8 EVM money-path guards (defense in depth)

1. **Type:** EVM executor/revm/calldata signatures take `Address`, not `TokenId` — a Cosmos
   token can't reach them without an explicit `as_evm()` unwrap.
2. **Unwrap guard:** `TokenId::as_evm() -> Result<Address>` errors on a `Cosmos` variant; the
   EVM encode path uses it and fails closed.
3. **Chain guard:** EVM execution/validation entry asserts `chain.kind() == Evm`.

## 4. Components & interfaces (units)

| Unit | Does | Used via | Depends on |
|---|---|---|---|
| `TokenId` + denom interner | Ecosystem-agnostic token key | value type across graph/solver/pools | nothing (leaf) |
| `ChainKind`/`Chain::kind()` | Classify a chain's ecosystem | top-level pipeline branch + guards | `Chain` |
| `CosmosLcdClient` | Typed LCD REST reads | discovery + refresh | reqwest, retry layer |
| `OsmosisGammPool` | GAMM closed-form quote + reserves | `AnyPool::Cosmos` dispatch | `TokenId`, denom interner |
| Osmosis discovery | Build Cosmos pools from LCD | engine discovery (Cosmos branch) | client, gamm pool |
| analytic GAMM coeffs | Size-optimize GAMM legs | `analytic_optimal_input` | pool reserves/weights |

## 5. Data flow

`CHAIN=osmosis` → `kind()==Cosmos` → Cosmos discovery (LCD pool list) → `Vec<AnyPool::Cosmos>`
(denoms interned to `TokenId::Cosmos`) → **shared** topology graph (TokenId nodes) → **shared**
loop-solver (cycles) → **shared** `analytic_optimal_input` (GAMM coeffs) → best cycle + profit.
Reporting resolves `TokenId::Cosmos(DenomId)` → denom string for human output.

## 6. Error handling

- LCD failures: retry/backoff (reuse existing); a failed pool page warns + continues (partial
  discovery), mirroring the on-chain discoveries.
- Interner: `resolve` of an unknown `DenomId` is a programmer error (panic in debug); intern is
  infallible.
- Guards (3.8) fail closed (error, never silently mis-encode).

## 7. Testing

- **Unit:** GAMM `quote_swap` vs known Osmosis pool numbers (golden values from the live LCD
  `EstimateSwapExactAmountIn`); weighted (non-50/50) case; analytic GAMM optimum vs a numeric
  sweep. Interner round-trip + `Copy`/`Hash`/`Ord`. `TokenId::as_evm()` errors on Cosmos.
- **Guard:** feeding a `TokenId::Cosmos` into the EVM calldata encoder returns an error.
- **Smoke (live Osmosis LCD):** `CHAIN=osmosis` discovers GAMM pools (>0) → graph → "loop
  solver produced K cycles" with no panic. `$0`/equilibrium is acceptable; the goal is the
  Cosmos path running through the shared core.
- **Regression:** the full existing EVM test suite still passes after the `TokenId` cutover
  (this is the primary safety gate for the B refactor).

## 8. Risks & mitigations

- **B refactor blast radius (touches every token site):** mitigated by `TokenId: Copy`
  (most sites compile after the type swap) and the compiler's exhaustiveness (no silent
  misses). Land the `TokenId` cutover as its own commit with the full EVM suite green BEFORE
  adding any Cosmos code.
- **EVM money-path regression:** the triple guard (3.8) + the existing revm/executor tests are
  the gate. The EVM execution path must be byte-identical before/after the cutover.
- **Perf:** `TokenId` is `Copy` and the same size class as `Address` (enum tag + ≤20 bytes /
  4-byte DenomId) → loop-solver hot loop unaffected; verify the fast-tick latency is unchanged.

## 9. Decomposition (the broader "Cosmos support" roadmap)

1. **(this spec)** TokenId/ChainKind abstraction + Osmosis GAMM detection.
2. Osmosis concentrated-liquidity + stableswap pool types (+ LCD quote confirm for CL).
3. Astroport (CosmWasm smart-query discovery, CP+stableswap).
4. Cosmos execution artifact (atomic multi-msg tx; separate, gated, key-required).
