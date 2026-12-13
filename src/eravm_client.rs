//! Client for the out-of-process **EraVM validator sidecar** (`eravm-validator/`).
//!
//! arlanda cannot host the ZKsync EraVM stack in its own binary: `zksync_multivm`
//! pulls an older RustCrypto (`crypto-common 0.1.6` → `sha2 0.10.8`) that can't
//! unify with arlanda's `revm 40` (`revm-precompile 36` needs `sha2 ^0.10.9`). So
//! the EraVM `eth_call` validator runs as a CHILD PROCESS and we talk to it over a
//! newline-delimited JSON stdio protocol. A warm call is ~1.8 ms (vs ~110 s for the
//! serial on-chain Quoter ladder it replaces).
//!
//! Protocol (one JSON object per line):
//!   →  {"block":<u64>,"calls":[{"to":"0x..","data":"0x.."}],"evict":["0x.."]}
//!   ←  {"outputs":["0x..",null,...]}        // null = revert/halt, order matches
//!   ←  {"error":"<msg>"}                    // malformed request; loop continues
//!
//! Monitor-only: the sidecar executes read-only `eth_call`s against forked state
//! and never submits anything.

use alloy::primitives::Address;
use serde::{Deserialize, Serialize};
use std::process::Stdio;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

#[derive(Serialize)]
struct WireCall {
    to: String,
    data: String,
}

#[derive(Serialize)]
struct WireRequest {
    block: u64,
    calls: Vec<WireCall>,
    #[serde(skip_serializing_if = "Option::is_none")]
    evict: Option<Vec<String>>,
}

#[derive(Deserialize)]
struct WireResponse {
    #[serde(default)]
    outputs: Option<Vec<Option<String>>>,
    #[serde(default)]
    error: Option<String>,
}

/// A spawned EraVM validator sidecar process + its stdio pipes. Drop kills it.
pub struct EravmClient {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl EravmClient {
    /// Default sidecar binary path: `ERAVM_VALIDATOR_BIN` env, else the release
    /// build under the repo's `eravm-validator/` crate.
    pub fn default_bin() -> String {
        std::env::var("ERAVM_VALIDATOR_BIN")
            .unwrap_or_else(|_| "eravm-validator/target/release/eravm-validator".to_string())
    }

    /// Spawn the sidecar binary with piped stdin/stdout (stderr inherited for its
    /// diagnostics). `ZKSYNC_RPC_URLS` (csv) is read by the child for its fork RPC.
    pub async fn spawn(bin: &str) -> Result<Self, String> {
        let mut child = Command::new(bin)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| format!("spawn eravm sidecar {:?}: {}", bin, e))?;
        let stdin = child.stdin.take().ok_or("sidecar: no stdin")?;
        let stdout = BufReader::new(child.stdout.take().ok_or("sidecar: no stdout")?);
        Ok(Self { child, stdin, stdout })
    }

    /// Run a batch of read-only `eth_call`s in the sidecar's in-process EraVM at
    /// `block`. `evict` drops those addresses' cached slots first (pass the WS
    /// changed-pool set so the warm fork re-fetches only what moved). Returns one
    /// output per call in order; `None` = the call reverted/halted.
    pub async fn eth_call_batch(
        &mut self,
        block: u64,
        calls: &[(Address, Vec<u8>)],
        evict: &[Address],
    ) -> Result<Vec<Option<Vec<u8>>>, String> {
        let req = WireRequest {
            block,
            calls: calls
                .iter()
                .map(|(to, data)| WireCall {
                    to: format!("0x{}", alloy::hex::encode(to.as_slice())),
                    data: format!("0x{}", alloy::hex::encode(data)),
                })
                .collect(),
            evict: if evict.is_empty() {
                None
            } else {
                Some(evict.iter().map(|a| format!("0x{}", alloy::hex::encode(a.as_slice()))).collect())
            },
        };
        let mut line = serde_json::to_string(&req).map_err(|e| format!("encode request: {}", e))?;
        line.push('\n');
        self.stdin
            .write_all(line.as_bytes())
            .await
            .map_err(|e| format!("write to sidecar: {}", e))?;
        self.stdin.flush().await.map_err(|e| format!("flush sidecar: {}", e))?;

        let mut resp_line = String::new();
        let n = self
            .stdout
            .read_line(&mut resp_line)
            .await
            .map_err(|e| format!("read from sidecar: {}", e))?;
        if n == 0 {
            return Err("sidecar closed stdout (process died?)".into());
        }
        let resp: WireResponse = serde_json::from_str(resp_line.trim())
            .map_err(|e| format!("parse sidecar response {:?}: {}", resp_line.trim(), e))?;
        if let Some(err) = resp.error {
            return Err(format!("sidecar reported error: {}", err));
        }
        let outs = resp.outputs.ok_or("sidecar response had no outputs")?;
        outs.into_iter()
            .map(|o| match o {
                None => Ok(None),
                Some(h) => {
                    let h = h.strip_prefix("0x").unwrap_or(&h);
                    alloy::hex::decode(h)
                        .map(Some)
                        .map_err(|e| format!("decode output hex: {}", e))
                }
            })
            .collect()
    }

    /// Convenience: a single `eth_call` (no eviction). `None` = reverted.
    pub async fn eth_call(
        &mut self,
        block: u64,
        to: Address,
        calldata: Vec<u8>,
    ) -> Result<Option<Vec<u8>>, String> {
        let mut out = self.eth_call_batch(block, &[(to, calldata)], &[]).await?;
        Ok(out.pop().flatten())
    }

    /// Best-effort shutdown (also enforced by `kill_on_drop`).
    pub async fn shutdown(mut self) {
        let _ = self.child.start_kill();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::providers::{Provider, ProviderBuilder};

    /// End-to-end: arlanda spawns the sidecar and drives an in-process EraVM
    /// `eth_call` over stdio. Gated on `ERAVM_SMOKE=1` (needs the release sidecar
    /// binary built + live ZKsync RPC). Run:
    ///   cargo build --release --manifest-path eravm-validator/Cargo.toml
    ///   ERAVM_SMOKE=1 cargo test eravm_client -- --nocapture
    #[tokio::test]
    async fn smoke_weth_decimals_via_sidecar() {
        if std::env::var("ERAVM_SMOKE").is_err() {
            return;
        }
        // Latest block (the sidecar forks at this exact block).
        let provider = ProviderBuilder::new()
            .connect("https://mainnet.era.zksync.io")
            .await
            .expect("connect zksync rpc");
        let head = provider.get_block_number().await.expect("block number");
        let block = head.saturating_sub(8); // a few blocks back for fork stability

        let bin = EravmClient::default_bin();
        let mut client = EravmClient::spawn(&bin).await.expect("spawn sidecar");

        let weth: Address = "0x5AEa5775959fBC2557Cc8789bC1bf90A239D9a91".parse().unwrap();
        let decimals = alloy::hex::decode("313ce567").unwrap();

        let t0 = std::time::Instant::now();
        let out = client
            .eth_call(block, weth, decimals.clone())
            .await
            .expect("sidecar call ok")
            .expect("decimals reverted");
        let cold = t0.elapsed();
        assert_eq!(out.last().copied(), Some(18u8), "WETH.decimals should be 18, got {:?}", out);

        // Warm repeat — should be far faster (cache persists in the sidecar).
        let t1 = std::time::Instant::now();
        let out2 = client.eth_call(block, weth, decimals).await.unwrap().unwrap();
        let warm = t1.elapsed();
        assert_eq!(out2.last().copied(), Some(18u8));

        eprintln!("eravm sidecar via arlanda OK — decimals=18, cold={:?}, warm={:?}", cold, warm);
    }
}
