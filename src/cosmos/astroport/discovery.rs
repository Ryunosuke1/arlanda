//! Astroport pool discovery via the CosmWasm LCD (REST) smart-query path.
//!
//! Astroport on a Cosmos chain (Neutron here) exposes a single **factory**
//! contract that enumerates every pair. We page the factory's `pairs` query,
//! then per-pair read reserves (and, for stable pairs, the amplification) via
//! CosmWasm smart queries. Two `pair_type`s have a closed-form swap we model:
//!
//! * `xyk`    — constant-product, [`AstroportXykPool`].
//! * `stable` — Curve StableSwap invariant with amp `A`, [`AstroportStablePool`].
//!
//! `concentrated` / `custom` / PCL pairs are detected-and-ignored (their swap
//! math needs the on-chain contract simulation, not a closed form).
//!
//! Tokens: a `native_token` denom OR a CW20 `token` contract address — BOTH
//! intern to [`TokenId::cosmos`] (a CW20's identity is its contract address
//! string). Reserves come from each pair's `{"pool":{}}` query; the per-pair
//! query is permissive — a pair whose contract panics or holds dust reserves is
//! skipped rather than failing the whole discovery.
//!
//! Swap fees are taken from the factory's `pair_configs` `total_fee_bps` per
//! `pair_type` (xyk 30 bps, stable 5 bps on Neutron today), falling back to
//! those Astroport defaults if the factory omits an entry.

use serde::Deserialize;

use crate::cosmos::astroport::stable::{AstroStableAsset, AstroportStablePool};
use crate::cosmos::astroport::xyk::{AstroAsset, AstroportXykPool};
use crate::cosmos::client::CosmosLcdClient;
use crate::errors::ArlandaError;
use crate::pool::{AnyPool, CosmosPool};
use crate::token_id::TokenId;

/// Astroport factory contract on Neutron.
pub const NEUTRON_ASTROPORT_FACTORY: &str =
    "neutron1hptk0k5kng7hjy35vmh009qd5m6l33609nypgf2yc6nqnewduqasxplt4e";

/// Pairs requested per factory `pairs` page.
const PAIRS_PAGE_LIMIT: u32 = 30;
/// Hard cap on factory pages (safety bound on the pair set).
const MAX_PAGES: u32 = 200;
/// Default min per-side reserve (base units) when `NEUTRON_MIN_LIQUIDITY` is
/// unset. Filters the many dust / freshly-created empty pairs.
const DEFAULT_MIN_LIQUIDITY: u128 = 1_000_000;
/// Default cap on the number of pairs examined (one `{"pool":{}}` reserve query
/// each), and thus the rough upper bound on pools returned. Astroport on Neutron
/// has thousands of pairs; a public LCD (polkachu) rate-limits an unbounded
/// reserve-query burst with HTTP 429 and drops the whole discovery. Cap the burst
/// and raise `ASTROPORT_MAX_POOLS` when a dedicated/keyed Neutron LCD is set.
const DEFAULT_MAX_POOLS: usize = 500;
/// Default delay (ms) between per-pair reserve queries — paces the burst under a
/// public LCD's rate limit. `ASTROPORT_QUERY_DELAY_MS` overrides it (0 = none).
const DEFAULT_QUERY_DELAY_MS: u64 = 40;

/// Astroport default total fee for an `xyk` pair (basis points).
const DEFAULT_XYK_FEE_BPS: u32 = 30;
/// Astroport default total fee for a `stable` pair (basis points).
const DEFAULT_STABLE_FEE_BPS: u32 = 5;

// ── Factory `pairs` response ─────────────────────────────────────────────────

#[derive(Deserialize)]
struct PairsResp {
    #[serde(default)]
    pairs: Vec<RawPair>,
}

#[derive(Deserialize)]
struct RawPair {
    #[serde(default)]
    asset_infos: Vec<AssetInfo>,
    #[serde(default)]
    contract_addr: Option<String>,
    #[serde(default)]
    pair_type: Option<PairType>,
}

/// An Astroport `AssetInfo`: either a native chain denom or a CW20 contract.
#[derive(Deserialize, Clone)]
#[serde(rename_all = "snake_case")]
enum AssetInfo {
    NativeToken { denom: String },
    Token { contract_addr: String },
}

impl AssetInfo {
    /// Intern this asset's identity. Native denom string, or the CW20 contract
    /// address string (the CW20 token's identity).
    fn token_id(&self) -> TokenId {
        match self {
            AssetInfo::NativeToken { denom } => TokenId::cosmos(denom),
            AssetInfo::Token { contract_addr } => TokenId::cosmos(contract_addr),
        }
    }
}

/// The pair's discriminant. Only `xyk` and `stable` are modeled; every other
/// shape (`concentrated`, `custom`, PCL, …) classifies as [`PairType::Other`]
/// and is skipped.
///
/// Astroport serializes `pair_type` as a single-key object whose VALUE varies:
/// a map for the built-ins (`{"xyk":{}}`, `{"stable":{}}`, `{"concentrated":{}}`)
/// but a STRING for custom pairs (`{"custom":"concentrated"}`). A derived enum
/// with `#[serde(other)]` cannot tolerate the string value, so we read the
/// object's single key by hand and classify on it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum PairType {
    Xyk,
    Stable,
    Other,
}

impl<'de> Deserialize<'de> for PairType {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        // The value of each key is irrelevant to classification; capture it as a
        // throwaway `IgnoredAny` so both map- and string-valued shapes parse.
        let map: std::collections::BTreeMap<String, serde::de::IgnoredAny> =
            Deserialize::deserialize(deserializer)?;
        Ok(match map.keys().next().map(String::as_str) {
            Some("xyk") => PairType::Xyk,
            Some("stable") => PairType::Stable,
            _ => PairType::Other,
        })
    }
}

// ── Per-pair `pool` response (reserves) ──────────────────────────────────────

#[derive(Deserialize)]
struct PoolResp {
    #[serde(default)]
    assets: Vec<PoolAsset>,
}

#[derive(Deserialize)]
struct PoolAsset {
    info: AssetInfo,
    amount: String,
}

// ── Per-pair `config` response (stable amp lives in base64 `params`) ─────────

#[derive(Deserialize)]
struct ConfigResp {
    #[serde(default)]
    params: Option<String>,
}

#[derive(Deserialize)]
struct StableParams {
    /// Amplification `A`, serialized as a string (e.g. "100").
    #[serde(default)]
    amp: Option<String>,
}

/// Decode the (standard) base64 `params` blob of a stable pair's `config` into
/// its amplification `A`. Returns `None` if the blob is absent or malformed.
fn decode_stable_amp(params_b64: &str) -> Option<f64> {
    let bytes = base64_decode(params_b64)?;
    let s = std::str::from_utf8(&bytes).ok()?;
    let p: StableParams = serde_json::from_str(s).ok()?;
    let amp: f64 = p.amp?.parse().ok()?;
    if amp.is_finite() && amp > 0.0 {
        Some(amp)
    } else {
        None
    }
}

// ── Factory `config` response (per-pair-type fee bps) ────────────────────────

#[derive(Deserialize)]
struct FactoryConfigResp {
    #[serde(default)]
    pair_configs: Vec<FactoryPairConfig>,
}

#[derive(Deserialize)]
struct FactoryPairConfig {
    #[serde(default)]
    pair_type: Option<PairType>,
    #[serde(default)]
    total_fee_bps: Option<u32>,
}

/// Resolved swap fees (basis points) per modeled pair type, read from the
/// factory's `pair_configs` with the Astroport defaults as a fallback.
#[derive(Clone, Copy)]
struct FeeTable {
    xyk_bps: u32,
    stable_bps: u32,
}

impl Default for FeeTable {
    fn default() -> Self {
        FeeTable {
            xyk_bps: DEFAULT_XYK_FEE_BPS,
            stable_bps: DEFAULT_STABLE_FEE_BPS,
        }
    }
}

/// Read the factory `config` to learn the `total_fee_bps` for the `xyk` and
/// `stable` pair types. Any failure (or missing entry) falls back to the
/// Astroport defaults — fees do not change a pair's *existence*, only its quote.
async fn read_fee_table(client: &CosmosLcdClient, factory: &str) -> FeeTable {
    let mut table = FeeTable::default();
    let cfg: Result<FactoryConfigResp, _> = client.smart_query(factory, r#"{"config":{}}"#).await;
    if let Ok(cfg) = cfg {
        for pc in cfg.pair_configs {
            match (pc.pair_type, pc.total_fee_bps) {
                (Some(PairType::Xyk), Some(bps)) => table.xyk_bps = bps,
                (Some(PairType::Stable), Some(bps)) => table.stable_bps = bps,
                _ => {}
            }
        }
    }
    table
}

/// Page the factory's `pairs` list, returning every raw pair. Pagination uses
/// `start_after` = the previous page's last `asset_infos`.
async fn fetch_all_pairs(
    client: &CosmosLcdClient,
    factory: &str,
    max_pairs: usize,
    delay_ms: u64,
) -> Vec<RawPair> {
    let mut out: Vec<RawPair> = Vec::new();
    let mut start_after: Option<Vec<AssetInfo>> = None;

    for page in 0..MAX_PAGES {
        // Pace the page burst too (the rate-limit hits pagination, not just the
        // per-pair reserve queries). Skip the delay before the first page.
        if delay_ms > 0 && page > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
        }
        let query = build_pairs_query(start_after.as_deref());
        let resp: PairsResp = match client.smart_query(factory, &query).await {
            Ok(r) => r,
            // Tolerate a mid-pagination failure (e.g. a public LCD's 429 after
            // retries): keep the pairs gathered so far rather than dropping the
            // whole discovery.
            Err(e) => {
                tracing::warn!(
                    "astroport pairs page {page} failed ({e}); continuing with {} pairs gathered so far",
                    out.len()
                );
                break;
            }
        };
        if resp.pairs.is_empty() {
            break;
        }
        // The next page starts after the last pair's asset_infos.
        start_after = resp.pairs.last().map(|p| p.asset_infos.clone());
        let got = resp.pairs.len();
        out.extend(resp.pairs);
        // Stop once the last page is short or we've collected the cap's worth of
        // candidates — no point paging (or later reserve-querying) beyond it.
        if (got as u32) < PAIRS_PAGE_LIMIT || out.len() >= max_pairs {
            break;
        }
    }
    out.truncate(max_pairs);
    out
}

/// Build the factory `pairs` query string, optionally paginating from a prior
/// page's last `asset_infos` (`start_after`).
fn build_pairs_query(start_after: Option<&[AssetInfo]>) -> String {
    match start_after {
        Some(infos) if !infos.is_empty() => {
            let arr = serde_json::to_string(&asset_infos_to_json(infos)).unwrap_or_default();
            format!(r#"{{"pairs":{{"limit":{PAIRS_PAGE_LIMIT},"start_after":{arr}}}}}"#)
        }
        _ => format!(r#"{{"pairs":{{"limit":{PAIRS_PAGE_LIMIT}}}}}"#),
    }
}

/// Re-serialize `asset_infos` back into the exact JSON the factory expects for
/// the `start_after` cursor (`[{"native_token":{"denom":...}}|{"token":...}]`).
fn asset_infos_to_json(infos: &[AssetInfo]) -> serde_json::Value {
    let items: Vec<serde_json::Value> = infos
        .iter()
        .map(|ai| match ai {
            AssetInfo::NativeToken { denom } => {
                serde_json::json!({ "native_token": { "denom": denom } })
            }
            AssetInfo::Token { contract_addr } => {
                serde_json::json!({ "token": { "contract_addr": contract_addr } })
            }
        })
        .collect();
    serde_json::Value::Array(items)
}

/// Read a single pair's reserves via `{"pool":{}}`. Returns the two
/// `(TokenId, reserve)` sides, or `None` if the contract panics (dead VM),
/// is not 2-asset, or has an unparseable amount.
async fn read_pair_reserves(
    client: &CosmosLcdClient,
    contract: &str,
) -> Option<[(TokenId, u128); 2]> {
    let pool: PoolResp = client.smart_query(contract, r#"{"pool":{}}"#).await.ok()?;
    if pool.assets.len() != 2 {
        return None;
    }
    let a0 = &pool.assets[0];
    let a1 = &pool.assets[1];
    let r0: u128 = a0.amount.parse().ok()?;
    let r1: u128 = a1.amount.parse().ok()?;
    Some([(a0.info.token_id(), r0), (a1.info.token_id(), r1)])
}

/// Discover all modeled Astroport pairs (`xyk` + `stable`) from a factory.
///
/// Pages the factory `pairs` list, reads each modeled pair's reserves (and a
/// stable pair's amplification), keeps pairs whose BOTH sides clear the
/// min-reserve floor (`NEUTRON_MIN_LIQUIDITY`, else [`DEFAULT_MIN_LIQUIDITY`]),
/// and returns them as [`AnyPool::Cosmos`]. Concentrated/custom pairs and pairs
/// whose contract panics or holds dust are skipped (never fail the whole run).
pub async fn discover_astroport(
    client: &CosmosLcdClient,
    factory: &str,
) -> Result<Vec<AnyPool>, ArlandaError> {
    let min_liquidity: u128 = std::env::var("NEUTRON_MIN_LIQUIDITY")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(DEFAULT_MIN_LIQUIDITY);
    let max_pools: usize = std::env::var("ASTROPORT_MAX_POOLS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(DEFAULT_MAX_POOLS);
    let query_delay_ms: u64 = std::env::var("ASTROPORT_QUERY_DELAY_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(DEFAULT_QUERY_DELAY_MS);

    let fees = read_fee_table(client, factory).await;
    // Bound the per-pair reserve-query burst: examine at most `max_pools` pairs.
    // Paginates resiliently (partial result on rate-limit) so the run is never
    // dropped wholesale by one throttled page.
    let pairs = fetch_all_pairs(client, factory, max_pools, query_delay_ms).await;

    let mut out: Vec<AnyPool> = Vec::new();
    let (mut xyk_n, mut stable_n, mut skipped) = (0usize, 0usize, 0usize);

    for pair in &pairs {
        let contract = match &pair.contract_addr {
            Some(c) if !c.is_empty() => c.as_str(),
            _ => continue,
        };
        let ptype = match pair.pair_type {
            Some(PairType::Xyk) => PairType::Xyk,
            Some(PairType::Stable) => PairType::Stable,
            // concentrated / custom / PCL / absent → detect-and-ignore.
            _ => {
                skipped += 1;
                continue;
            }
        };

        // Pace the burst so a public LCD does not 429 mid-discovery (and drop the
        // whole run). No-op when ASTROPORT_QUERY_DELAY_MS=0.
        if query_delay_ms > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(query_delay_ms)).await;
        }

        // Per-pair reserves (skip dead-VM / non-2-asset / unparseable).
        let sides = match read_pair_reserves(client, contract).await {
            Some(s) => s,
            None => {
                skipped += 1;
                continue;
            }
        };
        let clears = sides[0].1 >= min_liquidity && sides[1].1 >= min_liquidity;
        if !clears {
            skipped += 1;
            continue;
        }

        match ptype {
            PairType::Xyk => {
                let pool = AstroportXykPool {
                    contract: contract.to_string(),
                    assets: vec![
                        AstroAsset {
                            token: sides[0].0,
                            reserve: sides[0].1,
                            // Denom exponent is not on the pool query; the
                            // closed-form xyk quote works in raw base units.
                            exponent: 0,
                        },
                        AstroAsset {
                            token: sides[1].0,
                            reserve: sides[1].1,
                            exponent: 0,
                        },
                    ],
                    fee_bps: fees.xyk_bps,
                };
                out.push(AnyPool::Cosmos(CosmosPool::AstroportXyk(pool)));
                xyk_n += 1;
            }
            PairType::Stable => {
                // Stable pairs need the amplification from `config.params`.
                let amp = match client
                    .smart_query::<ConfigResp>(contract, r#"{"config":{}}"#)
                    .await
                    .ok()
                    .and_then(|c| c.params)
                    .as_deref()
                    .and_then(decode_stable_amp)
                {
                    Some(a) => a,
                    None => {
                        skipped += 1;
                        continue;
                    }
                };
                let pool = AstroportStablePool {
                    contract: contract.to_string(),
                    assets: vec![
                        AstroStableAsset {
                            token: sides[0].0,
                            reserve: sides[0].1,
                            // Decimals are not on the pool query; default to a
                            // shared exponent (0) so no normalization skew is
                            // introduced — both sides scale identically.
                            exponent: 0,
                        },
                        AstroStableAsset {
                            token: sides[1].0,
                            reserve: sides[1].1,
                            exponent: 0,
                        },
                    ],
                    amp,
                    fee_bps: fees.stable_bps,
                };
                out.push(AnyPool::Cosmos(CosmosPool::AstroportStable(pool)));
                stable_n += 1;
            }
            PairType::Other => unreachable!("Other filtered above"),
        }
    }

    tracing::info!(
        "astroport discovery: {} pools (xyk={xyk_n} stable={stable_n}, skipped={skipped} of {} pairs)",
        out.len(),
        pairs.len()
    );

    Ok(out)
}

/// Decode standard (RFC 4648) base64 into bytes. Implemented inline to avoid a
/// new direct dependency (mirrors the encoder in `cosmos::client`).
fn base64_decode(input: &str) -> Option<Vec<u8>> {
    fn val(c: u8) -> Option<u8> {
        match c {
            b'A'..=b'Z' => Some(c - b'A'),
            b'a'..=b'z' => Some(c - b'a' + 26),
            b'0'..=b'9' => Some(c - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let bytes: Vec<u8> = input.bytes().filter(|&b| b != b'=').collect();
    let mut out = Vec::with_capacity(bytes.len() * 3 / 4);
    for chunk in bytes.chunks(4) {
        let mut buf = [0u8; 4];
        let mut n = 0usize;
        for (i, &b) in chunk.iter().enumerate() {
            buf[i] = val(b)?;
            n += 1;
        }
        if n < 2 {
            return None;
        }
        let b0 = (buf[0] << 2) | (buf[1] >> 4);
        out.push(b0);
        if n >= 3 {
            out.push((buf[1] << 4) | (buf[2] >> 2));
        }
        if n >= 4 {
            out.push((buf[2] << 6) | buf[3]);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `asset_infos` round-trips back into the exact factory JSON shape, for
    /// both a native denom and a CW20 contract.
    #[test]
    fn asset_infos_json_roundtrip() {
        let infos = vec![
            AssetInfo::NativeToken {
                denom: "untrn".into(),
            },
            AssetInfo::Token {
                contract_addr: "neutron1cw20".into(),
            },
        ];
        let v = asset_infos_to_json(&infos);
        assert_eq!(
            v,
            serde_json::json!([
                { "native_token": { "denom": "untrn" } },
                { "token": { "contract_addr": "neutron1cw20" } },
            ])
        );
    }

    /// The paginated `pairs` query embeds the `start_after` cursor verbatim.
    #[test]
    fn pairs_query_with_and_without_cursor() {
        let base = build_pairs_query(None);
        assert_eq!(base, r#"{"pairs":{"limit":30}}"#);

        let infos = vec![AssetInfo::NativeToken {
            denom: "untrn".into(),
        }];
        let paged = build_pairs_query(Some(&infos));
        assert_eq!(
            paged,
            r#"{"pairs":{"limit":30,"start_after":[{"native_token":{"denom":"untrn"}}]}}"#
        );
    }

    /// AssetInfo decodes both variants and interns each to the right `TokenId`
    /// (CW20 identity = its contract address string).
    #[test]
    fn asset_info_interns_native_and_cw20() {
        let native: AssetInfo =
            serde_json::from_str(r#"{"native_token":{"denom":"untrn"}}"#).unwrap();
        assert_eq!(native.token_id(), TokenId::cosmos("untrn"));
        let cw20: AssetInfo =
            serde_json::from_str(r#"{"token":{"contract_addr":"neutron1abc"}}"#).unwrap();
        assert_eq!(cw20.token_id(), TokenId::cosmos("neutron1abc"));
    }

    /// `pair_type` decodes xyk/stable and folds every other shape into `Other`.
    #[test]
    fn pair_type_classifies_modeled_and_other() {
        let xyk: PairType = serde_json::from_str(r#"{"xyk":{}}"#).unwrap();
        assert_eq!(xyk, PairType::Xyk);
        let stable: PairType = serde_json::from_str(r#"{"stable":{}}"#).unwrap();
        assert_eq!(stable, PairType::Stable);
        let conc: PairType = serde_json::from_str(r#"{"concentrated":{}}"#).unwrap();
        assert_eq!(conc, PairType::Other);
        let custom: PairType = serde_json::from_str(r#"{"custom":"foo"}"#).unwrap();
        assert_eq!(custom, PairType::Other);
    }

    /// The base64 decoder matches known vectors and the live stable `params`
    /// blob decodes to amp = 100.
    #[test]
    fn base64_decode_known_vectors() {
        assert_eq!(base64_decode("Zg==").unwrap(), b"f");
        assert_eq!(base64_decode("Zm8=").unwrap(), b"fo");
        assert_eq!(base64_decode("Zm9v").unwrap(), b"foo");
        assert_eq!(base64_decode("Zm9vYg==").unwrap(), b"foob");
        assert_eq!(base64_decode("Zm9vYmFy").unwrap(), b"foobar");
    }

    /// The real stable-pair `config.params` blob (amp=100) decodes correctly.
    #[test]
    fn decode_stable_amp_from_live_blob() {
        // base64 of {"amp":"100","fee_share":null}
        let blob = "eyJhbXAiOiIxMDAiLCJmZWVfc2hhcmUiOm51bGx9";
        assert_eq!(decode_stable_amp(blob), Some(100.0));
    }

    #[test]
    fn decode_stable_amp_rejects_garbage() {
        assert_eq!(decode_stable_amp("not-base64-!!!"), None);
        // base64 of {} (no amp)
        let empty = "e30=";
        assert_eq!(decode_stable_amp(empty), None);
    }

    /// The factory `pairs` response decodes the live shape (native + CW20
    /// asset_infos, contract_addr, pair_type).
    #[test]
    fn pairs_resp_decodes_live_shape() {
        let json = r#"{"pairs":[
            {"asset_infos":[{"native_token":{"denom":"untrn"}},{"token":{"contract_addr":"neutron1cw20"}}],
             "contract_addr":"neutron1pair","liquidity_token":"neutron1lp","pair_type":{"xyk":{}}},
            {"asset_infos":[{"native_token":{"denom":"a"}},{"native_token":{"denom":"b"}}],
             "contract_addr":"neutron1pair2","liquidity_token":"neutron1lp2","pair_type":{"stable":{}}}
        ]}"#;
        let resp: PairsResp = serde_json::from_str(json).unwrap();
        assert_eq!(resp.pairs.len(), 2);
        assert_eq!(resp.pairs[0].pair_type, Some(PairType::Xyk));
        assert_eq!(resp.pairs[0].asset_infos.len(), 2);
        assert_eq!(
            resp.pairs[0].asset_infos[1].token_id(),
            TokenId::cosmos("neutron1cw20")
        );
        assert_eq!(resp.pairs[1].pair_type, Some(PairType::Stable));
    }

    /// The per-pair `pool` response decodes reserves and interns both sides.
    #[test]
    fn pool_resp_decodes_reserves() {
        let json = r#"{"assets":[
            {"info":{"native_token":{"denom":"untrn"}},"amount":"12345"},
            {"info":{"token":{"contract_addr":"neutron1cw20"}},"amount":"67890"}
        ],"total_share":"100"}"#;
        let resp: PoolResp = serde_json::from_str(json).unwrap();
        assert_eq!(resp.assets.len(), 2);
        assert_eq!(resp.assets[0].amount, "12345");
        assert_eq!(resp.assets[0].info.token_id(), TokenId::cosmos("untrn"));
        assert_eq!(
            resp.assets[1].info.token_id(),
            TokenId::cosmos("neutron1cw20")
        );
    }

    /// Gated live test: hit the real Neutron LCD, discover Astroport pools, and
    /// assert there is at least one pool and that `untrn` appears on some pool.
    /// Runs only when `COSMOS_LIVE=1`.
    #[tokio::test]
    async fn astroport_discovery_live() {
        if std::env::var("COSMOS_LIVE").is_err() {
            return; // gated
        }
        let lcd = std::env::var("NEUTRON_LCD")
            .unwrap_or_else(|_| "https://neutron-rest.publicnode.com".to_string());
        let client = CosmosLcdClient::new(&lcd);
        let pools = discover_astroport(&client, NEUTRON_ASTROPORT_FACTORY)
            .await
            .unwrap();
        assert!(!pools.is_empty(), "expected > 0 Astroport pools");

        let untrn = TokenId::cosmos("untrn");
        let has_untrn = pools.iter().any(|p| match p {
            AnyPool::Cosmos(CosmosPool::AstroportXyk(x)) => {
                x.assets.iter().any(|a| a.token == untrn)
            }
            AnyPool::Cosmos(CosmosPool::AstroportStable(s)) => {
                s.assets.iter().any(|a| a.token == untrn)
            }
            _ => false,
        });
        assert!(has_untrn, "expected untrn to appear in discovered pools");
    }
}
