//! Venus Protocol lending-LIQUIDATION discovery (Compound-V2 fork).
//!
//! Venus is a Compound-V2 fork: each market is a `vToken` (cToken) under a
//! `Comptroller`. A position is liquidatable when the Comptroller reports a
//! non-zero `shortfall`. The liquidator repays up to `closeFactor × borrowBalance`
//! of the borrowed market and seizes the borrower's collateral vToken at
//! `(1 + liquidationIncentive)` of the oracle value. We model that as one
//! [`AnyPool::Liquidation`] leg per `(user, debtUnderlying -> collateralUnderlying)`:
//!
//!   tokens = [debt underlying (repaid), collateral underlying (seized)]
//!
//! The seized asset is a *vToken*, but the executor redeems it immediately, so the
//! leg's `collateral` is modeled as the UNDERLYING of `vTokenCollateral`, and the
//! incentive + oracle + decimal scaling is baked into `rate_e18`
//! (same convention as `aave_liquidation::compute_rate_e18`).
//!
//! ## Execution call shape
//!   * **Core pool (BNB):** route through the `Liquidator` contract —
//!     `liquidateBorrow(vTokenBorrowed, borrower, repayAmount, vTokenCollateral)`.
//!   * **Isolated pools (zkSync Era, …):** no central Liquidator; call the
//!     borrowed market directly — `vToken.liquidateBorrow(borrower, repayAmount,
//!     vTokenCollateral)`.
//!
//! Both resolve to `LiquidationProtocol::Venus`; the executor picks the shape
//! per chain from the resolved `liquidator` address (`ZERO` ⇒ direct vToken).
//!
//! ## Borrower discovery
//! There is no on-chain borrower list. Candidates are supplied off-chain (env
//! `VENUS_CANDIDATES`, a comma-separated address list — typically populated from
//! a `Borrow`/`Mint`/`RepayBorrow` event index or a subgraph). Each candidate is
//! then gated on-chain via `Comptroller.getAccountLiquidity` and only kept when
//! `shortfall > 0`. With no candidates the discovery returns zero legs rather than
//! erroring.
//!
//! ## Resilience
//! All chain reads use a revert-tolerant Multicall3 `aggregate3(allowFailure)`
//! batched and wrapped in timeouts: a single reverting view (no underlying, no
//! borrow in a market, …) never aborts the discovery, which returns whatever it
//! successfully built. Env caps: `LIQ_MAX_USERS` (default 500), `VENUS_MAX_MARKETS`.

use std::time::Duration;

use alloy::primitives::{address, Address, Bytes, U256};
use alloy::providers::Provider;
use alloy::sol;
use alloy::sol_types::SolCall;

use crate::engine::Chain;
use crate::errors::ArlandaError;
use crate::pool::AnyPool;
use crate::pools::{LiquidationPool, LiquidationProtocol};

use super::PoolDiscovery;

/// Canonical Multicall3 (same address on every supported chain, incl. zkSync Era).
const MULTICALL3: Address = address!("cA11bde05977b3631167028862bE2a173976CA11");

/// 1e18 fixed-point scale (Compound/Venus mantissa unit).
const WAD: u128 = 1_000_000_000_000_000_000u128;

/// Default per-Comptroller cap on legs emitted when `LIQ_MAX_USERS` is unset.
const DEFAULT_MAX_USERS: usize = 500;

// ---------------------------------------------------------------------------
// On-chain interfaces (Venus = Compound V2 fork)
// ---------------------------------------------------------------------------

sol! {
    #[sol(rpc)]
    #[allow(missing_docs)]
    interface IComptroller {
        function getAccountLiquidity(address account) external view returns (uint256 err, uint256 liquidity, uint256 shortfall);
        function getAssetsIn(address account) external view returns (address[] memory);
        function closeFactorMantissa() external view returns (uint256);
        function liquidationIncentiveMantissa() external view returns (uint256);
        function oracle() external view returns (address);
    }

    #[sol(rpc)]
    #[allow(missing_docs)]
    interface IVToken {
        function underlying() external view returns (address);
        function borrowBalanceStored(address account) external view returns (uint256);
        function exchangeRateStored() external view returns (uint256);
        function getAccountSnapshot(address account) external view returns (uint256 err, uint256 vTokenBalance, uint256 borrowBalance, uint256 exchangeRateMantissa);
    }

    #[sol(rpc)]
    #[allow(missing_docs)]
    interface IVenusOracle {
        function getUnderlyingPrice(address vToken) external view returns (uint256);
    }

    #[sol(rpc)]
    #[allow(missing_docs)]
    interface IERC20Meta {
        function decimals() external view returns (uint8);
    }

    #[sol(rpc)]
    #[allow(missing_docs)]
    interface IMulticall3 {
        struct Call3 {
            address target;
            bool allowFailure;
            bytes callData;
        }
        struct Result {
            bool success;
            bytes returnData;
        }
        function aggregate3(Call3[] calldata calls) external payable returns (Result[] memory returnData);
    }
}

// ---------------------------------------------------------------------------
// Discovery configuration
// ---------------------------------------------------------------------------

/// Per-chain Venus deployment: the Comptroller(s) to scan plus the Core-pool
/// `Liquidator` address (or `ZERO` when liquidation is called directly on the
/// borrowed vToken, as in the isolated pools).
#[derive(Debug, Clone)]
pub struct VenusDeployment {
    /// Comptroller (Unitroller / isolated-pool Comptroller) contracts to scan.
    pub comptrollers: Vec<Address>,
    /// Core-pool `Liquidator` router. `ZERO` ⇒ call `vToken.liquidateBorrow`.
    pub liquidator: Address,
}

/// Discovery for Venus Protocol liquidation legs.
pub struct VenusLiquidationDiscovery {
    /// Venus deployment (Comptrollers + Liquidator) for the target chain.
    pub deployment: VenusDeployment,
    /// Borrower candidates to gate via `getAccountLiquidity` (`shortfall > 0`).
    /// No borrower list exists on-chain; populate from an event index / subgraph
    /// or via the `VENUS_CANDIDATES` env var.
    pub candidates: Vec<Address>,
    /// Cap on legs emitted across all Comptrollers (env `LIQ_MAX_USERS`).
    pub max_users: usize,
    /// Cap on markets (vTokens) inspected per borrower (env `VENUS_MAX_MARKETS`).
    pub max_markets_per_user: usize,
    /// RPC timeout for each multicall batch.
    pub timeout: Duration,
}

impl VenusLiquidationDiscovery {
    /// Build with an explicit deployment and candidate list.
    pub fn new(deployment: VenusDeployment, candidates: Vec<Address>) -> Self {
        Self {
            deployment,
            candidates,
            max_users: max_users_env(),
            max_markets_per_user: std::env::var("VENUS_MAX_MARKETS")
                .ok()
                .and_then(|v| v.parse::<usize>().ok())
                .filter(|n| *n > 0)
                .unwrap_or(24),
            timeout: Duration::from_secs(20),
        }
    }

    /// Use the well-known Venus deployment for a given chain, pulling borrower
    /// candidates from the `VENUS_CANDIDATES` env var (comma-separated). Returns
    /// an empty deployment (no Comptrollers ⇒ zero legs) for unconfigured chains.
    pub fn for_chain(chain: Chain) -> Self {
        Self::new(default_deployment(chain), candidates_from_env())
    }

    /// Attach (or replace) the borrower candidate list.
    pub fn with_candidates(mut self, candidates: Vec<Address>) -> Self {
        self.candidates = candidates;
        self
    }

    /// Revert-tolerant Multicall3 `aggregate3`, chunked + timed out.
    async fn aggregate<P: Provider>(
        &self,
        provider: &P,
        calls: Vec<IMulticall3::Call3>,
    ) -> Result<Vec<IMulticall3::Result>, ArlandaError> {
        if calls.is_empty() {
            return Ok(Vec::new());
        }
        let mc = IMulticall3::new(MULTICALL3, provider);
        let mut out = Vec::with_capacity(calls.len());
        for chunk in calls.chunks(80) {
            let builder = mc.aggregate3(chunk.to_vec());
            let res = tokio::time::timeout(self.timeout, builder.call())
                .await
                .map_err(|_| ArlandaError::RpcError("Venus multicall timed out".into()))?
                .map_err(|e| ArlandaError::RpcError(format!("Venus multicall failed: {e}")))?;
            out.extend(res);
        }
        Ok(out)
    }
}

/// A borrower flagged liquidatable, paired with the Comptroller it lives under.
#[derive(Clone)]
struct LiquidatableUser {
    /// Index into the discovery's `comptrollers` (selects closeFactor / oracle / …).
    cm_idx: usize,
    comptroller: Address,
    user: Address,
}

/// Per-(user, market) snapshot used to construct a leg.
struct MarketSnapshot {
    user_idx: usize,
    vtoken: Address,
    /// Underlying ERC-20 (or `ZERO` for the chain-native market).
    underlying: Address,
    underlying_decimals: u8,
    /// `borrowBalanceStored(user)` in debt underlying smallest-units.
    borrow_balance: U256,
    /// `getUnderlyingPrice(vToken)` (oracle USD price, mantissa-scaled).
    price: U256,
}

impl PoolDiscovery for VenusLiquidationDiscovery {
    async fn discover<P: Provider + Clone + 'static>(
        &self,
        provider: &P,
        chain: Chain,
    ) -> Result<Vec<AnyPool>, ArlandaError> {
        if self.deployment.comptrollers.is_empty() || self.candidates.is_empty() {
            return Ok(Vec::new());
        }

        // ---- Pass 1: per-Comptroller params + gate every candidate on shortfall. ----
        // closeFactor + liquidationIncentive + oracle per Comptroller, then
        // getAccountLiquidity(candidate) for each (comptroller, candidate).
        let comptrollers = &self.deployment.comptrollers;
        let mut p1_calls = Vec::new();
        for &cm in comptrollers {
            let c = IComptroller::new(cm, provider);
            p1_calls.push(call(cm, c.closeFactorMantissa().calldata().clone()));
            p1_calls.push(call(cm, c.liquidationIncentiveMantissa().calldata().clone()));
            p1_calls.push(call(cm, c.oracle().calldata().clone()));
        }
        let per_cm_calls = 3usize;
        let liquidity_offset = comptrollers.len() * per_cm_calls;

        let mut gate_index: Vec<(usize /*cm idx*/, Address /*user*/)> = Vec::new();
        for (ci, &cm) in comptrollers.iter().enumerate() {
            let c = IComptroller::new(cm, provider);
            for &user in self.candidates.iter() {
                p1_calls.push(call(cm, c.getAccountLiquidity(user).calldata().clone()));
                gate_index.push((ci, user));
            }
        }
        let p1 = self.aggregate(provider, p1_calls).await?;

        // Decode per-Comptroller params.
        let mut close_factor = vec![U256::ZERO; comptrollers.len()];
        let mut incentive = vec![U256::ZERO; comptrollers.len()];
        let mut oracle = vec![Address::ZERO; comptrollers.len()];
        for ci in 0..comptrollers.len() {
            let base = ci * per_cm_calls;
            close_factor[ci] = decode::<IComptroller::closeFactorMantissaCall>(&p1, base)
                .unwrap_or_else(|| U256::from(WAD / 2)); // 50% default
            incentive[ci] = decode::<IComptroller::liquidationIncentiveMantissaCall>(&p1, base + 1)
                .unwrap_or_else(|| U256::from(WAD)); // 1.0 ⇒ 0% bonus default
            oracle[ci] = decode::<IComptroller::oracleCall>(&p1, base + 2).unwrap_or(Address::ZERO);
        }

        // Keep candidates whose shortfall > 0.
        let mut users: Vec<LiquidatableUser> = Vec::new();
        for (k, (ci, user)) in gate_index.iter().enumerate() {
            if users.len() >= self.max_users {
                break;
            }
            let Some(acc) = decode::<IComptroller::getAccountLiquidityCall>(&p1, liquidity_offset + k)
            else {
                continue;
            };
            // err == 0 and shortfall > 0 ⇒ liquidatable.
            if acc.err == U256::ZERO && acc.shortfall > U256::ZERO && oracle[*ci] != Address::ZERO {
                users.push(LiquidatableUser {
                    cm_idx: *ci,
                    comptroller: comptrollers[*ci],
                    user: *user,
                });
            }
        }
        if users.is_empty() {
            return Ok(Vec::new());
        }

        // ---- Pass 2: per liquidatable user, enumerate entered markets. ----
        let mut p2_calls = Vec::new();
        for u in &users {
            let c = IComptroller::new(u.comptroller, provider);
            p2_calls.push(call(u.comptroller, c.getAssetsIn(u.user).calldata().clone()));
        }
        let p2 = self.aggregate(provider, p2_calls).await?;

        // markets[user_idx] = list of vTokens that user has entered.
        let mut markets: Vec<Vec<Address>> = Vec::with_capacity(users.len());
        for ui in 0..users.len() {
            let mut list = decode::<IComptroller::getAssetsInCall>(&p2, ui).unwrap_or_default();
            list.truncate(self.max_markets_per_user);
            markets.push(list);
        }

        // ---- Pass 3: per (user, market) read underlying / decimals / borrow / price. ----
        // For each market we need: underlying(), borrowBalanceStored(user),
        // getUnderlyingPrice(vToken) [via that user's Comptroller oracle], and the
        // underlying's decimals. We batch underlying+borrow+price first, then a
        // follow-up batch for the underlying decimals (addresses only known after).
        let mut p3_calls = Vec::new();
        let mut p3_index: Vec<(usize /*user idx*/, Address /*vtoken*/)> = Vec::new();
        for (ui, u) in users.iter().enumerate() {
            let oracle_addr = oracle[u.cm_idx];
            let orc = IVenusOracle::new(oracle_addr, provider);
            for &vt in &markets[ui] {
                let v = IVToken::new(vt, provider);
                p3_calls.push(call(vt, v.underlying().calldata().clone()));
                p3_calls.push(call(vt, v.borrowBalanceStored(u.user).calldata().clone()));
                p3_calls.push(call(oracle_addr, orc.getUnderlyingPrice(vt).calldata().clone()));
                p3_index.push((ui, vt));
            }
        }
        let p3 = self.aggregate(provider, p3_calls).await?;

        // Collect raw market reads; resolve underlying decimals in a follow-up batch.
        struct Raw {
            user_idx: usize,
            vtoken: Address,
            underlying: Address,
            borrow_balance: U256,
            price: U256,
        }
        let mut raws: Vec<Raw> = Vec::new();
        for (k, (ui, vt)) in p3_index.iter().enumerate() {
            let base = k * 3;
            // `underlying()` reverts on the native-asset market (vBNB / vETH) — treat
            // that as the chain-native token (ZERO sentinel, 18 decimals).
            let underlying =
                decode::<IVToken::underlyingCall>(&p3, base).unwrap_or(Address::ZERO);
            let borrow_balance =
                decode::<IVToken::borrowBalanceStoredCall>(&p3, base + 1).unwrap_or(U256::ZERO);
            let price = decode::<IVenusOracle::getUnderlyingPriceCall>(&p3, base + 2)
                .unwrap_or(U256::ZERO);
            raws.push(Raw {
                user_idx: *ui,
                vtoken: *vt,
                underlying,
                borrow_balance,
                price,
            });
        }

        // Follow-up batch: ERC-20 decimals for each non-native underlying.
        let mut dec_calls = Vec::new();
        let mut dec_index: Vec<usize> = Vec::new(); // -> raws index
        for (ri, r) in raws.iter().enumerate() {
            if r.underlying != Address::ZERO {
                dec_calls.push(call(r.underlying, IERC20Meta::decimalsCall {}.abi_encode().into()));
                dec_index.push(ri);
            }
        }
        let dec_res = self.aggregate(provider, dec_calls).await?;
        let mut decimals = vec![18u8; raws.len()]; // native default = 18
        for (j, &ri) in dec_index.iter().enumerate() {
            decimals[ri] = decode::<IERC20Meta::decimalsCall>(&dec_res, j).unwrap_or(18);
        }

        // Materialize snapshots, dropping markets with no debt or no price.
        let snapshots: Vec<MarketSnapshot> = raws
            .into_iter()
            .enumerate()
            .filter_map(|(ri, r)| {
                if r.borrow_balance.is_zero() || r.price.is_zero() {
                    return None;
                }
                Some(MarketSnapshot {
                    user_idx: r.user_idx,
                    vtoken: r.vtoken,
                    underlying: r.underlying,
                    underlying_decimals: decimals[ri],
                    borrow_balance: r.borrow_balance,
                    price: r.price,
                })
            })
            .collect();

        // ---- Build legs: per user, pick the largest debt market and the most ----
        // valuable *other* market as the seized collateral.
        let mut pools: Vec<AnyPool> = Vec::new();
        for (ui, u) in users.iter().enumerate() {
            if pools.len() >= self.max_users {
                break;
            }
            let cm_idx = u.cm_idx;
            let user_snaps: Vec<&MarketSnapshot> =
                snapshots.iter().filter(|s| s.user_idx == ui).collect();
            if user_snaps.len() < 2 {
                continue; // need a debt market and a distinct collateral market
            }

            // Debt = market with the largest USD borrow value.
            let debt = user_snaps.iter().copied().max_by(|a, b| {
                debt_value_usd(a).total_cmp(&debt_value_usd(b))
            });
            let Some(debt) = debt else { continue };

            // Collateral = the most valuable *other* market (highest oracle price as
            // a cheap proxy; the executor reconciles exact seizable amounts on-chain).
            let collateral = user_snaps
                .iter()
                .copied()
                .filter(|s| s.vtoken != debt.vtoken)
                .max_by(|a, b| a.price.cmp(&b.price));
            let Some(collateral) = collateral else { continue };

            let bonus_bps = bonus_bps_from_incentive(incentive[cm_idx]);
            let rate_e18 = compute_rate_e18(
                debt.price,
                collateral.price,
                debt.underlying_decimals,
                collateral.underlying_decimals,
                bonus_bps,
            );
            if rate_e18.is_zero() {
                continue;
            }

            // max_debt_to_cover = closeFactor × borrowBalance (debt smallest-units).
            let max_debt_to_cover = debt
                .borrow_balance
                .checked_mul(close_factor[cm_idx])
                .map(|v| v / U256::from(WAD))
                .unwrap_or(U256::ZERO);
            if max_debt_to_cover.is_zero() {
                continue;
            }

            pools.push(AnyPool::Liquidation(LiquidationPool::new(
                chain,
                leg_id(u.user, debt.vtoken, collateral.vtoken),
                LiquidationProtocol::Venus,
                u.user,
                debt.underlying,       // debt underlying (repaid)
                collateral.underlying, // collateral underlying (seized vToken's asset)
                debt.underlying_decimals,
                collateral.underlying_decimals,
                max_debt_to_cover,
                rate_e18,
                bonus_bps,
            )));
        }

        tracing::info!(
            "venus liquidation discovery: emitted {} legs on chain {:?} (liquidator={:?})",
            pools.len(),
            chain,
            self.deployment.liquidator
        );
        Ok(pools)
    }
}

// ---------------------------------------------------------------------------
// Pure helpers (unit-tested)
// ---------------------------------------------------------------------------

/// `LIQ_MAX_USERS` env cap (default 500, must be > 0).
fn max_users_env() -> usize {
    std::env::var("LIQ_MAX_USERS")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|n| *n > 0)
        .unwrap_or(DEFAULT_MAX_USERS)
}

/// Parse `VENUS_CANDIDATES` (comma/space separated hex addresses) into a list.
fn candidates_from_env() -> Vec<Address> {
    std::env::var("VENUS_CANDIDATES")
        .ok()
        .map(|s| {
            s.split([',', ' ', '\n', '\t'])
                .filter(|t| !t.trim().is_empty())
                .filter_map(|t| t.trim().parse::<Address>().ok())
                .collect()
        })
        .unwrap_or_default()
}

/// Liquidation bonus in bps from `liquidationIncentiveMantissa` (1e18-scaled):
///   bonus_bps = (incentive/1e18 − 1) × 10_000.
/// e.g. 1.1e18 ⇒ 1000 bps (10%). An incentive ≤ 1e18 yields 0.
fn bonus_bps_from_incentive(incentive_mantissa: U256) -> u32 {
    let wad = U256::from(WAD);
    if incentive_mantissa <= wad {
        return 0;
    }
    let num = (incentive_mantissa - wad)
        .checked_mul(U256::from(10_000u64))
        .unwrap_or(U256::ZERO);
    (num / wad).min(U256::from(u32::MAX)).to::<u32>()
}

/// `collateral_per_debt = (price_debt / price_collateral) × (1 + bonus_frac)
///   × 10^(collateral_decimals − debt_decimals)`, scaled by 1e18.
///
/// Venus oracle prices (`getUnderlyingPrice`) are USD with the same mantissa
/// scale across markets, so the price ratio is unit-free; mirrors
/// `aave_liquidation::compute_rate_e18`.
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
    if !(pd.is_finite() && pc.is_finite()) || pc <= 0.0 || pd <= 0.0 {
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

/// USD value of a market's borrow position (price × balance), as f64 for ranking.
fn debt_value_usd(s: &MarketSnapshot) -> f64 {
    crate::pool::u256_to_f64(s.price) * crate::pool::u256_to_f64(s.borrow_balance)
}

/// Deterministic leg id = keccak(user ++ vTokenDebt ++ vTokenCollateral)[12..].
fn leg_id(user: Address, vtoken_debt: Address, vtoken_collateral: Address) -> Address {
    let mut buf = Vec::with_capacity(60);
    buf.extend_from_slice(user.as_slice());
    buf.extend_from_slice(vtoken_debt.as_slice());
    buf.extend_from_slice(vtoken_collateral.as_slice());
    Address::from_slice(&alloy::primitives::keccak256(&buf)[12..])
}

/// Build a Multicall3 `Call3` with `allowFailure: true` so a reverting view never
/// aborts the batch.
fn call(target: Address, data: Bytes) -> IMulticall3::Call3 {
    IMulticall3::Call3 {
        target,
        allowFailure: true,
        callData: data,
    }
}

/// Decode the `index`-th multicall result for call type `C`, `None` on
/// failure / revert / decode error.
fn decode<C: SolCall>(results: &[IMulticall3::Result], index: usize) -> Option<C::Return> {
    let r = results.get(index)?;
    if !r.success {
        return None;
    }
    C::abi_decode_returns(&r.returnData).ok()
}

/// Well-known Venus deployments per chain.
///
/// Sources (verified June 2026):
///   * BNB Core Unitroller `0xfD36E2c2a6789Db23113685031d7F16329158384` and
///     Liquidator `0x0870793286aada55d39ce7f82fb2766e8004cf43`
///     — VenusProtocol/venus-protocol `deployments/bscmainnet_addresses.json`.
///   * zkSync Era Comptroller_Core `0xddE4D098D9995B659724ae6d5E3FB9681Ac941B1`
///     — VenusProtocol/isolated-pools `deployments/zksyncmainnet_addresses.json`.
///     Isolated pools have NO central Liquidator: liquidate directly on the
///     borrowed vToken, hence `liquidator = ZERO`.
///
/// NOTE: the engine has no BNB-Chain `Chain` variant, so the BNB Core deployment
/// is currently unreachable through `for_chain` and lives here only as a
/// reference / for callers that wire it explicitly via `new`. Ethereum/Arbitrum/
/// Base/Optimism/Unichain Venus deployments are left empty (pass via `new`) until
/// their isolated-pool Comptroller lists are confirmed.
fn default_deployment(chain: Chain) -> VenusDeployment {
    match chain {
        // zkSync Era — Venus isolated pools (under-served; the priority target).
        Chain::Zksync => VenusDeployment {
            comptrollers: vec![address!("ddE4D098D9995B659724ae6d5E3FB9681Ac941B1")],
            liquidator: Address::ZERO, // isolated pools: direct vToken.liquidateBorrow
        },
        // Other supported chains: no confirmed Venus deployment wired here yet.
        _ => VenusDeployment {
            comptrollers: Vec::new(),
            liquidator: Address::ZERO,
        },
    }
}

/// BNB Core Unitroller (Comptroller). The engine lacks a BNB `Chain` variant, so
/// this is exposed for callers that construct the discovery explicitly.
pub const BNB_CORE_COMPTROLLER: Address = address!("fD36E2c2a6789Db23113685031d7F16329158384");
/// BNB Core `Liquidator` router (`liquidateBorrow(vToken, borrower, repay, vTokenCollateral)`).
pub const BNB_CORE_LIQUIDATOR: Address = address!("0870793286aada55d39ce7f82fb2766e8004cf43");
/// zkSync Era Venus Comptroller_Core (isolated pool).
pub const ZKSYNC_CORE_COMPTROLLER: Address = address!("ddE4D098D9995B659724ae6d5E3FB9681Ac941B1");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bonus_bps_from_incentive_10pct() {
        // 1.1e18 ⇒ 10% bonus ⇒ 1000 bps.
        let inc = U256::from(1_100_000_000_000_000_000u128);
        assert_eq!(bonus_bps_from_incentive(inc), 1000);
    }

    #[test]
    fn bonus_bps_from_incentive_8pct() {
        // 1.08e18 ⇒ 800 bps.
        let inc = U256::from(1_080_000_000_000_000_000u128);
        assert_eq!(bonus_bps_from_incentive(inc), 800);
    }

    #[test]
    fn bonus_bps_no_incentive_is_zero() {
        // ≤ 1e18 ⇒ 0 bps (no bonus / malformed).
        assert_eq!(bonus_bps_from_incentive(U256::from(WAD)), 0);
        assert_eq!(bonus_bps_from_incentive(U256::ZERO), 0);
    }

    #[test]
    fn rate_e18_same_decimals_with_bonus() {
        // debt & collateral priced equally, 10% bonus, equal decimals ⇒
        // 1 debt buys 1.10 collateral. (f64 rounding ⇒ assert within slack.)
        let price = U256::from(1_000_000_000_000_000_000u128); // 1e18 mantissa
        let r = compute_rate_e18(price, price, 18, 18, 1000);
        let expected = U256::from(1_100_000_000_000_000_000u128);
        let diff = if r > expected { r - expected } else { expected - r };
        assert!(diff < U256::from(1_000_000u64), "rate {r} vs {expected}");
    }

    #[test]
    fn rate_e18_decimal_adjustment() {
        // debt = USDC(6dec, $1), collateral = WETH(18dec, $2000), 10% bonus.
        // price_debt = 1e18, price_collateral = 2000e18 (Venus 18-mantissa USD).
        // collateral_per_debt = (1/2000) * 1.10 * 10^(18-6)
        //   = 0.00055 * 1e12 = 5.5e8 collateral-units per debt-unit
        // rate_e18 = 5.5e8 * 1e18 = 5.5e26.
        let price_debt = U256::from(WAD); // 1e18
        let price_collateral = U256::from(2000u64) * U256::from(WAD); // 2000e18
        let r = compute_rate_e18(price_debt, price_collateral, 6, 18, 1000);
        let expected = U256::from(550_000_000u128) * U256::from(10u128).pow(U256::from(18u32));
        let diff = if r > expected { r - expected } else { expected - r };
        assert!(diff < U256::from(10u128).pow(U256::from(12u32)), "rate {r} vs {expected}");
    }

    #[test]
    fn rate_e18_zero_price_is_safe() {
        assert_eq!(compute_rate_e18(U256::ZERO, U256::from(1u32), 18, 18, 1000), U256::ZERO);
        assert_eq!(compute_rate_e18(U256::from(1u32), U256::ZERO, 18, 18, 1000), U256::ZERO);
    }

    #[test]
    fn rate_and_quote_roundtrip() {
        use crate::pool::Pool;
        // 1 USDC repay -> collateral worth $1.10 in WETH at $2000 -> 0.00055 WETH.
        let price_debt = U256::from(WAD);
        let price_collateral = U256::from(2000u64) * U256::from(WAD);
        let rate = compute_rate_e18(price_debt, price_collateral, 6, 18, 1000);
        let debt = Address::repeat_byte(0xDE);
        let coll = Address::repeat_byte(0xC0);
        let cap = U256::from(1_000_000u128); // 1 USDC
        let pool = LiquidationPool::new(
            Chain::Zksync,
            Address::ZERO,
            LiquidationProtocol::Venus,
            Address::ZERO,
            debt,
            coll,
            6,
            18,
            cap,
            rate,
            1000,
        );
        let out = pool.quote_swap(debt, coll, U256::from(1_000_000u128)).unwrap();
        // 0.00055 WETH = 5.5e14 wei.
        let expected = U256::from(550_000_000_000_000u128);
        let diff = if out.amount_out > expected { out.amount_out - expected } else { expected - out.amount_out };
        assert!(diff < U256::from(10u128).pow(U256::from(9u32)), "out {} vs {}", out.amount_out, expected);
        // over-cap clamps.
        let out2 = pool.quote_swap(debt, coll, U256::from(9_000_000u128)).unwrap();
        assert_eq!(out2.amount_out, out.amount_out);
        // reverse is a dead edge.
        assert_eq!(pool.quote_swap(coll, debt, U256::from(1u64)).unwrap().amount_out, U256::ZERO);
    }

    #[test]
    fn close_factor_caps_debt() {
        // closeFactor 0.5e18 against a 10 USDC borrow ⇒ 5 USDC repayable.
        let close_factor = U256::from(WAD / 2);
        let borrow = U256::from(10_000_000u64); // 10 USDC
        let max = borrow.checked_mul(close_factor).map(|v| v / U256::from(WAD)).unwrap();
        assert_eq!(max, U256::from(5_000_000u64));
    }

    #[test]
    fn leg_id_deterministic_and_distinct() {
        let u = Address::repeat_byte(0xAA);
        let d = Address::repeat_byte(0x01);
        let c = Address::repeat_byte(0x02);
        assert_eq!(leg_id(u, d, c), leg_id(u, d, c));
        assert_ne!(leg_id(u, d, c), leg_id(u, c, d));
    }

    #[test]
    fn for_chain_zksync_has_comptroller_others_empty() {
        let z = VenusLiquidationDiscovery::for_chain(Chain::Zksync);
        assert_eq!(z.deployment.comptrollers, vec![ZKSYNC_CORE_COMPTROLLER]);
        // Unconfigured chains ⇒ zero Comptrollers ⇒ zero legs.
        let e = VenusLiquidationDiscovery::for_chain(Chain::Ethereum);
        assert!(e.deployment.comptrollers.is_empty());
    }

    #[test]
    fn known_address_constants_parse() {
        let bnb: Address = "0xfD36E2c2a6789Db23113685031d7F16329158384".parse().unwrap();
        assert_eq!(BNB_CORE_COMPTROLLER, bnb);
        let liq: Address = "0x0870793286aada55d39ce7f82fb2766e8004cf43".parse().unwrap();
        assert_eq!(BNB_CORE_LIQUIDATOR, liq);
        let zk: Address = "0xddE4D098D9995B659724ae6d5E3FB9681Ac941B1".parse().unwrap();
        assert_eq!(ZKSYNC_CORE_COMPTROLLER, zk);
    }
}
