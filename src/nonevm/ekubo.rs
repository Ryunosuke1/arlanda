//! Starknet / Ekubo quote + discovery adapter.
//!
//! Sources (official, re-verified live 2026-12-27):
//! - Quoter API guide: ekubo.org/docs/integration-guides/quoter-api —
//!   `GET https://prod-api-quoter.ekubo.org/{chainId}/{amount}/{specified}/{other}`,
//!   no authentication; positive amount = exact input. Starknet mainnet
//!   chain id for the quoter is the decimal `23448594291968334`
//!   (ekubo.org/docs/integration-guides/starknet).
//! - Data API: `https://prod-api.ekubo.org` (OpenAPI at `/openapi.json`) —
//!   `/tokens?chainId=…` token list and `/pair/{chainId}/{a}/{b}/pools`
//!   top-pools discovery. Token addresses below are from that official
//!   token list (native USDC `0x0330…35fb`, *not* bridged USDC.e
//!   `0x053c…368a8` — quoting the bridged token against STRK returns
//!   insufficient liquidity; the native token is the main flow).
//!
//! Execution (not implemented here): Cairo `ILocker` callback on the
//! Ekubo Core singleton; flash accounting means a cycle needs no
//! principal. Quote route nodes carry the `pool_key` needed to encode
//! that callback later.
//!
//! Fee encoding: pool `fee` is a fraction scaled by 2^128
//! (e.g. `170141183460469235273462165868118016` = 0.0005 = 5 bps).

use crate::errors::ArlandaError;
use crate::nonevm::{get_json, json_u128, NonevmQuote, Roundtrip};
use crate::token_id::TokenId;

pub const CHAIN: &str = "starknet";
/// Ekubo quoter/data-API chain id for Starknet mainnet (decimal).
pub const CHAIN_ID: &str = "23448594291968334";
pub const QUOTER_BASE: &str = "https://prod-api-quoter.ekubo.org";
pub const DATA_BASE: &str = "https://prod-api.ekubo.org";

// Official Ekubo token list (prod-api.ekubo.org/tokens), 2026-12-27.
pub const ETH: &str = "0x49d36570d4e46f48e99674bd3fcc84644ddd6b96f7c741b1562b82f9e004dc7";
pub const STRK: &str = "0x4718f5a0fc34cc1af16a1cdee98ffb20c31f5cd61d6ab07201858f4287c938d";
pub const USDC: &str = "0x33068f6539f8e6e6b131e6b2b814e6c34a5224bc66947c47dab9dfee93b35fb";
pub const USDT: &str = "0x68f5c6a61780768455de69077e07e89787839bf8166decfbf92b645209c0fb8";

/// One pool in a quoted route / pair discovery.
#[derive(Debug, Clone)]
pub struct EkuboPool {
    pub token0: String,
    pub token1: String,
    /// Fee in ppm (parts per million), decoded from the 2^128-scaled fee.
    pub fee_ppm: u64,
    pub tick_spacing: u64,
    pub extension: String,
}

/// Decode Ekubo's 2^128-scaled fee fraction to ppm.
pub fn fee_to_ppm(fee_scaled: u128) -> u64 {
    // fee_ppm = fee / 2^128 * 1e6, computed without overflow:
    // (fee >> 64) * 1e6 >> 64 is exact enough at ppm granularity.
    (((fee_scaled >> 64) as f64) * 1e6 / (1u128 << 64) as f64).round() as u64
}

fn parse_pool_key(v: &serde_json::Value) -> Option<EkuboPool> {
    let fee: u128 = v.get("fee")?.as_str()?.parse().ok()?;
    Some(EkuboPool {
        token0: v.get("token0")?.as_str()?.to_string(),
        token1: v.get("token1")?.as_str()?.to_string(),
        fee_ppm: fee_to_ppm(fee),
        tick_spacing: v.get("tick_spacing")?.as_u64()?,
        extension: v
            .get("extension")
            .and_then(|e| e.as_str())
            .unwrap_or("0x0")
            .to_string(),
    })
}

/// Parse a quoter response into (amount_out, block, route pools).
/// Pure function so captured responses can be unit-tested offline.
pub fn parse_quote(v: &serde_json::Value) -> Result<(u128, Option<u64>, Vec<EkuboPool>), ArlandaError> {
    let total = v
        .get("total_calculated")
        .and_then(json_u128)
        .ok_or_else(|| ArlandaError::RpcError(format!("ekubo quote: no total_calculated in {v}")))?;
    let block = v.get("block_number").and_then(|b| b.as_u64());
    let mut pools = Vec::new();
    if let Some(splits) = v.get("splits").and_then(|s| s.as_array()) {
        for split in splits {
            if let Some(route) = split.get("route").and_then(|r| r.as_array()) {
                for node in route {
                    if let Some(pk) = node.get("pool_key") {
                        if let Some(p) = parse_pool_key(pk) {
                            pools.push(p);
                        }
                    }
                }
            }
        }
    }
    Ok((total, block, pools))
}

/// Exact-input quote: sell `amount_in` base units of `token_in` for
/// `token_out` across Ekubo pools (split routes included).
pub async fn quote_exact_in(
    amount_in: u128,
    token_in: &str,
    token_out: &str,
) -> Result<NonevmQuote, ArlandaError> {
    if amount_in == 0 {
        return Err(ArlandaError::Internal("ekubo quote: amount must be non-zero".into()));
    }
    let url = format!("{QUOTER_BASE}/{CHAIN_ID}/{amount_in}/{token_in}/{token_out}");
    let v = get_json(&url).await?;
    let (amount_out, block, pools) = parse_quote(&v)?;
    Ok(NonevmQuote {
        venue: "ekubo",
        token_in: TokenId::generic(CHAIN, token_in),
        token_out: TokenId::generic(CHAIN, token_out),
        amount_in,
        amount_out,
        block,
        route_hops: pools.len(),
        providers: vec!["ekubo".to_string()],
    })
}

/// Top pools for a pair from the data API (discovery).
pub async fn pair_top_pools(token_a: &str, token_b: &str) -> Result<Vec<serde_json::Value>, ArlandaError> {
    let url = format!("{DATA_BASE}/pair/{CHAIN_ID}/{token_a}/{token_b}/pools");
    let v = get_json(&url).await?;
    Ok(v.get("topPools")
        .and_then(|p| p.as_array())
        .cloned()
        .unwrap_or_default())
}

/// Quoted A→B→A roundtrip at `amount_in` base units of A.
pub async fn roundtrip(
    pair_label: &str,
    amount_in: u128,
    token_a: &str,
    token_b: &str,
) -> Result<Roundtrip, ArlandaError> {
    let q1 = quote_exact_in(amount_in, token_a, token_b).await?;
    let q2 = quote_exact_in(q1.amount_out, token_b, token_a).await?;
    Ok(Roundtrip {
        venue: "ekubo",
        pair: pair_label.to_string(),
        amount_in,
        amount_back: q2.amount_out,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fee_decoding() {
        // Live values 2026-12-27: ETH/USDC pool fee = 5 bps, USDC/USDT = 1 bp.
        assert_eq!(fee_to_ppm(170141183460469235273462165868118016), 500);
        assert_eq!(fee_to_ppm(34028236692093847977029636859101184), 100);
        assert_eq!(fee_to_ppm(0), 0);
    }

    #[test]
    fn parse_captured_quote() {
        // Captured live 2026-12-27: 0.1 ETH -> USDC.
        let v: serde_json::Value = serde_json::json!({
            "block_number": 20153557,
            "total_calculated": "159686271",
            "estimated_gas_cost": 4000000,
            "splits": [{
                "amount_specified": "100000000000000000",
                "amount_calculated": "159686271",
                "route": [{"pool_key": {
                    "token0": "0x033068f6539f8e6e6b131e6b2b814e6c34a5224bc66947c47dab9dfee93b35fb",
                    "token1": "0x049d36570d4e46f48e99674bd3fcc84644ddd6b96f7c741b1562b82f9e004dc7",
                    "fee": "170141183460469235273462165868118016",
                    "tick_spacing": 1000,
                    "extension": "0x0000000000000000000000000000000000000000000000000000000000000000"
                }}]
            }]
        });
        let (out, block, pools) = parse_quote(&v).unwrap();
        assert_eq!(out, 159_686_271);
        assert_eq!(block, Some(20153557));
        assert_eq!(pools.len(), 1);
        assert_eq!(pools[0].fee_ppm, 500);
        assert_eq!(pools[0].tick_spacing, 1000);
    }

    #[test]
    fn parse_quote_rejects_error_body() {
        let v = serde_json::json!({"error": "insufficient_liquidity"});
        assert!(parse_quote(&v).is_err());
    }
}
