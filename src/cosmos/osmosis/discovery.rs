//! Osmosis GAMM pool discovery via the LCD (REST) endpoint.
//!
//! Pages through `GET /osmosis/gamm/v1beta1/pools` and builds an
//! [`AnyPool::Cosmos(CosmosPool::OsmosisGamm(..))`] for every 2-asset
//! weighted-product (Balancer) pool that clears a configurable min-reserve
//! floor.
//!
//! The endpoint returns a heterogeneous list (balancer, stableswap, and — for
//! some forks — concentrated-liquidity pools) discriminated by the protobuf
//! `@type` field. We decode permissively and keep only the classic GAMM
//! balancer shape (`pool_assets` + `pool_params.swap_fee`); anything else
//! (CL/stableswap, missing assets, non-2-asset) is skipped rather than failing
//! the whole page.
//!
//! Denoms are interned via [`TokenId::cosmos`] so the resulting pools key their
//! tokens on the shared ecosystem-agnostic identity used by the loop solver.

use serde::Deserialize;

use crate::cosmos::client::CosmosLcdClient;
use crate::cosmos::osmosis::gamm::{GammAsset, OsmosisGammPool};
use crate::cosmos::osmosis::stableswap::{OsmosisStablePool, StableAsset};
use crate::errors::ArlandaError;
use crate::pool::{AnyPool, CosmosPool};
use crate::token_id::TokenId;

/// Page size requested from the LCD `pools` endpoint.
const PAGE_LIMIT: u32 = 500;
/// Hard cap on pages to page through, a safety bound on a huge pool set.
const MAX_PAGES: u32 = 50;
/// Default min-reserve floor (base units, applied to BOTH sides) when
/// `OSMOSIS_MIN_LIQUIDITY` is unset. Filters dust/empty pools.
const DEFAULT_MIN_LIQUIDITY: u128 = 1_000_000;

// ── LCD response shapes ──────────────────────────────────────────────────────
// Everything is permissive: the list mixes pool types, so non-balancer rows
// simply lack `pool_assets`/`pool_params.swap_fee` and are skipped.

#[derive(Deserialize)]
struct PoolsResp {
    #[serde(default)]
    pools: Vec<RawPool>,
    #[serde(default)]
    pagination: Option<Pagination>,
}

#[derive(Deserialize)]
struct Pagination {
    #[serde(default)]
    next_key: Option<String>,
}

#[derive(Deserialize)]
struct RawPool {
    #[serde(rename = "@type", default)]
    type_url: Option<String>,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    pool_params: Option<PoolParams>,
    #[serde(default)]
    pool_assets: Vec<PoolAsset>,
    /// Stableswap pools list their reserves here (a plain coin array) instead of
    /// the weighted `pool_assets`.
    #[serde(default)]
    pool_liquidity: Vec<Coin>,
    /// Per-asset scaling factors for stableswap pools (`sdk.Uint` strings).
    #[serde(default)]
    scaling_factors: Vec<String>,
}

#[derive(Deserialize)]
struct PoolParams {
    /// Swap fee as a Cosmos `sdk.Dec` string, e.g. "0.002000000000000000".
    #[serde(default)]
    swap_fee: Option<String>,
}

#[derive(Deserialize)]
struct PoolAsset {
    token: Coin,
    /// GAMM weight (raw, normalized by the chain), e.g. "536870912000000".
    #[serde(default)]
    weight: Option<String>,
}

#[derive(Deserialize)]
struct Coin {
    denom: String,
    amount: String,
}

/// Parse a Cosmos `sdk.Dec` fee string ("0.002...") into integer basis points.
fn swap_fee_bps(raw: &str) -> Option<u32> {
    let f: f64 = raw.parse().ok()?;
    if !f.is_finite() || f < 0.0 {
        return None;
    }
    Some((f * 10_000.0).round() as u32)
}

/// Build a single [`OsmosisGammPool`] from a raw LCD row, or `None` if the row
/// is not a usable 2-asset weighted pool.
fn build_pool(raw: &RawPool) -> Option<OsmosisGammPool> {
    // Classic GAMM balancer pools carry exactly two weighted assets.
    if raw.pool_assets.len() != 2 {
        return None;
    }
    let pool_id: u64 = raw.id.as_deref()?.parse().ok()?;
    let swap_fee_bps = swap_fee_bps(raw.pool_params.as_ref()?.swap_fee.as_deref()?)?;

    let mut assets = Vec::with_capacity(2);
    for a in &raw.pool_assets {
        let reserve: u128 = a.token.amount.parse().ok()?;
        // Weight ratio is what matters; default to 1 if a fork omits it.
        let weight: u64 = a
            .weight
            .as_deref()
            .and_then(|w| w.parse().ok())
            .unwrap_or(1);
        assets.push(GammAsset {
            token: TokenId::cosmos(&a.token.denom),
            weight,
            reserve,
            // Denom exponent is not on the pools endpoint; the closed-form
            // quote works in raw base units and does not need it.
            exponent: 0,
        });
    }

    Some(OsmosisGammPool {
        pool_id,
        assets,
        swap_fee_bps,
    })
}

/// Build a single [`OsmosisStablePool`] from a raw LCD row, or `None` if the row
/// is not a usable 2-asset stableswap pool. Stableswap pools carry their
/// reserves in `pool_liquidity` and a parallel `scaling_factors` array.
fn build_stable_pool(raw: &RawPool) -> Option<OsmosisStablePool> {
    // We model the 2-asset stableswap shape.
    if raw.pool_liquidity.len() != 2 || raw.scaling_factors.len() != 2 {
        return None;
    }
    let pool_id: u64 = raw.id.as_deref()?.parse().ok()?;
    let swap_fee_bps = swap_fee_bps(raw.pool_params.as_ref()?.swap_fee.as_deref()?)?;

    let mut assets = Vec::with_capacity(2);
    for (i, c) in raw.pool_liquidity.iter().enumerate() {
        let reserve: u128 = c.amount.parse().ok()?;
        let scaling_factor: u64 = raw.scaling_factors[i].parse().ok()?;
        if scaling_factor == 0 {
            return None;
        }
        assets.push(StableAsset {
            token: TokenId::cosmos(&c.denom),
            reserve,
            scaling_factor,
            // Denom exponent is not on the pools endpoint; the closed-form quote
            // works in scaled reserve units and does not need it.
            exponent: 0,
        });
    }

    Some(OsmosisStablePool {
        pool_id,
        assets,
        swap_fee_bps,
    })
}

/// Discover Osmosis GAMM (balancer) pools from an LCD endpoint.
///
/// Pages through the pool list, keeps 2-asset weighted pools whose reserves on
/// BOTH sides clear the min-reserve floor (env `OSMOSIS_MIN_LIQUIDITY`, else
/// [`DEFAULT_MIN_LIQUIDITY`]), and returns them wrapped as
/// [`AnyPool::Cosmos`]. Type-discriminated non-balancer rows are skipped.
pub async fn discover_osmosis_gamm(
    client: &CosmosLcdClient,
) -> Result<Vec<AnyPool>, ArlandaError> {
    let min_liquidity: u128 = std::env::var("OSMOSIS_MIN_LIQUIDITY")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(DEFAULT_MIN_LIQUIDITY);

    let mut out: Vec<AnyPool> = Vec::new();
    let mut next_key: Option<String> = None;

    for _ in 0..MAX_PAGES {
        let path = match &next_key {
            Some(k) => format!(
                "/osmosis/gamm/v1beta1/pools?pagination.limit={PAGE_LIMIT}&pagination.key={}",
                urlencoding_minimal(k)
            ),
            None => format!("/osmosis/gamm/v1beta1/pools?pagination.limit={PAGE_LIMIT}"),
        };

        let resp: PoolsResp = client.get_json(&path).await?;

        for raw in &resp.pools {
            // Skip the pool models we explicitly do not model when the type tag
            // is present. Classic GAMM balancer pools carry the bare
            // `/osmosis.gamm.v1beta1.Pool` type (no "balancer" substring), so we
            // reject by the known non-modeled markers rather than requiring a
            // positive "balancer" match — `build_pool` then validates the
            // 2-asset weighted shape for anything that survives.
            if let Some(t) = &raw.type_url {
                let tl = t.to_lowercase();
                if tl.contains("concentratedliquidity") {
                    // Concentrated-liquidity — discovered via its own endpoint.
                    continue;
                }
                if tl.contains("stableswap") {
                    // Stableswap — modeled via the Solidly scaled-invariant quote.
                    if let Some(pool) = build_stable_pool(raw) {
                        let clears = pool.assets.iter().all(|a| a.reserve >= min_liquidity);
                        if clears {
                            out.push(AnyPool::Cosmos(CosmosPool::OsmosisStable(pool)));
                        }
                    }
                    continue;
                }
            }
            if let Some(pool) = build_pool(raw) {
                let clears = pool
                    .assets
                    .iter()
                    .all(|a| a.reserve >= min_liquidity);
                if clears {
                    out.push(AnyPool::Cosmos(CosmosPool::OsmosisGamm(pool)));
                }
            }
        }

        next_key = resp
            .pagination
            .and_then(|p| p.next_key)
            .filter(|k| !k.is_empty());
        if next_key.is_none() {
            break;
        }
    }

    Ok(out)
}

/// Percent-encode the small set of base64 characters (`+`, `/`, `=`) that the
/// LCD pagination key may contain, so it survives the query string. Avoids a
/// new dependency for this single use.
fn urlencoding_minimal(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '+' => o.push_str("%2B"),
            '/' => o.push_str("%2F"),
            '=' => o.push_str("%3D"),
            _ => o.push(c),
        }
    }
    o
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Pure-decode/build unit test (no network): a balancer row builds, a
    /// CL/non-balancer row is skipped, and a sub-floor row is filtered.
    #[test]
    fn build_pool_decodes_balancer_row() {
        let raw = RawPool {
            type_url: Some("/osmosis.gamm.v1beta1.Pool".into()),
            id: Some("1".into()),
            pool_params: Some(PoolParams {
                swap_fee: Some("0.002000000000000000".into()),
            }),
            pool_assets: vec![
                PoolAsset {
                    token: Coin {
                        denom: "uosmo".into(),
                        amount: "10016544548255".into(),
                    },
                    weight: Some("536870912000000".into()),
                },
                PoolAsset {
                    token: Coin {
                        denom: "ibc/27394FB092D2ECCD56123C74F36E4C1F926001CEADA9CA97EA622B25F41E5EB2".into(),
                        amount: "236101380001".into(),
                    },
                    weight: Some("536870912000000".into()),
                },
            ],
            pool_liquidity: vec![],
            scaling_factors: vec![],
        };
        let p = build_pool(&raw).expect("balancer row should build");
        assert_eq!(p.pool_id, 1);
        assert_eq!(p.swap_fee_bps, 20);
        assert_eq!(p.assets.len(), 2);
        assert_eq!(p.assets[0].token, TokenId::cosmos("uosmo"));
        assert_eq!(p.assets[0].reserve, 10_016_544_548_255);
    }

    #[test]
    fn build_pool_rejects_non_two_asset() {
        let raw = RawPool {
            type_url: Some("/osmosis.concentratedliquidity.v1beta1.Pool".into()),
            id: Some("9".into()),
            pool_params: None,
            pool_assets: vec![],
            pool_liquidity: vec![],
            scaling_factors: vec![],
        };
        assert!(build_pool(&raw).is_none());
    }

    /// A stableswap row builds via `build_stable_pool` (reserves from
    /// `pool_liquidity`, scaling from `scaling_factors`).
    #[test]
    fn build_stable_pool_decodes_stableswap_row() {
        let raw = RawPool {
            type_url: Some("/osmosis.gamm.poolmodels.stableswap.v1beta1.Pool".into()),
            id: Some("1212".into()),
            pool_params: Some(PoolParams {
                swap_fee: Some("0.000500000000000000".into()),
            }),
            pool_assets: vec![],
            pool_liquidity: vec![
                Coin {
                    denom: "ibc/USDC".into(),
                    amount: "5000000000".into(),
                },
                Coin {
                    denom: "ibc/USDT".into(),
                    amount: "5100000000".into(),
                },
            ],
            scaling_factors: vec!["1".into(), "1".into()],
        };
        let p = build_stable_pool(&raw).expect("stableswap row should build");
        assert_eq!(p.pool_id, 1212);
        assert_eq!(p.swap_fee_bps, 5);
        assert_eq!(p.assets.len(), 2);
        assert_eq!(p.assets[0].token, TokenId::cosmos("ibc/USDC"));
        assert_eq!(p.assets[0].reserve, 5_000_000_000);
        assert_eq!(p.assets[0].scaling_factor, 1);
        // Classic balancer builder rejects a stableswap row (no pool_assets).
        assert!(build_pool(&raw).is_none());
        // Near-symmetric stable pool quotes ~1:1.
        assert!(p.quote_out(0, 1_000_000) > 990_000);
    }

    #[test]
    fn swap_fee_bps_parses_dec() {
        assert_eq!(swap_fee_bps("0.002000000000000000"), Some(20));
        assert_eq!(swap_fee_bps("0.003"), Some(30));
        assert_eq!(swap_fee_bps("0.0001"), Some(1));
    }

    /// Gated live test: hit the real Osmosis LCD, discover GAMM pools, and
    /// assert that there is at least one pool and that `uosmo` interns and
    /// appears on some discovered pool. Runs only when `COSMOS_LIVE=1`.
    #[tokio::test]
    async fn osmosis_gamm_discovery_live() {
        if std::env::var("COSMOS_LIVE").is_err() {
            return; // gated
        }
        let client = CosmosLcdClient::new("https://lcd.osmosis.zone");
        let pools = discover_osmosis_gamm(&client).await.unwrap();
        assert!(!pools.is_empty(), "expected > 0 Osmosis GAMM pools");

        let uosmo = TokenId::cosmos("uosmo");
        let has_uosmo = pools.iter().any(|p| match p {
            AnyPool::Cosmos(CosmosPool::OsmosisGamm(g)) => {
                g.assets.iter().any(|a| a.token == uosmo)
            }
            _ => false,
        });
        assert!(has_uosmo, "expected uosmo to appear in discovered pools");
    }
}
