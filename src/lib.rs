//! # Arlanda — No-Principal Arbitrage Detection Engine
//!
//! Arlanda is a chain-agnostic, multi-ecosystem (EVM + Cosmos) **detection** engine for
//! no-principal (flash-loan-backed) arbitrage opportunities across decentralised exchanges.
//! It is monitor-only by default; execution requires an operator to explicitly enable it.
//!
//! ## Architecture
//!
//! ```text
//! ┌─────────────────────────────────────────────────────────────────────┐
//! │  Ecosystem seam                                                      │
//! │  TokenId { Evm(Address), Cosmos(String) }                           │
//! │  Chain::kind() → ChainKind { Evm | Cosmos }                        │
//! └───────────────────────┬─────────────────────────────────────────────┘
//!                         │
//!              ┌──────────▼──────────┐
//!              │    AnyPool / Pool   │  ← per-DEX discovery modules
//!              │  (pool abstraction) │    (UniV2/V3/V4, Solidly/Velodrome,
//!              └──────────┬──────────┘     Curve, Balancer, SyncSwap, …)
//!                         │
//!              ┌──────────▼──────────────────┐
//!              │  LoopSolver                  │  negative-cycle finder
//!              │  (Bellman-Ford on log-price  │  over the pool graph
//!              │   weighted graph)            │
//!              └──────────┬───────────────────┘
//!                         │
//!              ┌──────────▼────────────────────────────┐
//!              │  tx_decomposer::analytic_optimal_input │  chain-agnostic
//!              │  (Möbius / closed-form optimal sizing) │  profit sizing
//!              └──────────┬────────────────────────────┘
//!                         │
//!        ┌────────────────┼──────────────────────┐
//!        │                │                       │
//! ┌──────▼──────┐  ┌──────▼───────┐  ┌──────────▼──────────┐
//! │  revm        │  │  EraVM       │  │  Closed-form         │
//! │ (in-process  │  │  sidecar     │  │  (Cosmos GAMM,       │
//! │  EVM sim)   │  │  (ZKsync /   │  │   constant-product)  │
//! └─────────────┘  │  zkEVM,      │  └─────────────────────-┘
//!                  │  eravm-       │
//!                  │  validator/) │
//!                  └──────────────┘
//! ```
//!
//! ## Detection Modes
//!
//! | Mode | Description |
//! |------|-------------|
//! | `snapshot` | Equilibrium scan — baseline, typically $0 net on mainnet |
//! | `WS_SUB=1` | Subscribe to confirmed swap logs; re-solve on each perturbation |
//! | `MEMPOOL_BACKRUN=1` | Monitor pending mempool txs; simulate then back-run (Ethereum) |
//! | `BG_ROUTE_LOOP=1` | Continuous background route re-evaluation |
//!
//! ## Safety
//!
//! **Monitor-only by default.** No `PRIVATE_KEY` is read and no transaction is submitted
//! unless an operator explicitly enables execution. All sizing uses an analytic closed-form
//! model validated against on-chain Quoters before any (optional) execution step.
//!
//! ## Quick Start
//!
//! ```sh
//! CHAIN=zksync RPC_URLS=wss://... cargo run
//! CHAIN=ethereum WS_SUB=1 RPC_URLS=wss://... cargo run
//! ```

pub mod errors;
pub mod token_id;
pub mod pool;
pub mod pools;
pub mod enumerator;
pub mod solver;
pub mod loop_solver;
pub mod engine;
pub mod topology;
pub mod discovery;
pub mod tx_decomposer;
pub mod executor;
pub mod revm_sim;
pub mod eravm_client;
pub mod accelerator;
pub mod constants;
pub mod registry;
pub mod mempool;
pub mod cosmos;

/// A configured retry/backoff transport layer for HTTP RPC clients. Attach it to
/// an `alloy` RPC client so transient `429`/timeout responses back off and retry
/// instead of failing the call (important for the revm lazy-fork burst and for
/// incremental log refresh on rate-limited public endpoints). Tuned by env:
/// `RPC_MAX_RETRIES` (10), `RPC_BACKOFF_MS` (400), `RPC_CUPS` (700 compute units/s).
pub fn rpc_retry_layer() -> alloy::transports::layers::RetryBackoffLayer {
    let max = std::env::var("RPC_MAX_RETRIES").ok().and_then(|s| s.parse().ok()).unwrap_or(10);
    let backoff = std::env::var("RPC_BACKOFF_MS").ok().and_then(|s| s.parse().ok()).unwrap_or(400);
    let cups = std::env::var("RPC_CUPS").ok().and_then(|s| s.parse().ok()).unwrap_or(700);
    alloy::transports::layers::RetryBackoffLayer::new(max, backoff, cups)
}

/// Resolve the RPC endpoint list: `RPC_URLS` (comma-separated) overrides, else a
/// single `RPC_URL`, else the supplied chain defaults. Empty/invalid entries are
/// dropped.
pub fn resolve_rpc_urls(chain_defaults: &[&str]) -> Vec<reqwest::Url> {
    let raw: Vec<String> = if let Ok(list) = std::env::var("RPC_URLS") {
        list.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect()
    } else if let Ok(one) = std::env::var("RPC_URL") {
        vec![one]
    } else {
        chain_defaults.iter().map(|s| s.to_string()).collect()
    };
    raw.iter().filter_map(|s| s.parse().ok()).collect()
}

/// Build an RPC client over one or more HTTP endpoints. With ≥2 URLs it uses
/// alloy's [`FallbackLayer`](alloy::transports::layers::FallbackLayer) — a
/// latency/stability-ranked load balancer that queries the best
/// `RPC_ACTIVE_COUNT` (default 2) endpoints in parallel and routes away from
/// throttled/slow ones — wrapped by the retry/backoff layer. This spreads the
/// discovery + refresh burst across providers so no single endpoint's rate limit
/// stalls a tick. A single URL just gets the retry layer.
pub fn build_rpc_client(urls: &[reqwest::Url]) -> alloy::rpc::client::RpcClient {
    use alloy::rpc::client::ClientBuilder;
    use alloy::transports::http::Http;
    use alloy::transports::layers::FallbackLayer;
    use std::num::NonZeroUsize;

    use tower::Layer;

    if urls.len() <= 1 {
        let url = urls.first().cloned().expect("at least one RPC URL");
        return ClientBuilder::default().layer(rpc_retry_layer()).http(url);
    }
    // Per-endpoint retry, then load-balance across them: each transport is wrapped
    // with the retry layer first, and FallbackLayer distributes over the retrying
    // transports (so a 429 retries on that endpoint, and the balancer routes away
    // from a persistently slow/throttled one). `.transport()` needs an
    // `IntoBoxTransport`, so FallbackLayer is applied directly to the Vec to build
    // the FallbackService (a transport) rather than via the client layer stack.
    let retry = rpc_retry_layer();
    let transports: Vec<_> = urls.iter().cloned()
        .map(|u| retry.layer(Http::<reqwest::Client>::new(u)))
        .collect();
    let active = std::env::var("RPC_ACTIVE_COUNT").ok()
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(2)
        .clamp(1, transports.len());
    let fallback_service = FallbackLayer::default()
        .with_active_transport_count(NonZeroUsize::new(active).expect("active >= 1"))
        .layer(transports);
    ClientBuilder::default().transport(fallback_service, false)
}

// --- Public API re-exports ---

// Error type
pub use errors::ArlandaError;

// Chain identity
pub use engine::{Chain, ChainKind};

// Token identity (EVM address or Cosmos denom)
pub use token_id::TokenId;

// Pool abstraction
pub use pool::{AnyPool, Pool, PoolMetadata, PoolType, DexType, QuoteResponse};

// Solving
pub use solver::TradeInstruction;
pub use loop_solver::{LoopSolver, LoopSolverConfig, LoopSolution};

// Engine
pub use engine::{Engine, BackgroundRouteFinder, CachedRoute, RouteReport, AnalyticTick};

// Discovery
pub use discovery::{PoolDiscovery, DiscoveryConfig};

// Pool enumeration + background routing
pub use enumerator::PoolEnumerator;

// Concrete discovery implementations (convenience re-exports)
pub use discovery::{
    uniswap_v2::UniswapV2Discovery,
    uniswap_v3::UniswapV3Discovery,
    uniswap_v4::UniswapV4Discovery,
    curve::CurveDiscovery,
    aave::AaveDiscovery,
    sky::SkyDiscovery,
    velodrome_v2::VelodromeDiscovery,
    velodrome_v2_messari::VelodromeV2MessariDiscovery,
    velodrome_slipstream::VelodromeSlipstreamDiscovery,
};
