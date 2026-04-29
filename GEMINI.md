# Arlanda Project Overview

Arlanda is a high-performance DeFi solver designed to find optimal trade routes and arbitrage opportunities across various Decentralized Exchanges (DEXs) using **Marginal Price Optimization (MPO)**. The project implements a Newton-Raphson solver to find equilibrium prices across interconnected liquidity pools.

## Architecture

The project is structured as a library and a CLI tool, following a modular architecture:

- **Core Abstractions (`src/pool.rs`)**: Defines the `Pool` trait, a standard interface that every DEX implementation must follow. It includes methods for quoting swaps, refreshing state, and computing price deltas.
- **Optimization Engine (`src/solver.rs`)**: Implements the Marginal Price Optimization algorithm. It uses numerical methods (Jacobian matrices via `nalgebra`) to solve for a price vector where net token flows are minimized.
- **Protocol Implementations (`src/pools/`)**:
  - `UniswapV2Pool`: Constant-product AMM implementation (xy=k) with fee support.
  - `CurvePool` / `IdentityPool`: Placeholders/implementations for other invariant types.
- **Pool Management (`src/enumerator.rs`)**: Logic for concurrently discovering and refreshing the state of multiple pools using `tokio` and `ethers-rs`.
- **Error Handling (`src/errors.rs`)**: Centralized `ArlandaError` enum using `thiserror`.

## Tech Stack

- **Language**: Rust (Edition 2024)
- **Blockchain Interface**: `ethers-rs` (Ethereum library)
- **Async Runtime**: `tokio`
- **Linear Algebra**: `nalgebra` (for matrix and vector operations in the solver)
- **Observability**: `tracing` and `tracing-subscriber`
- **CLI**: `clap`

## Building and Running

### Prerequisites
- Rust toolchain (latest stable)
- An Ethereum RPC URL (e.g., Infura, Alchemy, or a local node)

### Commands
- **Build**: `cargo build`
- **Run CLI**: `RPC_URL=<your_rpc_url> cargo run`
- **Run Tests**: `cargo test`

## Development Conventions

- **Async-First**: All I/O and RPC-bound operations use `async/await`.
- **Numerical Stability**: The solver uses `nalgebra`'s dynamic vectors and matrices. Regularization is applied during Jacobian inversion to ensure stability.
- **Protocol Extensibility**: To add a new DEX, implement the `Pool` trait in `src/pools/` and add the protocol to `DexType` and `PoolType`.
- **Observability**: Use `tracing::info!`, `tracing::warn!`, and `tracing::error!` for logging. The main entry point initializes a `tracing-subscriber`.
- **Testing**:
  - Unit tests are located within the source files (in `mod tests`).
  - Integration tests and complex solver scenarios are in the `tests/` directory.
  - Mock pools are used extensively in tests to verify solver convergence without requiring a live RPC.
