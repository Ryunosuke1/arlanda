//! Minimal Solana JSON-RPC client (read + simulate only).
//!
//! Deliberately has NO `sendTransaction`: this adapter is simulation-only.
//! Execution proof is `simulateTransaction` success (err = null,
//! unitsConsumed reported) against mainnet state with `sigVerify: false`,
//! never a broadcast. Account data is fetched base64 and decoded locally.

use serde_json::{json, Value};

use crate::errors::ArlandaError;
use crate::token_id::base58_encode;

pub const DEFAULT_RPC_URL: &str = "https://api.mainnet-beta.solana.com";

#[derive(Clone)]
pub struct SolanaRpc {
    url: String,
    http: reqwest::Client,
}

/// One fetched account.
#[derive(Debug, Clone)]
pub struct AccountInfo {
    pub lamports: u64,
    pub owner: [u8; 32],
    pub data: Vec<u8>,
}

/// `simulateTransaction` outcome.
#[derive(Debug, Clone)]
pub struct SimulationResult {
    /// `None` = simulation succeeded.
    pub err: Option<Value>,
    pub logs: Vec<String>,
    pub units_consumed: Option<u64>,
    pub slot: u64,
}

impl SolanaRpc {
    pub fn new(url: &str) -> Self {
        Self {
            url: url.trim_end_matches('/').to_string(),
            http: reqwest::Client::builder().timeout(std::time::Duration::from_secs(30)).build().expect("http client"),
        }
    }

    pub fn from_env() -> Self {
        let url = std::env::var("SOLANA_RPC_URL")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_RPC_URL.to_string());
        Self::new(&url)
    }

    async fn call(&self, method: &str, params: Value) -> Result<Value, ArlandaError> {
        // Public RPC rate limits (429) are transient; back off and retry.
        let mut attempt = 0;
        loop {
            match self.call_once(method, params.clone()).await {
                Ok(v) => return Ok(v),
                Err(e) if attempt < 3 && e.to_string().contains("429") => {
                    attempt += 1;
                    tokio::time::sleep(std::time::Duration::from_millis(2000 * attempt)).await;
                }
                Err(e) => return Err(e),
            }
        }
    }

    async fn call_once(&self, method: &str, params: Value) -> Result<Value, ArlandaError> {
        let body = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
        let resp = self
            .http
            .post(&self.url)
            .json(&body)
            .send()
            .await
            .map_err(|e| ArlandaError::Internal(format!("solana rpc {method}: {e}")))?;
        let v: Value = resp
            .json()
            .await
            .map_err(|e| ArlandaError::Internal(format!("solana rpc {method} decode: {e}")))?;
        if let Some(err) = v.get("error") {
            return Err(ArlandaError::Internal(format!("solana rpc {method}: {err}")));
        }
        v.get("result")
            .cloned()
            .ok_or_else(|| ArlandaError::Internal(format!("solana rpc {method}: no result")))
    }

    pub async fn get_balance(&self, pubkey: &[u8; 32]) -> Result<u64, ArlandaError> {
        let r = self
            .call("getBalance", json!([base58_encode(pubkey), {"commitment": "confirmed"}]))
            .await?;
        Ok(r["value"].as_u64().unwrap_or(0))
    }

    pub async fn get_latest_blockhash(&self) -> Result<[u8; 32], ArlandaError> {
        let r = self
            .call("getLatestBlockhash", json!([{"commitment": "confirmed"}]))
            .await?;
        let s = r["value"]["blockhash"].as_str().unwrap_or_default();
        crate::token_id::parse_pubkey(s)
            .ok_or_else(|| ArlandaError::Internal("solana rpc: bad blockhash".into()))
    }

    pub async fn get_account_info(&self, pubkey: &[u8; 32]) -> Result<Option<AccountInfo>, ArlandaError> {
        let r = self
            .call(
                "getAccountInfo",
                json!([base58_encode(pubkey), {"encoding": "base64", "commitment": "confirmed"}]),
            )
            .await?;
        Ok(parse_account(&r["value"]))
    }

    /// Batch account fetch (RPC caps at 100 keys per call; chunked here).
    pub async fn get_multiple_accounts(
        &self,
        pubkeys: &[[u8; 32]],
    ) -> Result<Vec<Option<AccountInfo>>, ArlandaError> {
        let mut out = Vec::with_capacity(pubkeys.len());
        for chunk in pubkeys.chunks(100) {
            let keys: Vec<String> = chunk.iter().map(|k| base58_encode(k)).collect();
            // Public RPCs rate-limit batch reads; retry with backoff rather
            // than losing the whole discovery source.
            let mut attempt = 0;
            let r = loop {
                match self
                    .call(
                        "getMultipleAccounts",
                        json!([keys, {"encoding": "base64", "commitment": "confirmed"}]),
                    )
                    .await
                {
                    Ok(r) => break r,
                    Err(e) if attempt < 3 => {
                        attempt += 1;
                        tokio::time::sleep(std::time::Duration::from_millis(500 * attempt)).await;
                        let _ = e;
                    }
                    Err(e) => return Err(e),
                }
            };
            let arr = r["value"].as_array().cloned().unwrap_or_default();
            for i in 0..chunk.len() {
                out.push(arr.get(i).and_then(parse_account));
            }
        }
        Ok(out)
    }

    /// Token accounts owned by `owner` for one mint: `(account, amount)`.
    pub async fn get_token_accounts_by_owner_mint(
        &self,
        owner: &[u8; 32],
        mint: &[u8; 32],
    ) -> Result<Vec<([u8; 32], u64)>, ArlandaError> {
        let r = self
            .call(
                "getTokenAccountsByOwner",
                json!([
                    base58_encode(owner),
                    {"mint": base58_encode(mint)},
                    {"encoding": "jsonParsed", "commitment": "confirmed"}
                ]),
            )
            .await?;
        let mut out = Vec::new();
        if let Some(arr) = r["value"].as_array() {
            for item in arr {
                let Some(acct) = item["pubkey"].as_str().and_then(crate::token_id::parse_pubkey)
                else {
                    continue;
                };
                let amount = item["account"]["data"]["parsed"]["info"]["tokenAmount"]["amount"]
                    .as_str()
                    .and_then(|s| s.parse::<u64>().ok())
                    .unwrap_or(0);
                out.push((acct, amount));
            }
        }
        Ok(out)
    }

    /// All SPL token accounts owned by `owner`: `(account, mint, amount)`.
    pub async fn get_token_accounts_by_owner(
        &self,
        owner: &[u8; 32],
    ) -> Result<Vec<([u8; 32], [u8; 32], u64)>, ArlandaError> {
        let r = self
            .call(
                "getTokenAccountsByOwner",
                json!([
                    base58_encode(owner),
                    {"programId": base58_encode(&super::tx::programs::token())},
                    {"encoding": "jsonParsed", "commitment": "confirmed"}
                ]),
            )
            .await?;
        let mut out = Vec::new();
        if let Some(arr) = r["value"].as_array() {
            for item in arr {
                let info = &item["account"]["data"]["parsed"]["info"];
                let (Some(acct), Some(mint)) = (
                    item["pubkey"].as_str().and_then(crate::token_id::parse_pubkey),
                    info["mint"].as_str().and_then(crate::token_id::parse_pubkey),
                ) else {
                    continue;
                };
                let amount = info["tokenAmount"]["amount"]
                    .as_str()
                    .and_then(|s| s.parse::<u64>().ok())
                    .unwrap_or(0);
                out.push((acct, mint, amount));
            }
        }
        Ok(out)
    }

    /// Owner of the largest token account for `mint` (for simulation-only
    /// proof with a funded public account; never signed or broadcast).
    pub async fn get_largest_token_account_owner(
        &self,
        mint: &[u8; 32],
    ) -> Result<Option<[u8; 32]>, ArlandaError> {
        let r = self
            .call(
                "getTokenLargestAccounts",
                json!([base58_encode(mint), {"commitment": "confirmed"}]),
            )
            .await?;
        let Some(acct) = r["value"].as_array().and_then(|a| a.first()) else {
            return Ok(None);
        };
        let Some(acct_key) = acct["address"].as_str().and_then(crate::token_id::parse_pubkey)
        else {
            return Ok(None);
        };
        let info = self
            .call(
                "getAccountInfo",
                json!([base58_encode(&acct_key), {"encoding": "jsonParsed", "commitment": "confirmed"}]),
            )
            .await?;
        Ok(info["value"]["data"]["parsed"]["info"]["owner"]
            .as_str()
            .and_then(crate::token_id::parse_pubkey))
    }

    /// Simulate a serialized (unsigned-placeholder) legacy transaction.
    /// `sigVerify: false` + `replaceRecentBlockhash: true`: the logic is
    /// executed against current state; nothing is broadcast and no signature
    /// is needed or checked.
    pub async fn simulate_transaction(&self, tx_bytes: &[u8]) -> Result<SimulationResult, ArlandaError> {
        let r = self
            .call(
                "simulateTransaction",
                json!([
                    base64_encode(tx_bytes),
                    {
                        "encoding": "base64",
                        "sigVerify": false,
                        "replaceRecentBlockhash": true,
                        "commitment": "confirmed"
                    }
                ]),
            )
            .await?;
        let slot = r["context"]["slot"].as_u64().unwrap_or(0);
        let value = &r["value"];
        let err = match &value["err"] {
            Value::Null => None,
            other => Some(other.clone()),
        };
        let logs = value["logs"]
            .as_array()
            .map(|a| a.iter().filter_map(|l| l.as_str().map(String::from)).collect())
            .unwrap_or_default();
        Ok(SimulationResult {
            err,
            logs,
            units_consumed: value["unitsConsumed"].as_u64(),
            slot,
        })
    }
}

fn parse_account(v: &Value) -> Option<AccountInfo> {
    if v.is_null() {
        return None;
    }
    let lamports = v["lamports"].as_u64().unwrap_or(0);
    let owner = v["owner"].as_str().and_then(crate::token_id::parse_pubkey)?;
    let data_b64 = v["data"].as_array()?.first()?.as_str()?;
    Some(AccountInfo { lamports, owner, data: base64_decode(data_b64)? })
}

// ── base64 (standard alphabet, padded) ──────────────────────────────────────

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub fn base64_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        let n = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
        out.push(B64[(n >> 18) as usize & 63] as char);
        out.push(B64[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 { B64[(n >> 6) as usize & 63] as char } else { '=' });
        out.push(if chunk.len() > 2 { B64[n as usize & 63] as char } else { '=' });
    }
    out
}

pub fn base64_decode(s: &str) -> Option<Vec<u8>> {
    let mut vals = Vec::with_capacity(s.len());
    for c in s.bytes() {
        if c == b'=' {
            break;
        }
        vals.push(B64.iter().position(|&a| a == c)? as u32);
    }
    let mut out = Vec::with_capacity(vals.len() * 3 / 4);
    for chunk in vals.chunks(4) {
        let mut n: u32 = 0;
        for (i, &v) in chunk.iter().enumerate() {
            n |= v << (18 - 6 * i);
        }
        out.push((n >> 16) as u8);
        if chunk.len() > 2 {
            out.push((n >> 8) as u8);
        }
        if chunk.len() > 3 {
            out.push(n as u8);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_roundtrip() {
        for case in [&b""[..], b"f", b"fo", b"foo", b"foob", b"fooba", b"foobar"] {
            assert_eq!(base64_decode(&base64_encode(case)).unwrap(), case);
        }
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
        assert_eq!(base64_decode("Zm9vYmFy").unwrap(), b"foobar");
        assert!(base64_decode("!!").is_none());
    }
}
