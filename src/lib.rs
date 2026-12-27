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
#[cfg(feature = "gpu-accelerator")]
pub mod accelerator;
pub mod constants;
pub mod registry;
pub mod mempool;
pub mod cosmos;
pub mod solana;
#[cfg(feature = "persistent-cache")]
pub mod persistent_cache;

/// Endpoint URL reduced to `scheme://host[:port]` for logging. RPC/subgraph
/// URLs routinely embed the API key in the path (Alchemy), userinfo, or query
/// (The Graph gateway), so the full URL must never reach a log or error
/// string. Unparsable input yields a fixed placeholder, never the input.
pub fn redact_endpoint(url: &str) -> String {
    match url.parse::<reqwest::Url>() {
        Ok(u) => match (u.host_str(), u.port()) {
            (Some(host), Some(port)) => format!("{}://{}:{}", u.scheme(), host, port),
            (Some(host), None) => format!("{}://{}", u.scheme(), host),
            _ => "<endpoint without host>".to_string(),
        },
        Err(_) => "<unparsable endpoint>".to_string(),
    }
}

/// Parse the WebSocket endpoint list for the log subscription:
/// `WS_RPC_URLS` (comma-separated, entries trimmed, empties dropped) wins;
/// else the legacy single `WS_RPC_URL`; else `ws://localhost:8545`.
/// A list that is set but empty after trimming counts as unset, so a stray
/// `WS_RPC_URLS=` cannot silently disable the legacy variable. The result is
/// never empty.
pub fn parse_ws_urls(list: Option<&str>, single: Option<&str>) -> Vec<String> {
    if let Some(list) = list {
        let urls: Vec<String> = list
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        if !urls.is_empty() {
            return urls;
        }
    }
    if let Some(single) = single {
        let single = single.trim();
        if !single.is_empty() {
            return vec![single.to_string()];
        }
    }
    vec!["ws://localhost:8545".to_string()]
}

/// [`parse_ws_urls`] from the process environment (`WS_RPC_URLS` /
/// `WS_RPC_URL`).
pub fn resolve_ws_urls() -> Vec<String> {
    parse_ws_urls(
        std::env::var("WS_RPC_URLS").ok().as_deref(),
        std::env::var("WS_RPC_URL").ok().as_deref(),
    )
}

/// Round-robin cursor over the WS endpoint list. `next` is the endpoint to
/// try FIRST on the next (re)connect; [`advance_past`](Self::advance_past)
/// moves it past an endpoint that just succeeded (so a later disconnect
/// reconnects to the *next* endpoint, not the one that died) or just failed
/// (so the retry loop moves on instead of hammering a dead provider).
#[derive(Debug, Clone)]
pub struct WsEndpointRotation {
    len: usize,
    next: usize,
}

impl WsEndpointRotation {
    pub fn new(len: usize) -> Self {
        Self { len: len.max(1), next: 0 }
    }

    /// Endpoint indices in the order they should be tried, starting at the
    /// cursor and wrapping once: every endpoint exactly once.
    pub fn order(&self) -> Vec<usize> {
        (0..self.len).map(|i| (self.next + i) % self.len).collect()
    }

    /// Index that will be tried first on the next (re)connect.
    pub fn next_index(&self) -> usize {
        self.next
    }

    /// Move the cursor to the endpoint after `idx` (wrapping).
    pub fn advance_past(&mut self, idx: usize) {
        self.next = (idx + 1) % self.len;
    }
}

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

/// HTTP client for RPC transports with a hard per-request timeout (env
/// `RPC_TIMEOUT_SECS`, default 20s, `0` disables). reqwest's default has NO
/// timeout, so one half-dead endpoint could block a serial revm state fetch
/// (and the whole scan behind it) indefinitely — the Unichain spot-pass
/// stall. The retry layer above still retries the resulting timeout error.
pub fn rpc_http_client() -> reqwest::Client {
    let secs = std::env::var("RPC_TIMEOUT_SECS").ok()
        .and_then(|s| s.trim().parse::<u64>().ok()).unwrap_or(20);
    let mut builder = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(5));
    if secs > 0 {
        builder = builder.timeout(std::time::Duration::from_secs(secs));
    }
    builder.build().unwrap_or_else(|_| reqwest::Client::new())
}

/// Resolve the RPC endpoint list: `RPC_URLS` (comma-separated) overrides, else a
/// single `RPC_URL`, else the supplied chain defaults. Entries may be `http(s)://`
/// or `ws(s)://` — the scheme selects the transport in [`build_rpc_client`].
/// Empty/invalid entries are dropped.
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

/// Build an RPC client over one or more endpoints, HTTP and WebSocket mixed.
/// With ≥2 usable endpoints it uses alloy's
/// [`FallbackLayer`](alloy::transports::layers::FallbackLayer) — a
/// latency/stability-ranked load balancer that queries the best
/// `RPC_ACTIVE_COUNT` (default 5) endpoints in parallel and routes away from
/// throttled/slow ones. Each per-endpoint transport is type-erased
/// ([`BoxTransport`](alloy::transports::BoxTransport)) so HTTP and WS endpoints
/// share one fallback set, and each carries the retry/backoff layer plus the
/// [`BlockPinLayer`] (block-pinned snapshot reads; see [`pin_common_head`]).
/// A WS endpoint that cannot be connected at build time is logged and dropped
/// from the set rather than failing the whole client. This spreads the
/// discovery + refresh burst across providers so no single endpoint's rate
/// limit stalls a tick.
pub async fn build_rpc_client(urls: &[reqwest::Url]) -> alloy::rpc::client::RpcClient {
    use alloy::rpc::client::ClientBuilder;
    use alloy::transports::layers::FallbackLayer;
    use std::num::NonZeroUsize;

    use tower::Layer;

    register_endpoints(urls);

    let mut transports = Vec::new();
    for url in urls {
        if let Some(t) = build_endpoint_transport(url).await {
            transports.push(t);
        }
    }
    if transports.is_empty() {
        // Every endpoint failed to build (e.g. a lone dead `wss://`). Preserve
        // the historical never-fail behavior: a plain retrying HTTP client on
        // the first URL — requests then error at call time, as before.
        let url = urls.first().cloned().expect("at least one RPC URL");
        tracing::warn!(
            "rpc: no endpoint transport could be built; falling back to plain HTTP on {}", redact_endpoint(url.as_str())
        );
        return ClientBuilder::default().layer(rpc_retry_layer()).http(url);
    }
    if transports.len() == 1 {
        let single = transports.into_iter().next().expect("one transport");
        return ClientBuilder::default().transport(single, false);
    }
    // Per-endpoint retry + pin, then load-balance across them: FallbackLayer
    // distributes over the wrapped transports (so a 429 retries on that
    // endpoint, and the balancer routes away from a persistently slow/throttled
    // one). `.transport()` needs an `IntoBoxTransport`, so FallbackLayer is
    // applied directly to the Vec to build the FallbackService (a transport)
    // rather than via the client layer stack.
    let active = std::env::var("RPC_ACTIVE_COUNT").ok()
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(5)
        .clamp(1, transports.len());
    let fallback_service = FallbackLayer::default()
        .with_active_transport_count(NonZeroUsize::new(active).expect("active >= 1"))
        .layer(transports);
    ClientBuilder::default().transport(fallback_service, false)
}

/// Build one endpoint's transport, scheme-aware: `ws://`/`wss://` becomes a
/// WebSocket (pubsub) transport, everything else HTTP. The transport is wrapped
/// in the retry/backoff layer (per-endpoint, so a 429 retries locally) and the
/// [`BlockPinLayer`] (outermost, so retries resend the already-pinned request),
/// then type-erased to a [`BoxTransport`](alloy::transports::BoxTransport) so
/// HTTP and WS endpoints can share one `FallbackLayer` set. Returns `None`
/// (after logging) if a WS endpoint cannot be connected.
async fn build_endpoint_transport(
    url: &reqwest::Url,
) -> Option<alloy::transports::BoxTransport> {
    use alloy::pubsub::PubSubConnect;
    use alloy::transports::{http::Http, ws::WsConnect, Transport};
    use tower::Layer;

    let retry = rpc_retry_layer();
    match url.scheme() {
        "ws" | "wss" => match WsConnect::new(url.to_string()).into_service().await {
            Ok(frontend) => Some(BlockPinLayer.layer(retry.layer(frontend)).boxed()),
            Err(e) => {
                tracing::warn!(
                    "rpc: WS endpoint {} unreachable ({e}) — excluded from the fallback set", redact_endpoint(url.as_str())
                );
                None
            }
        },
        _ => {
            let http = Http::with_client(rpc_http_client(), url.clone());
            Some(BlockPinLayer.layer(retry.layer(http)).boxed())
        }
    }
}

// ---------------------------------------------------------------------------
// Block pinning — common-head snapshot consistency across mixed endpoints.
//
// With several endpoints behind a load balancer, each endpoint's chain head
// differs by a few blocks. Reads issued at "latest" therefore mix block N
// state (from one endpoint) with block N+k state (from another), producing
// snapshots that never existed on-chain. To prevent that, each phase
// (discovery / refresh / solve-validation) starts by calling
// [`pin_common_head`]: every registered endpoint is probed individually for
// its head, and reads through the shared client are pinned — at the transport
// layer, by [`BlockPinLayer`] — to the MINIMUM head (the newest block every
// endpoint has reached) for the duration of the phase. The next phase
// re-probes and re-pins, so the pin never goes stale across phases.
// ---------------------------------------------------------------------------

/// The process-wide block pin: `(block, generation)`. The generation makes
/// guard drops safe under nesting (an inner phase's guard must not clear an
/// outer phase's pin).
static BLOCK_PIN: std::sync::RwLock<Option<(u64, u64)>> = std::sync::RwLock::new(None);
static BLOCK_PIN_GENERATION: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
/// Endpoint list of the first client built via [`build_rpc_client`] (the main
/// engine client). [`common_head`] probes these individually.
static REGISTERED_ENDPOINTS: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();

fn register_endpoints(urls: &[reqwest::Url]) {
    let _ = REGISTERED_ENDPOINTS.set(urls.iter().map(|u| u.to_string()).collect());
}

/// The block reads are currently pinned to, if a phase set one.
pub fn block_pin() -> Option<u64> {
    BLOCK_PIN.read().expect("block pin lock poisoned").map(|(b, _)| b)
}

/// RAII guard for the block pin (see [`pin_common_head`]). Clears the pin on
/// drop, but only if the pin is still the one this guard set.
pub struct BlockPinGuard {
    block: u64,
    generation: u64,
}

impl BlockPinGuard {
    fn set(block: u64) -> Self {
        let generation = BLOCK_PIN_GENERATION
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1;
        *BLOCK_PIN.write().expect("block pin lock poisoned") = Some((block, generation));
        Self { block, generation }
    }

    /// The block this guard pinned.
    pub fn block(&self) -> u64 {
        self.block
    }
}

impl Drop for BlockPinGuard {
    fn drop(&mut self) {
        let mut cur = BLOCK_PIN.write().expect("block pin lock poisoned");
        if *cur == Some((self.block, self.generation)) {
            *cur = None;
        }
    }
}

/// Probe ONE endpoint for its head block over a throwaway client (HTTP or WS
/// per its scheme). One endpoint's failure never fails the probe set.
async fn probe_head(url: &str) -> Option<u64> {
    use alloy::rpc::client::ClientBuilder;
    use alloy::transports::ws::WsConnect;

    let parsed: reqwest::Url = url.parse().ok()?;
    let client = match parsed.scheme() {
        "ws" | "wss" => ClientBuilder::default()
            .pubsub(WsConnect::new(url.to_string()))
            .await
            .ok()?,
        _ => ClientBuilder::default().http(parsed),
    };
    let res = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        client.request_noparams::<alloy::primitives::U64>("eth_blockNumber"),
    )
    .await
    .ok()?;
    res.ok().map(|n| n.to::<u64>())
}

/// The newest block EVERY registered endpoint has reached: each endpoint is
/// probed individually for `eth_blockNumber` and the minimum of the answering
/// endpoints is returned. `None` if no endpoints are registered (no client
/// built yet) or none answered.
pub async fn common_head() -> Option<u64> {
    let endpoints = REGISTERED_ENDPOINTS.get()?;
    if endpoints.is_empty() {
        return None;
    }
    let heads = futures::future::join_all(endpoints.iter().map(|u| probe_head(u))).await;
    let mut best: Option<u64> = None;
    for (url, head) in endpoints.iter().zip(heads.iter()) {
        match head {
            Some(b) => {
                tracing::debug!("common_head: {} at block {b}", redact_endpoint(url));
                best = Some(best.map_or(*b, |m: u64| m.min(*b)));
            }
            None => tracing::warn!("common_head: {} did not answer eth_blockNumber", redact_endpoint(url)),
        }
    }
    if let Some(m) = best {
        tracing::info!(
            "common_head: newest block shared by all answering endpoints = {m}"
        );
    }
    best
}

/// Pin the shared client's reads to the current common head (see
/// [`common_head`]) for the returned guard's lifetime. Phases call this at
/// their start; the next phase re-pins. Returns `None` when no common head
/// could be established (reads then proceed unpinned, as before this existed).
pub async fn pin_common_head() -> Option<BlockPinGuard> {
    common_head().await.map(BlockPinGuard::set)
}

/// Tower layer that rewrites the block tag of read requests to the current
/// block pin (see [`pin_common_head`]) as they pass to an endpoint transport.
/// Only tags that float — `"latest"`, `"pending"`, or a missing tag — are
/// rewritten, and only for state-read methods (`eth_call`, `eth_getCode`,
/// `eth_getBalance`, `eth_getStorageAt`, `eth_getTransactionCount`,
/// `eth_estimateGas`, and `eth_getLogs`' `toBlock`). Requests that already
/// carry an explicit block number/hash (e.g. the revm fork's AlloyDB reads,
/// the on-chain discoveries' log windows) pass through untouched, as do
/// `eth_blockNumber` and subscriptions. With no pin set the layer is a pure
/// pass-through.
#[derive(Debug, Clone, Copy, Default)]
pub struct BlockPinLayer;

impl<S> tower::Layer<S> for BlockPinLayer {
    type Service = BlockPinService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        BlockPinService { inner }
    }
}

/// The [`BlockPinLayer`]'s service. See the layer's docs.
#[derive(Debug, Clone)]
pub struct BlockPinService<S> {
    inner: S,
}

impl<S> tower::Service<alloy_json_rpc::RequestPacket> for BlockPinService<S>
where
    S: tower::Service<
            alloy_json_rpc::RequestPacket,
            Response = alloy_json_rpc::ResponsePacket,
            Error = alloy::transports::TransportError,
            Future = alloy::transports::TransportFut<'static>,
        > + Send
        + 'static,
{
    type Response = alloy_json_rpc::ResponsePacket;
    type Error = alloy::transports::TransportError;
    type Future = alloy::transports::TransportFut<'static>;

    fn poll_ready(
        &mut self,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(
        &mut self,
        req: alloy_json_rpc::RequestPacket,
    ) -> Self::Future {
        let req = match block_pin() {
            Some(pin) => pin_packet(req, pin),
            None => req,
        };
        Box::pin(self.inner.call(req))
    }
}

/// Rewrite every floating block tag in a request packet to `pin`.
fn pin_packet(
    packet: alloy_json_rpc::RequestPacket,
    pin: u64,
) -> alloy_json_rpc::RequestPacket {
    use alloy_json_rpc::RequestPacket;
    match packet {
        RequestPacket::Single(r) => RequestPacket::Single(pin_request(r, pin)),
        RequestPacket::Batch(rs) => {
            RequestPacket::Batch(rs.into_iter().map(|r| pin_request(r, pin)).collect())
        }
    }
}

/// The params index carrying the block tag for pinned read methods.
fn block_tag_index(method: &str) -> Option<usize> {
    match method {
        "eth_call" | "eth_getCode" | "eth_getBalance" | "eth_getTransactionCount"
        | "eth_estimateGas" => Some(1),
        "eth_getStorageAt" => Some(2),
        _ => None,
    }
}

/// Rewrite one request's floating block tag to `pin`. The request is returned
/// unchanged when it needs no rewrite (explicit block, untouched method,
/// subscription) or cannot be parsed. Rebuilding a request drops any
/// per-request headers/extensions — this codebase's client never sets any.
fn pin_request(
    req: alloy_json_rpc::SerializedRequest,
    pin: u64,
) -> alloy_json_rpc::SerializedRequest {
    use alloy_json_rpc::Request;

    let is_logs = req.method() == "eth_getLogs";
    let tag_idx = block_tag_index(req.method());
    if (!is_logs && tag_idx.is_none()) || req.is_subscription() {
        return req;
    }
    let mut value: serde_json::Value = match serde_json::from_str(req.serialized().get()) {
        Ok(v) => v,
        Err(_) => return req,
    };
    let hex = format!("0x{pin:x}");
    let mut changed = false;
    if is_logs {
        if let Some(filter) =
            value.get_mut("params").and_then(|p| p.as_array_mut()).and_then(|a| a.first_mut())
        {
            match filter.get_mut("toBlock") {
                Some(tb) => {
                    if matches!(tb.as_str(), Some("latest") | Some("pending")) {
                        *tb = serde_json::Value::String(hex.clone());
                        changed = true;
                    }
                }
                None => {
                    if let Some(obj) = filter.as_object_mut() {
                        obj.insert("toBlock".to_string(), serde_json::Value::String(hex.clone()));
                        changed = true;
                    }
                }
            }
        }
    } else if let Some(idx) = tag_idx {
        if let Some(params) =
            value.get_mut("params").and_then(|p| p.as_array_mut())
        {
            while params.len() <= idx {
                params.push(serde_json::Value::Null);
            }
            let tag = &mut params[idx];
            let floating = tag.is_null()
                || matches!(tag.as_str(), Some("latest") | Some("pending"));
            if floating {
                *tag = serde_json::Value::String(hex.clone());
                changed = true;
            }
        }
    }
    if !changed {
        return req;
    }
    // Rebuild from (method, id, mutated params) without consuming `req`, so a
    // serialization failure (not expected for JSON-value params) can still
    // return the original request untouched.
    let method = req.method_clone();
    let id = req.id().clone();
    let params = value.get("params").cloned().unwrap_or(serde_json::Value::Null);
    match Request::new(method, id, params).serialize() {
        Ok(rebuilt) => rebuilt,
        Err(_) => req,
    }
}

#[cfg(test)]
mod block_pin_tests {
    use super::{parse_ws_urls, pin_request, redact_endpoint, WsEndpointRotation};
    use alloy_json_rpc::{Id, Request};

    fn req(method: &str, params: serde_json::Value) -> alloy_json_rpc::SerializedRequest {
        Request::new(method.to_string(), Id::Number(1), params).serialize().unwrap()
    }

    #[test]
    fn eth_call_latest_is_pinned() {
        let r = req("eth_call", serde_json::json!([{"to": "0x0000000000000000000000000000000000000001", "data": "0x"}, "latest"]));
        let out = pin_request(r, 42);
        let s = out.serialized().get();
        assert!(s.contains("\"0x2a\""), "expected pinned block in {s}");
        assert!(!s.contains("latest"), "latest tag survived in {s}");
    }

    #[test]
    fn eth_call_explicit_block_untouched() {
        let r = req("eth_call", serde_json::json!([{"to": "0x0000000000000000000000000000000000000001", "data": "0x"}, "0x7"]));
        let out = pin_request(r, 42);
        assert!(out.serialized().get().contains("\"0x7\""));
    }

    #[test]
    fn get_logs_to_block_latest_is_pinned() {
        let r = req("eth_getLogs", serde_json::json!([{"fromBlock": "0x1", "toBlock": "latest", "address": "0x0000000000000000000000000000000000000001"}]));
        let out = pin_request(r, 42);
        let s = out.serialized().get();
        assert!(s.contains("\"toBlock\":\"0x2a\""), "toBlock not pinned in {s}");
        assert!(s.contains("\"fromBlock\":\"0x1\""), "fromBlock changed in {s}");
    }

    #[test]
    fn redact_endpoint_strips_key_path_userinfo_query() {
        assert_eq!(
            redact_endpoint("wss://eth-mainnet.g.alchemy.com/v2/SECRETKEY"),
            "wss://eth-mainnet.g.alchemy.com"
        );
        assert_eq!(
            redact_endpoint("https://user:pass@rpc.example.com:8545/path?api_key=SECRET"),
            "https://rpc.example.com:8545"
        );
        assert_eq!(redact_endpoint("ws://localhost:8545"), "ws://localhost:8545");
        assert_eq!(redact_endpoint("not a url SECRET"), "<unparsable endpoint>");
    }

    #[test]
    fn parse_ws_urls_list_trims_and_drops_empties() {
        assert_eq!(
            parse_ws_urls(Some(" wss://a.example/v2/K , ,wss://b.example, "), Some("wss://legacy.example")),
            vec!["wss://a.example/v2/K".to_string(), "wss://b.example".to_string()]
        );
    }

    #[test]
    fn parse_ws_urls_fallbacks() {
        // Unset list → legacy single; unset both → localhost default.
        assert_eq!(parse_ws_urls(None, Some(" wss://legacy.example ")), vec!["wss://legacy.example"]);
        assert_eq!(parse_ws_urls(None, None), vec!["ws://localhost:8545"]);
        // Set-but-empty list/single count as unset, never an empty result.
        assert_eq!(parse_ws_urls(Some(" , ,"), Some("wss://legacy.example")), vec!["wss://legacy.example"]);
        assert_eq!(parse_ws_urls(Some(""), Some("  ")), vec!["ws://localhost:8545"]);
    }

    #[test]
    fn ws_rotation_order_and_advance() {
        let mut r = WsEndpointRotation::new(3);
        assert_eq!(r.order(), vec![0, 1, 2]);
        // Endpoint 0 died / failed → next attempt starts at 1, wraps once.
        r.advance_past(0);
        assert_eq!(r.next_index(), 1);
        assert_eq!(r.order(), vec![1, 2, 0]);
        // Success on the last endpoint wraps the cursor to the first.
        r.advance_past(2);
        assert_eq!(r.order(), vec![0, 1, 2]);
        // Single endpoint: rotation is a no-op (legacy behaviour).
        let mut one = WsEndpointRotation::new(1);
        one.advance_past(0);
        assert_eq!(one.order(), vec![0]);
    }

    #[test]
    fn untouched_methods_pass_through() {
        let r = req("eth_blockNumber", serde_json::json!([]));
        let out = pin_request(r, 42);
        assert!(!out.serialized().get().contains("0x2a"));
    }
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

#[cfg(feature = "persistent-cache")]
pub use persistent_cache::PersistentCacheConfig;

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
