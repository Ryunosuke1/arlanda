//! iZiSwap (iZUMi) pool discovery via the iZUMi ZKsync subgraph.
//!
//! The subgraph is a Uniswap-V3-style fork: `pools { id, tokenX{..}, tokenY{..},
//! feeTier }`, with `tokenX < tokenY` (iZiSwap's invariant) already enforced by the
//! indexer, so we keep that order (`tokens[0]=tokenX`). Pools are constructed empty
//! (sqrtPrice/liquidity/tick) and hydrated by the on-chain `state()` refresh; the
//! exact amount-out comes from the iZiSwap Quoter at validation time.
//!
//! ZKsync has only a handful of active iZiSwap pools, so we page by id cursor with
//! no TVL where-filter (the engine's liquidity filter trims dust) — this also avoids
//! depending on the subgraph's USD field name.

use alloy::primitives::{Address, U256};
use alloy::providers::Provider;
use serde::{Deserialize, Serialize};
use crate::errors::ArlandaError;
use crate::engine::Chain;
use crate::pool::AnyPool;
use crate::pools::IziSwapPool;
use super::PoolDiscovery;

pub struct IzumiDiscovery {
    pub subgraph_url: String,
    /// iZiSwap Quoter (no-limit variant) applied to every discovered pool.
    pub quoter: Address,
}

impl IzumiDiscovery {
    pub fn new(subgraph_url: &str, quoter: Address) -> Self {
        Self { subgraph_url: subgraph_url.to_string(), quoter }
    }
}

#[derive(Serialize)]
struct GraphQLQuery {
    query: String,
}

#[derive(Deserialize)]
struct SubgraphResponse {
    data: SubgraphData,
}

#[derive(Deserialize)]
struct SubgraphData {
    pools: Vec<SubgraphPool>,
}

#[derive(Deserialize)]
struct SubgraphPool {
    id: String,
    #[serde(rename = "tokenX")]
    token_x: SubgraphToken,
    #[serde(rename = "tokenY")]
    token_y: SubgraphToken,
    #[serde(rename = "feeTier")]
    fee_tier: String,
}

#[derive(Deserialize)]
struct SubgraphToken {
    id: String,
    decimals: String,
}

impl PoolDiscovery for IzumiDiscovery {
    async fn discover<P: Provider + Clone + 'static>(&self, _provider: &P, chain: Chain) -> Result<Vec<AnyPool>, ArlandaError> {
        let client = reqwest::Client::new();
        let mut pools: Vec<AnyPool> = Vec::new();
        let limit = 1000;
        let mut cursor = String::from("0x0000000000000000000000000000000000000000");
        loop {
            let query = format!(r#"{{
                pools(first: {limit}, orderBy: id, orderDirection: asc, where: {{ id_gt: "{cursor}" }}) {{
                    id
                    tokenX {{ id decimals }}
                    tokenY {{ id decimals }}
                    feeTier
                }}
            }}"#);

            let response = client
                .post(&self.subgraph_url)
                .json(&GraphQLQuery { query })
                .send()
                .await
                .map_err(|e| ArlandaError::RpcError(format!("iZUMi subgraph request failed: {}", e)))?;
            let response_text = response
                .text()
                .await
                .map_err(|e| ArlandaError::RpcError(format!("iZUMi subgraph response text failed: {}", e)))?;

            let data: SubgraphResponse = serde_json::from_str(&response_text)
                .map_err(|e| {
                    tracing::error!("iZUMi subgraph JSON decode error: {}. Raw: {}", e, response_text);
                    ArlandaError::RpcError(format!("Failed to parse iZUMi subgraph response: {}", e))
                })?;

            let len = data.data.pools.len();
            if let Some(last) = data.data.pools.last() {
                cursor = last.id.clone();
            }

            for pool in data.data.pools {
                let id = match pool.id.parse::<Address>() { Ok(a) => a, Err(_) => continue };
                let token_x = match pool.token_x.id.parse::<Address>() { Ok(a) => a, Err(_) => continue };
                let token_y = match pool.token_y.id.parse::<Address>() { Ok(a) => a, Err(_) => continue };
                let dx = pool.token_x.decimals.parse::<u8>().unwrap_or(18);
                let dy = pool.token_y.decimals.parse::<u8>().unwrap_or(18);
                let fee_ppm = pool.fee_tier.parse::<u32>().unwrap_or(3000);

                pools.push(AnyPool::IziSwap(IziSwapPool::new(
                    chain, id, token_x, token_y, dx, dy,
                    U256::ZERO, 0, 0, // hydrated by on-chain refresh
                    fee_ppm,
                    self.quoter,
                )));
            }

            if len < limit {
                break;
            }
        }

        tracing::info!("izumi: discovered {} iZiSwap pool(s)", pools.len());
        Ok(pools)
    }
}
