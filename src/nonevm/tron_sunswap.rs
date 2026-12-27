//! Tron / SunSwap read adapter (V2 + V3 Uniswap forks on TVM).
//!
//! Sources (official):
//! - SunSwap V3 contract addresses: docs.sun.io
//!   (`protocols/sunswap-v3/reference/contract`) — Factory
//!   `TThJt8zaJzJMhCEScH7zWKnp5buVZqys9x`, SwapRouter
//!   `TQAvWQpT9H916GckwWDJNhYZvQMkuRL7PN`; Quoter
//!   `TLhZ48yfHygMLM2uZr87zJJusHjGen97gh` and WTRX
//!   `TNUC9Qb1rRpS5CbWLmNMxXBjyFoydXjWFR` from the sun-protocol
//!   deployment config. V3 read functions (`getPool`, pool `slot0`) are
//!   documented at docs.sun.io `protocols/sunswap-v3/reference/functions`.
//! - SunSwap V2 factory `TKWJdrQkqHisa1X8HUdHEfREvTzw4pMAaY` / router
//!   `TXF1xDbVGdxFGbovmmmXvBGu8ZiE3Lq4mR` (router is tagged deprecated
//!   for execution; its read-only `getAmountsOut` remains a valid quote
//!   source — execution would go through the V3 router / smart router).
//! - USDT (TRC-20, 6 decimals): `TR7NHqjeKQxGTCi8q8ZY4pL8otSzgjLj6t`.
//!
//! Reads go through TronGrid `POST /wallet/triggerconstantcontract`
//! (constant calls, no key for low rate; keyed access is recommended
//! for resident use). NOTE: live verification of this adapter was
//! blocked on 2026-12-27 by an approval timeout on the probe command,
//! so unlike Ekubo/Sui the Tron quote path is unit-tested (address
//! codec, ABI parameter encoding, response parsing) but **not yet
//! live-measured** — treat its first live run as the verification step.
//!
//! Execution (not implemented here): one TVM transaction; V2/V3 flash
//! swap with a callback router contract, energy/bandwidth instead of
//! EVM gas. SunSwap V4 exists but its flash/ABI surface is unverified,
//! so it is not wired.

use crate::errors::ArlandaError;
use crate::nonevm::{http_client, NonevmQuote};
use crate::token_id::TokenId;

pub const CHAIN: &str = "tron";
pub const TRONGRID_BASE: &str = "https://api.trongrid.io";

pub const SUNSWAP_V3_FACTORY: &str = "TThJt8zaJzJMhCEScH7zWKnp5buVZqys9x";
pub const SUNSWAP_V3_ROUTER: &str = "TQAvWQpT9H916GckwWDJNhYZvQMkuRL7PN";
pub const SUNSWAP_V3_QUOTER: &str = "TLhZ48yfHygMLM2uZr87zJJusHjGen97gh";
pub const SUNSWAP_V2_FACTORY: &str = "TKWJdrQkqHisa1X8HUdHEfREvTzw4pMAaY";
pub const SUNSWAP_V2_ROUTER: &str = "TXF1xDbVGdxFGbovmmmXvBGu8ZiE3Lq4mR";
pub const WTRX: &str = "TNUC9Qb1rRpS5CbWLmNMxXBjyFoydXjWFR";
pub const USDT: &str = "TR7NHqjeKQxGTCi8q8ZY4pL8otSzgjLj6t";
/// Black-hole address used as the constant-call owner (read-only calls
/// need a syntactically valid owner; this one holds no funds we control).
pub const READ_OWNER: &str = "T9yD14Nj9j7xAB4dbGeiX9h8unkKLxmGkn";

const B58: &[u8] = b"123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz";

/// Decode a Tron base58check address to its 21-byte form (`0x41` + 20
/// bytes). The 4-byte checksum is not verified (no sha256 dependency);
/// the prefix and length are.
pub fn base58_to_tron_bytes(addr: &str) -> Result<[u8; 21], ArlandaError> {
    let mut bytes: Vec<u8> = vec![0];
    for c in addr.bytes() {
        let digit = B58
            .iter()
            .position(|&b| b == c)
            .ok_or_else(|| ArlandaError::Internal(format!("tron address {addr}: bad base58 char")))?;
        let mut carry = digit as u32;
        for b in bytes.iter_mut().rev() {
            carry += 58 * (*b as u32);
            *b = (carry & 0xff) as u8;
            carry >>= 8;
        }
        while carry > 0 {
            bytes.insert(0, (carry & 0xff) as u8);
            carry >>= 8;
        }
    }
    let leading_ones = addr.bytes().take_while(|&c| c == b'1').count();
    let mut raw = vec![0u8; leading_ones];
    raw.extend_from_slice(&bytes);
    if raw.len() != 25 || raw[0] != 0x41 {
        return Err(ArlandaError::Internal(format!(
            "tron address {addr}: decoded {} bytes, prefix {:#04x}",
            raw.len(),
            raw.first().copied().unwrap_or(0)
        )));
    }
    let mut out = [0u8; 21];
    out.copy_from_slice(&raw[..21]);
    Ok(out)
}

/// ABI-encode a Tron address as a 32-byte parameter word (11 zero bytes
/// + 21-byte address), hex without `0x` — the `parameter` format
/// TronGrid's `triggerconstantcontract` expects.
pub fn addr_param(addr: &str) -> Result<String, ArlandaError> {
    let bytes = base58_to_tron_bytes(addr)?;
    Ok(format!("{}{}", "0".repeat(22), alloy::hex::encode(bytes)))
}

pub fn uint_param(v: u128) -> String {
    format!("{v:064x}")
}

/// Extract the first 32-byte word of a `constant_result` as an address
/// word's low 21 bytes (hex, `41…` form). Zero address → `None`.
pub fn parse_address_result(v: &serde_json::Value) -> Option<String> {
    let word = v.get("constant_result")?.as_array()?.first()?.as_str()?;
    if word.len() < 64 {
        return None;
    }
    let addr_hex = &word[22..64];
    if addr_hex.chars().all(|c| c == '0') {
        return None;
    }
    Some(addr_hex.to_string())
}

/// Parse `getAmountsOut` constant result: ABI `uint256[]`.
pub fn parse_amounts_out(v: &serde_json::Value) -> Result<Vec<u128>, ArlandaError> {
    let word = v
        .get("constant_result")
        .and_then(|r| r.as_array())
        .and_then(|a| a.first())
        .and_then(|w| w.as_str())
        .ok_or_else(|| ArlandaError::RpcError(format!("tron getAmountsOut: no constant_result in {v}")))?;
    let bytes = alloy::hex::decode(word)
        .map_err(|e| ArlandaError::RpcError(format!("tron getAmountsOut hex: {e}")))?;
    if bytes.len() < 64 {
        return Err(ArlandaError::RpcError("tron getAmountsOut: short result".into()));
    }
    let word_u128 = |i: usize| -> u128 {
        let mut buf = [0u8; 16];
        buf.copy_from_slice(&bytes[i * 32 + 16..i * 32 + 32]);
        u128::from_be_bytes(buf)
    };
    // word0 = offset (32), word1 = length, then elements.
    let len = word_u128(1) as usize;
    if bytes.len() < 64 + len * 32 {
        return Err(ArlandaError::RpcError("tron getAmountsOut: truncated array".into()));
    }
    Ok((0..len).map(|i| word_u128(2 + i)).collect())
}

async fn trigger_constant(
    contract: &str,
    selector: &str,
    parameter: &str,
) -> Result<serde_json::Value, ArlandaError> {
    let body = serde_json::json!({
        "owner_address": READ_OWNER,
        "contract_address": contract,
        "function_selector": selector,
        "parameter": parameter,
        "visible": true,
    });
    let resp = http_client()?
        .post(format!("{TRONGRID_BASE}/wallet/triggerconstantcontract"))
        .json(&body)
        .send()
        .await
        .map_err(|e| ArlandaError::RpcError(format!("trongrid {selector}: {e}")))?;
    let status = resp.status();
    let text = resp
        .text()
        .await
        .map_err(|e| ArlandaError::RpcError(format!("trongrid {selector} body: {e}")))?;
    if !status.is_success() {
        return Err(ArlandaError::RpcError(format!(
            "trongrid {selector}: HTTP {status}: {}",
            text.chars().take(300).collect::<String>()
        )));
    }
    serde_json::from_str(&text)
        .map_err(|e| ArlandaError::RpcError(format!("trongrid {selector} json: {e}")))
}

/// SunSwap V3 pool for (token_a, token_b, fee_ppm) as `41…` hex, or
/// `None` when no pool exists at that fee tier.
pub async fn v3_pool(token_a: &str, token_b: &str, fee_ppm: u32) -> Result<Option<String>, ArlandaError> {
    let param = format!(
        "{}{}{}",
        addr_param(token_a)?,
        addr_param(token_b)?,
        uint_param(fee_ppm as u128)
    );
    let v = trigger_constant(SUNSWAP_V3_FACTORY, "getPool(address,address,uint24)", &param).await?;
    Ok(parse_address_result(&v))
}

/// SunSwap V2 exact-input quote over a 2-token path via the router's
/// read-only `getAmountsOut`.
pub async fn v2_quote_exact_in(
    amount_in: u128,
    token_in: &str,
    token_out: &str,
) -> Result<NonevmQuote, ArlandaError> {
    if amount_in == 0 {
        return Err(ArlandaError::Internal("sunswap v2 quote: amount must be non-zero".into()));
    }
    // getAmountsOut(uint256,address[]): amount, offset=64, len=2, a, b.
    let param = format!(
        "{}{}{}{}{}",
        uint_param(amount_in),
        uint_param(64),
        uint_param(2),
        addr_param(token_in)?,
        addr_param(token_out)?
    );
    let v = trigger_constant(SUNSWAP_V2_ROUTER, "getAmountsOut(uint256,address[])", &param).await?;
    let amounts = parse_amounts_out(&v)?;
    let amount_out = *amounts
        .last()
        .ok_or_else(|| ArlandaError::RpcError("sunswap v2 quote: empty amounts".into()))?;
    Ok(NonevmQuote {
        venue: "sunswap_v2",
        token_in: TokenId::generic(CHAIN, token_in),
        token_out: TokenId::generic(CHAIN, token_out),
        amount_in,
        amount_out,
        block: None,
        route_hops: 1,
        providers: vec!["sunswap_v2".to_string()],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base58_black_hole_is_zero_address() {
        // T9yD14Nj9j7xAB4dbGeiX9h8unkKLxmGkn is Tron's black-hole
        // address: 0x41, then 19 zero bytes and a final 0x01.
        let b = base58_to_tron_bytes(READ_OWNER).unwrap();
        assert_eq!(b[0], 0x41);
        assert!(b[1..20].iter().all(|&x| x == 0));
        assert_eq!(b[20], 1);
    }

    #[test]
    fn base58_known_addresses_decode() {
        for a in [SUNSWAP_V3_FACTORY, SUNSWAP_V3_ROUTER, WTRX, USDT] {
            let b = base58_to_tron_bytes(a).unwrap();
            assert_eq!(b[0], 0x41, "{a}");
            assert!(b[1..].iter().any(|&x| x != 0), "{a}");
        }
        assert!(base58_to_tron_bytes("not-an-address!").is_err());
        assert!(base58_to_tron_bytes("T123").is_err());
    }

    #[test]
    fn addr_param_shape() {
        let p = addr_param(READ_OWNER).unwrap();
        assert_eq!(p.len(), 64);
        assert_eq!(p, format!("{}41{}01", "0".repeat(22), "0".repeat(38)));
    }

    #[test]
    fn parse_amounts_out_abi() {
        // offset=32, len=2, [1000000, 5745383]
        let word = format!(
            "{:064x}{:064x}{:064x}{:064x}",
            32u128, 2u128, 1_000_000u128, 5_745_383u128
        );
        let v = serde_json::json!({"constant_result": [word]});
        assert_eq!(parse_amounts_out(&v).unwrap(), vec![1_000_000, 5_745_383]);
    }

    #[test]
    fn parse_address_result_zero_is_none() {
        let v = serde_json::json!({"constant_result": ["0".repeat(64)]});
        assert_eq!(parse_address_result(&v), None);
        let word = format!("{}41{}", "0".repeat(22), "ab".repeat(20));
        let v = serde_json::json!({"constant_result": [word]});
        assert_eq!(parse_address_result(&v).unwrap(), format!("41{}", "ab".repeat(20)));
    }
}
