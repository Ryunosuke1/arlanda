//! EraVM validator SIDECAR — stdio server.
//!
//! Forks ZKsync Era mainnet (chain 324) and answers read-only `eth_call`s
//! in-process via EraVM, served over a newline-delimited JSON protocol on
//! stdin/stdout. This is a SEPARATE process from the arlanda bot because the
//! zksync stack's sha2/crypto-common versions conflict with arlanda's `revm 40`.
//!
//! ── PROTOCOL ────────────────────────────────────────────────────────────────
//! One JSON request per line on STDIN:
//!
//!   {"block": <u64>,
//!    "calls": [{"to":"0x<20-byte hex>","data":"0x<hex calldata>"}, ...],
//!    "evict": ["0x<addr>", ...] }            // "evict" is OPTIONAL
//!
//! One JSON response per line on STDOUT (stdout flushed after each line):
//!
//!   {"outputs": ["0x<hex>", null, ...]}      // null == revert/halt; order == calls
//!
//! On a malformed request line:
//!
//!   {"error":"<message>"}                    // loop continues, does not crash
//!
//! Eviction semantics (bounded warm-cache memory):
//!   * "evict" present  -> drop only cached slots whose address is listed.
//!   * "evict" absent/null AND block changed -> full value-cache clear (re-warm).
//!   * "evict" absent/null AND block same    -> keep everything warm.
//!   * bytecode cache (by hash) is immutable and never evicted.
//!
//! All diagnostics go to STDERR ONLY. STDOUT is the protocol channel.

use std::io::{BufRead, Write};
use std::time::Instant;

use anyhow::{anyhow, Context, Result};
use alloy::providers::{DynProvider, Provider, ProviderBuilder};
use serde::{Deserialize, Serialize};

use eravm_validator::{
    parse_addr_array, parse_hex_bytes, parse_zk_address, EravmValidator,
    PINNED_PROTOCOL_MINOR_VERSION,
};

const DEFAULT_RPC_URLS: &[&str] = &[
    "https://mainnet.era.zksync.io",
    "https://zksync.drpc.org",
];

// ── Request / response wire types ───────────────────────────────────────────
#[derive(Debug, Deserialize)]
struct Call {
    to: String,
    data: String,
}

#[derive(Debug, Deserialize)]
struct Request {
    block: u64,
    calls: Vec<Call>,
    #[serde(default)]
    evict: Option<Vec<String>>,
}

#[derive(Debug, Serialize)]
struct OkResponse {
    /// Each entry is `"0x..."` (success) or `null` (revert/halt). Order == calls.
    outputs: Vec<Option<String>>,
}

#[derive(Debug, Serialize)]
struct ErrResponse {
    error: String,
}

/// Connect to the first RPC URL that responds to `eth_chainId`. Returns the live
/// provider plus the URL it bound to. Tries every candidate before giving up.
async fn connect_provider(urls: &[String]) -> Result<(DynProvider, String)> {
    let mut last_err: Option<anyhow::Error> = None;
    for url in urls {
        eprintln!("[eravm] trying RPC {url} ...");
        let parsed = match url.parse() {
            Ok(u) => u,
            Err(e) => {
                eprintln!("[eravm]   bad URL {url}: {e}");
                last_err = Some(anyhow!("bad RPC URL {url}: {e}"));
                continue;
            }
        };
        let provider: DynProvider = ProviderBuilder::new().connect_http(parsed).erased();
        match provider.get_chain_id().await {
            Ok(chain_id) => {
                eprintln!("[eravm]   connected: {url} (chainId={chain_id})");
                return Ok((provider, url.clone()));
            }
            Err(e) => {
                eprintln!("[eravm]   {url} failed eth_chainId: {e}");
                last_err = Some(anyhow!("{url}: {e}"));
            }
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow!("no RPC URLs provided")))
}

/// Warn loudly (STDERR) if mainnet's protocol minorVersion != the pinned v29 the
/// embedded artifacts target. Proceeds either way (non-fatal).
async fn check_protocol_version(provider: &DynProvider) {
    let result: Result<serde_json::Value, _> = provider
        .raw_request("zks_getProtocolVersion".into(), ())
        .await;
    match result {
        Ok(v) => {
            let minor = v
                .get("minorVersion")
                .and_then(|m| m.as_u64())
                .or_else(|| v.get("version_id").and_then(|m| m.as_u64()));
            match minor {
                Some(m) if m == PINNED_PROTOCOL_MINOR_VERSION => {
                    eprintln!("[eravm] protocol minorVersion={m} matches pinned v{PINNED_PROTOCOL_MINOR_VERSION} artifacts");
                }
                Some(m) => {
                    eprintln!("============================================================");
                    eprintln!("[eravm] WARNING: mainnet protocol minorVersion={m} but the");
                    eprintln!("[eravm]   embedded artifacts are pinned to v{PINNED_PROTOCOL_MINOR_VERSION}.");
                    eprintln!("[eravm]   Results MAY be wrong — refresh artifacts + crate pins.");
                    eprintln!("============================================================");
                }
                None => {
                    eprintln!("[eravm] WARNING: zks_getProtocolVersion returned no minorVersion field: {v}");
                }
            }
        }
        Err(e) => {
            eprintln!("[eravm] WARNING: zks_getProtocolVersion failed ({e}); proceeding on pinned v{PINNED_PROTOCOL_MINOR_VERSION}");
        }
    }
}

/// Turn a parsed `Request` into a typed response, running the calls. Errors in
/// individual calls become `null`; only request-shaping errors (bad hex) bubble
/// up as a top-level `{"error":...}`.
fn handle_request(validator: &mut EravmValidator, req: Request) -> Result<OkResponse> {
    // Parse evict addresses (zksync Address) if present.
    let evict_addrs = match &req.evict {
        Some(list) => {
            let mut v = Vec::with_capacity(list.len());
            for s in list {
                v.push(parse_zk_address(s).with_context(|| format!("bad evict address {s}"))?);
            }
            Some(v)
        }
        None => None,
    };

    // Parse the calls.
    let mut parsed_calls: Vec<([u8; 20], Vec<u8>)> = Vec::with_capacity(req.calls.len());
    for c in &req.calls {
        let to = parse_addr_array(&c.to).with_context(|| format!("bad call.to {}", c.to))?;
        let data = parse_hex_bytes(&c.data).with_context(|| format!("bad call.data {}", c.data))?;
        parsed_calls.push((to, data));
    }

    let evict_slice = evict_addrs.as_deref();

    let t0 = Instant::now();
    let outputs = validator.eth_call_batch(req.block, &parsed_calls, evict_slice);
    let elapsed = t0.elapsed();

    let hex_outputs: Vec<Option<String>> = outputs
        .into_iter()
        .map(|o| o.map(|bytes| format!("0x{}", hex::encode(bytes))))
        .collect();

    eprintln!(
        "[eravm] block={} calls={} elapsed={:?} warm_slots={} bytecodes={}",
        req.block,
        req.calls.len(),
        elapsed,
        validator.value_cache_len(),
        validator.factory_dep_cache_len(),
    );

    Ok(OkResponse { outputs: hex_outputs })
}

fn write_line<T: Serialize>(stdout: &mut impl Write, value: &T) -> Result<()> {
    let line = serde_json::to_string(value)?;
    stdout.write_all(line.as_bytes())?;
    stdout.write_all(b"\n")?;
    stdout.flush()?; // STDOUT is the protocol channel — flush every response.
    Ok(())
}

#[tokio::main(flavor = "multi_thread", worker_threads = 4)]
async fn main() -> Result<()> {
    // RPC endpoints: env override (comma-separated) or built-in defaults.
    let urls: Vec<String> = match std::env::var("ZKSYNC_RPC_URLS") {
        Ok(s) if !s.trim().is_empty() => {
            s.split(',').map(|p| p.trim().to_string()).filter(|p| !p.is_empty()).collect()
        }
        _ => DEFAULT_RPC_URLS.iter().map(|s| s.to_string()).collect(),
    };
    eprintln!("[eravm] RPC candidates: {urls:?}");

    let (provider, bound_url) = connect_provider(&urls)
        .await
        .context("could not connect to any ZKsync Era RPC endpoint")?;
    eprintln!("[eravm] bound to {bound_url}");

    check_protocol_version(&provider).await;

    // Initial warm block = a few back from head for stability.
    let latest = provider.get_block_number().await.context("eth_blockNumber")?;
    let initial_block = latest.saturating_sub(8);
    eprintln!("[eravm] head={latest}, initial warm block={initial_block}");

    let handle = tokio::runtime::Handle::current();
    let mut validator = EravmValidator::new(provider, handle, initial_block);
    eprintln!("[eravm] validator ready; reading newline-delimited JSON requests on stdin");

    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();

    for line_res in stdin.lock().lines() {
        let line = match line_res {
            Ok(l) => l,
            Err(e) => {
                eprintln!("[eravm] stdin read error: {e}; exiting");
                break;
            }
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        match serde_json::from_str::<Request>(trimmed) {
            Ok(req) => match handle_request(&mut validator, req) {
                Ok(resp) => write_line(&mut stdout, &resp)?,
                Err(e) => {
                    eprintln!("[eravm] request error: {e:#}");
                    write_line(&mut stdout, &ErrResponse { error: format!("{e:#}") })?;
                }
            },
            Err(e) => {
                eprintln!("[eravm] malformed request line: {e}");
                write_line(
                    &mut stdout,
                    &ErrResponse { error: format!("malformed request: {e}") },
                )?;
            }
        }
    }

    eprintln!("[eravm] stdin closed; shutting down");
    Ok(())
}
