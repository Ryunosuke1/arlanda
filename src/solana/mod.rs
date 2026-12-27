//! Solana adapter (unit 4): Raydium + Orca discovery, Jupiter validation
//! oracle, LST linear leg, and swap-transaction encoding for simulation.
//!
//! The solver core (Möbius composition, cycle search, ranking) is
//! chain-agnostic; everything Solana-specific — discovery, quote state,
//! encoding, simulation — lives in this module, mirroring the Cosmos
//! adapter's split. Design points (2026-12-23):
//! - Tokens key on `TokenId::Solana(mint)`; pools enter the shared topology
//!   as `AnyPool::Solana`.
//! - Jupiter is a validation oracle only, never a topology pool.
//! - No flash loan: own-capital sizing; 1232-byte tx cap and compute-unit
//!   budget are modelled in the encoder.
//! - Simulation only: there is no send/broadcast path in this module.

pub mod discovery;
pub mod jupiter;
pub mod pool;
pub mod rpc;
pub mod tx;

pub use discovery::{discover_solana, SolanaDiscoveryConfig, SolanaDiscoveryStats};
pub use jupiter::{JupiterOracle, JupiterQuote};
pub use pool::{SolanaCurve, SolanaPool, SolanaVenue};
pub use rpc::{SimulationResult, SolanaRpc};
