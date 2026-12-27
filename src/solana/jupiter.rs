//! Jupiter as a **validation oracle only**.
//!
//! Jupiter is an aggregator: its quote already routes over the Raydium /
//! Orca (and other) pools this adapter discovers. Putting Jupiter itself in
//! the topology would double-count that liquidity and invent cycles through
//! the aggregator's own route. Instead, quotes here are the independent
//! cross-check for our pool math: for a given mint pair and size, Jupiter's
//! best-route `outAmount` should be >= any single discovered pool's quote
//! (it can split across venues), and close to it when one pool dominates.
//! A discovered-pool quote materially ABOVE Jupiter's is a red flag for
//! stale reserves / wrong fee / wrong curve — exactly the phantom-cycle
//! failure mode the analytic ranking must not forward as an opportunity.
//!
//! The swap-transaction builder exists solely so a Jupiter route can be
//! `simulateTransaction`-checked; nothing here broadcasts.

use serde_json::{json, Value};

use crate::errors::ArlandaError;
use crate::token_id::base58_encode;

pub const DEFAULT_JUPITER_BASE: &str = "https://lite-api.jup.ag/swap/v1";

#[derive(Clone)]
pub struct JupiterOracle {
    base: String,
    http: reqwest::Client,
}

/// One Jupiter quote (exact-in).
#[derive(Debug, Clone)]
pub struct JupiterQuote {
    pub in_amount: u64,
    pub out_amount: u64,
    pub price_impact_pct: f64,
    /// Route leg labels (e.g. "Raydium CLMM", "Orca Whirlpool"), in order.
    pub route_labels: Vec<String>,
    /// Raw quote JSON, kept for the swap-tx builder.
    pub raw: Value,
}

impl JupiterOracle {
    pub fn new(base: &str) -> Self {
        Self { base: base.trim_end_matches('/').to_string(), http: reqwest::Client::new() }
    }

    pub fn from_env() -> Self {
        let base = std::env::var("JUPITER_API_BASE")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_JUPITER_BASE.to_string());
        Self::new(&base)
    }

    pub async fn quote(
        &self,
        input_mint: &[u8; 32],
        output_mint: &[u8; 32],
        amount_in: u64,
        slippage_bps: u32,
    ) -> Result<JupiterQuote, ArlandaError> {
        let url = format!(
            "{}/quote?inputMint={}&outputMint={}&amount={}&slippageBps={}",
            self.base,
            base58_encode(input_mint),
            base58_encode(output_mint),
            amount_in,
            slippage_bps
        );
        let resp = self
            .http
            .get(&url)
            .send()
            .await
            .map_err(|e| ArlandaError::Internal(format!("jupiter quote: {e}")))?;
        let v: Value = resp
            .json()
            .await
            .map_err(|e| ArlandaError::Internal(format!("jupiter quote decode: {e}")))?;
        parse_quote(v)
    }

    /// Build the serialized swap transaction for `quote` and `user`
    /// (base64). For `simulateTransaction` validation only — the caller
    /// must not broadcast it (this adapter never sends).
    pub async fn build_swap_transaction(
        &self,
        quote: &JupiterQuote,
        user: &[u8; 32],
    ) -> Result<Vec<u8>, ArlandaError> {
        let body = json!({
            "quoteResponse": quote.raw,
            "userPublicKey": base58_encode(user),
            "wrapAndUnwrapSol": true,
            "dynamicComputeUnitLimit": true,
        });
        let resp = self
            .http
            .post(format!("{}/swap", self.base))
            .json(&body)
            .send()
            .await
            .map_err(|e| ArlandaError::Internal(format!("jupiter swap: {e}")))?;
        let v: Value = resp
            .json()
            .await
            .map_err(|e| ArlandaError::Internal(format!("jupiter swap decode: {e}")))?;
        let tx = v["swapTransaction"]
            .as_str()
            .ok_or_else(|| ArlandaError::Internal(format!("jupiter swap: no tx in {v}")))?;
        super::rpc::base64_decode(tx)
            .ok_or_else(|| ArlandaError::Internal("jupiter swap: bad base64 tx".into()))
    }
}

fn parse_quote(v: Value) -> Result<JupiterQuote, ArlandaError> {
    let parse_u64 = |k: &str| {
        v[k].as_str()
            .and_then(|s| s.parse::<u64>().ok())
            .ok_or_else(|| ArlandaError::Internal(format!("jupiter quote: missing {k} in {v}")))
    };
    let route_labels = v["routePlan"]
        .as_array()
        .map(|legs| {
            legs.iter()
                .filter_map(|l| l["swapInfo"]["label"].as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    Ok(JupiterQuote {
        in_amount: parse_u64("inAmount")?,
        out_amount: parse_u64("outAmount")?,
        price_impact_pct: v["priceImpactPct"]
            .as_str()
            .and_then(|s| s.parse::<f64>().ok())
            .unwrap_or(0.0),
        route_labels,
        raw: v,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_quote_shape() {
        let v = json!({
            "inputMint": "So11111111111111111111111111111111111111112",
            "inAmount": "1000000000",
            "outputMint": "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v",
            "outAmount": "149500000",
            "priceImpactPct": "0.01",
            "routePlan": [{"swapInfo": {"label": "Raydium CLMM"}, "percent": 100}]
        });
        let q = parse_quote(v).unwrap();
        assert_eq!(q.in_amount, 1_000_000_000);
        assert_eq!(q.out_amount, 149_500_000);
        assert_eq!(q.route_labels, vec!["Raydium CLMM".to_string()]);
        assert!(parse_quote(json!({"error": "no route"})).is_err());
    }
}
