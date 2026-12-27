//! Sui / Cetus aggregator quote adapter.
//!
//! Sources (official, re-verified live 2026-12-27):
//! - Cetus aggregator SDK (`@cetusprotocol/aggregator-sdk`, CetusProtocol/
//!   aggregator repo): route discovery is
//!   `GET {endpoint}/find_routes?from={coin}&target={coin}&amount={n}&by_amount_in={bool}&v={SDK_VERSION}`.
//!   The `router_v3` endpoint rejects requests without a current `v`
//!   (`code 4000 version too low`); with `v=1010106` it answers. This
//!   resolves the 2026-12-23 survey's unverified `code 5010` result,
//!   which came from a request shape the current endpoint no longer
//!   accepts. `router_v2` also answers but with worse routes.
//! - Native USDC coin type: Circle's USDC contract-address page /
//!   docs.sui.io stablecoins page. SUI is `0x2::sui::SUI`.
//!
//! The aggregator routes across ~30 Sui DEXes (Cetus CLMM, DeepBook,
//! Turbos, Aftermath, …) and splits across paths, so a quote here is a
//! multi-DEX *upper-bound* leg price. A cycle leg that must execute
//! inside one PTB with a flash receipt (Cetus `flash_swap`, DeepBook
//! flash loan at 0 fee) needs the per-pool breakdown in `paths`, which
//! [`parse_quote`] preserves as provider/hop counts.
//!
//! Execution (not implemented here): PTB composition; the aggregator
//! SDK's `fastRouterSwap` builds it in TypeScript — a Rust PTB encoder
//! is the remaining work, not the quote path.

use crate::errors::ArlandaError;
use crate::nonevm::{get_json, json_u128, NonevmQuote, Roundtrip};
use crate::token_id::TokenId;

pub const CHAIN: &str = "sui";
pub const ENDPOINT: &str = "https://api-sui.cetus.zone/router_v3";
/// Aggregator SDK version the router_v3 endpoint requires (`v` param).
pub const SDK_VERSION: &str = "1010106";

pub const SUI: &str = "0x2::sui::SUI";
/// Circle native USDC on Sui (6 decimals).
pub const USDC: &str =
    "0xdba34672e30cb065b1f93e3ab55318768fd6fef66c15942c9f7cb846e2f900e7::usdc::USDC";

/// Percent-encode a coin type for a query string (`::` and hex only need
/// `:` escaped for strict servers; keep it minimal and explicit).
fn enc(s: &str) -> String {
    s.replace(':', "%3A")
}

/// Parse a `find_routes` response into (amount_out, hops, providers).
/// Handles router_v3 (`data.paths[]`) and router_v2
/// (`data.routes[].path[]`) shapes. Pure for offline tests.
pub fn parse_quote(v: &serde_json::Value) -> Result<(u128, usize, Vec<String>), ArlandaError> {
    let code = v.get("code").and_then(|c| c.as_i64()).unwrap_or(-1);
    if code != 200 {
        let msg = v.get("msg").and_then(|m| m.as_str()).unwrap_or("");
        return Err(ArlandaError::RpcError(format!("cetus find_routes code {code}: {msg}")));
    }
    let data = v
        .get("data")
        .ok_or_else(|| ArlandaError::RpcError("cetus find_routes: no data".into()))?;
    let amount_out = data
        .get("amount_out")
        .and_then(json_u128)
        .ok_or_else(|| ArlandaError::RpcError("cetus find_routes: no amount_out".into()))?;
    let mut hops = 0usize;
    let mut providers: Vec<String> = Vec::new();
    let mut push = |p: &serde_json::Value, hops: &mut usize, providers: &mut Vec<String>| {
        *hops += 1;
        if let Some(name) = p.get("provider").and_then(|x| x.as_str()) {
            if !providers.iter().any(|x| x == name) {
                providers.push(name.to_string());
            }
        }
    };
    if let Some(paths) = data.get("paths").and_then(|p| p.as_array()) {
        for p in paths {
            push(p, &mut hops, &mut providers);
        }
    }
    if let Some(routes) = data.get("routes").and_then(|r| r.as_array()) {
        for r in routes {
            if let Some(path) = r.get("path").and_then(|p| p.as_array()) {
                for p in path {
                    push(p, &mut hops, &mut providers);
                }
            }
        }
    }
    Ok((amount_out, hops, providers))
}

/// Exact-input aggregator quote: sell `amount_in` base units of
/// `coin_in` for `coin_out`.
pub async fn quote_exact_in(
    amount_in: u128,
    coin_in: &str,
    coin_out: &str,
) -> Result<NonevmQuote, ArlandaError> {
    if amount_in == 0 {
        return Err(ArlandaError::Internal("cetus quote: amount must be non-zero".into()));
    }
    let url = format!(
        "{ENDPOINT}/find_routes?from={}&target={}&amount={amount_in}&by_amount_in=true&v={SDK_VERSION}",
        enc(coin_in),
        enc(coin_out)
    );
    let v = get_json(&url).await?;
    let (amount_out, hops, providers) = parse_quote(&v)?;
    Ok(NonevmQuote {
        venue: "cetus_aggregator",
        token_in: TokenId::generic(CHAIN, coin_in),
        token_out: TokenId::generic(CHAIN, coin_out),
        amount_in,
        amount_out,
        block: None,
        route_hops: hops,
        providers,
    })
}

/// Quoted A→B→A roundtrip at `amount_in` base units of A.
pub async fn roundtrip(
    pair_label: &str,
    amount_in: u128,
    coin_a: &str,
    coin_b: &str,
) -> Result<Roundtrip, ArlandaError> {
    let q1 = quote_exact_in(amount_in, coin_a, coin_b).await?;
    let q2 = quote_exact_in(q1.amount_out, coin_b, coin_a).await?;
    Ok(Roundtrip {
        venue: "cetus_aggregator",
        pair: pair_label.to_string(),
        amount_in,
        amount_back: q2.amount_out,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_captured_v3_quote() {
        // Captured live 2026-12-27 (trimmed): 10 SUI -> USDC via router_v3.
        let v: serde_json::Value = serde_json::json!({
            "code": 200, "msg": "Success",
            "data": {
                "amount_in": 10000000000u64, "amount_out": 5759205,
                "paths": [
                    {"provider": "CETUS", "amount_in": 2000000000u64, "amount_out": 1155898},
                    {"provider": "DEEPBOOKV3", "amount_in": 8000000000u64, "amount_out": 4603307}
                ]
            }
        });
        let (out, hops, providers) = parse_quote(&v).unwrap();
        assert_eq!(out, 5_759_205);
        assert_eq!(hops, 2);
        assert_eq!(providers, vec!["CETUS".to_string(), "DEEPBOOKV3".to_string()]);
    }

    #[test]
    fn parse_captured_v2_quote() {
        // Captured live 2026-12-27 (trimmed): router_v2 shape.
        let v: serde_json::Value = serde_json::json!({
            "code": 200, "msg": "Success",
            "data": {
                "amount_in": 10000000000u64, "amount_out": 5745383,
                "routes": [{"path": [{"provider": "AFTERMATH", "amount_out": 5745383}]}]
            }
        });
        let (out, hops, providers) = parse_quote(&v).unwrap();
        assert_eq!(out, 5_745_383);
        assert_eq!(hops, 1);
        assert_eq!(providers, vec!["AFTERMATH".to_string()]);
    }

    #[test]
    fn parse_error_codes() {
        // The exact failure shapes seen live: version gate and no-route.
        for (code, msg) in [(4000, "version too low"), (5010, "liquidity is not enough")] {
            let v = serde_json::json!({"code": code, "msg": msg});
            assert!(parse_quote(&v).is_err());
        }
    }
}
