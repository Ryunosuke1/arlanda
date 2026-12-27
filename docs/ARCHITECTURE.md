# Arlanda architecture map

Library-first: embed `Engine`, call `find_best_route_async` in a loop
(see `src/main.rs` for the reference bot). Simulation/monitoring needs no
router or private key; submission is opt-in via `executor`.

## Layers (top = entry)

| Module | Role |
|---|---|
| `main.rs` / `bin_run_modes.rs` | Reference bot, WS_SUB resident ticks, confirm/ALERT |
| `engine/` | Orchestration: discovery, refresh, WS subscription, validation dispatch |
| `engine/pricing.rs` | Pair pricing, gas→profit conversion, probe sizes, liquidity floors |
| `engine/get_logs.rs` | Adaptive `eth_getLogs` chunking (provider caps) |
| `engine/snapshot.rs` | Persistent-cache topology snapshot (feature-gated) |
| `topology.rs` / `loop_solver.rs` / `solver.rs` | Graph, cycle enumeration/ranking, Möbius optimization |
| `pool.rs` + `pools/` | Per-venue pool math (quote/spot/legs) |
| `discovery/` + `registry.rs` + `constants.rs` | Venue discovery and chain/DEX registry |
| `revm_sim.rs` | Local revm whole-cycle validation, warm state cache |
| `executor.rs` / `bin_encoding.rs` / `bin_submit.rs` | Leg encoding, Flashbots/direct submission |
| `persistent_cache.rs` | Optional on-disk revm/topology cache (`persistent-cache` feature) |
| `cosmos/` | Cosmos LCD discovery (Osmosis, Neutron); `TokenId::Cosmos` legs |
| `nonevm/` | Non-EVM quote/discovery adapters (Ekubo/Starknet, Cetus/Sui, SunSwap/Tron, Rhea/NEAR; Aptos documented); `TokenId::Generic` legs, read-only |

## Data flow

discovery → topology (analytic tick, ms) → candidate ranking
(log-rate filter, analytic-profit rank) → revm validation (confirm) →
`RouteReport { instructions, best_net_profit, .. }` → optional submit.

## Conventions

- `best_net_profit` is the single best validated cycle; summed estimates
  over pool-sharing cycles are not simultaneously realizable.
- Sentinel legs (ArbitrageRouter) must never go to the Balancer-flash
  `ArbitrageExecutor` (raw calls to code-less addresses silently no-op).
- Env vars are read at the binary layer where possible; library users
  configure via `Engine` setters.
