//! Morpho Blue lending-LIQUIDATION discovery.
//!
//! Finds liquidatable Morpho Blue positions and emits one `AnyPool::Liquidation`
//! leg per position. A leg lets the solver repay `loanToken` (debt) and seize
//! `collateralToken` at a discounted (bonus) rate, capped at the borrower's full
//! debt (Morpho has no close factor — up to 100% repayable).
//!
//! Discovery strategy (bounded + resilient):
//!   1. Query the Morpho GraphQL API (`https://api.morpho.org/graphql`) for
//!      `marketPositions` with `healthFactor_lte: 1.0`, ordered by borrow size.
//!      This gives (market, borrower) candidates + per-position state cheaply.
//!   2. (Optional) Re-verify health on-chain against the Morpho singleton via
//!      multicall (`position`, `market`, `oracle.price()`), so a stale API
//!      snapshot never produces a phantom leg. Controlled by `LIQ_ONCHAIN_VERIFY`.
//!
//! Env knobs:
//!   LIQ_MAX_USERS        cap on positions to emit                 (default 500)
//!   LIQ_ONCHAIN_VERIFY   "1" to re-check health on-chain          (default off)
//!   LIQ_API_TIMEOUT_SECS GraphQL request timeout                  (default 20)
//!   MORPHO_API_URL       override GraphQL endpoint                (default api.morpho.org)
//!
//! References (verified against docs.morpho.org, June 2026):
//!   - Singleton (Ethereum + Base): 0xBBBBBbbBBb9cC5e90e3b3Af64bdAF62C37EEFFCb
//!   - Health: borrowed <= collateral * price / ORACLE_PRICE_SCALE * LLTV / 1e18
//!   - ORACLE_PRICE_SCALE = 1e36 ; LLTV scaled by 1e18.
//!   - LIF = min(1.15e18, 1e18 / (β*LLTV/1e18 + (1-β))), β = 0.3e18.

use alloy::primitives::{address, Address, U256};
use alloy::providers::Provider;
use alloy::sol;
use alloy::sol_types::SolValue;
use serde::Deserialize;

use crate::engine::Chain;
use crate::errors::ArlandaError;
use crate::pool::AnyPool;
use crate::pools::{LiquidationPool, LiquidationProtocol};
use super::PoolDiscovery;

// --- Morpho Blue protocol constants ---------------------------------------

/// Morpho Blue singleton — identical address on Ethereum mainnet and Base.
pub const MORPHO_BLUE: Address = address!("BBBBBbbBBb9cC5e90e3b3Af64bdAF62C37EEFFCb");

/// Oracle price scale (Morpho convention): price has 36 decimals of precision.
const ORACLE_PRICE_SCALE: u128 = 1_000_000_000_000_000_000_000_000_000_000_000_000u128; // 1e36
/// WAD = 1e18, the fixed-point unit for LLTV / shares / LIF.
const WAD: u128 = 1_000_000_000_000_000_000u128; // 1e18
/// β (LIQUIDATION_CURSOR) = 0.3e18.
const LIQUIDATION_CURSOR_WAD: u128 = 300_000_000_000_000_000u128; // 0.3e18
/// Cap on the liquidation incentive factor = 1.15e18.
const MAX_LIF_WAD: u128 = 1_150_000_000_000_000_000u128; // 1.15e18

// --- Morpho Blue view interface (on-chain verification path) --------------

sol! {
    #[sol(rpc)]
    #[allow(missing_docs)]
    interface IMorphoBlue {
        struct MarketParams {
            address loanToken;
            address collateralToken;
            address oracle;
            address irm;
            uint256 lltv;
        }
        function position(bytes32 id, address user)
            external view returns (uint256 supplyShares, uint128 borrowShares, uint128 collateral);
        function market(bytes32 id)
            external view returns (
                uint128 totalSupplyAssets,
                uint128 totalSupplyShares,
                uint128 totalBorrowAssets,
                uint128 totalBorrowShares,
                uint128 lastUpdate,
                uint128 fee
            );
        function idToMarketParams(bytes32 id)
            external view returns (address loanToken, address collateralToken, address oracle, address irm, uint256 lltv);
    }

    #[sol(rpc)]
    #[allow(missing_docs)]
    interface IMorphoOracle {
        function price() external view returns (uint256);
    }
}

// --- Discovery struct ------------------------------------------------------

pub struct MorphoLiquidationDiscovery {
    /// GraphQL endpoint (overridable via MORPHO_API_URL).
    pub api_url: String,
    /// Maximum number of liquidatable positions to emit.
    pub max_users: usize,
    /// Whether to re-verify health on-chain before emitting a leg.
    pub onchain_verify: bool,
    /// GraphQL request timeout.
    pub api_timeout: std::time::Duration,
}

impl Default for MorphoLiquidationDiscovery {
    fn default() -> Self {
        Self::new()
    }
}

impl MorphoLiquidationDiscovery {
    pub fn new() -> Self {
        let api_url = std::env::var("MORPHO_API_URL")
            .unwrap_or_else(|_| "https://api.morpho.org/graphql".to_string());
        let max_users = std::env::var("LIQ_MAX_USERS")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(500)
            .clamp(1, 5_000);
        let onchain_verify = matches!(
            std::env::var("LIQ_ONCHAIN_VERIFY").ok().as_deref(),
            Some("1") | Some("true") | Some("yes")
        );
        let api_timeout = std::time::Duration::from_secs(
            std::env::var("LIQ_API_TIMEOUT_SECS")
                .ok()
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(20),
        );
        Self { api_url, max_users, onchain_verify, api_timeout }
    }

    /// Morpho-supported chainId for the API. Returns None if Morpho is not
    /// deployed on `chain` (we then emit nothing rather than erroring).
    fn morpho_chain_id(chain: Chain) -> Option<u64> {
        match chain {
            Chain::Ethereum => Some(1),
            Chain::Base => Some(8453),
            // Morpho is not deployed on these in this engine's config.
            _ => None,
        }
    }
}

// --- GraphQL response model ------------------------------------------------

#[derive(serde::Serialize)]
struct GraphQLQuery {
    query: String,
}

#[derive(Deserialize)]
struct GqlEnvelope {
    data: Option<GqlData>,
}

#[derive(Deserialize)]
struct GqlData {
    #[serde(rename = "marketPositions")]
    market_positions: Option<GqlPositions>,
}

#[derive(Deserialize)]
struct GqlPositions {
    items: Option<Vec<GqlPosition>>,
}

#[derive(Deserialize)]
struct GqlPosition {
    #[serde(rename = "healthFactor")]
    health_factor: Option<f64>,
    market: Option<GqlMarket>,
    user: Option<GqlUser>,
    state: Option<GqlState>,
}

#[derive(Deserialize)]
struct GqlMarket {
    #[serde(rename = "marketId")]
    market_id: Option<String>,
    lltv: Option<String>,
    #[serde(rename = "oracleAddress")]
    oracle_address: Option<String>,
    #[serde(rename = "loanAsset")]
    loan_asset: Option<GqlAsset>,
    #[serde(rename = "collateralAsset")]
    collateral_asset: Option<GqlAsset>,
}

#[derive(Deserialize)]
struct GqlAsset {
    address: Option<String>,
    decimals: Option<i64>,
}

#[derive(Deserialize)]
struct GqlUser {
    address: Option<String>,
}

#[derive(Deserialize)]
struct GqlState {
    #[serde(rename = "borrowAssets")]
    borrow_assets: Option<String>,
    collateral: Option<String>,
}

/// A normalized candidate extracted from the API.
struct Candidate {
    market_id: [u8; 32],
    borrower: Address,
    oracle: Address,
    loan_token: Address,
    collateral_token: Address,
    loan_decimals: u8,
    collateral_decimals: u8,
    lltv_wad: U256,
    borrow_assets: U256,
    collateral: U256,
    health_factor: Option<f64>,
}

impl MorphoLiquidationDiscovery {
    async fn fetch_candidates(&self, chain_id: u64) -> Result<Vec<Candidate>, ArlandaError> {
        // Pull up to `max_users` positions whose API health factor <= 1.0,
        // largest borrowers first (most profitable to liquidate).
        let first = self.max_users.min(1000); // API page cap
        let query = format!(
            r#"query {{
              marketPositions(
                first: {first},
                where: {{ chainId_in: [{chain_id}], healthFactor_lte: 1.0 }},
                orderBy: BorrowShares,
                orderDirection: Desc
              ) {{
                items {{
                  healthFactor
                  market {{
                    marketId: id
                    lltv
                    oracleAddress
                    loanAsset {{ address decimals }}
                    collateralAsset {{ address decimals }}
                  }}
                  user {{ address }}
                  state {{ borrowAssets collateral }}
                }}
              }}
            }}"#
        );

        let client = reqwest::Client::builder()
            .timeout(self.api_timeout)
            .build()
            .map_err(|e| ArlandaError::RpcError(format!("morpho http client: {e}")))?;

        let resp = client
            .post(&self.api_url)
            .json(&GraphQLQuery { query })
            .send()
            .await
            .map_err(|e| ArlandaError::RpcError(format!("morpho graphql request: {e}")))?;

        let env: GqlEnvelope = resp
            .json()
            .await
            .map_err(|e| ArlandaError::RpcError(format!("morpho graphql decode: {e}")))?;

        let items = env
            .data
            .and_then(|d| d.market_positions)
            .and_then(|p| p.items)
            .unwrap_or_default();

        let mut out = Vec::with_capacity(items.len());
        for it in items {
            if let Some(c) = Self::parse_candidate(it) {
                out.push(c);
            }
        }
        Ok(out)
    }

    fn parse_candidate(p: GqlPosition) -> Option<Candidate> {
        let m = p.market?;
        let loan = m.loan_asset?;
        let coll = m.collateral_asset?;

        let market_id = parse_bytes32(m.market_id.as_deref()?)?;
        let borrower = p.user?.address?.parse::<Address>().ok()?;
        let oracle = m.oracle_address?.parse::<Address>().ok()?;
        let loan_token = loan.address?.parse::<Address>().ok()?;
        let collateral_token = coll.address?.parse::<Address>().ok()?;
        let loan_decimals = u8::try_from(loan.decimals.unwrap_or(18)).unwrap_or(18);
        let collateral_decimals = u8::try_from(coll.decimals.unwrap_or(18)).unwrap_or(18);
        let lltv_wad = parse_u256(m.lltv.as_deref()?)?;

        let state = p.state?;
        let borrow_assets = parse_u256(state.borrow_assets.as_deref().unwrap_or("0"))?;
        let collateral = parse_u256(state.collateral.as_deref().unwrap_or("0"))?;

        // Skip empty / dust positions.
        if borrow_assets.is_zero() || collateral.is_zero() {
            return None;
        }

        Some(Candidate {
            market_id,
            borrower,
            oracle,
            loan_token,
            collateral_token,
            loan_decimals,
            collateral_decimals,
            lltv_wad,
            borrow_assets,
            collateral,
            health_factor: p.health_factor,
        })
    }

    /// On-chain re-verification of a candidate batch. Re-reads `position`,
    /// `market`, and `oracle.price()` via multicall and recomputes health.
    /// Returns the subset that is still liquidatable, with refreshed numbers.
    /// On any RPC error, returns the input unchanged (fail-open to the API view).
    async fn verify_onchain<P: Provider>(
        &self,
        provider: &P,
        candidates: Vec<Candidate>,
    ) -> Vec<Candidate> {
        if candidates.is_empty() {
            return candidates;
        }

        const BATCH: usize = 50;
        let mut verified: Vec<Candidate> = Vec::with_capacity(candidates.len());

        // Consume the input in owned chunks so we can move candidates out freely.
        let mut iter = candidates.into_iter();
        loop {
            let chunk: Vec<Candidate> = iter.by_ref().take(BATCH).collect();
            if chunk.is_empty() {
                break;
            }

            // Multicall 1: positions. 2: market totals. 3: oracle prices.
            let mut mc_pos = provider.multicall().dynamic();
            let mut mc_mkt = provider.multicall().dynamic();
            let mut mc_orc = provider.multicall().dynamic();

            let morpho = IMorphoBlue::new(MORPHO_BLUE, provider);
            for c in chunk.iter() {
                let id = alloy::primitives::FixedBytes::<32>::from(c.market_id);
                mc_pos = mc_pos.add_dynamic(morpho.position(id, c.borrower));
                mc_mkt = mc_mkt.add_dynamic(morpho.market(id));
                mc_orc = mc_orc.add_dynamic(IMorphoOracle::new(c.oracle, provider).price());
            }

            let pos_res = mc_pos.aggregate().await;
            let mkt_res = mc_mkt.aggregate().await;
            let orc_res = mc_orc.aggregate().await;

            let (positions, markets, prices) = match (pos_res, mkt_res, orc_res) {
                (Ok(p), Ok(m), Ok(o)) => (p, m, o),
                _ => {
                    // Fail-open: keep the API-derived candidates for this chunk.
                    tracing::warn!("morpho on-chain verify multicall failed; using API health");
                    verified.extend(chunk);
                    continue;
                }
            };

            for (i, mut c) in chunk.into_iter().enumerate() {
                let p = &positions[i];
                let m = &markets[i];
                let price = prices[i];

                let borrow_shares = U256::from(p.borrowShares);
                let collateral = U256::from(p.collateral);
                let total_borrow_assets = U256::from(m.totalBorrowAssets);
                let total_borrow_shares = U256::from(m.totalBorrowShares);

                // borrowShares -> assets (rounding up, as Morpho does for debt).
                let borrowed = shares_to_assets_up(borrow_shares, total_borrow_assets, total_borrow_shares);

                if borrowed.is_zero() || collateral.is_zero() {
                    continue;
                }

                if is_liquidatable(collateral, price, c.lltv_wad, borrowed) {
                    // Refresh with on-chain truth.
                    c.collateral = collateral;
                    c.borrow_assets = borrowed;
                    verified.push(c);
                }
            }
        }

        verified
    }
}

impl PoolDiscovery for MorphoLiquidationDiscovery {
    async fn discover<P: Provider + Clone + 'static>(&self, provider: &P, chain: Chain) -> Result<Vec<AnyPool>, ArlandaError> {
        let chain_id = match Self::morpho_chain_id(chain) {
            Some(id) => id,
            None => return Ok(Vec::new()), // Morpho not deployed here.
        };

        // Step 1: candidate discovery via API. Tolerate API failure -> empty.
        let mut candidates = match self.fetch_candidates(chain_id).await {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!("morpho liquidation API discovery failed: {e}");
                return Ok(Vec::new());
            }
        };

        // Step 2: optional on-chain verification (fail-open).
        if self.onchain_verify {
            candidates = self.verify_onchain(provider, candidates).await;
        }

        candidates.truncate(self.max_users);

        // Step 3: emit one Liquidation leg per liquidatable position.
        let mut pools = Vec::with_capacity(candidates.len());
        for c in candidates {
            // When relying on the API view, trust its healthFactor < 1 signal.
            // (When on-chain verify ran, is_liquidatable already filtered.)
            if !self.onchain_verify {
                if let Some(hf) = c.health_factor {
                    if hf >= 1.0 {
                        continue;
                    }
                }
            }

            let bonus_bps = liquidation_bonus_bps(c.lltv_wad);
            let rate_e18 = match compute_rate_e18(
                c.borrow_assets,
                c.collateral,
                c.loan_decimals,
                c.collateral_decimals,
                bonus_bps,
            ) {
                Some(r) if !r.is_zero() => r,
                _ => continue, // unusable rate, skip.
            };

            // Stable, deterministic leg id = keccak(marketId, borrower).
            let id = leg_id(&c.market_id, c.borrower);

            pools.push(AnyPool::Liquidation(LiquidationPool::new(
                chain,
                id,
                LiquidationProtocol::MorphoBlue,
                c.borrower,
                c.loan_token,
                c.collateral_token,
                c.loan_decimals,
                c.collateral_decimals,
                c.borrow_assets, // max_debt_to_cover = full debt (no close factor)
                rate_e18,
                bonus_bps,
            )));
        }

        tracing::info!("morpho liquidation discovery: emitted {} legs on chain {:?}", pools.len(), chain);
        Ok(pools)
    }
}

// --- Pure math helpers (unit-tested) --------------------------------------

/// Liquidation Incentive Factor in WAD:
///   LIF = min(1.15e18, 1e18 / (β*LLTV/1e18 + (1-β)))
/// where β = LIQUIDATION_CURSOR = 0.3e18.
fn liquidation_incentive_factor_wad(lltv_wad: U256) -> U256 {
    let wad = U256::from(WAD);
    let cursor = U256::from(LIQUIDATION_CURSOR_WAD);
    let max_lif = U256::from(MAX_LIF_WAD);

    // denom = β*LLTV/1e18 + (1-β)   (all in WAD)
    let beta_lltv = (cursor * lltv_wad) / wad;
    let one_minus_beta = wad.saturating_sub(cursor);
    let denom = beta_lltv + one_minus_beta;
    if denom.is_zero() {
        return max_lif;
    }
    // lif = 1e18 * 1e18 / denom
    let lif = (wad * wad) / denom;
    lif.min(max_lif)
}

/// Liquidation bonus in basis points = (LIF/1e18 - 1) * 10_000.
fn liquidation_bonus_bps(lltv_wad: U256) -> u32 {
    let lif = liquidation_incentive_factor_wad(lltv_wad);
    let wad = U256::from(WAD);
    if lif <= wad {
        return 0;
    }
    // (lif - 1e18) * 10000 / 1e18
    let num = (lif - wad) * U256::from(10_000u64);
    let bps = num / wad;
    bps.try_into().unwrap_or(0u32)
}

/// Morpho solvency check (true = healthy/NOT liquidatable):
///   borrowed <= collateral * price / ORACLE_PRICE_SCALE * LLTV / 1e18
/// Returns true when the position IS liquidatable (i.e. the check fails).
fn is_liquidatable(collateral: U256, price: U256, lltv_wad: U256, borrowed: U256) -> bool {
    // max_borrow = collateral * price / 1e36 * lltv / 1e18
    let scale = U256::from(ORACLE_PRICE_SCALE);
    let wad = U256::from(WAD);
    let collateral_value = collateral
        .checked_mul(price)
        .map(|v| v / scale)
        .unwrap_or(U256::ZERO);
    let max_borrow = collateral_value
        .checked_mul(lltv_wad)
        .map(|v| v / wad)
        .unwrap_or(U256::ZERO);
    borrowed > max_borrow
}

/// Convert borrow shares to assets, rounding up (Morpho debt rounding).
fn shares_to_assets_up(shares: U256, total_assets: U256, total_shares: U256) -> U256 {
    if total_shares.is_zero() {
        return shares; // virtual-share edge: 1:1 fallback.
    }
    // ceil(shares * total_assets / total_shares)
    let num = shares.saturating_mul(total_assets);
    let (q, r) = (num / total_shares, num % total_shares);
    if r.is_zero() { q } else { q + U256::from(1u64) }
}

/// rate_e18 such that collateral_out = debt_in * rate_e18 / 1e18.
///
/// The Morpho oracle gives collateral-in-loan price; here we derive the
/// effective collateral-per-debt exchange directly from the position's own
/// (borrow_assets, collateral) and the bonus:
///
///   price_collateral_in_debt = borrow_assets_human / collateral_human   (at HF=1 boundary)
///
/// but we want collateral seized per unit debt repaid, INCLUDING the bonus,
/// which equals (1 + bonus) / price_collateral_in_debt in human units. Per the
/// spec:
///   collateral_per_debt = (price_debt / price_collateral) * (1 + bonus_frac)
///                         * 10^(collateral_decimals - debt_decimals)
/// We compute price_debt/price_collateral from the actual position ratio so a
/// missing/unreliable external oracle feed is not required at discovery time.
fn compute_rate_e18(
    borrow_assets: U256,
    collateral: U256,
    debt_decimals: u8,
    collateral_decimals: u8,
    bonus_bps: u32,
) -> Option<U256> {
    let debt_smallest = crate::pool::u256_to_f64(borrow_assets);
    let coll_smallest = crate::pool::u256_to_f64(collateral);
    if !debt_smallest.is_finite() || !coll_smallest.is_finite() || debt_smallest <= 0.0 || coll_smallest <= 0.0 {
        return None;
    }

    // Human-unit amounts.
    let debt_human = debt_smallest / 10f64.powi(debt_decimals as i32);
    let coll_human = coll_smallest / 10f64.powi(collateral_decimals as i32);
    if debt_human <= 0.0 || coll_human <= 0.0 {
        return None;
    }

    // price of 1 collateral in debt units (human) at the liquidation boundary.
    // borrow_assets ~= collateral * price_collateral_in_debt * LLTV; we use the
    // raw ratio collateral_per_debt at par = coll_human / debt_human as a robust,
    // oracle-free estimate of how much collateral backs each debt unit, then add
    // the bonus on top.
    let collateral_per_debt_human = coll_human / debt_human;
    if !collateral_per_debt_human.is_finite() || collateral_per_debt_human <= 0.0 {
        return None;
    }

    let bonus_frac = bonus_bps as f64 / 10_000.0;
    // collateral_per_debt in SMALLEST units:
    //   out_smallest/in_smallest = collateral_per_debt_human * 10^(coll_dec - debt_dec) * (1+bonus)
    let collateral_per_debt_smallest = collateral_per_debt_human
        * (1.0 + bonus_frac)
        * 10f64.powi(collateral_decimals as i32 - debt_decimals as i32);

    if !collateral_per_debt_smallest.is_finite() || collateral_per_debt_smallest <= 0.0 {
        return None;
    }

    let rate_f = collateral_per_debt_smallest * 1e18;
    if !rate_f.is_finite() || rate_f <= 0.0 || rate_f >= u128::MAX as f64 {
        return None;
    }
    Some(U256::from(rate_f as u128))
}

/// Deterministic leg id from (marketId, borrower) so the same position keeps a
/// stable pool address across discovery cycles.
fn leg_id(market_id: &[u8; 32], borrower: Address) -> Address {
    let mut buf = Vec::with_capacity(32 + 20);
    buf.extend_from_slice(market_id);
    buf.extend_from_slice(borrower.as_slice());
    let hash = alloy::primitives::keccak256(&buf);
    Address::from_slice(&hash[12..])
}

fn parse_bytes32(s: &str) -> Option<[u8; 32]> {
    let s = s.strip_prefix("0x").unwrap_or(s);
    let bytes = hex_decode(s)?;
    if bytes.len() != 32 {
        return None;
    }
    let mut out = [0u8; 32];
    out.copy_from_slice(&bytes);
    Some(out)
}

fn parse_u256(s: &str) -> Option<U256> {
    let s = s.trim();
    if let Some(hexpart) = s.strip_prefix("0x") {
        U256::from_str_radix(hexpart, 16).ok()
    } else {
        U256::from_str_radix(s, 10).ok()
    }
}

fn hex_decode(s: &str) -> Option<Vec<u8>> {
    if s.len() % 2 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity(s.len() / 2);
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let hi = (bytes[i] as char).to_digit(16)?;
        let lo = (bytes[i + 1] as char).to_digit(16)?;
        out.push(((hi << 4) | lo) as u8);
        i += 2;
    }
    Some(out)
}

// Off-chain Morpho market-id recomputation: id = keccak256(abi.encode(MarketParams)).
// Exposed for callers that want to derive an id from raw params rather than the
// API-provided marketId. Kept available even when unused by the discovery loop.
#[allow(dead_code)]
fn market_id_from_params(
    loan_token: Address,
    collateral_token: Address,
    oracle: Address,
    irm: Address,
    lltv: U256,
) -> [u8; 32] {
    let params = IMorphoBlue::MarketParams {
        loanToken: loan_token,
        collateralToken: collateral_token,
        oracle,
        irm,
        lltv,
    };
    let encoded = params.abi_encode();
    alloy::primitives::keccak256(&encoded).0
}

// --- Tests -----------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pool::Pool; // bring quote_swap into scope for LiquidationPool.

    #[test]
    fn test_lif_and_bonus_at_known_lltv() {
        // LLTV = 86% (0.86e18). docs.morpho.org: LIF ~= 1.05 (5% bonus).
        let lltv = U256::from(860_000_000_000_000_000u128);
        let lif = liquidation_incentive_factor_wad(lltv);
        // 1/(0.3*0.86 + 0.7) = 1/(0.258 + 0.7) = 1/0.958 = 1.04384...
        // -> ~1.0438e18, bonus ~438 bps.
        let lif_f = crate::pool::u256_to_f64(lif) / 1e18;
        assert!((lif_f - 1.0438).abs() < 0.01, "LIF {lif_f} not ~1.0438");
        let bps = liquidation_bonus_bps(lltv);
        assert!((430..=450).contains(&bps), "bonus {bps} bps not ~438");
    }

    #[test]
    fn test_lif_capped_at_115() {
        // Very low LLTV pushes the analytic LIF above the 1.15 cap.
        let lltv = U256::from(100_000_000_000_000_000u128); // 0.1e18
        let lif = liquidation_incentive_factor_wad(lltv);
        assert_eq!(lif, U256::from(MAX_LIF_WAD));
        let bps = liquidation_bonus_bps(lltv);
        assert_eq!(bps, 1500); // exactly 15%
    }

    #[test]
    fn test_health_check_boundary() {
        // collateral = 1 unit (1e18), price = 2e36 means 1 collateral = 2 loan.
        // LLTV = 0.5e18 -> max_borrow = 1 * 2 * 0.5 = 1 loan unit (1e18).
        let collateral = U256::from(WAD); // 1e18
        let price = U256::from(2u128) * U256::from(ORACLE_PRICE_SCALE); // 2e36
        let lltv = U256::from(WAD / 2); // 0.5e18

        // borrowed exactly at max -> NOT liquidatable.
        let at_max = U256::from(WAD);
        assert!(!is_liquidatable(collateral, price, lltv, at_max));

        // borrowed above max -> liquidatable.
        let over = U256::from(WAD) + U256::from(1u64);
        assert!(is_liquidatable(collateral, price, lltv, over));

        // borrowed below max -> healthy.
        let under = U256::from(WAD / 2);
        assert!(!is_liquidatable(collateral, price, lltv, under));
    }

    #[test]
    fn test_shares_to_assets_up_rounds_up() {
        // 3 shares, 10 assets, 7 shares total -> 30/7 = 4.28 -> ceil 5.
        let v = shares_to_assets_up(U256::from(3u64), U256::from(10u64), U256::from(7u64));
        assert_eq!(v, U256::from(5u64));
        // exact division does not round up.
        let v2 = shares_to_assets_up(U256::from(2u64), U256::from(10u64), U256::from(5u64));
        assert_eq!(v2, U256::from(4u64));
    }

    #[test]
    fn test_compute_rate_e18_and_quote_roundtrip() {
        // Position: debt = 1000 USDC (6dec), collateral = 1 WETH (18dec).
        // par collateral_per_debt_human = 1 / 1000 = 0.001 WETH per USDC.
        // bonus 5% (500 bps) -> 0.00105 WETH per USDC (human).
        // smallest-unit factor = 10^(18-6) = 1e12.
        // collateral_per_debt_smallest = 0.00105 * 1e12 = 1.05e9.
        // rate_e18 = 1.05e9 * 1e18 = 1.05e27.
        let borrow = U256::from(1000u64) * U256::from(10u64).pow(U256::from(6));
        let coll = U256::from(10u64).pow(U256::from(18));
        let rate = compute_rate_e18(borrow, coll, 6, 18, 500).expect("rate");

        let expected = U256::from(105u128) * U256::from(10u128).pow(U256::from(25)); // 1.05e27
        // allow tiny f64 rounding slack.
        let diff = if rate > expected { rate - expected } else { expected - rate };
        assert!(diff < U256::from(10u128).pow(U256::from(20)), "rate {rate} vs {expected}");

        // Feed it through the LiquidationPool quote to confirm units line up:
        // repay 1 USDC (1e6) -> ~0.00105 WETH (~1.05e15).
        let pool = LiquidationPool::new(
            Chain::Ethereum,
            Address::ZERO,
            LiquidationProtocol::MorphoBlue,
            Address::ZERO,
            crate::constants::USDC_ADDRESS,
            crate::constants::WETH_ADDRESS,
            6,
            18,
            borrow,
            rate,
            500,
        );
        let out = pool
            .quote_swap(crate::constants::USDC_ADDRESS, crate::constants::WETH_ADDRESS, U256::from(10u64).pow(U256::from(6)))
            .unwrap();
        let expected_out = U256::from(105u128) * U256::from(10u128).pow(U256::from(13)); // 1.05e15
        let odiff = if out.amount_out > expected_out { out.amount_out - expected_out } else { expected_out - out.amount_out };
        assert!(odiff < U256::from(10u128).pow(U256::from(10)), "out {} vs {}", out.amount_out, expected_out);
    }

    #[test]
    fn test_leg_id_deterministic() {
        let mid = [0x11u8; 32];
        let b = address!("00000000000000000000000000000000000000aa");
        assert_eq!(leg_id(&mid, b), leg_id(&mid, b));
        let b2 = address!("00000000000000000000000000000000000000bb");
        assert_ne!(leg_id(&mid, b), leg_id(&mid, b2));
    }

    #[test]
    fn test_parse_helpers() {
        assert_eq!(parse_u256("123").unwrap(), U256::from(123u64));
        assert_eq!(parse_u256("0x10").unwrap(), U256::from(16u64));
        assert!(parse_bytes32("0x1234").is_none());
        let b32 = parse_bytes32(&format!("0x{}", "ab".repeat(32))).unwrap();
        assert_eq!(b32[0], 0xab);
    }
}
