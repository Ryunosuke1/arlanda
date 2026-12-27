//! Aptos adapter — documented, not yet quoting.
//!
//! Status: ThalaSwap (weighted/stable/CL pools) is Aptos' main DEX and
//! ships a router SDK (`@thalalabs/router-sdk`, ThalaLabs/thala-router)
//! that routes over ≤3 hops by reading pool state from a fullnode. What
//! is *not* yet verified from a primary source is an on-chain lens/quote
//! entry point (address + function) that a Rust adapter can call
//! directly, nor Thala's flash-loan surface. Per this repo's rule
//! (no guessed addresses), this module therefore provides only:
//!
//! - the official fullnode endpoint + a generic view-function client
//!   (`POST /v1/view`, Aptos REST API), and
//! - the APT coin type constant.
//!
//! Next step to make this a quote adapter: pin Thala's lens/router
//! addresses from ThalaLabs' own deployment records, verify them with
//! view calls (pool enumeration + a quote both directions), then add
//! `quote_exact_in` in the same shape as the other adapters. Execution
//! would be a Move entry-function composition in one transaction
//! (atomic); flash sourcing is unverified, so assume own-capital until
//! proven otherwise.

use crate::errors::ArlandaError;
use crate::nonevm::http_client;

pub const CHAIN: &str = "aptos";
pub const FULLNODE_BASE: &str = "https://fullnode.mainnet.aptoslabs.com/v1";
/// Native APT coin type (8 decimals).
pub const APT: &str = "0x1::aptos_coin::AptosCoin";

/// Call a Move view function via the fullnode REST API.
/// `function` is `"<address>::<module>::<name>"`; returns the JSON array
/// of return values.
pub async fn view_function(
    function: &str,
    type_arguments: &[&str],
    arguments: serde_json::Value,
) -> Result<serde_json::Value, ArlandaError> {
    let body = serde_json::json!({
        "function": function,
        "type_arguments": type_arguments,
        "arguments": arguments,
    });
    let resp = http_client()?
        .post(format!("{FULLNODE_BASE}/view"))
        .json(&body)
        .send()
        .await
        .map_err(|e| ArlandaError::RpcError(format!("aptos view {function}: {e}")))?;
    let status = resp.status();
    let text = resp
        .text()
        .await
        .map_err(|e| ArlandaError::RpcError(format!("aptos view {function} body: {e}")))?;
    if !status.is_success() {
        return Err(ArlandaError::RpcError(format!(
            "aptos view {function}: HTTP {status}: {}",
            text.chars().take(300).collect::<String>()
        )));
    }
    serde_json::from_str(&text)
        .map_err(|e| ArlandaError::RpcError(format!("aptos view {function} json: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constants_are_well_formed() {
        assert!(FULLNODE_BASE.starts_with("https://"));
        assert_eq!(APT, "0x1::aptos_coin::AptosCoin");
    }
}
