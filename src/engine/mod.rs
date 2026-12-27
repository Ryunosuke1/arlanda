//! Orchestration layer for the Arlanda DeFi solver.
//!
//! The Engine coordinates pool discovery, state refreshing, and the optimization process.
//! 
//! # RPC Transport and Failover
//!
//! The Engine accepts any provider implementing `alloy::providers::Provider`.
//! For production use with endpoint failover:
//!
//! ```ignore
//! use alloy::providers::ProviderBuilder;
//! 
//! let endpoints = vec![
//!     "https://ethereum-rpc.publicnode.com".parse().unwrap(),
//!     "https://eth.drpc.org".parse().unwrap(),
//! ];
//! 
//! let provider = ProviderBuilder::new()
//!     .with_retry_provider(endpoints)
//!     .build();
//! 
//! let engine = Engine::new(provider);
//! ```
//!
//! Alternatively, use a custom transport layer wrapper that implements round-robin
//! or weighted endpoint selection for resilience.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::RwLock;
use alloy::primitives::{Address, U256, B256};
use alloy::providers::Provider;
use alloy::rpc::types::Filter;
use alloy::sol;
use alloy::sol_types::SolEvent;
use crate::errors::ArlandaError;
use crate::enumerator::PoolEnumerator;
use crate::solver::TradeInstruction;
use crate::tx_decomposer;
use crate::pool::{AnyPool, DexType};
use crate::discovery::{AnyDiscovery, DiscoveryConfig};
use crate::token_id::TokenId;

mod get_logs;
mod pricing;
#[cfg(feature = "persistent-cache")]
mod snapshot;
use get_logs::get_logs_chunked;
use pricing::*;
#[cfg(feature = "persistent-cache")]
use snapshot::{pool_from_tagged, pool_to_tagged, TopologySnapshot};

sol! {
    /// UniswapV2 `Sync` — emitted on every reserve change; carries the NEW reserves.
    /// Event name must match exactly so the generated topic0 hash is correct.
    event Sync(uint112 reserve0, uint112 reserve1);
    /// UniswapV3 `Swap` — carries the new sqrtPriceX96, liquidity and tick.
    event Swap(
        address indexed sender,
        address indexed recipient,
        int256 amount0,
        int256 amount1,
        uint160 sqrtPriceX96,
        uint128 liquidity,
        int24 tick
    );
}

/// Uniswap V4 `Swap` is emitted by the PoolManager **singleton** (keyed by the
/// indexed `PoolId`), not per-pool like V2/V3 — so it has a distinct signature
/// and is routed by poolId, not by emitting address. Kept in a submodule because
/// the generated type name `Swap` collides with the V3 event above.
mod v4_events {
    alloy::sol! {
        event Swap(
            bytes32 indexed id,
            address indexed sender,
            int128 amount0,
            int128 amount1,
            uint160 sqrtPriceX96,
            uint128 liquidity,
            int24 tick,
            uint24 fee
        );
        /// Liquidity add/remove/poke. Subscribed so revm warm-cache slot
        /// invalidation covers tick/bitmap/position writes directly,
        /// instead of relying on incidental whole-PoolManager eviction on
        /// the next swap (which scoped eviction removed).
        event ModifyLiquidity(
            bytes32 indexed id,
            address indexed sender,
            int24 tickLower,
            int24 tickUpper,
            int256 liquidityDelta,
            bytes32 salt
        );
        event Donate(
            bytes32 indexed id,
            address indexed sender,
            uint256 amount0,
            uint256 amount1
        );
    }
}

/// Supported blockchain networks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Chain {
    Ethereum,
    Arbitrum,
    Optimism,
    Base,
    Polygon,
    /// Monad mainnet (high-performance EVM L1; chain id 143, ~400ms blocks).
    Monad,
    /// Unichain mainnet (Uniswap's OP Stack L2; chain id 130, ~1s blocks).
    Unichain,
    /// ZKsync Era mainnet (Matter Labs zkEVM; chain id 324). Markedly higher
    /// cross-DEX arbitrage inefficiency than the OP-stack L2s — thinner bot
    /// competition (zkEVM tooling friction) leaves cross-DEX dislocations open for
    /// multiple blocks. EVM-read-compatible (alloy/Multicall3 work); revm cannot
    /// simulate its VM, so detection is off-chain and execution needs a zksolc path.
    Zksync,
    Sepolia,
    /// Arbitrum Sepolia testnet (chain id 421614).
    ArbitrumSepolia,
    /// Base Sepolia testnet (chain id 84532).
    BaseSepolia,
    /// OP Sepolia testnet (chain id 11155420).
    OptimismSepolia,
    /// BNB Smart Chain testnet (chain id 97).
    BscTestnet,
    /// Avalanche Fuji testnet (chain id 43113).
    AvalancheFuji,
    /// Kaia mainnet (formerly Klaytn; chain id 8217).
    Kaia,
    /// Kaia Kairos testnet (formerly Baobab; chain id 1001).
    KaiaKairos,
    /// Kava EVM mainnet (chain id 2222).
    Kava,
    /// Kava EVM testnet (chain id 2221).
    KavaTestnet,
    /// Tempo mainnet (Stripe/Paradigm payments L1; chain id 4217).
    Tempo,
    /// Tempo Moderato testnet (chain id 42431).
    TempoTestnet,
    /// Circle Arc testnet (EVM L1; chain id 5042002). USDC is the native gas
    /// token (ERC-20 iface, 6 decimals). Plain EVM (alloy/Multicall3/revm all
    /// work) — wired like ZKsync's on-chain-factory venues but with no EraVM
    /// caveat. Monitor-only (no execution path). `eth_getLogs` is capped at a
    /// 10k-block range, so the V3 PoolCreated scan must page in ≤10k chunks
    /// (the onchain_v3 discovery already does; set `V3_FROM_BLOCK` for a fast
    /// partial scan on the ~45.7M-block head).
    Arc,
    /// Osmosis mainnet (Cosmos SDK app-chain; chain id `osmosis-1`). NOT EVM —
    /// pools are GAMM weighted-product AMMs read over the LCD (REST) API rather
    /// than via alloy/Multicall3. Classified [`ChainKind::Cosmos`] so the engine
    /// routes discovery through the LCD path instead of the on-chain enumerator.
    Osmosis,
    /// Neutron mainnet (Cosmos SDK app-chain; chain id `neutron-1`). NOT EVM —
    /// the DEX is Astroport (a CosmWasm contract suite) read over the LCD (REST)
    /// API via CosmWasm smart queries. Classified [`ChainKind::Cosmos`] so the
    /// engine routes discovery through the LCD path (Astroport factory) instead
    /// of the on-chain enumerator.
    Neutron,
    /// Robinhood Chain mainnet (Arbitrum Orbit L2 settling to Ethereum; chain
    /// id 4663, ETH gas, ~100ms blocks). Uniswap v2/v3/v4 deployed day one
    /// (2026-07-01). The Graph has NO subgraphs for this chain, so discovery is
    /// on-chain factory enumeration (V2 `allPairs`, V3 `PoolCreated` scan),
    /// wired like Kaia/Tempo. Monitor/detection only until an executor is
    /// deployed — no ArbitrageRouter exists on this chain yet.
    Robinhood,
    /// Elysium mainnet (Kinetiq's Hyperliquid L2, Arbitrum Orbit settling to
    /// HyperEVM; chain id 99901, HYPE gas, ~100ms blocks). Uniswap v2/v3/v4
    /// deployed 2026-11-11, plus Ramses V3 and Aero Slipstream. The Graph has
    /// no subgraphs for this chain, so discovery is on-chain factory
    /// enumeration (V2 `allPairs`, V3 `PoolCreated` scan, V4 `Initialize`
    /// scan since 2026-12-15). Monitor/detection only — no ArbitrageRouter
    /// exists on this chain yet.
    Elysium,
    /// Circle Arc mainnet (EVM L1; chain id 5042, native USDC gas at 18
    /// decimals). Uniswap v2/v3/v4 live from the 2026-09-16 launch. Discovery
    /// is on-chain factory enumeration (V2 `allPairs`, V3 `PoolCreated` scan,
    /// V4 `Initialize` scan since 2026-12-15). Monitor/detection only — no
    /// ArbitrageRouter exists on this chain yet.
    ArcMainnet,
    /// BNB Smart Chain mainnet (chain id 56, BNB gas, sub-second blocks).
    /// PancakeSwap is the dominant venue (V2 factory holds ~3.84M pairs);
    /// Uniswap v3/v4, SushiSwap v2 also live. Discovery is on-chain factory
    /// enumeration (V2 `allPairs`, V3 `PoolCreated` scan) plus the V4
    /// subgraph. Monitor/detection only — no ArbitrageRouter exists on this
    /// chain yet.
    Bsc,
    /// Avalanche C-Chain mainnet (chain id 43114, AVAX gas, ~1s blocks).
    /// Pangolin is the native DEX; Uniswap v2/v3, SushiSwap v2/v3 and
    /// Balancer v2 are also live. Trader Joe's Liquidity Book is NOT a
    /// V2/V3-style AMM and is not modelled. Discovery is on-chain factory
    /// enumeration (V2 `allPairs`, V3 `PoolCreated` scan) plus the Balancer
    /// API. Monitor/detection only — no ArbitrageRouter exists on this
    /// chain yet.
    Avalanche,
    /// Mantle mainnet (chain id 5000, MNT gas, OP-stack L2). Agni is the
    /// native V3 DEX; Uniswap v3 (official GFX deployment) and FusionX v3
    /// are also live. Merchant Moe's Liquidity Book is a bin-based AMM and
    /// is NOT modelled (same exclusion as Trader Joe). Discovery is
    /// on-chain factory enumeration (V3 `PoolCreated` scan). Monitor/
    /// detection only — no ArbitrageRouter exists on this chain yet.
    Mantle,
    /// Berachain mainnet (chain id 80094, BERA gas). Kodiak (V2 + V3, a
    /// Uniswap V3 fork) and BEX weighted pools (Balancer V2 fork; stable
    /// pools skipped) are wired. Discovery is on-chain enumeration (V2
    /// `allPairs`, V3 `PoolCreated`, BEX Vault `PoolRegistered` scans).
    /// Monitor/detection only — no ArbitrageRouter exists on this chain yet.
    Berachain,
    /// Linea mainnet (chain id 59144, ETH gas, Consensys zkEVM L2).
    /// Uniswap v3 (Linea-specific GFX deployment — NOT the canonical
    /// factory) and PancakeSwap v3 are wired. Discovery is on-chain
    /// factory enumeration (V3 `PoolCreated` scan). Monitor/detection
    /// only — no ArbitrageRouter exists on this chain yet.
    Linea,
    /// Sonic mainnet (chain id 146, S gas). Uniswap V3 wired via on-chain
    /// PoolCreated scan; Shadow Exchange omitted (no verified deployment).
    /// Monitor/detection only — no ArbitrageRouter exists on this chain yet.
    Sonic,
    /// Scroll mainnet (chain id 534352, ETH gas, zkEVM L2). Uniswap V3
    /// wired via on-chain PoolCreated scan; bridged USDC.e in the usdc slot
    /// (no native Circle USDC on Scroll). Monitor/detection only — no
    /// ArbitrageRouter exists on this chain yet.
    Scroll,
    /// Ink mainnet (chain id 57073, ETH gas, Kraken OP-Stack L2). Velodrome
    /// V2 + Slipstream CL, Uniswap V4 and InkySwap V2 wired via on-chain
    /// factory enumeration / event scans. Monitor/detection only — no
    /// ArbitrageRouter exists on this chain yet.
    Ink,
    /// X Layer mainnet (chain id 196, OKB gas, OKX zkEVM L2). Uniswap V3/V4
    /// and PotatoSwap V2 wired via on-chain factory enumeration / event
    /// scans; the weth slot holds WOKB. Public RPCs cap `eth_getLogs` at
    /// 100 blocks, so full-history scans are impractical without a keyed
    /// RPC (bounded scans via `V3_FROM_BLOCK`/`V4_FROM_BLOCK`).
    /// Monitor/detection only — no ArbitrageRouter exists on this chain yet.
    XLayer,
    /// Soneium mainnet (chain id 1868, ETH gas, Sony OP-Stack L2).
    /// Velodrome V2 + Slipstream CL and Uniswap V4 wired via on-chain
    /// factory enumeration / event scans; bridged USDC.e in the usdc slot.
    /// Official RPC caps `eth_getLogs` at 1,000 blocks. Monitor/detection
    /// only — no ArbitrageRouter exists on this chain yet.
    Soneium,
    /// Plasma mainnet (chain id 9745, XPL gas, stablecoin-focused L1).
    /// Uniswap V3 (GFX deployment, Oku Trade frontend), Curve NG factories
    /// and Fluid DEX wired. The V3 factory's full `PoolCreated` history
    /// spans ~41M blocks against a ~10k-block `eth_getLogs` cap on the
    /// official RPC, so V3 discovery is GeckoTerminal-seeded (factory-
    /// verified) like Monad. No Uniswap V4 PoolManager — validation
    /// injects DragonArbExecutor (`REVM_DRAGON=1`). Monitor/detection
    /// only — no ArbitrageRouter exists on this chain yet.
    Plasma,
    /// HyperEVM mainnet (Hyperliquid's EVM; chain id 999, HYPE gas).
    /// Project X / HyperSwap V2+V3 / Uniswap V3 / Ramses V3 wired via
    /// GeckoTerminal enumeration + on-chain factory verification (official
    /// RPC: 100 req/min, `eth_getLogs` range-capped, latest-state only, so
    /// PoolCreated scans are impractical). Algebra venues (KittenSwap,
    /// nest) are NOT modelled. Monitor/detection only — no
    /// ArbitrageRouter exists on this chain yet.
    HyperEvm,
    /// Solana mainnet-beta. NOT EVM — pools are Raydium/Orca AMMs read via
    /// their public APIs + Solana JSON-RPC account reads (see `crate::solana`).
    /// Classified [`ChainKind::Solana`]; detection is analytic-only with
    /// simulateTransaction / Jupiter-oracle validation, own-capital sizing
    /// (no flash leg), simulation-only (no broadcast path).
    Solana,
    /// Fraxtal mainnet (chain id 252, FRAX gas, Frax OP-Stack L2).
    /// Fraxswap (V2 fork) + Curve NG factories wired via on-chain factory
    /// enumeration. The `weth` slot holds WFRAX and the `usdc` slot frxUSD
    /// (both 18 decimals) — the chain's native pair anchors. Monitor/
    /// detection only — no ArbitrageRouter exists on this chain yet.
    Fraxtal,
}

/// Ecosystem classification for a chain. Used as the single branch point for
/// EVM vs Cosmos dispatch — callers branch on `chain.kind()` once rather than
/// scattering per-chain match arms throughout the codebase.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChainKind {
    Evm,
    Cosmos,
    Solana,
}

impl Chain {
    /// Return the ecosystem kind for this chain.
    ///
    /// New Cosmos chains add one match arm here (e.g. `Chain::Osmosis`);
    /// everything else remains `Evm` via the catch-all arm.
    pub fn kind(&self) -> ChainKind {
        match self {
            Chain::Osmosis | Chain::Neutron => ChainKind::Cosmos,
            Chain::Solana => ChainKind::Solana,
            _ => ChainKind::Evm,
        }
    }
}

/// Results of a successful route optimization.
#[derive(Debug, Clone)]
pub struct RouteReport {
    /// The instructions to execute, grouped by atomic cycle. Used by the
    /// cycle-by-cycle execution path (each cycle is a self-balancing loop).
    pub instructions: Vec<Vec<TradeInstruction>>,
    /// The raw per-pool δ instructions from MPO (`extract_arbitrage`), BEFORE
    /// cycle decomposition. Used by the MPO-direct execution path where all
    /// trades run in one atomic unlock() session — orphan trades that don't
    /// fit into any profit_token cycle are preserved here.
    pub raw_mpo_instructions: Vec<TradeInstruction>,
    /// The token in which profit is denominated.
    pub profit_token: TokenId,
    /// Sum of the independently validated per-cycle net profits. Cycles can
    /// share pools, so this total is generally NOT simultaneously realizable
    /// and overstates what one execution could capture.
    pub estimated_net_profit: U256,
    /// Largest single-cycle net profit among the validated cycles — the
    /// single-cycle upper-bound figure to report/alert on (still before any
    /// OP-stack L1 data fee, which validation does not deduct).
    pub best_net_profit: U256,
    /// DEX type + fee_bps lookup by pool_id (for calldata encoding).
    pub pool_info: HashMap<Address, (DexType, u32)>,
    /// Full pool snapshots — needed for accurate on-chain quote refinement
    /// (V3 QuoterV2 calls, V2 router getAmountsOut) before MPO DAG execution.
    pub pools: Vec<AnyPool>,
}

/// Result of an analytic-only WS tick (`Engine::analytic_tick`): the best
/// CLOSED-FORM profit across candidate cycles, with NO on-chain validation.
/// The detection signal for a fast (~40 ms) transient loop; confirm a hit with
/// a full `find_best_route_async`.
#[derive(Debug, Clone)]
pub struct AnalyticTick {
    /// Best analytic optimal-size profit across candidates, in profit_token wei
    /// (as f64 — same units as the `best ANALYTIC … wei` log).
    pub best_profit_wei: f64,
    /// Best analytic profit NET of estimated execution gas (fee is already
    /// inside the analytic Möbius composition; gas = `estimate_cycle_gas`
    /// × cached gas price, converted to profit-token wei). This is the
    /// confirm-trigger figure: at a $0.1 threshold the gross figure would
    /// fire on cycles whose gas alone eats the profit. Excludes the
    /// OP-stack L1 data fee, same as validation. Negative when every
    /// candidate's gas exceeds its gross.
    pub best_net_profit_wei: f64,
    /// Estimated gas cost (profit-token wei) of the net-best cycle.
    pub best_gas_cost_wei: f64,
    /// Gas price (wei/gas) used for the deduction; cached up to
    /// `ANALYTIC_GAS_TTL_SECS` (default 30) so the tick stays RPC-free,
    /// or pinned via `ANALYTIC_GAS_PRICE_WEI`.
    pub gas_price_wei: u128,
    /// How many candidates are positive NET of estimated gas.
    pub n_net_profitable: usize,
    /// The closed-form optimal input `x*` for that best cycle.
    pub best_input: U256,
    /// Number of legs in the best cycle (0 if none profitable).
    pub best_cycle_len: usize,
    /// Total candidate cycles the loop-solver produced this tick.
    pub n_cycles: usize,
    /// How many candidates have a positive analytic profit.
    pub n_profitable: usize,
    /// The NET-best cycle's legs, with `leg[0].amount_in` set to the analytic optimal
    /// `x*` — ready to hand to `confirm_cycle_via_sidecar` for an exact recheck.
    /// Empty if no profitable cycle.
    pub best_cycle: Vec<TradeInstruction>,
    /// Decimals of the profit token (so the caller can convert `best_profit_wei`
    /// to a human/USD figure correctly — e.g. 18 for WETH, 6 for USDC). Chains
    /// whose base token isn't 18-dec WETH (Arc = USDC-6) need this.
    pub profit_token_decimals: u32,
}


/// True when an `eth_getLogs` error is the provider's per-filter
/// Venues whose state changes emit logs FROM the pool address itself
/// (Curve TokenExchange, Velodrome/Slipstream Swap, LB/iZi/Maverick/
/// KlaySwap swaps) but whose reserves the topology cannot apply from
/// log payloads. Any log from such a pool marks it dirty: the revm
/// warm cache and the confirm result cache evict it, even though the
/// analytic topology stays stale until the next refresh. Singleton-
/// manager venues (Balancer Vault, Fluid, Pancake Infinity),
/// rate-accruing legs (Linear/Aave/Sky/Liquidation), and oracle-guided
/// Metric (reference price re-anchors on provider updates) are excluded
/// — their state can move without a pool-address log.
fn is_dirty_tracked(dex: DexType) -> bool {
    matches!(dex,
        DexType::Curve
        | DexType::VelodromeV1Volatile | DexType::VelodromeV1Stable
        | DexType::VelodromeV2Volatile | DexType::VelodromeV2Stable
        | DexType::VelodromeSlipstream
        | DexType::KlaySwap | DexType::LiquidityBook
        | DexType::IziSwap | DexType::Maverick)
}

fn build_pool_index(pools: &[AnyPool]) -> (HashMap<Address, usize>, HashMap<B256, usize>) {
    let mut idx: HashMap<Address, usize> = HashMap::with_capacity(pools.len());
    let mut v4_idx: HashMap<B256, usize> = HashMap::new();
    for (i, p) in pools.iter().enumerate() {
        idx.insert(p.metadata().id, i);
        if let AnyPool::UniswapV4(v4) = p {
            v4_idx.insert(v4.pool_id, i);
        }
    }
    (idx, v4_idx)
}

/// Subscribe to Sync/Swap logs scoped to our pools, chunking the address /
/// PoolId sets into multiple subscriptions and merging their streams.
/// Providers cap addresses/topics per filter and kill address-less
/// signature-only subscriptions on busy chains, so both the scoping and the
/// chunking are required. `WS_ADDR_CHUNK` (default 500) tunes the chunk size.
async fn subscribe_scoped_logs<W>(
    ws_provider: &W,
    addrs: &[Address],
    dirty_addrs: &[Address],
    pool_ids: &[B256],
    pool_manager: Address,
    chunk: usize,
) -> Result<
    std::pin::Pin<Box<dyn futures::Stream<Item = alloy::rpc::types::Log> + Send>>,
    ArlandaError,
>
where
    W: Provider + Clone + Send + core::marker::Sync + 'static,
{
    use futures::StreamExt;
    // A half-dead WS connection can leave `subscribe_logs` pending forever
    // (observed: connect stage hung ~10 min before reset). Bound each
    // subscribe so the reconnect loop's backoff actually gets to run instead
    // of the task parking inside one await with `ws_active` stale.
    // `WS_SUBSCRIBE_TIMEOUT_SECS` (default 30) tunes the bound.
    let timeout_secs: u64 = std::env::var("WS_SUBSCRIBE_TIMEOUT_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .filter(|&n| n > 0)
        .unwrap_or(30);
    let subscribe = |filter: Filter, label: &'static str| async move {
        match tokio::time::timeout(
            Duration::from_secs(timeout_secs),
            ws_provider.subscribe_logs(&filter),
        )
        .await
        {
            Ok(Ok(sub)) => Ok(sub),
            Ok(Err(e)) => Err(ArlandaError::RpcError(format!("{label}: {e}"))),
            Err(_) => Err(ArlandaError::RpcError(format!(
                "{label}: timed out after {timeout_secs}s"
            ))),
        }
    };
    let mut streams = Vec::new();
    for batch in addrs.chunks(chunk) {
        let filter = Filter::new()
            .address(batch.to_vec())
            .event_signature(vec![Sync::SIGNATURE_HASH, Swap::SIGNATURE_HASH]);
        let sub = subscribe(filter, "subscribe_logs").await?;
        streams.push(sub.into_stream().boxed());
    }
    // Dirty-tracked venues: any log from the pool address (no topic
    // filter — event shapes vary by venue) marks the pool changed for
    // cache eviction; payloads are not applied to the topology.
    for batch in dirty_addrs.chunks(chunk) {
        let filter = Filter::new().address(batch.to_vec());
        let sub = subscribe(filter, "subscribe_logs(dirty)").await?;
        streams.push(sub.into_stream().boxed());
    }
    if !pool_ids.is_empty() && !pool_manager.is_zero() {
        for batch in pool_ids.chunks(chunk) {
            let filter = Filter::new()
                .address(pool_manager)
                .event_signature(vec![
                    v4_events::Swap::SIGNATURE_HASH,
                    v4_events::ModifyLiquidity::SIGNATURE_HASH,
                    v4_events::Donate::SIGNATURE_HASH,
                ])
                .topic1(batch.to_vec());
            let sub = subscribe(filter, "subscribe_logs(v4)").await?;
            streams.push(sub.into_stream().boxed());
        }
    }
    if streams.is_empty() {
        return Ok(Box::pin(futures::stream::pending()));
    }
    Ok(futures::stream::select_all(streams).boxed())
}

/// Merged scoped-log stream returned by [`subscribe_scoped_logs`].
type WsLogStream =
    std::pin::Pin<Box<dyn futures::Stream<Item = alloy::rpc::types::Log> + Send>>;

/// One live WS session: the provider (kept for same-endpoint resubscribe on
/// the catch-up path), its merged log stream, and which endpoint it is.
struct WsSession {
    provider: alloy::providers::RootProvider,
    stream: WsLogStream,
    idx: usize,
}

/// Strip any verbatim copy of `url` (which may embed an API key) out of an
/// error string before it reaches a log; the redacted host form replaces it.
fn scrub_endpoint(url: &str, msg: String) -> String {
    if url.is_empty() {
        msg
    } else {
        msg.replace(url, &crate::redact_endpoint(url))
    }
}

/// One connect+subscribe attempt against endpoint `idx`. Both stages are
/// time-bounded (connect by `connect_timeout`, subscribe inside
/// [`subscribe_scoped_logs`]) so a half-dead endpoint fails over instead of
/// parking the caller. Errors name the endpoint by index + redacted host.
#[allow(clippy::too_many_arguments)]
async fn try_ws_endpoint(
    idx: usize,
    urls: &[String],
    addrs: &[Address],
    dirty_addrs: &[Address],
    pool_ids: &[B256],
    pool_manager: Address,
    chunk: usize,
    connect_timeout: Duration,
) -> Result<WsSession, String> {
    use alloy::providers::{ProviderBuilder, WsConnect};
    let url = &urls[idx];
    let label = format!("endpoint {}/{} {}", idx + 1, urls.len(), crate::redact_endpoint(url));
    // Fillers disabled: this provider only subscribes, and the plain
    // RootProvider type lets sessions be stored/swapped on rotation.
    let provider = match tokio::time::timeout(
        connect_timeout,
        ProviderBuilder::new().disable_recommended_fillers().connect_ws(WsConnect::new(url.clone())),
    )
    .await
    {
        Ok(Ok(p)) => p,
        Ok(Err(e)) => return Err(format!("{label}: connect failed: {}", scrub_endpoint(url, e.to_string()))),
        Err(_) => return Err(format!("{label}: connect timed out after {connect_timeout:?}")),
    };
    match subscribe_scoped_logs(&provider, addrs, dirty_addrs, pool_ids, pool_manager, chunk).await {
        Ok(stream) => {
            tracing::info!("WS connected + subscribed via {label}");
            Ok(WsSession { provider, stream, idx })
        }
        Err(e) => Err(format!("{label}: subscribe failed: {}", scrub_endpoint(url, e.to_string()))),
    }
}

/// Reconnect after a disconnect, rotating endpoints: each failure advances
/// the cursor so the next try hits the *next* endpoint (never re-hammering
/// the one that just died), with exponential backoff between tries. Loops
/// until a session is established; `ws_active` stays false throughout, so
/// ticks keep polling. On success the cursor sits past the live endpoint,
/// so the NEXT disconnect starts from its successor.
#[allow(clippy::too_many_arguments)]
async fn reconnect_ws_rotating(
    urls: &[String],
    rotation: &mut crate::WsEndpointRotation,
    addrs: &[Address],
    dirty_addrs: &[Address],
    pool_ids: &[B256],
    pool_manager: Address,
    chunk: usize,
    connect_timeout: Duration,
    backoff_secs: &mut u64,
) -> WsSession {
    loop {
        let idx = rotation.next_index();
        match try_ws_endpoint(idx, urls, addrs, dirty_addrs, pool_ids, pool_manager, chunk, connect_timeout).await {
            Ok(session) => {
                rotation.advance_past(idx);
                tracing::info!(
                    "WS reconnected via endpoint {}/{} {}; catching up",
                    idx + 1,
                    urls.len(),
                    crate::redact_endpoint(&urls[idx])
                );
                return session;
            }
            Err(e) => {
                tracing::warn!("WS reconnect attempt failed ({e}); retrying in {}s", backoff_secs);
                rotation.advance_past(idx);
                tokio::time::sleep(Duration::from_secs(*backoff_secs)).await;
                *backoff_secs = (*backoff_secs * 2).min(60);
            }
        }
    }
}

/// Apply a single Sync/Swap log to the matching pool in `pools`. Returns the
/// revm warm-cache invalidation for everything the swap touched, or `None`
/// if no pool matched. Shared by the polling (`refresh_via_logs`) and
/// WS-streaming paths. With `apply=false` (a `removed`/reorg log) the
/// topology is NOT mutated — the payload describes state that no longer
/// exists — but the invalidation is still returned so the warm cache drops
/// the affected accounts, and the caller forces a full refresh.
///
/// The invalidation is account-level, not pool-id-level: a swap moves the
/// pool's own storage AND both tokens' balances (stored in the token
/// contracts), and a V4 swap's state lives in the PoolManager singleton
/// (the pool id is a synthesized address, not an account). See
/// `revm_sim::CacheInvalidation`.
///
/// Routing differs by venue:
/// - V2 `Sync` / V3 `Swap` are emitted by the pool itself → matched via `idx`
///   (pool address → index).
/// - V4 `Swap` is emitted by the `pool_manager` singleton and carries the pool
///   in the indexed `PoolId` (topic1) → matched via `v4_idx` (poolId → index).
fn apply_log_to_pools(
    pools: &mut [AnyPool],
    idx: &HashMap<Address, usize>,
    v4_idx: &HashMap<B256, usize>,
    pool_manager: Address,
    log: &alloy::rpc::types::Log,
    apply: bool,
) -> Option<crate::revm_sim::CacheInvalidation> {
    let topic0 = log.topic0()?;

    // V4: PoolManager-emitted events, routed by the indexed PoolId.
    if log.address() == pool_manager {
        use crate::revm_sim::{V4ChangeKind, V4PoolChange};
        // Decode pulls `id` from topic1 plus the new sqrtPrice/liquidity/tick.
        if *topic0 == v4_events::Swap::SIGNATURE_HASH {
            let decoded = v4_events::Swap::decode_log_data(log.data()).ok()?;
            let &i = v4_idx.get(&decoded.id)?;
            if let AnyPool::UniswapV4(v4) = &mut pools[i] {
                let old_tick = v4.tick;
                if apply {
                    v4.sqrt_price_x96 = U256::from(decoded.sqrtPriceX96);
                    v4.liquidity = decoded.liquidity;
                    v4.tick = decoded.tick.as_i32();
                    v4.stale = false;
                }
                let mut inv = crate::revm_sim::CacheInvalidation::default();
                inv.v4_pools.insert(v4.pool_id);
                inv.v4_changes.push(V4PoolChange {
                    pool_manager,
                    pool_id: v4.pool_id,
                    tick_spacing: v4.tick_spacing,
                    kind: V4ChangeKind::Swap { old_tick, new_tick: decoded.tick.as_i32() },
                });
                for t in v4.tokens {
                    if !t.is_zero() { inv.accounts.insert(t); }
                }
                if !v4.hooks.is_zero() { inv.accounts.insert(v4.hooks); }
                return Some(inv);
            }
            return None;
        }
        // ModifyLiquidity / Donate: topology price/liquidity are not carried
        // by these events (liquidity is refreshed by the next full refresh /
        // swap), but the revm cache must drop the written tick/bitmap/
        // position/fee-growth slots for this pool.
        let (pool_id, kind) = if *topic0 == v4_events::ModifyLiquidity::SIGNATURE_HASH {
            let d = v4_events::ModifyLiquidity::decode_log_data(log.data()).ok()?;
            (d.id, V4ChangeKind::ModifyLiquidity {
                tick_lower: d.tickLower.as_i32(),
                tick_upper: d.tickUpper.as_i32(),
                sender: d.sender,
                salt: d.salt,
            })
        } else if *topic0 == v4_events::Donate::SIGNATURE_HASH {
            let d = v4_events::Donate::decode_log_data(log.data()).ok()?;
            (d.id, V4ChangeKind::Donate)
        } else {
            return None;
        };
        let &i = v4_idx.get(&pool_id)?;
        if let AnyPool::UniswapV4(v4) = &pools[i] {
            let mut inv = crate::revm_sim::CacheInvalidation::default();
            inv.v4_pools.insert(v4.pool_id);
            inv.v4_changes.push(V4PoolChange {
                pool_manager,
                pool_id: v4.pool_id,
                tick_spacing: v4.tick_spacing,
                kind,
            });
            for t in v4.tokens {
                if !t.is_zero() { inv.accounts.insert(t); }
            }
            if !v4.hooks.is_zero() { inv.accounts.insert(v4.hooks); }
            return Some(inv);
        }
        return None;
    }

    // V2/V3: per-pool address.
    let &i = idx.get(&log.address())?;
    let matched = if *topic0 == Sync::SIGNATURE_HASH {
        if let AnyPool::UniswapV2(v2) = &mut pools[i]
            && let Ok(decoded) = Sync::decode_log_data(log.data()) {
                if apply {
                    v2.reserve0 = U256::from(decoded.reserve0);
                    v2.reserve1 = U256::from(decoded.reserve1);
                    v2.stale = false;
                }
                true
            } else { false }
    } else if *topic0 == Swap::SIGNATURE_HASH {
        if let AnyPool::UniswapV3(v3) = &mut pools[i]
            && let Ok(decoded) = Swap::decode_log_data(log.data()) {
                if apply {
                    v3.sqrt_price_x96 = U256::from(decoded.sqrtPriceX96);
                    v3.liquidity = decoded.liquidity;
                    v3.tick = decoded.tick.as_i32();
                    v3.stale = false;
                }
                true
            } else { false }
    } else { false };
    if !matched {
        // Dirty-tracked venue: any log from the pool address means its
        // state moved. Topology reserves are not updated (payload shapes
        // vary), but caches must evict the pool + its tokens.
        if is_dirty_tracked(pools[i].metadata().dex_type) {
            let mut inv = crate::revm_sim::CacheInvalidation::default();
            inv.accounts.insert(log.address());
            for t in pools[i].metadata().tokens {
                if !t.is_zero() { inv.accounts.insert(t); }
            }
            return Some(inv);
        }
        return None;
    }
    let mut inv = crate::revm_sim::CacheInvalidation::default();
    inv.accounts.insert(log.address());
    for t in pools[i].metadata().tokens {
        if !t.is_zero() { inv.accounts.insert(t); }
    }
    Some(inv)
}

/// Mutable state for the incremental (`find_best_route_async`) path.
#[derive(Default)]
struct IncrementalState {
    /// Cached discovery + BFS topology, with reserves kept up to date by
    /// incremental log application (Sync/Swap events) across calls.
    topology: Option<Vec<AnyPool>>,
    /// Last block scanned for Sync/Swap logs. `None` → do a full refresh next.
    last_block: Option<u64>,
    /// True when a WebSocket subscription is keeping `topology` fresh in real
    /// time — `find_best_route_async` then skips its own polling refresh.
    ws_active: bool,
    /// Warm-cache invalidation accumulated from Sync/Swap logs the WS task
    /// applied since the last route call. Drained each tick and handed to
    /// the revm validator, so only accounts that actually traded (pool +
    /// tokens + V4 PoolManager) are dropped/refetched in the warm cache.
    changed_pools: crate::revm_sim::CacheInvalidation,
    /// Set when a `removed` (reorg) log is seen, or a catch-up finds the
    /// head rewound below `last_block`. The topology may carry orphaned-fork
    /// state that a canonical log rescan cannot repair (a pool that swapped
    /// only on the orphaned fork emits no canonical log), so the next route
    /// call does a full per-pool refresh and a full revm re-warm instead of
    /// trusting incremental state. Reorgs are rare; correctness wins.
    force_full_refresh: bool,
    /// Cached (fetched_at, wei/gas) for the analytic tick's net-of-gas
    /// figure. Fetching per tick would put an RPC round-trip (VM egress
    /// ~0.8 s) inside a ~40 ms tick; gas price moves slowly vs the tick.
    gas_price_cache: Option<(std::time::Instant, u128)>,
}

/// How `route_from_topology` should obtain fresh pool reserves.
#[derive(Clone, Copy, PartialEq)]
enum RefreshMode {
    /// Full per-pool RPC refresh (cold path / first call).
    Full,
    /// Pools were already refreshed by the caller (incremental log path).
    Skip,
}

/// Identity of a candidate cycle for the confirm result cache: profit
/// token, executor flavour, solver seed size, and the ordered leg list
/// (pool, token_in, token_out). Probe sizes derive deterministically
/// from the seed + env sweep, so equal keys probe equal sizes.
type CycleCacheKey = (Address, bool, U256, Vec<(Address, Address, Address)>);

/// One cycle's revm validation outcome, cached across CONFIRM rounds.
/// `sized` holds (gross profit, gas used) per probe size (`None` =
/// reverted); gross is gas-independent, so the net gate re-derives net
/// from the CURRENT gas price on every reuse. An entry is evicted as
/// soon as a WS/poll log touches any dependency account / V4 pool, so a
/// hit means every leg's on-chain state is unchanged since validation.
struct CachedCycleValidation {
    deps_accounts: HashSet<Address>,
    deps_v4_pools: HashSet<B256>,
    sized: Vec<Option<(U256, u64)>>,
    validated_at: Instant,
}

/// A cached validation may only be served when it cannot produce an
/// ALERT: every probe size reverted or returned zero gross. A
/// gross-positive entry is always revalidated fresh, so a net>0
/// candidate is never reported from cache alone. Dependency eviction
/// cannot guarantee freshness for fossil pools (no logs ever touch
/// them, so the entry survives until TTL and the same gross is
/// re-served every round — observed on Monad as thousands of
/// identical ALERTs from executed=0 rounds). Gross-positive cycles
/// are rare (single digits per round), so revalidating them costs
/// almost nothing; the cache win is skipping known phantoms.
fn cache_entry_servable(sized: &[Option<(U256, u64)>]) -> bool {
    sized.iter().all(|s| match s {
        None => true,
        Some((g, _)) => g.is_zero(),
    })
}

/// The main execution engine that orchestrates the discovery and optimization flow.
pub struct Engine<P: Provider + Clone + 'static> {
    pub enumerator: PoolEnumerator<P>,
    pub discovery_targets: Vec<AnyDiscovery>,
    incremental: tokio::sync::Mutex<IncrementalState>,
    /// When set, candidate cycles are validated with ONE whole-cycle `eth_call`
    /// to this router's `multicall` per probed size (via `executor`), instead of
    /// per-leg quotes — far fewer round-trips and the real execution path.
    validation_router: Option<Address>,
    /// When set, candidates are validated entirely in-process via local revm
    /// against a forked state — exact contract math, no per-call RPC. The
    /// validator keeps its state cache warm across ticks (Mutex for `&self`).
    /// Takes precedence over `validation_router`.
    revm_validator: Option<tokio::sync::Mutex<crate::revm_sim::RevmValidator>>,
    /// REVM_DRAGON: injected executor is DragonArbExecutor (PM-less chains);
    /// validation calldatas are executeCyclePrefunded + dealt input, and
    /// the return is input+profit (gross = return - input).
    revm_dragon: bool,
    /// Confirm result cache (incremental validation): cycle key →
    /// per-size gross results. Evicted by dependency intersection with
    /// each round's changed-account set; cleared on full refresh.
    /// `CONFIRM_RESULT_CACHE=0` disables.
    confirm_result_cache: std::sync::Mutex<HashMap<CycleCacheKey, CachedCycleValidation>>,
    #[cfg(feature = "persistent-cache")]
    persistent_cache: Option<crate::persistent_cache::PersistentCacheConfig>,
    #[cfg(feature = "persistent-cache")]
    last_topology_saved_block: std::sync::Mutex<u64>,
}

/// On-disk topology snapshot (`persistent-cache` feature). Pools are tagged
/// JSON values; Cosmos pools are excluded (interned denom ids are not
/// stable across processes) — a topology containing one is not persisted.


/// Extra profit-token anchors from `PROFIT_TOKENS` (csv of EVM addresses).
/// Profit-token base units per lamport, for Solana fee deduction in the
/// analytic tick. 1.0 when the profit token is wSOL (lamport = wSOL base
/// unit); otherwise the deepest discovered wSOL/profit pool's spot ratio
/// (reserves are base units, so the ratio is already base-per-base).
/// Falls back to 1.0 when no such pool is discovered.
fn solana_lamport_to_profit_factor(pools: &[AnyPool], profit_token: TokenId) -> f64 {
    let Some(wsol) = TokenId::solana_base58(crate::solana::discovery::WSOL_MINT) else {
        return 1.0;
    };
    if profit_token == wsol {
        return 1.0;
    }
    let mut best: Option<(f64, f64)> = None; // (tvl, factor)
    for pool in pools {
        let AnyPool::Solana(sp) = pool else { continue };
        let (Some(w_idx), Some(p_idx)) = (sp.side_of(wsol), sp.side_of(profit_token)) else {
            continue;
        };
        if w_idx == p_idx {
            continue;
        }
        let (r_a, r_b) = sp.virtual_reserves_f64();
        let (r_w, r_p) = if w_idx == 0 { (r_a, r_b) } else { (r_b, r_a) };
        if r_w > 0.0 && r_p > 0.0 {
            let factor = r_p / r_w;
            if best.is_none_or(|(tvl, _)| sp.tvl_usd > tvl) {
                best = Some((sp.tvl_usd, factor));
            }
        }
    }
    best.map(|(_, f)| f).unwrap_or(1.0)
}

fn extra_profit_tokens() -> Vec<TokenId> {
    std::env::var("PROFIT_TOKENS").ok().map(|v| v.split(',')
        .filter_map(|a| a.trim().parse::<Address>().ok())
        .map(TokenId::evm).collect()).unwrap_or_default()
}

impl<P: Provider + Clone + 'static> Engine<P> {
    /// Create a new Engine with the provided JSON-RPC provider.
    pub fn new(provider: P) -> Self {
        Self {
            enumerator: PoolEnumerator::new(provider),
            discovery_targets: Vec::new(),
            incremental: tokio::sync::Mutex::new(IncrementalState::default()),
            validation_router: None,
            revm_validator: None,
            revm_dragon: false,
            confirm_result_cache: std::sync::Mutex::new(HashMap::new()),
            #[cfg(feature = "persistent-cache")]
            persistent_cache: None,
            #[cfg(feature = "persistent-cache")]
            last_topology_saved_block: std::sync::Mutex::new(0),
        }
    }

    /// Validate candidates entirely in-process via local revm forked at the current
    /// block (exact math, no per-call RPC), keeping the state cache warm across
    /// ticks. `rpc_url` backs the lazy state fetch; `router_init_code` is the
    /// router CREATE bytecode (creation code ++ constructor args) — the router is
    /// deployed *inside revm*, so this works against a raw RPC with no fork and no
    /// real on-chain deployment.
    pub fn set_revm_validation(&mut self, rpc_url: String, router_init_code: Vec<u8>) {
        #[allow(unused_mut)]
        let mut validator = crate::revm_sim::RevmValidator::new(rpc_url, router_init_code);
        #[cfg(feature = "persistent-cache")]
        if let Some(config) = &self.persistent_cache {
            validator.set_persistence(config.clone());
        }
        self.revm_validator = Some(tokio::sync::Mutex::new(validator));
    }

    /// Enable optional on-disk persistence (`persistent-cache` feature):
    /// the revm warm cache and the discovered pool topology are snapshotted
    /// to `config.dir` and restored on the next start, so a restart does
    /// not pay full discovery + cold state fetch. Restored revm slots are
    /// always refetched at the fork block; restored topology is caught up
    /// via the incremental log refresh. Call before or after
    /// `set_revm_validation` — either order works.
    #[cfg(feature = "persistent-cache")]
    pub fn set_persistent_cache(
        &mut self,
        config: crate::persistent_cache::PersistentCacheConfig,
    ) {
        if let Some(validator) = &self.revm_validator {
            if let Ok(mut v) = validator.try_lock() {
                v.set_persistence(config.clone());
            }
        }
        self.persistent_cache = Some(config);
    }

    #[cfg(feature = "persistent-cache")]
    fn topology_key(&self, chain: Chain, profit_token: TokenId) -> String {
        crate::persistent_cache::fnv_key(&[
            format!("{chain:?}").as_bytes(),
            format!("{profit_token:?}").as_bytes(),
            self.discovery_targets.len().to_string().as_bytes(),
        ])
    }

    /// Load a persisted topology if present, matching, and within
    /// `max_age_blocks` of `head`. Reserves are as of the snapshot block;
    /// the caller's incremental log refresh / WS catch-up brings them
    /// current, exactly as after a disconnect.
    #[cfg(feature = "persistent-cache")]
    fn load_topology_snapshot(
        &self,
        chain: Chain,
        profit_token: TokenId,
        head: u64,
    ) -> Option<(Vec<AnyPool>, u64)> {
        let config = self.persistent_cache.as_ref()?;
        let path = config.topology_path(&self.topology_key(chain, profit_token));
        let bytes = crate::persistent_cache::read_capped(&path, config.max_bytes)?;
        let snap: TopologySnapshot = serde_json::from_slice(&bytes)
            .map_err(|e| tracing::warn!("persistent cache: corrupt topology snapshot ignored: {e}"))
            .ok()?;
        if snap.version != 1
            || snap.chain != chain
            || snap.profit_token != format!("{profit_token:?}")
            || snap.discovery_targets != self.discovery_targets.len()
            || snap.block > head
            || head - snap.block > config.max_age_blocks
        {
            tracing::warn!(
                "persistent cache: topology snapshot rejected (block={} head={} max_age={})",
                snap.block, head, config.max_age_blocks
            );
            return None;
        }
        let pools: Option<Vec<AnyPool>> = snap
            .pools
            .into_iter()
            .map(|(tag, v)| pool_from_tagged(&tag, v))
            .collect();
        let pools = pools?;
        tracing::info!(
            "persistent cache: restored topology {} pools at block {} (head {}, age {})",
            pools.len(), snap.block, head, head - snap.block
        );
        Some((pools, snap.block))
    }

    /// Restore persisted topology into incremental state if none exists.
    /// Returns true when restored (discovery can be skipped; the caller's
    /// log refresh / WS catch-up from `last_block` restores freshness).
    #[cfg(feature = "persistent-cache")]
    async fn try_restore_topology(&self, chain: Chain, profit_token: TokenId) -> bool {
        if self.persistent_cache.is_none() {
            return false;
        }
        if self.incremental.lock().await.topology.is_some() {
            return false;
        }
        let Ok(head) = self.enumerator.provider.get_block_number().await else {
            return false;
        };
        let Some((pools, block)) = self.load_topology_snapshot(chain, profit_token, head) else {
            return false;
        };
        let mut state = self.incremental.lock().await;
        state.topology = Some(pools);
        state.last_block = Some(block);
        true
    }

    #[cfg(feature = "persistent-cache")]
    fn save_topology_snapshot(&self, chain: Chain, profit_token: TokenId, pools: &[AnyPool], block: u64) {
        let Some(config) = &self.persistent_cache else { return };
        {
            let mut last = self.last_topology_saved_block.lock().unwrap();
            if block < *last + 500 {
                return;
            }
            *last = block;
        }
        let Some(tagged): Option<Vec<_>> = pools.iter().map(pool_to_tagged).collect() else {
            tracing::warn!("persistent cache: topology not persisted (Cosmos pool or serialize failure)");
            return;
        };
        let snap = TopologySnapshot {
            version: 1,
            chain,
            profit_token: format!("{profit_token:?}"),
            discovery_targets: self.discovery_targets.len(),
            block,
            pools: tagged,
        };
        let path = config.topology_path(&self.topology_key(chain, profit_token));
        match serde_json::to_vec(&snap).map_err(|e| e.to_string()).and_then(|bytes| {
            crate::persistent_cache::write_atomic(&path, &bytes, config.max_bytes)
                .map_err(|e| e.to_string())
        }) {
            Ok(n) => tracing::info!(
                "persistent cache: saved topology {} pools block={} bytes={}",
                pools.len(), block, n
            ),
            Err(e) => tracing::warn!("persistent cache: topology save failed: {e}"),
        }
    }

    /// Dragon variant of revm validation for chains without a V4
    /// PoolManager (BSC/Avalanche/Mantle/...): injects DragonArbExecutor
    /// and validates via executeCyclePrefunded with dealt inputs.
    pub fn set_revm_validation_dragon(&mut self, rpc_url: String, dragon_init_code: Vec<u8>) {
        self.set_revm_validation(rpc_url, dragon_init_code);
        self.revm_dragon = true;
    }

    /// Whether an in-process revm validator is configured (set by `REVM_SIM=1` on
    /// EVM chains). The WS fast-tick confirm uses revm in-process here, and the
    /// out-of-process EraVM sidecar only where revm can't run (ZKsync/zkEVM).
    pub fn has_revm_validator(&self) -> bool {
        self.revm_validator.is_some()
    }

    /// Add a discovery target to the engine.
    pub fn add_discovery(&mut self, discovery: AnyDiscovery) {
        self.discovery_targets.push(discovery);
    }

    /// Validate candidates via a single whole-cycle `eth_call` to `router`'s
    /// `multicall` (one round-trip per size) instead of per-leg quotes. The router
    /// must have code on the read RPC (deployed chain or fork).
    pub fn set_validation_router(&mut self, router: Address) {
        self.validation_router = Some(router);
    }

    /// Orchestrates the end-to-end flow to find the best trade route.
    ///
    /// This is the primary (cold-start) method: full discovery + loop solver
    /// every call. For a stateful, warm-started variant see
    /// [`find_best_route_async`](Self::find_best_route_async).
    pub async fn find_best_route(
        &self,
        chain: Chain,
        profit_token: TokenId,
    ) -> Result<RouteReport, ArlandaError> {
        let topology = self.discover_topology(chain, profit_token).await;
        if topology.is_empty() {
            return Err(ArlandaError::NoArbitrageFound);
        }
        self.route_from_topology(topology, profit_token, RefreshMode::Full, chain, None).await
    }

    /// Discover + fully refresh the pool topology and return it. For callers that
    /// drive their own route computation off a perturbed snapshot (the mempool
    /// backrun detector applies post-pending-tx reserves before solving).
    pub async fn discover_and_refresh(&self, chain: Chain, profit_token: TokenId) -> Vec<AnyPool> {
        let mut pools = self.discover_topology(chain, profit_token).await;
        // Refresh phase: re-pin to the (possibly advanced) common head so all
        // per-pool reads below observe one single block.
        let _pin = crate::pin_common_head().await;
        if let Err(e) = self.enumerator.refresh_pools(&mut pools).await {
            tracing::warn!("discover_and_refresh: refresh failed: {e}");
        }
        pools
    }

    /// Stateful route finder. Reuses cached pool topology (discovery runs only
    /// once) and applies incremental log refresh. Designed for the hot loop of a
    /// continuously-running bot. Oracle/warm-start removed; the loop solver is
    /// used on every call.
    pub async fn find_best_route_async(
        &self,
        chain: Chain,
        profit_token: TokenId,
    ) -> Result<RouteReport, ArlandaError> {
        // 1. Topology: discover once, then reuse (or restore persisted).
        #[cfg(feature = "persistent-cache")]
        self.try_restore_topology(chain, profit_token).await;
        {
            let state = self.incremental.lock().await;
            if state.topology.is_none() {
                drop(state);
                let topo = self.discover_topology(chain, profit_token).await;
                self.incremental.lock().await.topology = Some(topo);
            }
        }
        // 2. Snapshot cached topology + last block + WS flag, and (when WS-active)
        // atomically drain the set of pools the WS stream changed since last tick.
        let (mut topology, last_block, ws_active, ws_changed, force_full) = {
            let mut state = self.incremental.lock().await;
            let ws_changed = if state.ws_active {
                std::mem::take(&mut state.changed_pools)
            } else {
                Default::default()
            };
            let force_full = std::mem::take(&mut state.force_full_refresh);
            (state.topology.clone().unwrap_or_default(), state.last_block, state.ws_active, ws_changed, force_full)
        };
        if topology.is_empty() {
            return Err(ArlandaError::NoArbitrageFound);
        }

        // 3. Refresh:
        //    - WS active: a background subscription already keeps `topology`
        //      fresh, so the snapshot we took is current → no refresh here.
        //    - Else first call (no last_block): full per-pool refresh.
        //    - Else: incremental Sync/Swap log poll for the changed pools only.
        // `changed` carries the exact pools that changed this tick (from the WS
        // stream, or the incremental log poll), so the revm validator evicts ONLY
        // those from its warm cache. `None` ⇒ full refresh ⇒ re-warm everything.
        let mut changed: Option<crate::revm_sim::CacheInvalidation> =
            if ws_active { Some(ws_changed) } else { None };
        // Refresh phase pin: every read in this section (full per-pool refresh
        // or the incremental log poll) observes the one common-head block
        // shared by all endpoints. Held until `route_from_topology` re-pins
        // for the validation phase.
        let _refresh_pin = crate::pin_common_head().await;
        // Reorg (`removed` log / rewound head) since last tick: incremental
        // state cannot be trusted (see `force_full_refresh`). Full per-pool
        // refresh + `changed = None` (full revm re-warm).
        if force_full {
            tracing::warn!("reorg detected since last tick: full refresh + full revm re-warm");
            self.enumerator.refresh_pools(&mut topology).await?;
            changed = None;
            let mut state = self.incremental.lock().await;
            state.topology = Some(topology.clone());
            if let Ok(nb) = self.enumerator.provider.get_block_number().await {
                state.last_block = Some(nb);
            }
        }
        if !ws_active {
            let new_block = match last_block {
                None => {
                    self.enumerator.refresh_pools(&mut topology).await?;
                    self.enumerator
                        .provider
                        .get_block_number()
                        .await
                        .map_err(|e| ArlandaError::RpcError(format!("get_block_number: {}", e)))?
                }
                Some(b) => match self.refresh_via_logs(&mut topology, b, chain).await {
                    Ok((nb, inv)) => {
                        changed = Some(inv);
                        nb
                    }
                    // Some RPCs (publicnode free tier, etc.) block `eth_getLogs`.
                    // Fall back to a full per-pool refresh so the bot keeps ticking
                    // (slower, but robust). `changed = None` ⇒ full re-warm.
                    Err(e) => {
                        tracing::warn!("log refresh failed ({}); falling back to full refresh", e);
                        self.enumerator.refresh_pools(&mut topology).await?;
                        changed = None;
                        self.enumerator.provider.get_block_number().await
                            .map_err(|e| ArlandaError::RpcError(format!("get_block_number: {}", e)))?
                    }
                },
            };
            // Store the freshly-refreshed topology + block back into the cache.
            let mut state = self.incremental.lock().await;
            state.topology = Some(topology.clone());
            state.last_block = Some(new_block);
            drop(state);
            #[cfg(feature = "persistent-cache")]
            self.save_topology_snapshot(chain, profit_token, &topology, new_block);
        }

        // Pools are already refreshed → RefreshMode::Skip.
        self.route_from_topology(topology, profit_token, RefreshMode::Skip, chain, changed.as_ref()).await
    }

    /// Analytic-only tick: read the live (WS push-updated) topology, run the
    /// loop-solver, and return the best CLOSED-FORM analytic profit across
    /// candidate cycles — skipping the on-chain Quoter validation entirely.
    ///
    /// On ZKsync (no revm), per-tick validation is ~1600 serial Quoter eth_calls
    /// (~110 s); the loop-solver + analytic is ~40 ms. This is the MEMPOOL_BACKRUN
    /// pattern: the off-chain analytic on the live snapshot IS the detection
    /// signal. Monitor-only — computes nothing on-chain, submits nothing.
    pub async fn analytic_tick(&self, chain: Chain, profit_token: TokenId) -> AnalyticTick {
        // Ensure the topology exists (first call discovers; WS keeps it fresh after).
        #[cfg(feature = "persistent-cache")]
        self.try_restore_topology(chain, profit_token).await;
        {
            let state = self.incremental.lock().await;
            if state.topology.is_none() {
                drop(state);
                let topo = self.discover_topology(chain, profit_token).await;
                self.incremental.lock().await.topology = Some(topo);
            }
        }
        let mut pools = {
            let state = self.incremental.lock().await;
            state.topology.clone().unwrap_or_default()
        };

        // Same liquidity floors as route_from_topology (drops dust CL/V2 pools
        // whose degenerate reserves would invent phantom analytic edges).
        let (min_v3, min_v4, min_v2) = liquidity_floors_from_env();
        pools.retain(|p| passes_liquidity_floor(p, min_v3, min_v4, min_v2));

        let sol = crate::loop_solver::LoopSolver::new(
            &pools, profit_token, crate::loop_solver::LoopSolverConfig::from_env(),
        ).with_additional_profit_tokens(extra_profit_tokens()).solve();

        // Profit-token decimals (for a correct USD figure on non-WETH-base chains).
        let profit_token_decimals: u32 = pools.iter().find_map(|p| {
            p.tokens().iter().position(|t| *t == profit_token).map(|idx| {
                let m = p.metadata();
                if idx == 0 { m.token0_decimals } else { m.token1_decimals }
            })
        }).unwrap_or(18) as u32;

        // Net-of-gas analytic: DEX fees are already inside the Möbius
        // composition; execution gas is not. Deduct the same estimate the
        // validation net screen uses (estimate_cycle_gas x gas price,
        // converted via gas_factor) so a low confirm threshold ($0.1)
        // does not fire on gross-positive / net-negative cycles. Gas
        // price is cached (ANALYTIC_GAS_TTL_SECS, default 30) or pinned
        // (ANALYTIC_GAS_PRICE_WEI) — a per-tick RPC fetch would dominate
        // the tick. NET_GAS_SCREEN=0 disables the deduction, matching
        // validation. OP-stack L1 data fee excluded, as in validation.
        let net_screen = std::env::var("NET_GAS_SCREEN").map(|v| v != "0").unwrap_or(true);
        let is_solana = chain.kind() == crate::engine::ChainKind::Solana;
        let gas_price_wei: u128 = if !net_screen || is_solana {
            0
        } else if let Some(pinned) = std::env::var("ANALYTIC_GAS_PRICE_WEI")
            .ok().and_then(|v| v.parse::<u128>().ok())
        {
            pinned
        } else {
            let ttl = std::time::Duration::from_secs(
                std::env::var("ANALYTIC_GAS_TTL_SECS").ok()
                    .and_then(|v| v.parse().ok()).unwrap_or(30),
            );
            let cached = {
                let state = self.incremental.lock().await;
                state.gas_price_cache
            };
            match cached {
                Some((at, price)) if at.elapsed() < ttl => price,
                _ => {
                    let fetched = self.enumerator.provider.get_gas_price().await
                        .unwrap_or_else(|_| cached.map(|(_, p)| p).unwrap_or(1_000_000_000));
                    self.incremental.lock().await.gas_price_cache =
                        Some((std::time::Instant::now(), fetched));
                    fetched
                }
            }
        };
        let chain_config = crate::constants::get_config(chain);
        let gas_factor: f64 = match profit_token.as_evm().ok() {
            Some(pa) if pa == chain_config.weth => 1.0,
            Some(pa) => gas_to_profit_factor(
                &pools, &HashMap::new(), pa, chain_config.weth,
                chain_config.usdc, profit_token_decimals,
            ).unwrap_or(1.0),
            None => 1.0,
        };
        let pool_info: HashMap<Address, (DexType, u32)> = pools.iter().map(|p| {
            let meta = p.metadata();
            (meta.id, (meta.dex_type, 0))
        }).collect();

        let pools_ref = &pools;
        let mut best_profit_wei = 0.0f64;
        let mut best_net_profit_wei = f64::NEG_INFINITY;
        let mut best_gas_cost_wei = 0.0f64;
        let mut best_input = U256::ZERO;
        let mut best_cycle_len = 0usize;
        let mut n_profitable = 0usize;
        let mut n_net_profitable = 0usize;
        let mut best_cycle: Vec<TradeInstruction> = Vec::new();
        for (c, anchor) in sol.cycles.iter().zip(&sol.anchors) {
            // Analytic best is primary-anchor only (units differ per anchor).
            if *anchor != profit_token { continue; }
            if let Some((x, p)) = tx_decomposer::analytic_optimal_input(c, pools_ref) {
                if p > 0.0 { n_profitable += 1; }
                let (net, gas_cost) = if is_solana {
                    // Solana fee: 5000 lamports/signature + priority fee,
                    // converted into profit-token base units. No flash leg;
                    // gross is own-capital analytic optimum.
                    let cu_price = std::env::var("SOLANA_CU_PRICE_MICRO")
                        .ok().and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
                    let fee_lamports = crate::solana::tx::estimate_fee_lamports(
                        crate::solana::tx::DEFAULT_CU_LIMIT, cu_price,
                    ) as f64;
                    let gas_cost = fee_lamports
                        * solana_lamport_to_profit_factor(pools_ref, profit_token);
                    (p - gas_cost, gas_cost)
                } else {
                    analytic_net_of_gas(
                        p, tx_decomposer::estimate_cycle_gas(c, &pool_info),
                        gas_price_wei, gas_factor,
                    )
                };
                if net > 0.0 { n_net_profitable += 1; }
                if p > best_profit_wei { best_profit_wei = p; }
                if net > best_net_profit_wei {
                    best_net_profit_wei = net;
                    best_gas_cost_wei = gas_cost;
                    best_input = x;
                    best_cycle_len = c.len();
                    // Capture the net-winning cycle sized at the analytic optimum.
                    let mut bc = c.clone();
                    if let Some(first) = bc.first_mut() { first.amount_in = x; }
                    best_cycle = bc;
                }
            }
        }
        if !best_net_profit_wei.is_finite() { best_net_profit_wei = 0.0; }

        AnalyticTick {
            best_profit_wei, best_net_profit_wei, best_gas_cost_wei,
            gas_price_wei, n_net_profitable,
            best_input, best_cycle_len,
            n_cycles: sol.cycles.len(), n_profitable, best_cycle, profit_token_decimals,
        }
    }

    /// Current chain head (pins the sidecar fork for a confirm).
    pub async fn current_block(&self) -> u64 {
        self.enumerator.provider.get_block_number().await.unwrap_or(0)
    }

    /// Confirm a candidate cycle's EXACT absolute profit by threading its optimal
    /// input through the legs against the **EraVM sidecar** (exact local execution,
    /// no per-leg RPC): concentrated-liquidity legs (V3/iZiSwap/Maverick) are quoted
    /// by the sidecar's in-process `eth_call` to their Quoter; V2-style legs use the
    /// off-chain constant-product math on the WS-fresh cached reserves. Returns
    /// `(input, output)` in profit_token wei, or `None` if any leg reverts / has no
    /// quote. `evict` (the WS changed-pool set) is applied to the sidecar's warm fork
    /// on the first CL call so it re-fetches only what moved. Monitor-only.
    pub async fn confirm_cycle_via_sidecar(
        &self,
        cycle: &[TradeInstruction],
        client: &mut crate::eravm_client::EravmClient,
        block: u64,
        evict: &[Address],
    ) -> Option<(U256, U256)> {
        if cycle.is_empty() { return None; }
        let pools = { self.incremental.lock().await.topology.clone().unwrap_or_default() };
        let by_id: HashMap<Address, &AnyPool> =
            pools.iter().map(|p| (p.metadata().id, p)).collect();
        let input = cycle[0].amount_in;
        let mut current = input;
        let mut first_cl = true;
        for leg in cycle {
            let pool = by_id.get(&leg.pool_id)?;
            // EVM-only consumer: recover the raw token addresses, fail closed on Cosmos.
            let token_in = leg.token_in.as_evm().ok()?;
            let token_out = leg.token_out.as_evm().ok()?;
            match pool.quote_call(token_in, token_out, current) {
                // CL leg → exact via the sidecar's in-process EraVM Quoter eth_call.
                Some((target, calldata)) => {
                    let ev: &[Address] = if first_cl { evict } else { &[] };
                    first_cl = false;
                    let outs = client.eth_call_batch(block, &[(target, calldata)], ev).await.ok()?;
                    let bytes = outs.into_iter().next().flatten()?;
                    current = pool.decode_quote(&bytes)?;
                }
                // V2-style leg → off-chain CP math on WS-fresh cached reserves.
                None => {
                    current = pool.quote_swap(token_in, token_out, current).ok()?.amount_out;
                }
            }
            if current.is_zero() { return None; }
        }
        Some((input, current))
    }

    /// Cosmos discovery dispatch. Builds an LCD client for the chain and runs
    /// the chain's REST pool discovery (Osmosis GAMM today). Returns the raw
    /// pool set; the shared BFS/refresh in [`Self::discover_topology`] handles
    /// the rest. Errors are logged and degrade to an empty set so the engine
    /// loop keeps running.
    async fn discover_cosmos(&self, chain: Chain) -> Vec<AnyPool> {
        let config = crate::constants::get_config(chain);
        // LCD base URL: a per-chain env override (e.g. `OSMOSIS_LCD`,
        // `NEUTRON_LCD`) else the config's first endpoint (which for a Cosmos
        // config holds the LCD base URL).
        let lcd_env = match chain {
            Chain::Osmosis => "OSMOSIS_LCD",
            Chain::Neutron => "NEUTRON_LCD",
            _ => "",
        };
        let lcd_base = std::env::var(lcd_env)
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| config.default_rpc_endpoints.first().copied().unwrap_or("").to_string());
        let client = crate::cosmos::client::CosmosLcdClient::new(&lcd_base);
        match chain {
            Chain::Osmosis => match crate::cosmos::osmosis::discovery::discover_osmosis_gamm(&client).await {
                Ok(pools) => pools,
                Err(e) => {
                    tracing::warn!("osmosis discovery failed: {e} — continuing with empty set");
                    vec![]
                }
            },
            Chain::Neutron => {
                let factory =
                    crate::cosmos::astroport::discovery::NEUTRON_ASTROPORT_FACTORY;
                match crate::cosmos::astroport::discovery::discover_astroport(&client, factory).await {
                    Ok(pools) => pools,
                    Err(e) => {
                        tracing::warn!("astroport discovery failed: {e} — continuing with empty set");
                        vec![]
                    }
                }
            }
            _ => {
                tracing::warn!("discover_cosmos called for non-Cosmos chain {:?}", chain);
                vec![]
            }
        }
    }

    /// Solana discovery dispatch. Raydium/Orca API inventory + on-chain CL
    /// state + JitoSOL linear leg (see `crate::solana::discovery`). Errors
    /// degrade to an empty set so the engine loop keeps running.
    async fn discover_solana(&self) -> Vec<AnyPool> {
        let rpc = crate::solana::SolanaRpc::from_env();
        let cfg = crate::solana::SolanaDiscoveryConfig::from_env();
        match crate::solana::discover_solana(&rpc, &cfg).await {
            Ok((pools, stats)) => {
                tracing::info!(
                    "solana discovery: raydium_standard={} raydium_clmm={} orca={} lst={} skipped_below_tvl={} skipped_no_state={}",
                    stats.raydium_standard, stats.raydium_clmm, stats.orca, stats.lst,
                    stats.skipped_below_tvl, stats.skipped_no_state
                );
                pools
            }
            Err(e) => {
                tracing::warn!("solana discovery failed: {e} — continuing with empty set");
                vec![]
            }
        }
    }

    /// Discovery + dedup + BFS reachability filter. Returns the unrefreshed
    /// pool set (reserves are stale; caller refreshes). Cacheable across calls
    /// because pool topology rarely changes.
    async fn discover_topology(&self, chain: Chain, profit_token: TokenId) -> Vec<AnyPool> {
        let mut pools: Vec<AnyPool> = vec![];

        // Single ecosystem branch point: Cosmos chains read pools over the LCD
        // (REST) API; EVM chains use the on-chain discovery targets + enumerator.
        match chain.kind() {
            crate::engine::ChainKind::Cosmos => {
                pools = self.discover_cosmos(chain).await;
                tracing::info!("discovered pools: {} (cosmos LCD)", pools.len());
            }
            crate::engine::ChainKind::Solana => {
                pools = self.discover_solana().await;
                tracing::info!("discovered pools: {} (solana)", pools.len());
            }
            crate::engine::ChainKind::Evm => {
                // Pin this discovery phase's reads to the newest block every
                // RPC endpoint has reached (common head), so the mixed
                // HTTP/WS endpoint set can't produce a snapshot that mixes
                // block N state from one endpoint with block N+k from another.
                // Re-probed per phase; see `crate::pin_common_head`.
                let _pin = crate::pin_common_head().await;
                let provider = &self.enumerator.provider;
                let discovery_config = DiscoveryConfig::unfiltered();
                for (i, discovery) in self.discovery_targets.iter().enumerate() {
                    match discovery.discover(provider, chain, &discovery_config).await {
                        Ok(discovered) => {
                            tracing::info!("discovery[{}] produced {} pools", i, discovered.len());
                            pools.extend(discovered);
                        }
                        Err(e) => {
                            tracing::warn!("discovery[{}] failed: {} — continuing", i, e);
                        }
                    }
                }
                tracing::info!("discovered pools: {}", pools.len());

                // Deduplicate identical pool ids: same venue discovered
                // twice (e.g. Slipstream via subgraph AND on-chain CLFactory
                // enumeration) or a V2 factory also hosting V3-style pools.
                // Preference: non-V2 copy over V2; otherwise first wins
                // (discovery order = config order).
                let mut slot_of: HashMap<Address, usize> = HashMap::new();
                let mut deduped: Vec<AnyPool> = Vec::with_capacity(pools.len());
                let mut dropped = 0usize;
                for pool in pools.drain(..) {
                    let id = pool.metadata().id;
                    match slot_of.get(&id) {
                        None => {
                            slot_of.insert(id, deduped.len());
                            deduped.push(pool);
                        }
                        Some(&slot) => {
                            dropped += 1;
                            if matches!(deduped[slot], AnyPool::UniswapV2(_))
                                && !matches!(pool, AnyPool::UniswapV2(_))
                            {
                                deduped[slot] = pool;
                            }
                        }
                    }
                }
                if dropped > 0 {
                    tracing::warn!("discover_topology: dropped {} duplicate pool id(s)", dropped);
                }
                pools = deduped;
            }
        }
        if pools.is_empty() {
            return vec![];
        }

        // BFS reachability from profit_token. Token-identity (TokenId) space so the
        // reachability graph is ecosystem-agnostic: EVM pools key on their addresses
        // (TokenId::Evm) and Cosmos pools on their denoms (TokenId::Cosmos). Use
        // `pool.tokens()` rather than `metadata().tokens` so the Cosmos placeholder
        // addresses are not misread as EVM identities.
        let mut adj_list: HashMap<TokenId, Vec<TokenId>> = HashMap::new();
        for pool in &pools {
            let toks = pool.tokens();
            if toks.len() < 2 {
                continue;
            }
            let t0 = toks[0];
            let t1 = toks[1];
            adj_list.entry(t0).or_default().push(t1);
            adj_list.entry(t1).or_default().push(t0);
        }
        let mut reachable: HashSet<TokenId> = HashSet::new();
        let mut queue: VecDeque<TokenId> = VecDeque::new();
        reachable.insert(profit_token);
        queue.push_back(profit_token);
        while let Some(current) = queue.pop_front() {
            if let Some(neighbors) = adj_list.get(&current) {
                for &neighbor in neighbors {
                    if reachable.insert(neighbor) {
                        queue.push_back(neighbor);
                    }
                }
            }
        }
        pools.retain(|pool| {
            let toks = pool.tokens();
            toks.len() >= 2 && reachable.contains(&toks[0]) && reachable.contains(&toks[1])
        });
        tracing::info!("pools after BFS filter: {} (reachable tokens: {})", pools.len(), reachable.len());
        pools
    }

    /// Incremental refresh via on-chain logs. Fetches `Sync`(V2) / `Swap`(V3)
    /// events (by pool address) **and** V4 `Swap` events (by the PoolManager
    /// singleton, scoped to our pools' PoolIds) in `(from_block, latest]`, and
    /// applies the new state directly from the event payload — no per-pool RPC
    /// reads. Returns the latest block scanned and the set of changed pools.
    ///
    /// In production this would be fed by a WebSocket `eth_subscribe("logs")`
    /// stream; here we poll `eth_getLogs` for the block range, which works the
    /// same way over HTTP and against an anvil fork.
    async fn refresh_via_logs(
        &self,
        pools: &mut [AnyPool],
        from_block: u64,
        chain: Chain,
    ) -> Result<(u64, crate::revm_sim::CacheInvalidation), ArlandaError> {
        let provider = &self.enumerator.provider;
        let latest = provider
            .get_block_number()
            .await
            .map_err(|e| ArlandaError::RpcError(format!("get_block_number: {}", e)))?;
        // Cap the scan at the phase's pinned common head: endpoints behind it
        // must not be asked for logs past the block they have reached, and the
        // returned `latest` must describe the range actually scanned.
        let latest = match crate::block_pin() {
            Some(p) => latest.min(p),
            None => latest,
        };
        if latest <= from_block {
            return Ok((latest, Default::default()));
        }

        // pool address → index (V2/V3) and V4 PoolId → index (V4 swaps come from
        // the PoolManager, not the pool, so they're routed by the indexed PoolId).
        let (idx, v4_idx) = build_pool_index(pools);

        let sync_sig: B256 = Sync::SIGNATURE_HASH;
        let swap_sig: B256 = Swap::SIGNATURE_HASH;
        let v4_sigs: Vec<B256> = vec![
            v4_events::Swap::SIGNATURE_HASH,
            v4_events::ModifyLiquidity::SIGNATURE_HASH,
            v4_events::Donate::SIGNATURE_HASH,
        ];
        let pool_manager = crate::constants::uniswap_v4_pool_manager(chain);

        // Restrict the filter to our tracked pool addresses. Public RPCs reject an
        // address-less event-signature-only `eth_getLogs` (`-32701`), and scoping
        // to our pools is also far cheaper. Skip Sky's 0x0 synthetic id.
        let addrs: Vec<Address> = idx.keys().copied().filter(|a| !a.is_zero()).collect();

        // Public RPCs also cap the number of addresses per `eth_getLogs` (e.g. dRPC:
        // `-32602` "exceed max addresses or topics per search position"). Chunk the
        // address set and merge the results, so the cheap incremental refresh keeps
        // working instead of erroring out and falling back to a full refresh every
        // tick. GET_LOGS_ADDR_CHUNK tunes the batch size (default 200).
        let chunk: usize = std::env::var("GET_LOGS_ADDR_CHUNK").ok()
            .and_then(|s| s.parse().ok()).filter(|&n| n > 0).unwrap_or(200);
        // Adaptive: providers cap addresses/topics per filter well below
        // the default chunk (publicnode free: 10 addresses). Shrinking on
        // the cap error keeps catch-up/polling refresh alive there instead
        // of failing every time and freezing the analytic topology.
        let mut logs = get_logs_chunked(provider, addrs, chunk, "v2v3", move |batch| {
            Filter::new()
                .from_block(from_block + 1)
                .to_block(latest)
                .address(batch.to_vec())
                .event_signature(vec![sync_sig, swap_sig])
        })
        .await?;

        // V4: one PoolManager-scoped query per PoolId chunk. V4 `Swap` is indexed
        // by PoolId (topic1), so filtering on topic1 keeps it to OUR pools and
        // bounds the result size the same way the V2/V3 address filter does.
        if !v4_idx.is_empty() {
            let pool_ids: Vec<B256> = v4_idx.keys().copied().collect();
            let part = get_logs_chunked(provider, pool_ids, chunk, "v4", move |batch| {
                Filter::new()
                    .from_block(from_block + 1)
                    .to_block(latest)
                    .address(pool_manager)
                    .event_signature(v4_sigs.clone())
                    .topic1(batch.to_vec())
            })
            .await?;
            logs.extend(part);
        }

        // Dirty-tracked venues: any log from the pool address in range
        // marks it changed (payload not applied; see is_dirty_tracked).
        let dirty_addrs: Vec<Address> = pools.iter()
            .filter(|p| is_dirty_tracked(p.metadata().dex_type))
            .map(|p| p.metadata().id)
            .filter(|a| !a.is_zero())
            .collect();
        if !dirty_addrs.is_empty() {
            let part = get_logs_chunked(provider, dirty_addrs, chunk, "dirty", move |batch| {
                Filter::new()
                    .from_block(from_block + 1)
                    .to_block(latest)
                    .address(batch.to_vec())
            })
            .await?;
            logs.extend(part);
        }

        let mut changed = crate::revm_sim::CacheInvalidation::default();
        let mut n_applied = 0usize;
        for log in &logs {
            if let Some(inv) = apply_log_to_pools(pools, &idx, &v4_idx, pool_manager, log, true) {
                n_applied += 1;
                changed.merge(inv);
            }
        }

        tracing::info!(
            "refresh_via_logs: blocks ({}, {}] → {} logs, {} pools updated, {} accounts invalidated",
            from_block, latest, logs.len(), n_applied, changed.account_count()
        );
        Ok((latest, changed))
    }

    /// Spawn a **WebSocket** log subscription that keeps the cached topology
    /// fresh in real time (push, not poll). `ws_urls` is the endpoint list to
    /// rotate over (see [`crate::resolve_ws_urls`]: `WS_RPC_URLS`, else legacy
    /// `WS_RPC_URL`, else localhost); a single-element list is the legacy
    /// behaviour.
    ///
    /// While running, `find_best_route_async` skips its own log polling and reads
    /// the continuously-updated topology directly — the lowest-latency path.
    ///
    /// The subscription filter is scoped to OUR pools only: V2 `Sync` / V3 `Swap`
    /// by pool address (chunked into multiple subscriptions, merged), V4 `Swap`
    /// by PoolManager address + indexed PoolId topic. An address-less
    /// signature-only filter makes the provider stream every Sync/Swap on the
    /// chain and then drop the connection (observed on BSC/Alchemy: stream
    /// ended immediately), so the scoping is load-bearing, not an optimization.
    ///
    /// On disconnect the task clears `ws_active` (ticks fall back to polling
    /// `refresh_via_logs`), then reconnects with exponential backoff starting
    /// from the *next* endpoint in rotation (each failed try advances again,
    /// so a dead provider is never re-hammered); after resubscribing it
    /// catches up via a diff `eth_getLogs` from `last_block` before marking
    /// `ws_active` again, so no gap is silently skipped. A catch-up failure
    /// alone does NOT rotate endpoints — it is an HTTP-side problem, and the
    /// resubscribe on that path stays on the current endpoint; only if that
    /// resubscribe also fails (a WS-layer failure) does rotation kick in.
    ///
    /// Discovers + does an initial full refresh first, then streams Sync/Swap
    /// events and applies each to the shared cache. The task aborts when the
    /// returned handle is dropped.
    pub async fn spawn_log_subscription(
        self: Arc<Self>,
        ws_urls: Vec<String>,
        chain: Chain,
        profit_token: TokenId,
    ) -> Result<tokio::task::JoinHandle<()>, ArlandaError>
    {
        // Ensure topology exists + is fully refreshed before streaming deltas.
        #[cfg(feature = "persistent-cache")]
        self.try_restore_topology(chain, profit_token).await;
        {
            let need_init = { self.incremental.lock().await.topology.is_none() };
            if need_init {
                let mut topo = self.discover_topology(chain, profit_token).await;
                // Initial refresh under a common-head pin (consistent snapshot
                // before the WS stream takes over freshness).
                let _pin = crate::pin_common_head().await;
                self.enumerator.refresh_pools(&mut topo).await?;
                let blk = self
                    .enumerator
                    .provider
                    .get_block_number()
                    .await
                    .map_err(|e| ArlandaError::RpcError(format!("get_block_number: {}", e)))?;
                #[cfg(feature = "persistent-cache")]
                self.save_topology_snapshot(chain, profit_token, &topo, blk);
                let mut state = self.incremental.lock().await;
                state.topology = Some(topo);
                state.last_block = Some(blk);
            }
        }

        // Build the pool index ONCE. The topology pool set/order is stable for
        // the life of the subscription (polling fallback clones it in place),
        // so per-log index rebuilds are pure waste.
        let (idx, v4_idx) = {
            let state = self.incremental.lock().await;
            build_pool_index(state.topology.as_deref().unwrap_or_default())
        };
        // Only V2/V3 pools emit Sync/Swap logs we can apply. Dirty-tracked
        // venues (Curve/Velodrome/Slipstream/...) get an address-only
        // subscription so any state-moving log evicts them from caches.
        let (addrs, dirty_addrs): (Vec<Address>, Vec<Address>) = {
            let state = self.incremental.lock().await;
            let topo = state.topology.as_deref().unwrap_or_default();
            let addrs = topo.iter()
                .filter(|p| matches!(p, AnyPool::UniswapV2(_) | AnyPool::UniswapV3(_)))
                .map(|p| p.metadata().id)
                .filter(|a| !a.is_zero())
                .collect();
            let dirty = topo.iter()
                .filter(|p| is_dirty_tracked(p.metadata().dex_type))
                .map(|p| p.metadata().id)
                .filter(|a| !a.is_zero())
                .collect();
            (addrs, dirty)
        };
        let pool_ids: Vec<B256> = v4_idx.keys().copied().collect();
        let pool_manager = crate::constants::uniswap_v4_pool_manager(chain);
        let chunk: usize = std::env::var("WS_ADDR_CHUNK")
            .ok()
            .and_then(|s| s.parse().ok())
            .filter(|&n| n > 0)
            .unwrap_or(500);
        tracing::info!(
            "WS subscription: {} pool addresses + {} dirty-tracked + {} v4 pool ids, chunk={} ({} subscriptions)",
            addrs.len(),
            dirty_addrs.len(),
            pool_ids.len(),
            chunk,
            addrs.len().div_ceil(chunk) + dirty_addrs.len().div_ceil(chunk)
                + pool_ids.len().div_ceil(chunk)
        );

        // First connect+subscribe is synchronous so bad endpoints fail fast
        // here, preserving the historical error surface for the caller.
        // Endpoints are tried in rotation order; a connect failure/timeout or
        // a subscribe failure (e.g. subscription cap) moves to the NEXT
        // endpoint immediately — no backoff between endpoints, that would
        // only delay failover. `WS_CONNECT_ATTEMPTS` (default 5) is the TOTAL
        // attempt budget for this initial phase, floored at the endpoint
        // count so every endpoint is tried at least once; the 1s→16s backoff
        // applies only between full rounds. With one endpoint this is exactly
        // the legacy retry loop. `WS_CONNECT_TIMEOUT_SECS` (default 30)
        // bounds each connect (a half-dead endpoint once parked startup
        // ~10 min, BSC/Alchemy 2026-12-15).
        let ws_urls = if ws_urls.is_empty() {
            vec!["ws://localhost:8545".to_string()]
        } else {
            ws_urls
        };
        let connect_timeout = Duration::from_secs(
            std::env::var("WS_CONNECT_TIMEOUT_SECS")
                .ok()
                .and_then(|s| s.parse().ok())
                .filter(|&n| n > 0)
                .unwrap_or(30),
        );
        let connect_attempts: u32 = std::env::var("WS_CONNECT_ATTEMPTS")
            .ok()
            .and_then(|s| s.parse().ok())
            .filter(|&n| n > 0)
            .unwrap_or(5);
        let budget = connect_attempts.max(ws_urls.len() as u32);
        let mut rotation = crate::WsEndpointRotation::new(ws_urls.len());
        let order = rotation.order();
        let mut first: Option<WsSession> = None;
        let mut failures: Vec<String> = Vec::new();
        let mut backoff = Duration::from_secs(1);
        for attempt in 1..=budget {
            let idx = order[((attempt - 1) as usize) % order.len()];
            match try_ws_endpoint(
                idx, &ws_urls, &addrs, &dirty_addrs, &pool_ids, pool_manager, chunk, connect_timeout,
            )
            .await
            {
                Ok(session) => {
                    rotation.advance_past(idx);
                    first = Some(session);
                    break;
                }
                Err(e) => {
                    tracing::warn!("WS initial attempt {attempt}/{budget} failed: {e}");
                    failures.push(e);
                }
            }
            if attempt < budget && (attempt as usize) % order.len() == 0 {
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(Duration::from_secs(16));
            }
        }
        let first = match first {
            Some(session) => session,
            None => {
                return Err(ArlandaError::RpcError(format!(
                    "WS connect/subscribe failed on all {} endpoint(s) after {budget} attempt(s): {}",
                    ws_urls.len(),
                    failures.join("; ")
                )));
            }
        };

        let engine = self.clone();
        let task = tokio::spawn(async move {
            use futures::StreamExt;
            let mut ws_provider = first.provider;
            let mut current_idx = first.idx;
            let mut stream = first.stream;
            let mut backoff_secs: u64 = 1;
            let mut received: u64 = 0;
            let mut applied: u64 = 0;
            let mut removed: u64 = 0;
            let mut last_stats = Instant::now();
            loop {
                // Catch up on anything missed between the snapshot/reconnect
                // point and now, THEN mark ws_active. Logs arriving during
                // catch-up sit in the subscription buffer and are applied
                // after; Sync/Swap carry absolute state, so duplicates are
                // idempotent.
                match engine.catch_up_via_logs(chain).await {
                    Ok((from, to, n_changed)) => {
                        tracing::info!(
                            "WS catch-up: blocks ({}, {}], {} pools updated",
                            from, to, n_changed
                        );
                    }
                    Err(e) => {
                        tracing::warn!("WS catch-up failed ({e}); will retry after backoff");
                        engine.incremental.lock().await.ws_active = false;
                        tokio::time::sleep(Duration::from_secs(backoff_secs)).await;
                        backoff_secs = (backoff_secs * 2).min(60);
                        match subscribe_scoped_logs(
                            &ws_provider, &addrs, &dirty_addrs, &pool_ids, pool_manager, chunk,
                        )
                        .await
                        {
                            Ok(s) => stream = s,
                            Err(e) => {
                                // The catch-up failure itself did not rotate
                                // (HTTP-side; resubscribe above stayed on the
                                // current endpoint). But the resubscribe
                                // failing is a WS-layer failure — the provider
                                // is likely dead — so reconnect rotating from
                                // the next endpoint instead of retrying it
                                // forever. The cursor already sits past
                                // `current_idx` from when it connected.
                                tracing::warn!(
                                    "WS resubscribe on endpoint {}/{} {} failed ({e}); reconnecting via next endpoint",
                                    current_idx + 1,
                                    ws_urls.len(),
                                    crate::redact_endpoint(&ws_urls[current_idx])
                                );
                                let session = reconnect_ws_rotating(
                                    &ws_urls, &mut rotation, &addrs, &dirty_addrs, &pool_ids,
                                    pool_manager, chunk, connect_timeout, &mut backoff_secs,
                                )
                                .await;
                                ws_provider = session.provider;
                                current_idx = session.idx;
                                stream = session.stream;
                            }
                        }
                        continue;
                    }
                }
                engine.incremental.lock().await.ws_active = true;
                backoff_secs = 1;
                tracing::info!(
                    "WS log subscription active via endpoint {}/{} {} (scoped: {} addrs, {} v4 ids)",
                    current_idx + 1,
                    ws_urls.len(),
                    crate::redact_endpoint(&ws_urls[current_idx]),
                    addrs.len(),
                    pool_ids.len()
                );

                // Drain logs in batches under one lock acquisition.
                while let Some(first) = stream.next().await {
                    let mut batch = vec![first];
                    while batch.len() < 512 {
                        match futures::FutureExt::now_or_never(stream.next()) {
                            Some(Some(log)) => batch.push(log),
                            _ => break,
                        }
                    }
                    received += batch.len() as u64;
                    let mut batch_changed = crate::revm_sim::CacheInvalidation::default();
                    let mut batch_max_block: Option<u64> = None;
                    let mut batch_reorg = false;
                    {
                        let mut state = engine.incremental.lock().await;
                        if let Some(topo) = state.topology.as_mut() {
                            for log in &batch {
                                if log.removed {
                                    // Reorg: do NOT apply the orphaned payload,
                                    // but DO invalidate the warm cache for the
                                    // touched accounts and force a full
                                    // refresh on the next route call.
                                    removed += 1;
                                    batch_reorg = true;
                                    if let Some(inv) = apply_log_to_pools(
                                        topo, &idx, &v4_idx, pool_manager, log, false,
                                    ) {
                                        batch_changed.merge(inv);
                                    }
                                    continue;
                                }
                                if let Some(inv) =
                                    apply_log_to_pools(topo, &idx, &v4_idx, pool_manager, log, true)
                                {
                                    applied += 1;
                                    if let Some(bn) = log.block_number {
                                        batch_max_block =
                                            Some(batch_max_block.map_or(bn, |b| b.max(bn)));
                                    }
                                    batch_changed.merge(inv);
                                }
                            }
                        }
                        if let Some(bn) = batch_max_block {
                            state.last_block =
                                Some(state.last_block.map_or(bn, |b| b.max(bn)));
                        }
                        if batch_reorg {
                            state.force_full_refresh = true;
                            tracing::warn!(
                                "WS removed log(s): full refresh + re-warm on next route call"
                            );
                        }
                        state.changed_pools.merge(batch_changed);
                    }
                    if last_stats.elapsed() >= Duration::from_secs(60) {
                        tracing::info!(
                            "WS stats: received={} applied={} removed={} last_block={:?}",
                            received,
                            applied,
                            removed,
                            engine.incremental.lock().await.last_block
                        );
                        last_stats = Instant::now();
                    }
                }

                // Stream ended: stop claiming freshness so ticks fall back to
                // polling refresh, then reconnect with backoff.
                engine.incremental.lock().await.ws_active = false;
                tracing::warn!(
                    "WS log subscription stream ended on endpoint {}/{} {} (received={} applied={}); polling fallback active, reconnecting in {}s via next endpoint",
                    current_idx + 1,
                    ws_urls.len(),
                    crate::redact_endpoint(&ws_urls[current_idx]),
                    received, applied, backoff_secs
                );
                tokio::time::sleep(Duration::from_secs(backoff_secs)).await;
                backoff_secs = (backoff_secs * 2).min(60);
                // Reconnect rotating: starts at the endpoint after the one
                // that just died, each failure advances again, backoff
                // between tries. ws_active stays false throughout, so ticks
                // keep polling.
                let session = reconnect_ws_rotating(
                    &ws_urls, &mut rotation, &addrs, &dirty_addrs, &pool_ids, pool_manager, chunk,
                    connect_timeout, &mut backoff_secs,
                )
                .await;
                ws_provider = session.provider;
                current_idx = session.idx;
                stream = session.stream;
            }
        });

        Ok(task)
    }

    /// Diff catch-up for the WS path: apply Sync/Swap logs in
    /// `(last_block, latest]` to the cached topology via `refresh_via_logs`.
    /// Returns `(from_block, to_block, n_changed)`. A no-op when there is no
    /// topology/`last_block` yet (initial snapshot is already fresh).
    async fn catch_up_via_logs(
        &self,
        chain: Chain,
    ) -> Result<(u64, u64, usize), ArlandaError> {
        let (mut topo, last_block) = {
            let state = self.incremental.lock().await;
            (state.topology.clone(), state.last_block)
        };
        let (Some(topo_ref), Some(from)) = (topo.as_mut(), last_block) else {
            return Ok((last_block.unwrap_or(0), last_block.unwrap_or(0), 0));
        };
        let (to, changed) = self.refresh_via_logs(topo_ref, from, chain).await?;
        let n_changed = changed.account_count();
        if to < from {
            // Head rewound below our snapshot while disconnected: canonical
            // state may differ anywhere. Force full refresh next route call.
            tracing::warn!("WS catch-up: head rewound {} -> {}; forcing full refresh", from, to);
            self.incremental.lock().await.force_full_refresh = true;
        }
        let mut state = self.incremental.lock().await;
        // Only store if no tick advanced the cache past our snapshot meanwhile
        // (polling fallback runs while ws_active=false); never regress it.
        if state.last_block.map_or(true, |b| b <= to) {
            state.topology = topo;
            state.last_block = Some(to);
        }
        state.changed_pools.merge(changed);
        Ok((from, to, n_changed))
    }

    /// Refresh the pool set, run the loop solver, validate cycles on-chain, build
    /// the RouteReport. This is the only routing path (MPO/LM removed).
    async fn route_from_topology(
        &self,
        mut pools: Vec<AnyPool>,
        profit_token: TokenId,
        refresh: RefreshMode,
        chain: Chain,
        changed: Option<&crate::revm_sim::CacheInvalidation>,
    ) -> Result<RouteReport, ArlandaError> {
        // The routing/validation/execution path here is EVM-only (revm + executor
        // calldata). Cosmos chains route elsewhere; assert the invariant so a
        // mis-wired Cosmos chain trips in debug rather than silently building EVM
        // calldata against a non-EVM token identity.
        debug_assert_eq!(chain.kind(), crate::engine::ChainKind::Evm);
        let provider = &self.enumerator.provider;

        // Solve/validation phase pin: the refresh below AND every validation
        // read in this call (quoter calls, the revm fork block) observe the
        // single common-head block shared by all endpoints, so the solver
        // validates exactly the snapshot the refresh produced. `phase_block`
        // is handed to the revm validator as its fork block; without a pin
        // (no registered endpoints / no probe answer) the legacy per-call
        // head reads are used.
        let _pin = crate::pin_common_head().await;
        let phase_block: Option<u64> = _pin.as_ref().map(|g| g.block());

        if refresh == RefreshMode::Full {
            self.enumerator.refresh_pools(&mut pools).await?;
        }
        // In-range concentrated-liquidity floor (the pool's active `liquidity`,
        // not USD TVL). V3 and V4 share the same uint128 L, so V4 gets the same
        // floor by default — previously V4 only required `> 0`, which let dust
        // pools (real on-chain L ~3e9, observed on Unichain) through; their swap
        // reverts `NotEnoughLiquidity` at quote time (~19% of validation calls)
        // and their phantom negative-weight cycles crowd out the candidate budget.
        // `MIN_V3_LIQUIDITY` tunes the V3 floor; `MIN_V4_LIQUIDITY` /
        // `MIN_V2_LIQUIDITY` the V4 / V2 floors (both default to the V3 value;
        // the V2 leg screens sqrt(r0·r1), same units as CL L). Set 0 to
        // disable a leg.
        let (min_v3_liquidity, min_v4_liquidity, min_v2_liquidity) =
            liquidity_floors_from_env();
        let before = pools.len();
        pools.retain(|p| {
            passes_liquidity_floor(p, min_v3_liquidity, min_v4_liquidity, min_v2_liquidity)
        });
        tracing::info!(
            "pools after liquidity filter: {} (dropped {} below floors v3={} v4={} v2={})",
            pools.len(), before - pools.len(),
            min_v3_liquidity, min_v4_liquidity, min_v2_liquidity
        );

        // Exact spot for HOOKED V4 pools via local revm — the reserves/sqrtPrice
        // approximation ignores the hook's effect on the swap. Computed BEFORE the
        // solver so candidate generation ranks these pools off the real rate.
        let mut spot_overrides: HashMap<Address, (f64, f64)> = HashMap::new();
        let mut evict_done = false;
        // Exact spot for Solidly-type stable pools (Velodrome V1/V2 stable)
        // from the invariant derivative on DECIMALS-NORMALIZED reserves.
        // topology.rs prices edges by r1/r0, which is wrong for stable curves
        // (and the raw-reserve derivative in compute_delta is wrong too: for
        // the Base WETH/USDC pool it gives ~15,431 USDC/WETH vs the true
        // ~1,714.6). Overrides are NET (after-fee) rates in topology.rs, so
        // the fee is folded in here via gamma. Pure math, no RPC needed.
        for p in &pools {
            if !matches!(p, AnyPool::VelodromeV2Stable(_) | AnyPool::VelodromeV1Stable(_)) {
                continue;
            }
            let m = p.metadata();
            let (r0, r1) = p.reserves();
            let x = crate::pool::u256_to_f64(r0) / 10f64.powi(m.token0_decimals as i32);
            let y = crate::pool::u256_to_f64(r1) / 10f64.powi(m.token1_decimals as i32);
            if x <= 0.0 || y <= 0.0 {
                continue;
            }
            // |dy/dx| of x^3*y + x*y^3 = k, in human (decimals-normalized) units.
            let deriv = (3.0 * x * x * y + y * y * y) / (x * x * x + 3.0 * x * y * y);
            if !deriv.is_finite() || deriv <= 0.0 {
                continue;
            }
            let gamma = (1_000_000 - m.fee_ppm) as f64 / 1_000_000.0;
            spot_overrides.insert(m.id, (deriv * gamma, (1.0 / deriv) * gamma));
        }
        if let Some(validator) = &self.revm_validator
            && let Some(quoter) = crate::constants::uniswap_v4_quoter(chain) {
                let mut meta_list: Vec<(Address, i32, i32, U256, U256)> = Vec::new();
                let mut calldatas: Vec<Vec<u8>> = Vec::new();
                for p in &pools {
                    if let AnyPool::UniswapV4(v4) = p {
                        if v4.hooks == Address::ZERO { continue; } // only hooked pools
                        let (r0, r1) = p.reserves();
                        let a0 = r0 / U256::from(10_000u64);
                        let a1 = r1 / U256::from(10_000u64);
                        if a0.is_zero() || a1.is_zero() { continue; }
                        let m = p.metadata();
                        calldatas.push(v4.quote_calldata(v4.tokens[0], a0)); // 0→1
                        calldatas.push(v4.quote_calldata(v4.tokens[1], a1)); // 1→0
                        meta_list.push((v4.id, m.token0_decimals as i32, m.token1_decimals as i32, a0, a1));
                    }
                }
                if !calldatas.is_empty() {
                    let block = match phase_block {
                        Some(b) => b,
                        None => provider.get_block_number().await.unwrap_or(0),
                    };
                    // Warm every V4 pool's fixed state slots in a few batched
                    // `extsload` calls before the cold spot pass, so the hooked-pool
                    // swap simulations don't each block on serial per-slot RPC.
                    let pm = crate::constants::uniswap_v4_pool_manager(chain);
                    let v4_ids: Vec<B256> = pools.iter().filter_map(|p| match p {
                        AnyPool::UniswapV4(v4) => Some(v4.pool_id),
                        _ => None,
                    }).collect();
                    let outs = {
                        let mut v = validator.lock().await;
                        v.set_v4_prefetch(pm, v4_ids);
                        v.call_outputs(block, changed, quoter, &calldatas).await.unwrap_or_default()
                    };
                    evict_done = true;
                    for (i, (id, dec0, dec1, a0, a1)) in meta_list.iter().enumerate() {
                        let dec = |o: Option<&Option<(Vec<u8>, u64)>>| o.and_then(|x| x.as_ref())
                            .and_then(|(b, _)| crate::pools::UniswapV4Pool::decode_quote_output(b));
                        let (Some(o01), Some(o10)) = (dec(outs.get(i * 2)), dec(outs.get(i * 2 + 1))) else { continue };
                        let r01 = crate::pool::u256_to_f64(o01) / crate::pool::u256_to_f64(*a0) * 10.0f64.powi(dec0 - dec1);
                        let r10 = crate::pool::u256_to_f64(o10) / crate::pool::u256_to_f64(*a1) * 10.0f64.powi(dec1 - dec0);
                        if r01.is_finite() && r01 > 0.0 && r10.is_finite() && r10 > 0.0 {
                            spot_overrides.insert(*id, (r01, r10));
                        }
                    }
                    tracing::info!("revm V4-hook spot overrides applied: {}", spot_overrides.len());
                }
            }

        // Custom-math hooked V4 pools (admitted via V4_INCLUDE_HOOKED) are only
        // trustworthy WITH a revm spot override — their closed-form rate is
        // invalid. Drop any without one: that recovers the hooks revm could quote
        // (category A) and cleanly excludes the ones whose hook reverts the quote
        // (category B), since a reverting quote yields no override. With no revm
        // validator, none get overrides ⇒ all such pools are dropped (safe).
        let before_hooked = pools.len();
        pools.retain(|p| match p {
            AnyPool::UniswapV4(v4) if v4.has_custom_swap_math() => spot_overrides.contains_key(&v4.id),
            _ => true,
        });
        let dropped_hooked = before_hooked - pools.len();
        if dropped_hooked > 0 {
            tracing::info!(
                "dropped {} custom-math V4 pool(s) without a revm spot override (kept {} revm-quoted)",
                dropped_hooked, spot_overrides.len()
            );
        }

        // Gas-cost denomination for the NET gates below. Gas is paid in the
        // chain's native token, but cycle gross is denominated in the profit
        // token; the gates subtract one from the other, so the gas cost must
        // be converted into profit-token wei first. With the default profit
        // token (= the wrapped native) the factor is exactly 1; with a
        // PROFIT_TOKEN override (e.g. USDC) it comes from the deepest
        // discovered pool path. No path ⇒ keep the legacy 1:1 subtraction
        // and warn, instead of silently mispricing gas.
        let chain_config = crate::constants::get_config(chain);
        let profit_addr = profit_token.as_evm().ok();
        let profit_decimals: u32 = profit_addr.and_then(|pa| {
            pools.iter().find_map(|p| {
                let m = p.metadata();
                m.tokens.iter().position(|t| *t == pa)
                    .map(|idx| if idx == 0 { m.token0_decimals } else { m.token1_decimals })
            })
        }).unwrap_or(18) as u32;
        let gas_factor: f64 = match profit_addr {
            Some(pa) if pa == chain_config.weth => 1.0,
            Some(pa) => match gas_to_profit_factor(&pools, &spot_overrides, pa, chain_config.weth, chain_config.usdc, profit_decimals) {
                Some(f) => {
                    tracing::info!(
                        "gas gate: converting native gas cost into profit-token wei at factor {:.6e} (profit token {} is not the wrapped native)",
                        f, pa
                    );
                    f
                }
                None => {
                    tracing::warn!(
                        "gas gate: no pool path from the gas token to profit token {} — falling back to the legacy 1:1 assumption (net figures assume profit ≈ gas token)",
                        pa
                    );
                    1.0
                }
            },
            None => 1.0,
        };
        // USD price of one human profit token, for the analytic log line:
        // PROFIT_TOKEN_USD env wins, else pool-derived, else the run-mode
        // convention ($1 for ≤8-dec stable bases / $3000 for 18-dec
        // ETH-like bases).
        let profit_usd: f64 = std::env::var("PROFIT_TOKEN_USD").ok()
            .and_then(|s| s.parse::<f64>().ok())
            .or_else(|| profit_addr.and_then(|pa| token_price_in_usdc(&pools, &spot_overrides, pa, chain_config.weth, chain_config.usdc)))
            .unwrap_or(if profit_decimals <= 8 { 1.0 } else { 3000.0 });

        let sol = crate::loop_solver::LoopSolver::new(
            &pools, profit_token, crate::loop_solver::LoopSolverConfig::from_env(),
        ).with_additional_profit_tokens(extra_profit_tokens())
         .with_spot_overrides(spot_overrides).solve();
        tracing::info!("loop solver produced {} candidate cycles", sol.cycles.len());

        // pool_info (DexType + fee per pool) — needed by the router-validation
        // encoder and reused in the RouteReport below.
        let pool_info: HashMap<Address, (DexType, u32)> = pools.iter().map(|p| {
            let meta = p.metadata();
            let fee = if let AnyPool::UniswapV3(v3) = p { v3.fee_ppm } else { 0 };
            (meta.id, (meta.dex_type, fee))
        }).collect();

        // Fastest path: validate ALL candidates in-process via local revm (exact
        // contract math, one local execution per cycle, zero per-call RPC).
        if let Some(validator) = &self.revm_validator {
            let ctx = crate::executor::ExecContext::from_pools(&pools, chain);
            let block = match phase_block {
                Some(b) => b,
                None => provider.get_block_number().await.unwrap_or(0),
            };

            // SIZE SEARCH (B): probe each cycle across a GEOMETRIC sweep of input
            // sizes so the *absolute* net profit is measured at the real optimal
            // size, not the solver's tiny fixed seed (the in-memory quote misprices
            // thin pools, so the optimum is usually far above the seed). Doublings
            // bracket the peak and revm picks it; over-sized probes (flash-take >
            // pool depth → revert) self-prune. A cycle with a V4 leg gets a
            // downward ladder instead (see `cycle_probe_sizes`).
            //
            // The grid is COARSE by default (step 2 = 4× spacing) and capped, because
            // each large probe crosses many V3 ticks → a burst of lazy RPC fetches on
            // the COLD first tick (warm ticks re-use the cache, so they're cheap). A
            // 4× grid still lands near the flat profit peak. Tune with env:
            //   SIZE_SWEEP_MAX_SHIFT (default 16 ≈ seed×65k ≈ 500 WETH upper bound)
            //   SIZE_SWEEP_MIN_SHIFT (default -6) / SIZE_SWEEP_STEP (default 2).
            let max_shift: i32 = std::env::var("SIZE_SWEEP_MAX_SHIFT").ok()
                .and_then(|s| s.parse().ok()).unwrap_or(16);
            let min_shift: i32 = std::env::var("SIZE_SWEEP_MIN_SHIFT").ok()
                .and_then(|s| s.parse().ok()).unwrap_or(-6);
            let step: i32 = std::env::var("SIZE_SWEEP_STEP").ok()
                .and_then(|s| s.parse().ok()).filter(|&s| s >= 1).unwrap_or(2);
            // INCREMENTAL VALIDATION (result cache): a cycle whose leg
            // pools' on-chain state has not changed since its last revm
            // validation returns the identical gross per probe size, so
            // re-running its 5-12 sized calls is pure waste (the bulk of
            // warm CONFIRM time). Entries are evicted by dependency
            // intersection with this round's changed set (WS/poll logs);
            // a full refresh (`changed = None`) clears everything.
            // Cacheable only when every leg's state changes are visible
            // to the log stream: V2/V3 (Sync/Swap), V4 unhooked
            // (PoolManager Swap by PoolId), or a dirty-tracked venue
            // (any log from the pool address; see is_dirty_tracked).
            // Balancer/Fluid/PancakeInfinity (singleton managers) and
            // Linear/Aave/Sky (rate can accrue without a pool log) legs
            // always revalidate. CONFIRM_RESULT_CACHE=0 disables;
            // CONFIRM_RESULT_CACHE_TTL_SECS (default 300) bounds entry
            // age as a safety net.
            let confirm_t0 = Instant::now();
            let result_cache_on = std::env::var("CONFIRM_RESULT_CACHE")
                .map(|v| v != "0").unwrap_or(true);
            let result_cache_ttl = Duration::from_secs(
                std::env::var("CONFIRM_RESULT_CACHE_TTL_SECS").ok()
                    .and_then(|v| v.parse().ok()).unwrap_or(300),
            );
            let pool_by_id: HashMap<Address, &AnyPool> =
                pools.iter().map(|p| (p.metadata().id, p)).collect();
            // Per-cycle cache key + dependencies (None = not cacheable).
            let cycle_cache: Vec<Option<(CycleCacheKey, HashSet<Address>, HashSet<B256>)>> =
                sol.cycles.iter().map(|c| {
                    if !result_cache_on || c.is_empty() { return None; }
                    let pa = profit_token.as_evm().ok()?;
                    let mut legs = Vec::with_capacity(c.len());
                    let mut deps_accounts = HashSet::new();
                    let mut deps_v4 = HashSet::new();
                    for l in c {
                        let pool = pool_by_id.get(&l.pool_id)?;
                        let meta = pool.metadata();
                        match meta.dex_type {
                            DexType::UniswapV2 | DexType::UniswapV3 => {}
                            d if is_dirty_tracked(d) => {}
                            DexType::UniswapV4 => {
                                if let AnyPool::UniswapV4(v4) = pool {
                                    if v4.hooks != Address::ZERO { return None; }
                                    deps_v4.insert(v4.pool_id);
                                } else { return None; }
                            }
                            _ => return None,
                        }
                        deps_accounts.insert(l.pool_id);
                        for t in meta.tokens {
                            if !t.is_zero() { deps_accounts.insert(t); }
                        }
                        legs.push((l.pool_id, l.token_in.as_evm().ok()?, l.token_out.as_evm().ok()?));
                    }
                    Some(((pa, self.revm_dragon, c[0].amount_in, legs), deps_accounts, deps_v4))
                }).collect();
            // Evict dirty entries, then partition cycles into hits/misses.
            let mut dirty_evicted = 0usize;
            let mut cached_sized: HashMap<usize, Vec<Option<(U256, u64)>>> = HashMap::new();
            if result_cache_on {
                let mut cache = self.confirm_result_cache.lock().unwrap();
                match changed {
                    None => { dirty_evicted = cache.len(); cache.clear(); }
                    Some(inv) => {
                        let before = cache.len();
                        if inv.v4_pool_managers.is_empty() {
                            cache.retain(|_, e| {
                                e.deps_accounts.is_disjoint(&inv.accounts)
                                    && e.deps_v4_pools.is_disjoint(&inv.v4_pools)
                            });
                        } else {
                            // Whole-PM eviction: any V4-dependent entry is dirty.
                            cache.retain(|_, e| {
                                e.deps_v4_pools.is_empty()
                                    && e.deps_accounts.is_disjoint(&inv.accounts)
                            });
                        }
                        dirty_evicted = before - cache.len();
                    }
                }
                for (ci, cc) in cycle_cache.iter().enumerate() {
                    let Some((key, _, _)) = cc else { continue };
                    if let Some(e) = cache.get(key) {
                        if e.validated_at.elapsed() < result_cache_ttl
                            && cache_entry_servable(&e.sized)
                        {
                            cached_sized.insert(ci, e.sized.clone());
                        }
                    }
                }
            }
            let mut variants: Vec<Vec<TradeInstruction>> = Vec::new();
            let mut variant_cycle: Vec<usize> = Vec::new(); // variant idx → cycle idx
            let mut cycle_sizes: HashMap<usize, Vec<U256>> = HashMap::new();
            for (ci, c) in sol.cycles.iter().enumerate() {
                if c.is_empty() || c[0].amount_in.is_zero() { continue; }
                let has_v4 = c.iter().any(|l| matches!(pool_info.get(&l.pool_id), Some((DexType::UniswapV4, _))));
                let base = c[0].amount_in;
                let sizes = cycle_probe_sizes(base, has_v4, min_shift, max_shift, step);
                // A hit is only valid for the identical probe ladder
                // (env sweep changes between rounds would change sizes).
                if let Some(sized) = cached_sized.get(&ci) {
                    if sized.len() != sizes.len() {
                        cached_sized.remove(&ci);
                    }
                }
                cycle_sizes.insert(ci, sizes.clone());
                if cached_sized.contains_key(&ci) { continue; }
                for s in sizes {
                    let mut v = c.clone();
                    v[0].amount_in = s;
                    variants.push(v);
                    variant_cycle.push(ci);
                }
            }
            let calldatas: Vec<Vec<u8>> = if self.revm_dragon {
                let cds: Vec<Vec<u8>> = variants.iter()
                    .map(|v| crate::executor::encode_dragon_cycle_calldata(
                        v, &pools, chain, profit_token, 4_000_000_000)
                        .unwrap_or_default())
                    .collect();
                // Empty calldata = encode failed (unsupported leg kind etc.);
                // it reverts instantly in revm and would silently inflate
                // the not-executed count, so surface it.
                let empty = cds.iter().filter(|c| c.is_empty()).count();
                if empty > 0 {
                    tracing::warn!(
                        "dragon encode failed for {empty}/{} sized calls (empty calldata)",
                        cds.len()
                    );
                }
                cds
            } else {
                variants.iter()
                    .map(|v| ctx.encode_cycle_calldata(v, &pool_info, 4_000_000_000, profit_token, U256::ZERO))
                    .collect()
            };
            if std::env::var("DEBUG_CYCLES").is_ok() {
                for (vi, v) in variants.iter().enumerate() {
                    let legs: Vec<String> = v.iter().map(|l| format!(
                        "{:?} {:?}->{:?} amt_in={}",
                        pool_info.get(&l.pool_id).map(|(d, _)| *d),
                        l.token_in, l.token_out, l.amount_in
                    )).collect();
                    tracing::info!("DEBUG_CYCLES variant {vi} cycle {} legs: {}", variant_cycle[vi], legs.join(" | "));
                }
            }
            // `changed` (from the log poll/WS) is the exact set to evict; `None` ⇒
            // full re-warm. If the V4-spot pass above already evicted this tick,
            // pass an empty set so we don't drop freshly-warmed pools again.
            let empty_inv = crate::revm_sim::CacheInvalidation::default();
            let evict: Option<&crate::revm_sim::CacheInvalidation> =
                if evict_done { Some(&empty_inv) } else { changed };
            let results = if self.revm_dragon {
                let amounts: Vec<[u8; 32]> = variants.iter()
                    .map(|v| v[0].amount_in.to_be_bytes::<32>()).collect();
                match profit_token.as_evm() {
                    Ok(pt) => validator.lock().await
                        .validate_dragon(block, evict, &calldatas, pt, &amounts)
                        .await
                        .unwrap_or_else(|e| {
                            // Never swallow this silently: an Err here reads
                            // as "0/N executed, gross/net 0", which looks
                            // exactly like a real measured zero.
                            tracing::warn!("revm dragon validation failed: {e}");
                            Vec::new()
                        }),
                    Err(_) => Vec::new(),
                }
            } else {
                validator.lock().await.validate(block, evict, &calldatas)
                    .await
                    .unwrap_or_else(|e| {
                        tracing::warn!("revm validation failed: {e}");
                        Vec::new()
                    })
            };

            // NET-of-gas gate (absolute wei) + per-cycle best-size selection.
            // The native-wei gas cost is converted into profit-token wei via
            // `gas_factor` (exactly 1 when the profit token is the wrapped
            // native; pool-derived otherwise). Set MIN_PROFIT_WEI to require
            // a margin above break-even.
            let gas_price = provider.get_gas_price().await.unwrap_or(1_000_000_000);
            let min_net = std::env::var("MIN_PROFIT_WEI").ok()
                .and_then(|s| s.parse::<u128>().ok()).map(U256::from).unwrap_or(U256::ZERO);
            // revm's gas_used under-counts real execution (intrinsic 21k + calldata +
            // access-list warming aren't all reflected), so a cycle that's "net
            // positive" here can revert against the submit path's estimateGas-based
            // minProfit guard. Inflate revm gas by REVM_GAS_BUFFER_PCT (default 25%)
            // to keep this detection gate aligned with on-chain reality.
            let gas_buf_pct: u128 = std::env::var("REVM_GAS_BUFFER_PCT").ok()
                .and_then(|s| s.parse().ok()).unwrap_or(25);
            let mut executed = 0usize; // sized calls that returned (didn't revert)
            let mut gross_positive = 0usize;
            // Fresh results grouped per cycle as (gross, gas_used) per
            // probe size — the exact shape the result cache stores, so
            // fresh and cached cycles flow through one net gate below.
            let mut fresh_sized: HashMap<usize, Vec<Option<(U256, u64)>>> = HashMap::new();
            let mut ladder_pos: HashMap<usize, usize> = HashMap::new();
            for (vi, res) in results.iter().enumerate() {
                let ci = variant_cycle[vi];
                let n_sizes = cycle_sizes.get(&ci).map(|v| v.len()).unwrap_or(0);
                let entry = fresh_sized.entry(ci).or_insert_with(|| vec![None; n_sizes]);
                // Position of this variant within its cycle's ladder:
                // variants were pushed cycle-by-cycle in ladder order.
                let pos = {
                    let e = ladder_pos.entry(ci).or_insert(0);
                    let p = *e; *e += 1; p
                };
                if let Some((bytes, gas)) = res {
                    executed += 1;
                    let ret = U256::from_be_slice(&bytes[..]);
                    // Dragon prefunded returns input+profit; Router returns profit.
                    let gross = if self.revm_dragon {
                        ret.saturating_sub(variants[vi][0].amount_in)
                    } else { ret };
                    if pos < entry.len() {
                        entry[pos] = Some((gross, *gas));
                    }
                }
            }
            // Store fresh outcomes (all-revert included: skipping known
            // phantoms is most of the win) for cacheable cycles.
            if result_cache_on {
                let mut cache = self.confirm_result_cache.lock().unwrap();
                if cache.len() > 8192 { cache.clear(); }
                for (ci, sized) in &fresh_sized {
                    if let Some(Some((key, deps_accounts, deps_v4))) = cycle_cache.get(*ci) {
                        cache.insert(key.clone(), CachedCycleValidation {
                            deps_accounts: deps_accounts.clone(),
                            deps_v4_pools: deps_v4.clone(),
                            sized: sized.clone(),
                            validated_at: Instant::now(),
                        });
                    }
                }
            }
            let revalidated = fresh_sized.len();
            // Net gate over fresh + cached alike; net is re-derived from
            // the current gas price, so a cached gross never carries a
            // stale gas deduction.
            let mut best: HashMap<usize, (U256, Vec<TradeInstruction>)> = HashMap::new();
            // DEBUG_GROSS=1: track the largest validated gross and the gas
            // cost at that size, so a net=0 round still reports how far
            // the best distortion sits below gas (distortion/gas ratio).
            let mut max_gross = U256::ZERO;
            let mut max_gross_gas_cost = U256::ZERO;
            for (ci, sized) in fresh_sized.iter().chain(cached_sized.iter()) {
                let Some(sizes) = cycle_sizes.get(ci) else { continue };
                for (pos, item) in sized.iter().enumerate() {
                    let Some((gross, gas)) = item else { continue };
                    if *gross > U256::ZERO { gross_positive += 1; }
                    let gas_adj = (*gas as u128).saturating_mul(100 + gas_buf_pct) / 100;
                    let gas_cost_native = U256::from(gas_adj).saturating_mul(U256::from(gas_price));
                    let gas_cost = scale_wei_by_factor(gas_cost_native, gas_factor);
                    if *gross > max_gross {
                        max_gross = *gross;
                        max_gross_gas_cost = gas_cost;
                    }
                    if *gross <= gas_cost { continue; }
                    let net = *gross - gas_cost;
                    match best.get(ci) {
                        Some((bn, _)) if *bn >= net => {}
                        _ => {
                            let mut v = sol.cycles[*ci].clone();
                            if let (Some(l0), Some(sz)) = (v.first_mut(), sizes.get(pos)) {
                                l0.amount_in = *sz;
                            }
                            best.insert(*ci, (net, v));
                        }
                    }
                }
            }
            tracing::info!(
                "confirm result cache: candidates={} cacheable={} hits={} revalidated={} dirty_evicted={} sized_calls={} elapsed={:?}",
                sol.cycles.len(), cycle_cache.iter().filter(|c| c.is_some()).count(),
                cached_sized.len(), revalidated, dirty_evicted,
                variants.len(), confirm_t0.elapsed()
            );
            // RANK (A): keep cycles whose best size clears min_net, each carried at
            // its optimal size, sorted by ABSOLUTE net profit descending (the cycle
            // that actually makes the most money first — not the highest rate).
            let mut scored: Vec<(U256, Vec<TradeInstruction>)> = best.into_iter()
                .filter(|(_, (net, _))| *net > min_net)
                .map(|(_, (net, v))| (net, v))
                .collect();
            scored.sort_by_key(|a| std::cmp::Reverse(a.0));
            let estimated_net_profit = scored.iter()
                .fold(U256::ZERO, |acc, (n, _)| acc.saturating_add(*n));
            let best_net = scored.first().map(|(n, _)| *n).unwrap_or(U256::ZERO);
            let final_cycles: Vec<Vec<TradeInstruction>> = scored.into_iter().map(|(_, c)| c).collect();

            tracing::info!(
                "on-chain validated {} net-profitable cycles (revm size-search, local; {}/{} sized calls executed, {} gross>0, best_net={} wei, gas_price={} gwei)",
                final_cycles.len(), executed, variants.len(), gross_positive, best_net, gas_price / 1_000_000_000
            );
            if std::env::var("DEBUG_GROSS").is_ok() {
                tracing::info!(
                    "DEBUG_GROSS max_gross={} wei gas_cost_at_max={} wei gas_price_wei={}",
                    max_gross, max_gross_gas_cost, gas_price
                );
            }
            if final_cycles.is_empty() {
                return Err(ArlandaError::NoArbitrageFound);
            }
            return Ok(RouteReport {
                instructions: final_cycles,
                raw_mpo_instructions: sol.raw_instructions,
                profit_token,
                estimated_net_profit,
                best_net_profit: best_net,
                pool_info,
                pools,
            });
        }

        // Validate every candidate cycle on-chain concurrently. With a configured
        // router, each candidate is one whole-cycle eth_call to router.multicall
        // per probed size (real execution path, ~legs× fewer round-trips);
        // otherwise fall back to per-leg quotes.
        let router_opt = self.validation_router;
        let ctx = router_opt.map(|_| crate::executor::ExecContext::from_pools(&pools, chain));
        let ctx_ref = ctx.as_ref();
        let pi_ref = &pool_info;
        let pools_ref = &pools;
        let debug_cycles = std::env::var("DEBUG_CYCLES").is_ok();

        // NET-of-gas screen (router-free): a cycle's gross profit must clear the
        // estimated L2 execution-gas cost. `gas_price` is the chain's wei/gas
        // and the resulting native-wei cost is converted into profit-token wei
        // via `gas_factor`; `MIN_PROFIT_WEI` requires a margin above break-even. NOTE: this excludes
        // the OP-stack L1 data fee — a cleared cycle is a net-positive *candidate*.
        // Set `NET_GAS_SCREEN=0` to revert to the gross-only gate.
        let gas_price = U256::from(provider.get_gas_price().await.unwrap_or(0));
        let net_screen = std::env::var("NET_GAS_SCREEN").map(|v| v != "0").unwrap_or(true);
        let min_net = std::env::var("MIN_PROFIT_WEI").ok()
            .and_then(|s| s.parse::<u128>().ok()).map(U256::from).unwrap_or(U256::ZERO);
        let mut gross_positive = 0usize;

        let mut final_cycles: Vec<Vec<TradeInstruction>> = Vec::new();
        let mut estimated_net_profit = U256::ZERO;
        let mut best_net_profit = U256::ZERO;
        // Predicted max profit at the closed-form optimum, across all candidates
        // (pure CPU, no RPC) — the analytic upper bound.
        let best_analytic_profit = sol.cycles.iter()
            .filter_map(|c| tx_decomposer::analytic_optimal_input(c, pools_ref).map(|(_, p)| p))
            .fold(0.0f64, f64::max);

        // Validation strategy:
        //  - with a router: one whole-cycle eth_call per cycle (real exec path).
        //  - else (default): per-cycle analytic-seeded probe ladder, cycles run
        //    concurrently in chunks. The analytic x* seed keeps the ladder near
        //    the optimum so few probes are needed.
        //  - `VALIDATE_BATCH=1`: experimental Multicall3 hop-layer batch. NOTE: it
        //    does NOT beat the per-cycle path here — each aggregate3 of N V3/V4
        //    Quoter sims is a heavy eth_call (node-compute bound, not round-trip
        //    bound), so batching bundles round-trips but not the server work, and
        //    the node's eth_call gas cap limits batch size. True sub-block-time
        //    validation needs LOCAL revm simulation (no per-call RPC), not this.
        let use_batch = std::env::var("VALIDATE_BATCH").map(|v| v == "1").unwrap_or(false);
        let validate_chunk: usize = std::env::var("VALIDATE_CHUNK").ok().and_then(|v| v.parse().ok()).filter(|&n| n > 0).unwrap_or(8);
        let results: Vec<Option<(U256, U256, Vec<TradeInstruction>)>> = match (router_opt, ctx_ref) {
            (Some(router), Some(ctx)) => {
                let mut acc = Vec::with_capacity(sol.cycles.len());
                for chunk in sol.cycles.chunks(validate_chunk) {
                    let part = futures::future::join_all(chunk.iter().map(|cycle| {
                        crate::executor::optimize_cycle_via_router(cycle, pi_ref, ctx, router, profit_token, provider)
                    })).await;
                    acc.extend(part);
                }
                acc
            }
            _ if use_batch => tx_decomposer::optimize_cycles_batched(&sol.cycles, pools_ref, provider).await,
            _ => {
                let mut acc = Vec::with_capacity(sol.cycles.len());
                for chunk in sol.cycles.chunks(validate_chunk) {
                    let part = futures::future::join_all(chunk.iter().map(|cycle| {
                        let seed = tx_decomposer::analytic_optimal_input(cycle, pools_ref)
                            .map(|(x, _)| x).unwrap_or(cycle[0].amount_in);
                        tx_decomposer::optimize_cycle_size_onchain(seed, cycle, pools_ref, provider)
                    })).await;
                    acc.extend(part);
                }
                acc
            }
        };

        for (ci, res) in results.into_iter().enumerate() {
            if let Some((best_in, best_out, legs)) = res {
                if debug_cycles {
                    let path: Vec<String> = sol.cycles[ci].iter()
                        .map(|l| format!("{:?}", l.pool_id)[..10].to_string()).collect();
                    tracing::info!("cand path={:?} -> in={} out={}", path, best_in, best_out);
                }
                let gross = best_out.saturating_sub(best_in);
                gross_positive += 1;
                let gas_cost = if net_screen {
                    let native = U256::from(tx_decomposer::estimate_cycle_gas(&legs, pi_ref)).saturating_mul(gas_price);
                    scale_wei_by_factor(native, gas_factor)
                } else {
                    U256::ZERO
                };
                let net = gross.saturating_sub(gas_cost);
                if net_screen && net <= min_net {
                    if debug_cycles {
                        tracing::info!("  net-screen drop: gross={} gas_cost={} net={}", gross, gas_cost, net);
                    }
                    continue;
                }
                estimated_net_profit = estimated_net_profit.saturating_add(net);
                if net > best_net_profit { best_net_profit = net; }
                final_cycles.push(legs);
            }
        }
        tracing::info!(
            "on-chain validated {} net-profitable cycles ({} gross>0, gas_price={} wei/gas, net_screen={}), est_net={} wei, best_net={} wei; best ANALYTIC optimal-size profit across candidates = {:.0} wei (~${:.4})",
            final_cycles.len(), gross_positive, gas_price, net_screen, estimated_net_profit, best_net_profit,
            best_analytic_profit, best_analytic_profit / 10f64.powi(profit_decimals as i32) * profit_usd
        );
        if final_cycles.is_empty() {
            return Err(ArlandaError::NoArbitrageFound);
        }

        Ok(RouteReport {
            instructions: final_cycles,
            raw_mpo_instructions: sol.raw_instructions,
            profit_token,
            estimated_net_profit,
            best_net_profit,
            pool_info,
            pools,
        })
    }
}

// ---------------------------------------------------------------------------
// Background route updater
// ---------------------------------------------------------------------------

/// Cached snapshot of the latest route plus the time it was computed at.
#[derive(Debug, Clone)]
pub struct CachedRoute {
    pub report: RouteReport,
    pub computed_at: Instant,
    pub generation: u64,
}

/// Periodically recomputes `find_best_route` in a background task and
/// exposes the latest snapshot for immediate consumption.
///
/// Typical use: HFT-style bot that wants to consult "what's the best arb right
/// now?" cheaply, with the heavy work (pool refresh, solver, decomposer,
/// V3 Quoter filtering) happening off the critical path.
///
/// The background task aborts when this struct is dropped.
pub struct BackgroundRouteFinder {
    cache: Arc<RwLock<Option<CachedRoute>>>,
    task: tokio::task::JoinHandle<()>,
    generation: Arc<std::sync::atomic::AtomicU64>,
}

impl BackgroundRouteFinder {
    /// Spawn the background refresh loop. `interval` is the *minimum* delay
    /// between attempts — if a refresh takes longer, the next one starts
    /// immediately after.
    pub fn new<P>(
        engine: Engine<P>,
        chain: Chain,
        profit_token: TokenId,
        interval: Duration,
    ) -> Self
    where
        P: Provider + Clone + 'static,
    {
        let cache: Arc<RwLock<Option<CachedRoute>>> = Arc::new(RwLock::new(None));
        let cache_writer = cache.clone();
        let generation = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let gen_writer = generation.clone();

        let task = tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            // Don't burst-fire at startup if the first refresh outlasts the interval.
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                ticker.tick().await;
                let started = Instant::now();
                match engine.find_best_route_async(chain, profit_token).await {
                    Ok(report) => {
                        let g = gen_writer.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                        let snapshot = CachedRoute {
                            report,
                            computed_at: started,
                            generation: g,
                        };
                        *cache_writer.write().await = Some(snapshot);
                        tracing::info!(
                            "background route updater: snapshot #{} ready in {:?}",
                            g, started.elapsed()
                        );
                    }
                    Err(e) => {
                        tracing::warn!(
                            "background route updater: refresh failed after {:?}: {}",
                            started.elapsed(), e
                        );
                    }
                }
            }
        });

        Self { cache, task, generation }
    }

    /// Read the latest snapshot. Returns `None` until the first refresh
    /// completes. The read is non-blocking (RwLock read), so safe to call
    /// from a hot loop.
    pub async fn latest(&self) -> Option<CachedRoute> {
        self.cache.read().await.clone()
    }

    /// Total number of successful refreshes since startup.
    pub fn generation(&self) -> u64 {
        self.generation.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Block (synchronously) until the first snapshot lands. Useful at
    /// startup before entering the hot loop.
    pub async fn wait_for_first(&self, timeout: Duration) -> Option<CachedRoute> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Some(snap) = self.latest().await {
                return Some(snap);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        None
    }
}

impl Drop for BackgroundRouteFinder {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::get_logs::{is_get_logs_cap_error, parse_get_logs_cap};
    use alloy::providers::ProviderBuilder;

    #[test]
    fn analytic_net_of_gas_deducts_execution_gas() {
        // 500k gas x 1 gwei = 5e14 wei; gross 4e14 => net negative.
        let (net, cost) = analytic_net_of_gas(4e14, 500_000, 1_000_000_000, 1.0);
        assert_eq!(cost, 5e14);
        assert_eq!(net, -1e14);
        // USDC profit token: factor converts native wei to USDC wei.
        let (net, cost) = analytic_net_of_gas(1e6, 500_000, 1_000_000_000, 3e-9);
        assert!((cost - 1.5e6).abs() < 1.0);
        assert!(net < 0.0);
        // Gas screen off (price 0): net == gross.
        assert_eq!(analytic_net_of_gas(123.0, 500_000, 0, 1.0), (123.0, 0.0));
    }

    #[tokio::test]
    async fn test_engine_init() {
        let provider = ProviderBuilder::new().connect_http("http://localhost:8545".parse().unwrap());
        let _engine = Engine::new(provider);
    }

    #[test]
    fn cycle_probe_sizes_v4_downward_ladder() {
        let base = U256::from(8_192_000_000_000_000u64); // solver seed
        // V4: seed/65,536 .. seed, 16x spacing — thin CL pools peak far
        // below the seed, so the ladder must reach tiny sizes.
        assert_eq!(
            cycle_probe_sizes(base, true, -6, 16, 2),
            vec![base >> 16, base >> 12, base >> 8, base >> 4, base]
        );
        // Non-V4: env sweep unchanged.
        assert_eq!(
            cycle_probe_sizes(base, false, -2, 2, 2),
            vec![base >> 2, base, base << 2]
        );
        // Tiny base: zero sizes dropped, never empty.
        assert_eq!(cycle_probe_sizes(U256::from(3u64), true, -6, 16, 2), vec![U256::from(3u64)]);
    }

    #[test]
    fn chain_kind_classifies() {
        assert_eq!(Chain::Ethereum.kind(), ChainKind::Evm);
        assert_eq!(Chain::Zksync.kind(), ChainKind::Evm);
        assert_eq!(Chain::Osmosis.kind(), ChainKind::Cosmos);
    }

    use crate::pools::{UniswapV3Pool, UniswapV4Pool};
    use alloy::primitives::{Address, B256, U256};

    fn v4(liquidity: u128) -> AnyPool {
        AnyPool::UniswapV4(UniswapV4Pool::new(
            Chain::Unichain,
            B256::repeat_byte(0x11),
            Address::repeat_byte(1),
            Address::repeat_byte(2),
            18, 6,
            U256::from(1u64) << 96, // sqrtPriceX96 ~ price 1.0
            liquidity,
            0, 3000, 60, Address::ZERO,
        ))
    }

    fn v3(liquidity: u128) -> AnyPool {
        AnyPool::UniswapV3(UniswapV3Pool::new(
            Chain::Unichain,
            Address::repeat_byte(3),
            Address::repeat_byte(1),
            Address::repeat_byte(2),
            18, 6,
            U256::ZERO, liquidity, 0, 3000,
        ))
    }

    #[test]
    fn test_cl_liquidity_floor_drops_dust_v4() {
        // Real observed dust pool on Unichain: in-range L = 3.38e9, which reverts
        // `NotEnoughLiquidity` at quote time. The V3 floor is 1e12.
        let dust = v4(3_383_749_980u128);
        let deep = v4(2_000_000_000_000u128);
        assert!(!passes_cl_liquidity_floor(&dust, 1_000_000_000_000, 1_000_000_000_000),
            "dust V4 (L=3.38e9) must be dropped by the 1e12 floor");
        assert!(passes_cl_liquidity_floor(&deep, 1_000_000_000_000, 1_000_000_000_000),
            "deep V4 (L=2e12) must survive");
        // Regression guard for the old `v4.liquidity > 0` bug: a 1-wei-liquidity
        // pool must NOT pass once a real floor is applied.
        assert!(!passes_cl_liquidity_floor(&v4(1), 1_000_000_000_000, 1_000_000_000_000));
        // V4 floor is independently tunable: a 0 V4 floor keeps everything > 0.
        assert!(passes_cl_liquidity_floor(&dust, 1_000_000_000_000, 0));
    }

    #[test]
    fn test_cl_liquidity_floor_v3_unchanged() {
        assert!(passes_cl_liquidity_floor(&v3(2_000_000_000_000), 1_000_000_000_000, 1_000_000_000_000));
        assert!(!passes_cl_liquidity_floor(&v3(500), 1_000_000_000_000, 1_000_000_000_000));
    }

    #[test]
    fn test_v2_liquidity_floor_drops_dust() {
        use crate::pools::UniswapV2Pool;
        let v2 = |r0: u128, r1: u128| {
            AnyPool::UniswapV2(UniswapV2Pool::new(
                Chain::Ethereum,
                Address::repeat_byte(9),
                Address::repeat_byte(1),
                Address::repeat_byte(2),
                18, 6,
                U256::from(r0), U256::from(r1),
            ))
        };
        let floor = 1_000_000_000_000u128; // 1e12, same as CL default
        // Dust: 0.001 WETH (1e15) / 3 USDC (3e6) -> sqrt(r0*r1) ~= 5.5e10.
        assert!(!passes_liquidity_floor(&v2(1_000_000_000_000_000, 3_000_000), floor, floor, floor));
        // Deep: 1,000 WETH (1e21) / 3M USDC (3e12) -> sqrt ~= 5.5e16.
        assert!(passes_liquidity_floor(
            &v2(1_000_000_000_000_000_000_000, 3_000_000_000_000), floor, floor, floor));
        // Empty pool never passes a nonzero floor; 0 disables the V2 leg.
        assert!(!passes_liquidity_floor(&v2(0, 3_000_000), floor, floor, floor));
        assert!(passes_liquidity_floor(&v2(1, 1), floor, floor, 0));
        // Legacy CL-only predicate leaves V2 untouched.
        assert!(passes_cl_liquidity_floor(&v2(1, 1), floor, floor));
    }

    fn v4_with_id(pool_id: B256, liquidity: u128) -> AnyPool {
        AnyPool::UniswapV4(UniswapV4Pool::new(
            Chain::Unichain, pool_id,
            Address::repeat_byte(1), Address::repeat_byte(2),
            18, 6,
            U256::from(1u64) << 96, liquidity, 0, 3000, 60, Address::ZERO,
        ))
    }

    /// A V4 `Swap` emitted by the PoolManager (keyed by indexed PoolId) must
    /// refresh the matching pool's sqrtPrice/liquidity/tick — the path that was
    /// previously missing (V4 pools never got incremental log refresh).
    #[test]
    fn test_v4_poolmanager_swap_refreshes_pool() {
        use alloy::primitives::aliases::{I24, U24, U160};
        use alloy::sol_types::SolEvent;

        let pool_id = B256::repeat_byte(0xAB);
        let pm = Address::repeat_byte(0x44);
        let mut pools = vec![v4_with_id(pool_id, 1)];
        let idx: HashMap<Address, usize> = HashMap::new();
        let mut v4_idx: HashMap<B256, usize> = HashMap::new();
        v4_idx.insert(pool_id, 0);

        let new_sqrt = U160::from(123_456_789u64);
        let ev = v4_events::Swap {
            id: pool_id,
            sender: Address::ZERO,
            amount0: -5i128,
            amount1: 7i128,
            sqrtPriceX96: new_sqrt,
            liquidity: 999_000_000_000u128,
            tick: I24::try_from(42i32).unwrap(),
            fee: U24::from(3000u32),
        };
        let log = alloy::rpc::types::Log {
            inner: alloy::primitives::Log { address: pm, data: ev.encode_log_data() },
            block_hash: None, block_number: Some(100), block_timestamp: None,
            transaction_hash: None, transaction_index: None, log_index: None, removed: false,
        };

        let changed = apply_log_to_pools(&mut pools, &idx, &v4_idx, pm, &log, true)
            .expect("V4 swap must produce an invalidation");
        // The invalidation must carry a scoped V4 change for the PoolManager
        // + both token accounts — NOT the synthesized pool id (not an
        // account; evicting it was the old bug that left PM slots stale),
        // and NOT a whole-PM eviction (slot attribution scopes it).
        assert!(changed.v4_pool_managers.is_empty());
        assert_eq!(changed.v4_changes.len(), 1);
        assert_eq!(changed.v4_changes[0].pool_manager, pm);
        assert!(changed.v4_pools.contains(&pool_id));
        assert!(changed.accounts.contains(&Address::repeat_byte(1)));
        assert!(changed.accounts.contains(&Address::repeat_byte(2)));
        assert!(!changed.accounts.contains(&pools[0].metadata().id));
        if let AnyPool::UniswapV4(v4) = &pools[0] {
            assert_eq!(v4.liquidity, 999_000_000_000u128);
            assert_eq!(v4.tick, 42);
            assert_eq!(v4.sqrt_price_x96, U256::from(123_456_789u64));
        } else { panic!("expected V4"); }

        // Same log from a NON-PoolManager address must be ignored (belt-and-suspenders).
        let mut pools2 = vec![v4_with_id(pool_id, 1)];
        let log_wrong_addr = alloy::rpc::types::Log {
            inner: alloy::primitives::Log { address: Address::repeat_byte(0x99), data: ev.encode_log_data() },
            block_hash: None, block_number: Some(100), block_timestamp: None,
            transaction_hash: None, transaction_index: None, log_index: None, removed: false,
        };
        assert!(apply_log_to_pools(&mut pools2, &idx, &v4_idx, pm, &log_wrong_addr, true).is_none());

        // Unknown PoolId must not match any pool.
        let mut v4_idx_other: HashMap<B256, usize> = HashMap::new();
        v4_idx_other.insert(B256::repeat_byte(0xCD), 0);
        let mut pools3 = vec![v4_with_id(pool_id, 1)];
        assert!(apply_log_to_pools(&mut pools3, &idx, &v4_idx_other, pm, &log, true).is_none());
    }
    /// A `removed` (reorg) V4 log must NOT mutate the topology, but must
    /// still invalidate the warm cache for the touched accounts.
    #[test]
    fn test_removed_v4_log_invalidates_without_applying() {
        use alloy::primitives::aliases::{I24, U24, U160};
        use alloy::sol_types::SolEvent;
        let pool_id = B256::repeat_byte(0xAB);
        let pm = Address::repeat_byte(0x44);
        let mut pools = vec![v4_with_id(pool_id, 777)];
        let idx: HashMap<Address, usize> = HashMap::new();
        let mut v4_idx: HashMap<B256, usize> = HashMap::new();
        v4_idx.insert(pool_id, 0);
        let ev = v4_events::Swap {
            id: pool_id, sender: Address::ZERO, amount0: -5i128, amount1: 7i128,
            sqrtPriceX96: U160::from(999u64), liquidity: 1u128,
            tick: I24::try_from(42i32).unwrap(), fee: U24::from(3000u32),
        };
        let log = alloy::rpc::types::Log {
            inner: alloy::primitives::Log { address: pm, data: ev.encode_log_data() },
            block_hash: None, block_number: Some(100), block_timestamp: None,
            transaction_hash: None, transaction_index: None, log_index: None, removed: true,
        };
        let inv = apply_log_to_pools(&mut pools, &idx, &v4_idx, pm, &log, false)
            .expect("removed log still invalidates");
        assert!(inv.v4_pool_managers.is_empty());
        assert_eq!(inv.v4_changes.len(), 1);
        if let AnyPool::UniswapV4(v4) = &pools[0] {
            assert_eq!(v4.liquidity, 777, "orphaned payload must not be applied");
        } else { panic!("expected V4"); }
    }

    #[test]
    fn test_get_logs_cap_error_detection() {
        // publicnode free tier (observed live, Unichain 2026-12-19).
        let publicnode = "get_logs: HTTP error 403 with body: {\"jsonrpc\":\"2.0\",\
            \"error\":{\"code\":-32602,\"message\":\"A maximum of 10 addresses is \
            allowed. No limit on a dedicated node\"},\"id\":194}";
        assert!(is_get_logs_cap_error(publicnode));
        assert_eq!(parse_get_logs_cap(publicnode), Some(10));
        // dRPC wording.
        assert!(is_get_logs_cap_error(
            "-32602 exceed max addresses or topics per search position"
        ));
        assert_eq!(parse_get_logs_cap("exceed max addresses"), None);
        // Unrelated errors must not trigger chunk shrinking.
        assert!(!is_get_logs_cap_error("error sending request for url"));
        assert!(!is_get_logs_cap_error("-32000 execution reverted"));
    }

    #[test]
    fn test_cache_entry_servable_only_when_no_gross() {
        // All-revert / zero-gross entries are the cache win: servable.
        assert!(cache_entry_servable(&[None, None]));
        assert!(cache_entry_servable(&[Some((U256::ZERO, 100)), None]));
        assert!(cache_entry_servable(&[]));
        // Any gross-positive probe must revalidate fresh so a net>0
        // ALERT is never served from cache (Monad residual ALERT).
        assert!(!cache_entry_servable(&[None, Some((U256::from(1), 100))]));
        assert!(!cache_entry_servable(&[Some((U256::from(1), 100))]));
    }
}
