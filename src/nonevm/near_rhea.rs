//! NEAR / Rhea Finance (formerly Ref Finance) classic-AMM quote adapter.
//!
//! Sources (official):
//! - Classic AMM contract `v2.ref-finance.near`, DCL (concentrated
//!   liquidity) contract `dclv2.ref-labs.near` (Rhea docs / Intear DEX
//!   aggregator reference). This adapter quotes the classic AMM via its
//!   `get_return(pool_id, token_in, amount_in, token_out)` view method
//!   and discovers pools via `get_number_of_pools` / `get_pools`.
//!   DCL quoting needs its pool-id/quote view surface verified first,
//!   so DCL is constants-only for now.
//! - Native USDC: Circle's USDC contract-address page (implicit account
//!   `17208628…36133a1`, 6 decimals). wNEAR is `wrap.near` (24 decimals).
//! - NEAR JSON-RPC view calls: `query` / `call_function` with
//!   base64-encoded JSON args (docs.near.org).
//!
//! Flash: Rhea classic/DCL have no DEX flash swap, so cycles here are
//! own-capital. NEAR Intents (the bulk of NEAR DEX volume) is a
//! solver/intent system — non-atomic by construction and out of scope.
//! Execution (not implemented here): `ft_transfer_call` swap actions
//! chained in one NEAR transaction (receipt chain; atomicity of a
//! multi-leg cycle needs care — a failed later leg does not roll back
//! earlier receipts, so cycle execution wants a single-contract route
//! or the DCL contract's internal balances).

use crate::errors::ArlandaError;
use crate::nonevm::{http_client, NonevmQuote, Roundtrip};
use crate::token_id::TokenId;

pub const CHAIN: &str = "near";
pub const RPC_BASE: &str = "https://rpc.mainnet.near.org";
pub const RHEA_CLASSIC: &str = "v2.ref-finance.near";
pub const RHEA_DCL: &str = "dclv2.ref-labs.near";
pub const WNEAR: &str = "wrap.near";
/// Circle native USDC on NEAR (6 decimals).
pub const USDC: &str = "17208628f84f5d6ad33f0da3bbbeb27ffcb398eac501a31bd6ad2011e36133a1";

const B64: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub fn base64_encode(data: &[u8]) -> String {
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        let n = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
        out.push(B64[(n >> 18) as usize & 63] as char);
        out.push(B64[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 { B64[(n >> 6) as usize & 63] as char } else { '=' });
        out.push(if chunk.len() > 2 { B64[n as usize & 63] as char } else { '=' });
    }
    out
}

/// NEAR view call: returns the decoded JSON result bytes parsed as JSON.
pub async fn view_call(
    contract: &str,
    method: &str,
    args: serde_json::Value,
) -> Result<serde_json::Value, ArlandaError> {
    let body = serde_json::json!({
        "jsonrpc": "2.0", "id": "arlanda-nonevm", "method": "query",
        "params": {
            "request_type": "call_function",
            "finality": "final",
            "account_id": contract,
            "method_name": method,
            "args_base64": base64_encode(args.to_string().as_bytes()),
        }
    });
    let rpc_base = std::env::var("NONEVM_NEAR_RPC")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| RPC_BASE.to_string());
    let client = http_client()?;
    let mut last_err = String::new();
    let mut resp = None;
    for _ in 0..3 {
        match client.post(&rpc_base).json(&body).send().await {
            Ok(r) => {
                resp = Some(r);
                break;
            }
            Err(e) => {
                last_err = format!("{e}");
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            }
        }
    }
    let resp = resp.ok_or_else(|| {
        ArlandaError::RpcError(format!("near view {contract}.{method}: {last_err}"))
    })?;
    let v: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| ArlandaError::RpcError(format!("near view {contract}.{method} json: {e}")))?;
    parse_view_result(&v)
}

/// Parse a NEAR `query/call_function` JSON-RPC response. Pure for tests.
pub fn parse_view_result(v: &serde_json::Value) -> Result<serde_json::Value, ArlandaError> {
    if let Some(err) = v.get("error") {
        return Err(ArlandaError::RpcError(format!("near rpc error: {err}")));
    }
    let result = v
        .get("result")
        .ok_or_else(|| ArlandaError::RpcError(format!("near view: no result in {v}")))?;
    if let Some(err) = result.get("error") {
        return Err(ArlandaError::RpcError(format!("near view execution error: {err}")));
    }
    let bytes: Vec<u8> = result
        .get("result")
        .and_then(|r| r.as_array())
        .ok_or_else(|| ArlandaError::RpcError("near view: result is not a byte array".into()))?
        .iter()
        .filter_map(|b| b.as_u64().map(|x| x as u8))
        .collect();
    serde_json::from_slice(&bytes)
        .map_err(|e| ArlandaError::RpcError(format!("near view result json: {e}")))
}

/// One classic-AMM pool as returned by `get_pools`.
#[derive(Debug, Clone)]
pub struct RheaPool {
    pub pool_id: u64,
    pub token_account_ids: Vec<String>,
    pub amounts: Vec<u128>,
    pub total_fee: u64,
}

pub fn parse_pool(pool_id: u64, v: &serde_json::Value) -> Option<RheaPool> {
    let tokens: Vec<String> = v
        .get("token_account_ids")?
        .as_array()?
        .iter()
        .filter_map(|t| t.as_str().map(|s| s.to_string()))
        .collect();
    let amounts: Vec<u128> = v
        .get("amounts")?
        .as_array()?
        .iter()
        .filter_map(|a| a.as_str().and_then(|s| s.parse().ok()))
        .collect();
    Some(RheaPool {
        pool_id,
        token_account_ids: tokens,
        amounts,
        total_fee: v.get("total_fee").and_then(|f| f.as_u64()).unwrap_or(0),
    })
}

pub async fn number_of_pools() -> Result<u64, ArlandaError> {
    let v = view_call(RHEA_CLASSIC, "get_number_of_pools", serde_json::json!({})).await?;
    v.as_u64()
        .ok_or_else(|| ArlandaError::RpcError(format!("near get_number_of_pools: {v}")))
}

/// Fetch pools `[from_index, from_index+limit)`.
pub async fn pools(from_index: u64, limit: u64) -> Result<Vec<RheaPool>, ArlandaError> {
    let v = view_call(
        RHEA_CLASSIC,
        "get_pools",
        serde_json::json!({"from_index": from_index, "limit": limit}),
    )
    .await?;
    let arr = v
        .as_array()
        .ok_or_else(|| ArlandaError::RpcError(format!("near get_pools: {v}")))?;
    Ok(arr
        .iter()
        .enumerate()
        .filter_map(|(i, p)| parse_pool(from_index + i as u64, p))
        .collect())
}

/// Find simple 2-token pools for a pair by scanning pool pages.
/// `max_scan` bounds the work (the classic AMM has thousands of pools,
/// most of them dust); returns matches in pool-id order.
pub async fn find_pools(token_a: &str, token_b: &str, max_scan: u64) -> Result<Vec<RheaPool>, ArlandaError> {
    let total = number_of_pools().await?.min(max_scan);
    let mut out = Vec::new();
    let mut from = 0;
    while from < total {
        let page = pools(from, 500).await?;
        if page.is_empty() {
            break;
        }
        for p in &page {
            if p.token_account_ids.len() == 2
                && p.token_account_ids.iter().any(|t| t == token_a)
                && p.token_account_ids.iter().any(|t| t == token_b)
            {
                out.push(p.clone());
            }
        }
        from += page.len() as u64;
    }
    Ok(out)
}

/// Exact-input quote on one classic pool via `get_return`.
pub async fn quote_exact_in(
    pool_id: u64,
    amount_in: u128,
    token_in: &str,
    token_out: &str,
) -> Result<NonevmQuote, ArlandaError> {
    if amount_in == 0 {
        return Err(ArlandaError::Internal("rhea quote: amount must be non-zero".into()));
    }
    let v = view_call(
        RHEA_CLASSIC,
        "get_return",
        serde_json::json!({
            "pool_id": pool_id,
            "token_in": token_in,
            "amount_in": amount_in.to_string(),
            "token_out": token_out,
        }),
    )
    .await?;
    let amount_out: u128 = v
        .as_str()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| ArlandaError::RpcError(format!("near get_return: {v}")))?;
    Ok(NonevmQuote {
        venue: "rhea_classic",
        token_in: TokenId::generic(CHAIN, token_in),
        token_out: TokenId::generic(CHAIN, token_out),
        amount_in,
        amount_out,
        block: None,
        route_hops: 1,
        providers: vec![format!("rhea_classic pool {pool_id}")],
    })
}

/// Quoted A→B→A roundtrip through the same classic pool.
pub async fn roundtrip(
    pool_id: u64,
    pair_label: &str,
    amount_in: u128,
    token_a: &str,
    token_b: &str,
) -> Result<Roundtrip, ArlandaError> {
    let q1 = quote_exact_in(pool_id, amount_in, token_a, token_b).await?;
    let q2 = quote_exact_in(pool_id, q1.amount_out, token_b, token_a).await?;
    Ok(Roundtrip {
        venue: "rhea_classic",
        pair: pair_label.to_string(),
        amount_in,
        amount_back: q2.amount_out,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_vectors() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"{\"pool_id\":1}"), "eyJwb29sX2lkIjoxfQ==");
    }

    #[test]
    fn parse_view_result_ok_and_errors() {
        let ok = serde_json::json!({
            "jsonrpc": "2.0", "id": "x",
            "result": {"result": b"\"12345\"".to_vec(), "logs": []}
        });
        assert_eq!(parse_view_result(&ok).unwrap(), serde_json::json!("12345"));
        let err = serde_json::json!({"error": {"code": -32000, "message": "boom"}});
        assert!(parse_view_result(&err).is_err());
        let exec_err = serde_json::json!({"result": {"error": "panicked", "result": []}});
        assert!(parse_view_result(&exec_err).is_err());
    }

    #[test]
    fn parse_pool_shape() {
        let v = serde_json::json!({
            "pool_kind": "SIMPLE_POOL",
            "token_account_ids": ["wrap.near", "usdc.example"],
            "amounts": ["1000", "2000"],
            "total_fee": 30,
            "shares_total_supply": "0"
        });
        let p = parse_pool(42, &v).unwrap();
        assert_eq!(p.pool_id, 42);
        assert_eq!(p.amounts, vec![1000, 2000]);
        assert_eq!(p.total_fee, 30);
    }
}
