pub mod errors;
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
pub mod accelerator;
pub mod constants;
pub mod registry;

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

pub use errors::ArlandaError;
pub use pool::{Pool, PoolMetadata, PoolType, DexType, QuoteResponse};
pub use solver::TradeInstruction;
pub use loop_solver::{LoopSolver, LoopSolverConfig, LoopSolution};
pub use enumerator::PoolEnumerator;
pub use engine::{Engine, Chain, BackgroundRouteFinder, CachedRoute, RouteReport};
pub use discovery::{PoolDiscovery, DiscoveryConfig, uniswap_v2::UniswapV2Discovery, uniswap_v3::UniswapV3Discovery, uniswap_v4::UniswapV4Discovery, curve::CurveDiscovery, aave::AaveDiscovery, sky::SkyDiscovery, velodrome_v2::VelodromeDiscovery, velodrome_v2_messari::VelodromeV2MessariDiscovery, velodrome_slipstream::VelodromeSlipstreamDiscovery};
