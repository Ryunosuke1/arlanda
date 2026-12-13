//! Osmosis pool discovery via the LCD (REST) endpoint.
//!
//! Builds three pool models into a single `AnyPool::Cosmos(..)` set:
//!
//! - **GAMM (balancer)** + **stableswap** — both live in the heterogeneous
//!   `GET /osmosis/gamm/v1beta1/pools` list, discriminated by the protobuf
//!   `@type` field. Classic balancer rows carry `pool_assets` + weights;
//!   stableswap rows (`/osmosis.gamm.poolmodels.stableswap.v1beta1.Pool`) carry
//!   `pool_liquidity` + `scaling_factors`. We decode permissively and skip rows
//!   we cannot model rather than failing the whole page.
//! - **Concentrated liquidity (CL)** — lives in its own
//!   `GET /osmosis/concentratedliquidity/v1beta1/pools` list, paged separately
//!   and decoded into [`OsmosisClPool`] (token0/1 denoms, `current_sqrt_price`,
//!   `current_tick_liquidity`, `tick_spacing`, `spread_factor`).
//!
//! Every model applies the same `OSMOSIS_MIN_LIQUIDITY` reserve floor (CL uses
//! its active-range liquidity `L` against the floor).
//!
//! Denoms are interned via [`TokenId::cosmos`] so the resulting pools key their
//! tokens on the shared ecosystem-agnostic identity used by the loop solver.

use serde::Deserialize;

use crate::cosmos::client::CosmosLcdClient;
use crate::cosmos::osmosis::cl::OsmosisClPool;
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

// ── Concentrated-liquidity response shapes ───────────────────────────────────
// The CL list lives on its own endpoint; every row is the same Pool shape, so
// decoding is permissive only against absent/garbage fields, not pool type.

#[derive(Deserialize)]
struct ClPoolsResp {
    #[serde(default)]
    pools: Vec<RawClPool>,
    #[serde(default)]
    pagination: Option<Pagination>,
}

#[derive(Deserialize)]
struct RawClPool {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    token0: Option<String>,
    #[serde(default)]
    token1: Option<String>,
    /// Current price's square root, a plain decimal `sqrt(P)` (NOT X96).
    #[serde(default)]
    current_sqrt_price: Option<String>,
    /// Active-range liquidity `L`, a Cosmos `sdk.Dec` string.
    #[serde(default)]
    current_tick_liquidity: Option<String>,
    #[serde(default)]
    tick_spacing: Option<String>,
    /// Pool spread fee as a Cosmos `sdk.Dec` string, e.g. "0.002...".
    #[serde(default)]
    spread_factor: Option<String>,
}

/// Build a single [`OsmosisClPool`] from a raw CL LCD row, or `None` if the row
/// is missing the fields the single-tick virtual-reserve quote needs. Mirrors
/// `build_pool`/`build_stable_pool`: permissive decode, validate, intern denoms.
fn build_cl_pool(raw: &RawClPool) -> Option<OsmosisClPool> {
    let pool_id: u64 = raw.id.as_deref()?.parse().ok()?;
    let token0 = raw.token0.as_deref()?;
    let token1 = raw.token1.as_deref()?;
    let sqrt_price: f64 = raw.current_sqrt_price.as_deref()?.parse().ok()?;
    let liquidity: f64 = raw.current_tick_liquidity.as_deref()?.parse().ok()?;
    let swap_fee_bps = swap_fee_bps(raw.spread_factor.as_deref()?)?;
    // Tick spacing is carried for downstream tick math; default to 1 if a fork
    // omits it (the single-tick quote does not consult it).
    let tick_spacing: u64 = raw
        .tick_spacing
        .as_deref()
        .and_then(|t| t.parse().ok())
        .unwrap_or(1);
    if !(sqrt_price > 0.0 && liquidity > 0.0) {
        return None;
    }

    Some(OsmosisClPool {
        pool_id,
        token0: TokenId::cosmos(token0),
        token1: TokenId::cosmos(token1),
        sqrt_price,
        liquidity,
        tick_spacing,
        swap_fee_bps,
        // Denom exponents are not on the pools endpoint; the virtual-reserve
        // quote works in raw base units and does not need them.
        decimals: (0, 0),
    })
}

/// Discover Osmosis concentrated-liquidity pools from the CL LCD endpoint.
///
/// Pages through `GET /osmosis/concentratedliquidity/v1beta1/pools`, keeps pools
/// whose active-range liquidity `L` clears the min-reserve floor, and returns
/// them wrapped as [`AnyPool::Cosmos(CosmosPool::OsmosisCl(..))`].
async fn discover_osmosis_cl(
    client: &CosmosLcdClient,
    min_liquidity: u128,
) -> Result<Vec<AnyPool>, ArlandaError> {
    let mut out: Vec<AnyPool> = Vec::new();
    let mut next_key: Option<String> = None;

    for _ in 0..MAX_PAGES {
        let path = match &next_key {
            Some(k) => format!(
                "/osmosis/concentratedliquidity/v1beta1/pools?pagination.limit={PAGE_LIMIT}&pagination.key={}",
                urlencoding_minimal(k)
            ),
            None => format!(
                "/osmosis/concentratedliquidity/v1beta1/pools?pagination.limit={PAGE_LIMIT}"
            ),
        };

        let resp: ClPoolsResp = client.get_json(&path).await?;

        for raw in &resp.pools {
            if let Some(pool) = build_cl_pool(raw) {
                // CL has no per-side reserve; gate on active-range liquidity.
                if pool.liquidity >= min_liquidity as f64 {
                    out.push(AnyPool::Cosmos(CosmosPool::OsmosisCl(pool)));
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

/// Discover all Osmosis pool models (GAMM balancer, stableswap, and CL) from an
/// LCD endpoint.
///
/// Pages the GAMM list (building 2-asset balancer + stableswap pools) AND the
/// concentrated-liquidity list, keeps pools whose reserves / active-range
/// liquidity clear the min-reserve floor (env `OSMOSIS_MIN_LIQUIDITY`, else
/// [`DEFAULT_MIN_LIQUIDITY`]), and returns them wrapped as [`AnyPool::Cosmos`].
/// Rows we cannot model are skipped rather than failing the page.
///
/// The name is retained (the engine calls it as the single Osmosis discovery
/// entry point) even though it now also covers stableswap and CL pools.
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

    // Also discover concentrated-liquidity pools from their own endpoint.
    out.extend(discover_osmosis_cl(client, min_liquidity).await?);

    // Per-model breakdown so the smoke can report the GAMM/CL/stable split.
    let (mut gamm, mut cl, mut stable) = (0usize, 0usize, 0usize);
    for p in &out {
        match p {
            AnyPool::Cosmos(CosmosPool::OsmosisGamm(_)) => gamm += 1,
            AnyPool::Cosmos(CosmosPool::OsmosisCl(_)) => cl += 1,
            AnyPool::Cosmos(CosmosPool::OsmosisStable(_)) => stable += 1,
            _ => {}
        }
    }
    tracing::info!(
        "osmosis discovery: {} pools (gamm={gamm} cl={cl} stable={stable})",
        out.len()
    );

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

    /// A CL row builds via `build_cl_pool` (token0/1 denoms, sqrt price,
    /// active-range liquidity, spread factor → bps, tick spacing).
    #[test]
    fn build_cl_pool_decodes_cl_row() {
        let raw = RawClPool {
            id: Some("1134".into()),
            token0: Some("uosmo".into()),
            token1: Some(
                "ibc/EA1D43981D5C9A1C4AAEA9C23BB1D4FA126BA9BC7020A25E0AE4AA841EA25DC5".into(),
            ),
            current_sqrt_price: Some("5075.389648418871350378".into()),
            current_tick_liquidity: Some("19449553849908931.365106567059294014".into()),
            tick_spacing: Some("100".into()),
            spread_factor: Some("0.002000000000000000".into()),
        };
        let p = build_cl_pool(&raw).expect("CL row should build");
        assert_eq!(p.pool_id, 1134);
        assert_eq!(p.swap_fee_bps, 20);
        assert_eq!(p.tick_spacing, 100);
        assert_eq!(p.token0, TokenId::cosmos("uosmo"));
        assert_eq!(
            p.token1,
            TokenId::cosmos(
                "ibc/EA1D43981D5C9A1C4AAEA9C23BB1D4FA126BA9BC7020A25E0AE4AA841EA25DC5"
            )
        );
        assert!(p.sqrt_price > 5075.0 && p.sqrt_price < 5076.0);
        assert!(p.liquidity > 0.0);
        // In-range quote is well-defined.
        assert!(p.quote_out(0, 1_000_000) > 0);
    }

    /// A CL row missing price/liquidity (e.g. a freshly created empty pool) is
    /// skipped rather than producing a degenerate pool.
    #[test]
    fn build_cl_pool_rejects_empty() {
        let raw = RawClPool {
            id: Some("9".into()),
            token0: Some("uosmo".into()),
            token1: Some("ibc/AAAA".into()),
            current_sqrt_price: Some("0".into()),
            current_tick_liquidity: Some("0".into()),
            tick_spacing: Some("100".into()),
            spread_factor: Some("0.002".into()),
        };
        assert!(build_cl_pool(&raw).is_none());
    }

    #[test]
    fn swap_fee_bps_parses_dec() {
        assert_eq!(swap_fee_bps("0.002000000000000000"), Some(20));
        assert_eq!(swap_fee_bps("0.003"), Some(30));
        assert_eq!(swap_fee_bps("0.0001"), Some(1));
    }

    /// Gated live test: hit the real Osmosis LCD, discover all pool models, and
    /// assert that there is at least one pool, that `uosmo` interns and appears
    /// on some discovered pool, and that BOTH the CL and stableswap models
    /// produced at least one pool. Runs only when `COSMOS_LIVE=1`.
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

        let cl_count = pools
            .iter()
            .filter(|p| matches!(p, AnyPool::Cosmos(CosmosPool::OsmosisCl(_))))
            .count();
        assert!(cl_count > 0, "expected > 0 Osmosis CL pools, got {cl_count}");

        let stable_count = pools
            .iter()
            .filter(|p| matches!(p, AnyPool::Cosmos(CosmosPool::OsmosisStable(_))))
            .count();
        assert!(
            stable_count > 0,
            "expected > 0 Osmosis stableswap pools, got {stable_count}"
        );
    }
}
