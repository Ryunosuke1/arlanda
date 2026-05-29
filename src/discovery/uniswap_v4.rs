use alloy::primitives::{Address, B256, U256};
use alloy::providers::Provider;
use serde::{Deserialize, Serialize};
use crate::errors::ArlandaError;
use crate::engine::Chain;
use crate::pool::AnyPool;
use crate::pools::UniswapV4Pool;
use super::PoolDiscovery;

pub struct UniswapV4Discovery {
    pub subgraph_url: String,
}

impl UniswapV4Discovery {
    pub fn new(subgraph_url: &str) -> Self {
        Self { subgraph_url: subgraph_url.to_string() }
    }
}

#[derive(Serialize)]
struct GraphQLQuery {
    query: String,
}

#[derive(Deserialize)]
struct SubgraphResponse {
    data: Option<SubgraphData>,
    errors: Option<Vec<serde_json::Value>>,
}

#[derive(Deserialize)]
struct SubgraphData {
    pools: Vec<SubgraphPool>,
}

#[derive(Deserialize)]
struct SubgraphPool {
    /// V4 PoolId — 32-byte hex (the keccak of the PoolKey), not an address.
    id: String,
    token0: SubgraphToken,
    token1: SubgraphToken,
    #[serde(rename = "feeTier")]
    fee_tier: Option<String>,
    #[serde(rename = "tickSpacing")]
    tick_spacing: Option<String>,
    hooks: Option<String>,
    #[serde(rename = "sqrtPrice")]
    sqrt_price: Option<String>,
    liquidity: Option<String>,
    tick: Option<String>,
}

#[derive(Deserialize)]
struct SubgraphToken {
    id: String,
    #[serde(default)]
    decimals: Option<String>,
}

impl PoolDiscovery for UniswapV4Discovery {
    async fn discover<P: Provider + Clone + 'static>(&self, _provider: &P, chain: Chain) -> Result<Vec<AnyPool>, ArlandaError> {
        // V4 dynamic-fee sentinel (LPFeeLibrary.DYNAMIC_FEE_FLAG): the feeTier
        // field is 0x800000, and the real fee is decided by the hook at swap
        // time. Our closed-form compute_delta needs a known static fee, so these
        // pools can't be modelled by the solver and are skipped.
        const DYNAMIC_FEE_FLAG: u32 = 0x800000;

        let client = reqwest::Client::new();
        let mut pools: Vec<AnyPool> = Vec::new();
        let mut skipped_hooked = 0usize;
        let mut skipped_dynamic_fee = 0usize;
        let mut skip = 0;
        let limit = 1000;

        // Order by USD TVL (most-liquid first) but keep the threshold at 0: on
        // chains without a price oracle (e.g. Sepolia) the subgraph's USD TVL is
        // unreliable, so a high threshold silently drops real pools. The engine's
        // on-chain liquidity floor and Quoter validation are the real quality gate.
        loop {
            // V4 subgraph: `Pool` entity keyed by bytes32 id, with tickSpacing/hooks.
            let query = format!(r#"{{
                pools(first: {}, skip: {}, orderBy: totalValueLockedUSD, orderDirection: desc, where: {{ totalValueLockedUSD_gt: 0 }}) {{
                    id
                    token0 {{ id decimals }}
                    token1 {{ id decimals }}
                    feeTier
                    tickSpacing
                    hooks
                    sqrtPrice
                    liquidity
                    tick
                }}
            }}"#, limit, skip);

            let response = client
                .post(&self.subgraph_url)
                .json(&GraphQLQuery { query })
                .send()
                .await
                .map_err(|e| ArlandaError::RpcError(format!("The Graph request failed: {}", e)))?;

            let data: SubgraphResponse = response
                .json()
                .await
                .map_err(|e| ArlandaError::RpcError(format!("Failed to parse V4 Subgraph response: {}", e)))?;

            if let Some(errors) = &data.errors {
                if !errors.is_empty() {
                    return Err(ArlandaError::RpcError(format!("V4 Subgraph errors: {:?}", errors)));
                }
            }
            let subgraph_data = data.data.ok_or_else(|| ArlandaError::RpcError("No data in V4 Subgraph response".to_string()))?;
            let len = subgraph_data.pools.len();

            for pool in subgraph_data.pools {
                // PoolId is a 32-byte value. Parse hex (with or without 0x).
                let id_hex = pool.id.trim_start_matches("0x");
                let pool_id = match B256::from_str_radix_hex(id_hex) {
                    Some(b) => b,
                    None => {
                        tracing::debug!("V4 discovery: skipping pool with bad id {}", pool.id);
                        continue;
                    }
                };
                // V4 uses native ETH as Currency address(0); parse handles it.
                let Ok(token0) = pool.token0.id.parse::<Address>() else { continue };
                let Ok(token1) = pool.token1.id.parse::<Address>() else { continue };
                let token0_decimals = pool.token0.decimals.and_then(|d| d.parse().ok()).unwrap_or(18);
                let token1_decimals = pool.token1.decimals.and_then(|d| d.parse().ok()).unwrap_or(18);
                let fee_ppm = pool.fee_tier.and_then(|f| f.parse().ok()).unwrap_or(3000u32);
                // Dynamic-fee pools: feeTier is the 0x800000 sentinel, not a real
                // ppm fee — the solver can't use it. Skip before constructing.
                if fee_ppm == DYNAMIC_FEE_FLAG {
                    skipped_dynamic_fee += 1;
                    continue;
                }
                let tick_spacing = pool.tick_spacing.and_then(|t| t.parse().ok()).unwrap_or(60i32);
                let hooks = pool.hooks.and_then(|h| h.parse().ok()).unwrap_or(Address::ZERO);
                let sqrt_price = pool.sqrt_price.and_then(|s| s.parse::<u128>().ok()).map(U256::from).unwrap_or(U256::ZERO);
                let liquidity = pool.liquidity.and_then(|l| l.parse().ok()).unwrap_or(0u128);
                let tick = pool.tick.and_then(|t| t.parse().ok()).unwrap_or(0i32);

                let v4 = UniswapV4Pool::new(
                    chain, pool_id, token0, token1,
                    token0_decimals, token1_decimals,
                    sqrt_price, liquidity, tick, fee_ppm, tick_spacing, hooks,
                );

                // Skip pools whose hook can override the swap delta — our
                // V3-style closed-form math (used by the solver's compute_delta)
                // would be wrong for them. Only the V4 Quoter could quote these,
                // but the solver needs a closed form, so exclude for now.
                if v4.has_custom_swap_math() {
                    skipped_hooked += 1;
                    continue;
                }

                pools.push(AnyPool::UniswapV4(v4));
            }

            if len < limit || skip + limit >= 5000 {
                break;
            }
            skip += limit;
        }

        if skipped_hooked > 0 || skipped_dynamic_fee > 0 {
            tracing::info!(
                "UniswapV4 discovery: {} pools usable, {} skipped (custom-math hooks), {} skipped (dynamic fee)",
                pools.len(), skipped_hooked, skipped_dynamic_fee
            );
        }
        Ok(pools)
    }
}

/// Minimal hex → B256 parser (32 bytes). Returns None on bad input.
trait FromHex {
    fn from_str_radix_hex(s: &str) -> Option<B256>;
}
impl FromHex for B256 {
    fn from_str_radix_hex(s: &str) -> Option<B256> {
        if s.len() != 64 {
            return None;
        }
        let mut out = [0u8; 32];
        for i in 0..32 {
            out[i] = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok()?;
        }
        Some(B256::from(out))
    }
}
