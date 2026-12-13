# Arlanda — DeFi arbitrage solver

## Build & test
- `cargo build` / `cargo test` — standard. Tests live in `#[cfg(test)] mod tests` inside each source file.
- Default features include **`ipopt-solver`**. **`ipopt-src`** pulls **Coin-OR Ipopt + MUMPS + OpenBLAS** (heavy first-time compile). **`[patch.crates-io]`** redirects **`ipopt-sys`** to **[`vendor/ipopt-sys`](vendor/ipopt-sys)** so its `build.rs` prefers **`DEP_IPOPT_INCLUDE`** from `ipopt-src` before **`pkg-config`**. Fortran (e.g. **gfortran**) may be required; see [**ipopt-sys** README](https://github.com/elrnv/ipopt-rs/tree/master/ipopt-sys). If patching causes trouble, revert the patch entry and rely on **`brew install ipopt`** / `coinor-libipopt-dev` so `pkg-config` finds Ipopt alone.

- **`cargo build --no-default-features`** — Newton-only path (`solve_marginal_prices` → `newton_raphson` without linking Ipopt).
- Optional threading: **`OMP_NUM_THREADS`**, **`OPENBLAS_NUM_THREADS`** (linear algebra backends used by Ipopt).
- Pre-existing failure: `test_solver_extreme_prices` (convergence threshold on pathological prices, unrelated to changes).

## Run
- `cargo run --bin arlanda` — connects to Ethereum mainnet via endpoints in `src/constants.rs`. Requires no env vars by default (API keys are in code for Alchemy/DRPC/Tenderly).
- Env vars: `CHAIN` (ethereum|arbitrum|optimism|base|polygon|sonic), `SUBGRAPH_URL`, `V3_SUBGRAPH_URL`, `PROFIT_TOKEN`. Sonic defaults to the public `https://rpc.soniclabs.com` endpoint.
- Subgraph gateways embed a hardcoded API key (`1002e50af6d7c36e73dd4025908b89b7`); override via env or constants.

## Architecture
- **Entrypoint**: `src/main.rs` → `Engine::find_best_route()` (`src/engine.rs`)
- **Discovery** (`src/discovery/`): fetches pool lists from The Graph subgraphs (Uniswap V2/V3, Curve, Aave, Sky). BFS-filters to connected component of `profit_token`.
- **Topology** (`src/topology.rs`): builds a directed marginal-weight graph from all pools, runs Bellman-Ford variant to find candidate negative-weight cycles.
- **Solver** (`src/solver.rs`): `solve_marginal_prices` tries **Ipopt** (equality constraints `R(log_prices)=0`, LBFGS Hessian, central FD on residuals; sync CPU) when `ipopt-solver` is enabled, otherwise **Newton-Raphson** (`nalgebra`). Extracts arbitrage trades from equilibrium prices.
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
