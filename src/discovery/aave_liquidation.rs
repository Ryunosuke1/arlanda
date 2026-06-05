//! Aave-V3-family lending **liquidation** discovery.
//!
//! Scans an Aave-V3 (or Spark, an Aave-V3 fork) deployment for borrowers whose
//! `healthFactor < 1e18` and emits one [`AnyPool::Liquidation`] leg per
//! `(user, debtAsset -> collateralAsset)` opportunity.
//!
//! ## Strategy
//! 1. **Candidate set (off-chain):** query an Aave-V3 subgraph (Messari /
//!    aave-schema) for accounts that currently have an open borrow, together
//!    with their per-reserve borrow/collateral balances. This is far more
//!    robust than scanning `Borrow` events over a block range.
//! 2. **On-chain gate (multicall):** for each candidate, call
//!    `getUserAccountData(user)` in tolerant multicall batches and keep only
//!    users with `healthFactor < LIQ_HF_MAX * 1e18`.
//! 3. **Leg construction:** for each liquidatable user pick the largest debt
//!    reserve and the largest collateral reserve (from the subgraph balances),
//!    fetch asset prices from the `AaveOracle`, the per-reserve liquidation
//!    bonus from the `AaveProtocolDataProvider`, compute a fixed
//!    collateral-per-debt `rate_e18` (bonus included) and the close-factor
//!    capped `max_debt_to_cover`, then build a single leg.
//!
//! The struct is generic over the Pool / Oracle / data-provider addresses so a
//! single implementation serves both Aave V3 and Spark. If only a
//! `PoolAddressesProvider` is supplied, the oracle and data provider are
//! resolved on-chain via `getPriceOracle()` / `getPoolDataProvider()`.
//!
//! ## Resilience
//! All network calls are wrapped in timeouts and tolerate errors: a failed
//! subgraph page, a reverting multicall item, or a missing price simply skips
//! that candidate and the discovery returns whatever it successfully built.
//! Env caps: `LIQ_MAX_USERS` (default 500), `LIQ_HF_MAX` (default 1.0).

use std::time::Duration;

use alloy::primitives::{Address, U256};
use alloy::providers::Provider;
use alloy::sol;
use serde::{Deserialize, Serialize};
use tokio::time::timeout;

use crate::engine::Chain;
use crate::errors::ArlandaError;
use crate::pool::AnyPool;
use crate::pools::{LiquidationPool, LiquidationProtocol};

use super::PoolDiscovery;

// ---------------------------------------------------------------------------
// On-chain interfaces (Aave V3 / Spark share the same ABI)
// ---------------------------------------------------------------------------

sol! {
    #[sol(rpc)]
    interface IAaveV3Pool {
        function getUserAccountData(address user) external view returns (
            uint256 totalCollateralBase,
            uint256 totalDebtBase,
            uint256 availableBorrowsBase,
            uint256 currentLiquidationThreshold,
            uint256 ltv,
            uint256 healthFactor
        );
    }

    #[sol(rpc)]
    interface IPoolAddressesProvider {
        function getPriceOracle() external view returns (address);
        function getPoolDataProvider() external view returns (address);
        function getPool() external view returns (address);
    }

    #[sol(rpc)]
    interface IAaveOracle {
        function getAssetPrice(address asset) external view returns (uint256);
    }

    #[sol(rpc)]
    interface IAaveProtocolDataProvider {
        function getReserveConfigurationData(address asset) external view returns (
            uint256 decimals,
            uint256 ltv,
            uint256 liquidationThreshold,
            uint256 liquidationBonus,
            uint256 reserveFactor,
            bool usageAsCollateralEnabled,
            bool borrowingEnabled,
            bool stableBorrowRateEnabled,
            bool isActive,
            bool isFrozen
        );
    }
}

const DEFAULT_MAX_USERS: usize = 500;
/// 0.95 in WAD (1e18) — the Aave V3 close-factor health-factor threshold.
const CLOSE_FACTOR_HF_THRESHOLD: U256 = U256::from_limbs([950_000_000_000_000_000u64, 0, 0, 0]);
/// Spark Pool on Ethereum mainnet (Aave V3 fork).
pub const SPARK_POOL_ETHEREUM: Address =
    Address::new(*b"\xC1\x3e\x21\xB6\x48\xA5\xEe\x79\x49\x02\x34\x20\x38\xFF\x3a\xDA\xB6\x6B\xE9\x87");

// ---------------------------------------------------------------------------
// Discovery configuration
// ---------------------------------------------------------------------------

/// How the oracle + protocol-data-provider addresses are obtained.
#[derive(Debug, Clone)]
enum AddressSource {
    /// Resolve oracle + data provider on-chain from the addresses provider.
    Provider(Address),
    /// Use the explicitly supplied oracle + data provider addresses.
    Explicit { oracle: Address, data_provider: Address },
}

pub struct AaveLiquidationDiscovery {
    /// The protocol this discovery targets (Aave V3 or Spark).
    pub protocol: LiquidationProtocol,
    /// The lending Pool contract (`liquidationCall` / `getUserAccountData`).
    pub pool: Address,
    /// Subgraph endpoint (Messari / aave-schema) used to enumerate borrowers.
    pub subgraph_url: String,
    source: AddressSource,
}

impl AaveLiquidationDiscovery {
    /// Construct using a `PoolAddressesProvider` — the oracle and protocol data
    /// provider are resolved on-chain at discovery time.
    pub fn from_addresses_provider(
        protocol: LiquidationProtocol,
        pool: Address,
        addresses_provider: Address,
        subgraph_url: &str,
    ) -> Self {
        Self {
            protocol,
            pool,
            subgraph_url: subgraph_url.to_string(),
            source: AddressSource::Provider(addresses_provider),
        }
    }

    /// Construct with explicit oracle + protocol-data-provider addresses
    /// (avoids two extra RPC round-trips).
    pub fn with_addresses(
        protocol: LiquidationProtocol,
        pool: Address,
        oracle: Address,
        data_provider: Address,
        subgraph_url: &str,
    ) -> Self {
        Self {
            protocol,
            pool,
            subgraph_url: subgraph_url.to_string(),
            source: AddressSource::Explicit { oracle, data_provider },
        }
    }

    /// Convenience constructor for Spark on Ethereum mainnet.
    pub fn spark_ethereum(addresses_provider: Address, subgraph_url: &str) -> Self {
        Self::from_addresses_provider(
            LiquidationProtocol::Spark,
            SPARK_POOL_ETHEREUM,
            addresses_provider,
            subgraph_url,
        )
    }

    fn max_users() -> usize {
        std::env::var("LIQ_MAX_USERS")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .filter(|n| *n > 0)
            .unwrap_or(DEFAULT_MAX_USERS)
    }

    /// Health-factor ceiling (in WAD). Default 1.0 (only already-liquidatable).
    /// Setting `LIQ_HF_MAX` above 1.0 also surfaces near-liquidation positions.
    fn hf_max_wad() -> U256 {
        let hf: f64 = std::env::var("LIQ_HF_MAX")
            .ok()
            .and_then(|v| v.parse::<f64>().ok())
            .filter(|v| v.is_finite() && *v > 0.0)
            .unwrap_or(1.0);
        U256::from((hf * 1e18) as u128)
    }

    /// Resolve oracle + data-provider addresses, tolerating RPC failures.
    async fn resolve_addresses<P: Provider>(&self, provider: &P) -> Option<(Address, Address)> {
        match &self.source {
            AddressSource::Explicit { oracle, data_provider } => Some((*oracle, *data_provider)),
            AddressSource::Provider(ap) => {
                let provider_iface = IPoolAddressesProvider::new(*ap, provider);
                let oracle = timeout(
                    Duration::from_secs(10),
                    provider_iface.getPriceOracle().call(),
                )
                .await
                .ok()?
                .ok()?;
                let data_provider = timeout(
                    Duration::from_secs(10),
                    provider_iface.getPoolDataProvider().call(),
                )
                .await
                .ok()?
                .ok()?;
                Some((oracle, data_provider))
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Subgraph models (Messari / aave-schema)
// ---------------------------------------------------------------------------

#[derive(Serialize)]
struct GraphQLQuery {
    query: String,
}

#[derive(Deserialize)]
struct SubgraphEnvelope {
    data: Option<AccountsData>,
    #[serde(default)]
    errors: Option<Vec<serde_json::Value>>,
}

#[derive(Deserialize)]
struct AccountsData {
    #[serde(default)]
    accounts: Vec<SgAccount>,
}

#[derive(Deserialize)]
struct SgAccount {
    id: String,
    #[serde(default)]
    positions: Vec<SgPosition>,
}

#[derive(Deserialize)]
struct SgPosition {
    /// "BORROWER" | "COLLATERAL" | "LENDER" ...
    #[serde(default)]
    side: Option<String>,
    /// True while the position is open.
    #[serde(rename = "isCollateral", default)]
    is_collateral: Option<bool>,
    /// Current balance in the asset's smallest units (as a decimal string).
    #[serde(default)]
    balance: Option<String>,
    #[serde(default)]
    asset: Option<SgAsset>,
}

#[derive(Deserialize)]
struct SgAsset {
    /// Underlying token address.
    id: String,
    #[serde(default)]
    decimals: Option<i64>,
}

/// A flattened per-reserve balance for one user.
#[derive(Debug, Clone)]
struct ReserveBalance {
    asset: Address,
    decimals: u8,
    /// raw smallest-unit balance
    balance: U256,
}

/// A candidate borrower with their largest debt and collateral reserves.
#[derive(Debug, Clone)]
struct Candidate {
    user: Address,
    debt: ReserveBalance,
    collateral: ReserveBalance,
}

fn parse_u256_dec(s: &str) -> Option<U256> {
    let t = s.trim();
    // Subgraph "balance" is normally an integer string of smallest units, but
    // tolerate a stray decimal point just in case.
    let int_part = t.split('.').next().unwrap_or(t);
    if int_part.is_empty() {
        return Some(U256::ZERO);
    }
    U256::from_str_radix(int_part, 10).ok()
}

impl AaveLiquidationDiscovery {
    /// Page through the subgraph and build per-user candidates (largest debt +
    /// largest collateral reserve). Returns at most `max_users` candidates.
    async fn fetch_candidates(&self, max_users: usize) -> Vec<Candidate> {
        let client = match reqwest::Client::builder()
            .timeout(Duration::from_secs(20))
            .build()
        {
            Ok(c) => c,
            Err(_) => return Vec::new(),
        };

        let mut candidates: Vec<Candidate> = Vec::new();
        let mut skip = 0usize;
        let page = 200usize;

        while candidates.len() < max_users {
            // Accounts that currently hold an open BORROWER position. We pull
            // every open position so we can pick largest debt + collateral.
            let query = format!(
                r#"{{
                    accounts(
                        first: {page}, skip: {skip},
                        where: {{ openPositionCount_gt: 0 }},
                        orderBy: openPositionCount, orderDirection: desc
                    ) {{
                        id
                        positions(where: {{ balance_gt: 0 }}, first: 50) {{
                            side
                            isCollateral
                            balance
                            asset {{ id decimals }}
                        }}
                    }}
                }}"#
            );

            let resp = match timeout(
                Duration::from_secs(20),
                client
                    .post(&self.subgraph_url)
                    .json(&GraphQLQuery { query })
                    .send(),
            )
            .await
            {
                Ok(Ok(r)) => r,
                _ => break, // network failure -> return what we have
            };

            let env: SubgraphEnvelope = match resp.json().await {
                Ok(v) => v,
                Err(_) => break,
            };

            if env.errors.as_ref().map(|e| !e.is_empty()).unwrap_or(false) {
                // Schema mismatch or query error: stop, return what we built.
                break;
            }

            let accounts = match env.data {
                Some(d) => d.accounts,
                None => break,
            };

            let len = accounts.len();
            for acc in accounts {
                if let Some(c) = candidate_from_account(acc) {
                    candidates.push(c);
                    if candidates.len() >= max_users {
                        break;
                    }
                }
            }

            if len < page {
                break;
            }
            skip += page;
        }

        candidates
    }

    /// Tolerant, multicall-batched health-factor filter. Keeps users whose
    /// `healthFactor < hf_max_wad` (and `> 0`; HF == u256::MAX means no debt).
    async fn filter_liquidatable<P: Provider>(
        &self,
        provider: &P,
        candidates: Vec<Candidate>,
        hf_max: U256,
    ) -> Vec<Candidate> {
        let mut kept = Vec::new();

        for batch in candidates.chunks(50) {
            let mut mc = provider.multicall().dynamic();
            for c in batch {
                mc = mc.add_dynamic(IAaveV3Pool::new(self.pool, provider).getUserAccountData(c.user));
            }

            // try_aggregate(false): per-call failures don't abort the batch.
            let results = match timeout(Duration::from_secs(20), mc.try_aggregate(false)).await {
                Ok(Ok(r)) => r,
                _ => continue, // whole batch failed -> skip it, keep going
            };

            for (c, res) in batch.iter().zip(results.into_iter()) {
                let Ok(data) = res else { continue };
                let hf = data.healthFactor;
                // HF == 0 can mean "no debt / undefined"; require a real debt.
                if hf > U256::ZERO && hf < hf_max && data.totalDebtBase > U256::ZERO {
                    kept.push(c.clone());
                }
            }
        }

        kept
    }
}

/// Pick the largest debt reserve and the largest collateral reserve for a
/// subgraph account. Returns `None` if either side is missing.
fn candidate_from_account(acc: SgAccount) -> Option<Candidate> {
    let user = acc.id.parse::<Address>().ok()?;

    let mut best_debt: Option<ReserveBalance> = None;
    let mut best_collateral: Option<ReserveBalance> = None;

    for pos in acc.positions {
        let Some(asset_raw) = pos.asset.as_ref() else { continue };
        let Ok(asset) = asset_raw.id.parse::<Address>() else { continue };
        let decimals = asset_raw.decimals.unwrap_or(18).clamp(0, 36) as u8;
        let balance = pos
            .balance
            .as_deref()
            .and_then(parse_u256_dec)
            .unwrap_or(U256::ZERO);
        if balance.is_zero() {
            continue;
        }

        let rb = ReserveBalance { asset, decimals, balance };
        let side = pos.side.as_deref().unwrap_or("").to_ascii_uppercase();
        let is_collateral = pos.is_collateral.unwrap_or(false);

        if side.contains("BORROW") {
            if best_debt.as_ref().map(|b| balance > b.balance).unwrap_or(true) {
                best_debt = Some(rb);
            }
        } else if is_collateral || side.contains("COLLATERAL") || side.contains("LENDER") || side.contains("SUPPLI") {
            if best_collateral.as_ref().map(|b| balance > b.balance).unwrap_or(true) {
                best_collateral = Some(rb);
            }
        }
    }

    Some(Candidate {
        user,
        debt: best_debt?,
        collateral: best_collateral?,
    })
}

/// `collateral_per_debt = (price_debt / price_collateral) * (1 + bonus_frac)
///   * 10^(collateral_decimals - debt_decimals)`, then scaled by 1e18.
fn compute_rate_e18(
    price_debt: U256,
    price_collateral: U256,
    debt_decimals: u8,
    collateral_decimals: u8,
    bonus_bps: u32,
) -> U256 {
    if price_collateral.is_zero() {
        return U256::ZERO;
    }
    let pd = crate::pool::u256_to_f64(price_debt);
    let pc = crate::pool::u256_to_f64(price_collateral);
    if !(pd.is_finite() && pc.is_finite()) || pc <= 0.0 {
        return U256::ZERO;
    }
    let bonus_frac = 1.0 + (bonus_bps as f64) / 10_000.0;
    let dec_adj = 10f64.powi(collateral_decimals as i32 - debt_decimals as i32);
    let collateral_per_debt = (pd / pc) * bonus_frac * dec_adj;
    if !collateral_per_debt.is_finite() || collateral_per_debt <= 0.0 {
        return U256::ZERO;
    }
    let scaled = collateral_per_debt * 1e18;
    if !scaled.is_finite() || scaled <= 0.0 || scaled >= 3.4e38 {
        return U256::ZERO;
    }
    U256::from(scaled as u128)
}

/// Close factor numerator/denominator: 100% of the debt if `HF < 0.95`,
/// otherwise 50% (Aave V3 semantics).
fn close_factor_num_den(hf_wad: U256) -> (U256, U256) {
    if hf_wad < CLOSE_FACTOR_HF_THRESHOLD {
        (U256::from(100u32), U256::from(100u32))
    } else {
        (U256::from(50u32), U256::from(100u32))
    }
}

impl PoolDiscovery for AaveLiquidationDiscovery {
    async fn discover<P: Provider + Clone + 'static>(&self, provider: &P, chain: Chain) -> Result<Vec<AnyPool>, ArlandaError> {
        let max_users = Self::max_users();
        let hf_max = Self::hf_max_wad();

        // 1. Candidate borrowers from the subgraph (off-chain, tolerant).
        let candidates = self.fetch_candidates(max_users).await;
        if candidates.is_empty() {
            return Ok(Vec::new());
        }

        // 2. On-chain health-factor gate (tolerant multicall). Re-fetch HF per
        //    user so we know the close factor precisely.
        let liquidatable = self.filter_liquidatable(provider, candidates, hf_max).await;
        if liquidatable.is_empty() {
            return Ok(Vec::new());
        }

        // 3. Resolve oracle + data provider (tolerant). Without prices we
        //    cannot price the legs, so bail out gracefully with what we have.
        let Some((oracle_addr, dp_addr)) = self.resolve_addresses(provider).await else {
            return Ok(Vec::new());
        };

        let mut pools: Vec<AnyPool> = Vec::new();

        for cand in liquidatable {
            // Per-user HF for the close factor (cheap single call, tolerated).
            let hf = match timeout(
                Duration::from_secs(8),
                IAaveV3Pool::new(self.pool, provider)
                    .getUserAccountData(cand.user)
                    .call(),
            )
            .await
            {
                Ok(Ok(d)) => d.healthFactor,
                _ => continue,
            };

            // Asset prices (base currency, same scale across assets).
            let oracle = IAaveOracle::new(oracle_addr, provider);
            let price_debt = match timeout(
                Duration::from_secs(8),
                oracle.getAssetPrice(cand.debt.asset).call(),
            )
            .await
            {
                Ok(Ok(p)) => p,
                _ => continue,
            };
            let price_collateral = match timeout(
                Duration::from_secs(8),
                oracle.getAssetPrice(cand.collateral.asset).call(),
            )
            .await
            {
                Ok(Ok(p)) => p,
                _ => continue,
            };
            if price_debt.is_zero() || price_collateral.is_zero() {
                continue;
            }

            // Per-reserve liquidation bonus (e.g. 10500 = 5% bonus).
            let dp = IAaveProtocolDataProvider::new(dp_addr, provider);
            let bonus_bps: u32 = match timeout(
                Duration::from_secs(8),
                dp.getReserveConfigurationData(cand.collateral.asset).call(),
            )
            .await
            {
                Ok(Ok(cfg)) => {
                    let lb = cfg.liquidationBonus;
                    if lb > U256::from(10_000u32) {
                        (lb - U256::from(10_000u32)).saturating_to::<u32>()
                    } else {
                        0
                    }
                }
                // If the bonus call fails, fall back to a conservative 5%.
                _ => 500,
            };

            let rate_e18 = compute_rate_e18(
                price_debt,
                price_collateral,
                cand.debt.decimals,
                cand.collateral.decimals,
                bonus_bps,
            );
            if rate_e18.is_zero() {
                continue;
            }

            // Close factor: 100% of debt if HF < 0.95, else 50%.
            let (cf_num, cf_den) = close_factor_num_den(hf);
            let max_debt_to_cover = cand.debt.balance.saturating_mul(cf_num) / cf_den;
            if max_debt_to_cover.is_zero() {
                continue;
            }

            // Synthetic pool id encodes the borrower for uniqueness.
            let id = cand.user;

            pools.push(AnyPool::Liquidation(LiquidationPool::new(
                chain,
                id,
                self.protocol,
                cand.user,
                cand.debt.asset,
                cand.collateral.asset,
                cand.debt.decimals,
                cand.collateral.decimals,
                max_debt_to_cover,
                rate_e18,
                bonus_bps,
            )));
        }

        Ok(pools)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rate_e18_same_decimals_with_bonus() {
        // debt and collateral both priced 1.0 in base units, 5% bonus,
        // identical decimals -> 1 debt buys 1.05 collateral.
        let price = U256::from(100_000_000u64); // 1e8 (Aave base scale)
        let r = compute_rate_e18(price, price, 18, 18, 500);
        assert_eq!(r, U256::from(1_050_000_000_000_000_000u128));
    }

    #[test]
    fn rate_e18_decimal_adjustment() {
        // debt = USDC(6 dec, $1), collateral = WETH(18 dec, $2000), 8% bonus.
        // price_debt = 1e8, price_collateral = 2000e8.
        // collateral_per_debt = (1/2000) * 1.08 * 10^(18-6)
        //                     = 0.00054 * 1e12 = 5.4e8 collateral-units per debt-unit
        // rate_e18 = 5.4e8 * 1e18 = 5.4e26
        let price_debt = U256::from(100_000_000u64); // 1e8
        let price_collateral = U256::from(200_000_000_000u64); // 2000e8
        let r = compute_rate_e18(price_debt, price_collateral, 6, 18, 800);
        // 5.4e26
        let expected = U256::from(540_000_000u128) * U256::from(10u128).pow(U256::from(18u32));
        // Allow tiny float rounding (< 1e10 on a 5.4e26 magnitude).
        let diff = if r > expected { r - expected } else { expected - r };
        assert!(diff < U256::from(10u128).pow(U256::from(12u32)), "rate {r} vs {expected}");
    }

    #[test]
    fn rate_e18_zero_price_is_safe() {
        assert_eq!(compute_rate_e18(U256::ZERO, U256::from(1u32), 18, 18, 500), U256::ZERO);
        assert_eq!(compute_rate_e18(U256::from(1u32), U256::ZERO, 18, 18, 500), U256::ZERO);
    }

    #[test]
    fn parse_u256_dec_tolerates_decimal() {
        assert_eq!(parse_u256_dec("12345"), Some(U256::from(12345u32)));
        assert_eq!(parse_u256_dec("12345.678"), Some(U256::from(12345u32)));
        assert_eq!(parse_u256_dec(""), Some(U256::ZERO));
    }

    #[test]
    fn spark_pool_address_constant() {
        // Sanity: the byte literal parses back to the documented checksum addr.
        let expected: Address = "0xC13e21B648A5Ee794902342038FF3aDAB66BE987".parse().unwrap();
        assert_eq!(SPARK_POOL_ETHEREUM, expected);
    }
}
