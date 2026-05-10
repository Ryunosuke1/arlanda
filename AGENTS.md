# Arlanda — DeFi arbitrage solver

## Build & test
- `cargo build` / `cargo test` — standard. Tests live in `#[cfg(test)] mod tests` inside each source file.
- Pre-existing failure: `test_solver_extreme_prices` (convergence threshold on pathological prices, unrelated to changes).

## Run
- `cargo run --bin arlanda` — connects to Ethereum mainnet via endpoints in `src/constants.rs`. Requires no env vars by default (API keys are in code for Alchemy/DRPC/Tenderly).
- Env vars: `CHAIN` (ethereum|arbitrum|optimism|base|polygon), `SUBGRAPH_URL`, `V3_SUBGRAPH_URL`, `PROFIT_TOKEN`.
- Subgraph gateways embed a hardcoded API key (`1002e50af6d7c36e73dd4025908b89b7`); override via env or constants.

## Architecture
- **Entrypoint**: `src/main.rs` → `Engine::find_best_route()` (`src/engine.rs`)
- **Discovery** (`src/discovery/`): fetches pool lists from The Graph subgraphs (Uniswap V2/V3, Curve, Aave, Sky). BFS-filters to connected component of `profit_token`.
- **Topology** (`src/topology.rs`): builds a directed marginal-weight graph from all pools, runs Bellman-Ford variant to find candidate negative-weight cycles.
- **Solver** (`src/solver.rs`): Newton-Raphson optimizer (Jacobian via `nalgebra`) for local price equilibrium. Extracts arbitrage trades from equilibrium prices.
- **Tx decomposer** (`src/tx_decomposer.rs`): simulates exact cycle amounts, splits flows across pools.
- **Accelerator** (`src/accelerator/`): GPU-accelerated solver via wgpu (WGSL shaders in `src/accelerator/shaders/`).

## Debug output (debug builds only)
- `debug_discovery_pools.json` — pools metadata after BFS filtering
- `debug_topology_graph.json` — PoolGraph (nodes + edges with weights)
- `debug_topology_candidates.json` — candidate cycles + TopologyReport

## Key conventions
- `Pool` trait (`src/pool.rs`) — all DEX protocols implement this. Add new DEX: implement trait in `src/pools/`, add variant to `AnyPool` in `src/pool.rs`, add discovery in `src/discovery/`.
- `#[derive(Serialize)]` already on topology structs: `PoolGraph`, `GraphEdge`, `CandidateCycle`, `TopologyReport`.
- Uses alloy v1.x (NOT ethers-rs). `Provider` trait from `alloy::providers`.
- GEMINI.md is stale (references ethers-rs, v0 API).
