//! Compound V3 (Comet) lending-LIQUIDATION discovery.
//!
//! Compound V3 liquidations are a 2-step protocol flow:
//!   1. `absorb(absorber, accounts)` — the protocol seizes an underwater account's
//!      collateral into protocol reserves (the protocol eats the position).
//!   2. `buyCollateral(asset, minAmount, baseAmount, recipient)` — anyone may buy
//!      that protocol-held collateral at a *storefront discount*, paying with the
//!      market's BASE token. **Your profit is realized here.**
//!
//! We therefore model the OPPORTUNITY as a bounded leg where you SPEND the Comet
//! BASE token to RECEIVE discounted collateral:
//!     tokens = [baseToken (debt-side, spent), collateralAsset (received)]
//! emitted as `AnyPool::Liquidation`.
//!
//! ## What we actually detect
//! The cleanest *immediately-actionable* leg needs no off-chain borrower index:
//! for each configured Comet, for each registered collateral asset whose
//! `getCollateralReserves(asset) > 0` (the protocol already holds seized
//! collateral that is buyable *now*) AND whose storefront is open
//! (`getReserves() < targetReserves()`), we derive the discount rate from the
//! on-chain `quoteCollateral(asset, probeBase)` and emit a base->collateral leg.
//!
//! Accounts that are currently `isLiquidatable` but not yet absorbed are *also*
//! surfaced (best-effort, behind an env flag) — but note in the emitted comment
//! that those require an `absorb()` first before `buyCollateral` works, so they
//! are speculative and capped hard.
//!
//! All on-chain reads use a revert-tolerant Multicall3 `aggregate3` so a single
//! reverting view (common for assets with no open storefront) never aborts the
//! whole discovery.

use std::time::Duration;

use alloy::primitives::{address, Address, Bytes, I256, U256};
use alloy::providers::Provider;
use alloy::sol;
use alloy::sol_types::SolCall;

use crate::engine::Chain;
use crate::errors::ArlandaError;
use crate::pool::AnyPool;
use crate::pools::{LiquidationPool, LiquidationProtocol};
use super::PoolDiscovery;

/// Canonical Multicall3 (same address on every supported chain).
const MULTICALL3: Address = address!("cA11bde05977b3631167028862bE2a173976CA11");

/// 1e18 fixed-point scale.
const WAD: u128 = 1_000_000_000_000_000_000u128;

sol! {
    #[sol(rpc)]
    interface IComet {
        function baseToken() external view returns (address);
        function numAssets() external view returns (uint8);
        function isLiquidatable(address account) external view returns (bool);
        function getReserves() external view returns (int256);
        function targetReserves() external view returns (uint256);
        function storeFrontPriceFactor() external view returns (uint256);
        function getCollateralReserves(address asset) external view returns (uint256);
        function quoteCollateral(address asset, uint256 baseAmount) external view returns (uint256);
        function getPrice(address priceFeed) external view returns (uint256);
        function getAssetInfo(uint8 i) external view returns (
            uint8 offset,
            address asset,
            address priceFeed,
            uint64 scale,
            uint64 borrowCollateralFactor,
            uint64 liquidateCollateralFactor,
            uint64 liquidationFactor,
            uint128 supplyCap
        );
    }

    #[sol(rpc)]
    interface IERC20Meta {
        function decimals() external view returns (uint8);
    }

    #[sol(rpc)]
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

/// Discovery for Compound V3 (Comet) liquidation/storefront legs.
pub struct CometLiquidationDiscovery {
    /// Comet market contracts to scan (one per base asset per chain).
    pub comets: Vec<Address>,
    /// Optional explicit borrower candidates to gate via `isLiquidatable`.
    /// (No borrower list exists on-chain; populate from a subgraph or an event
    /// index of `Withdraw`/`Absorb`/`AbsorbCollateral` over a recent range.)
    pub candidate_accounts: Vec<Address>,
    /// Per-Comet cap on collateral legs emitted (env: `LIQ_MAX_USERS`).
    pub max_legs_per_comet: usize,
    /// Per-Comet base-units probe used to derive the `quoteCollateral` rate.
    /// 0 => auto-derive from `getCollateralReserves` value.
    pub probe_base: U256,
    /// RPC timeout for the multicall batches.
    pub timeout: Duration,
}

impl CometLiquidationDiscovery {
    /// Build with an explicit Comet list.
    pub fn new(comets: Vec<Address>) -> Self {
        let max_legs = std::env::var("LIQ_MAX_USERS")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(64);
        Self {
            comets,
            candidate_accounts: Vec::new(),
            max_legs_per_comet: max_legs,
            probe_base: U256::ZERO,
            timeout: Duration::from_secs(20),
        }
    }

    /// Use the well-known Comet deployments for a given chain.
    /// Addresses sourced from docs.compound.finance / compound-finance/comet
    /// `deployments/`. Returns an empty discovery (no comets) for unsupported
    /// chains, which then yields zero legs rather than erroring.
    pub fn for_chain(chain: Chain) -> Self {
        Self::new(default_comets(chain))
    }

    /// Attach off-chain borrower candidates (subgraph / event index) to also gate
    /// via `isLiquidatable`. These legs need an `absorb()` first.
    pub fn with_candidates(mut self, accounts: Vec<Address>) -> Self {
        self.candidate_accounts = accounts;
        self
    }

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
        // Chunk to keep individual eth_call payloads sane.
        for chunk in calls.chunks(80) {
            let builder = mc.aggregate3(chunk.to_vec());
            let res = tokio::time::timeout(self.timeout, builder.call())
                .await
                .map_err(|_| ArlandaError::RpcError("Comet multicall timed out".into()))?
                .map_err(|e| ArlandaError::RpcError(format!("Comet multicall failed: {e}")))?;
            out.extend(res);
        }
        Ok(out)
    }
}

/// Per-Comet static metadata gathered in the first pass.
struct CometMeta {
    comet: Address,
    base_token: Address,
    base_decimals: u8,
    num_assets: u8,
    /// reserves vs target — storefront is "open" when reserves < target.
    reserves: I256,
    target_reserves: U256,
}

/// Per-asset info gathered in the second pass.
struct AssetInfo {
    asset: Address,
    liquidation_factor: u64, // 1e18-scaled
}

impl PoolDiscovery for CometLiquidationDiscovery {
    async fn discover<P: Provider + Clone + 'static>(&self, provider: &P, chain: Chain) -> Result<Vec<AnyPool>, ArlandaError> {
        if self.comets.is_empty() {
            return Ok(Vec::new());
        }

        // ---- Pass 1: per-Comet base token, asset count, reserves vs target. ----
        let mut p1_calls = Vec::new();
        for &comet in &self.comets {
            let c = IComet::new(comet, provider);
            p1_calls.push(call(comet, c.baseToken().calldata().clone()));
            p1_calls.push(call(comet, c.numAssets().calldata().clone()));
            p1_calls.push(call(comet, c.getReserves().calldata().clone()));
            p1_calls.push(call(comet, c.targetReserves().calldata().clone()));
        }
        let p1 = self.aggregate(provider, p1_calls).await?;

        let mut metas: Vec<CometMeta> = Vec::new();
        for (i, &comet) in self.comets.iter().enumerate() {
            let base = i * 4;
            let base_token = match decode::<IComet::baseTokenCall>(&p1, base) {
                Some(r) => r,
                None => continue, // not a Comet / RPC issue — skip this market.
            };
            let num_assets = decode::<IComet::numAssetsCall>(&p1, base + 1).unwrap_or(0);
            let reserves = decode::<IComet::getReservesCall>(&p1, base + 2).unwrap_or(I256::ZERO);
            let target_reserves =
                decode::<IComet::targetReservesCall>(&p1, base + 3).unwrap_or(U256::ZERO);
            metas.push(CometMeta {
                comet,
                base_token,
                base_decimals: 0, // filled in pass 2
                num_assets,
                reserves,
                target_reserves,
            });
        }
        if metas.is_empty() {
            return Ok(Vec::new());
        }

        // ---- Pass 2: base-token decimals + per-asset getAssetInfo. ----
        let mut p2_calls = Vec::new();
        // base decimals
        for m in &metas {
            p2_calls.push(call(
                m.base_token,
                IERC20Meta::decimalsCall {}.abi_encode().into(),
            ));
        }
        // getAssetInfo(i) for each asset of each comet
        let mut asset_index: Vec<(usize /*meta idx*/, u8 /*asset i*/)> = Vec::new();
        for (mi, m) in metas.iter().enumerate() {
            let c = IComet::new(m.comet, provider);
            for i in 0..m.num_assets {
                p2_calls.push(call(m.comet, c.getAssetInfo(i).calldata().clone()));
                asset_index.push((mi, i));
            }
        }
        let p2 = self.aggregate(provider, p2_calls).await?;

        for (mi, m) in metas.iter_mut().enumerate() {
            m.base_decimals = decode::<IERC20Meta::decimalsCall>(&p2, mi).unwrap_or(18);
        }
        let assets_offset = metas.len();
        let mut assets_by_comet: Vec<Vec<AssetInfo>> = (0..metas.len()).map(|_| Vec::new()).collect();
        for (k, (mi, _i)) in asset_index.iter().enumerate() {
            if let Some(info) = decode::<IComet::getAssetInfoCall>(&p2, assets_offset + k) {
                assets_by_comet[*mi].push(AssetInfo {
                    asset: info.asset,
                    liquidation_factor: info.liquidationFactor,
                });
            }
        }

        // ---- Pass 3: collateral reserves + asset decimals + storeFrontPriceFactor + probe quote. ----
        // Build the probe per comet (in base smallest-units).
        let mut probes: Vec<U256> = Vec::with_capacity(metas.len());
        for m in &metas {
            probes.push(self.probe_for(m));
        }

        let mut p3_calls = Vec::new();
        // storeFrontPriceFactor per comet
        for m in &metas {
            p3_calls.push(call(
                m.comet,
                IComet::storeFrontPriceFactorCall {}.abi_encode().into(),
            ));
        }
        // per (comet, asset): getCollateralReserves, decimals, quoteCollateral(probe)
        let mut triple_index: Vec<(usize, usize)> = Vec::new(); // (meta idx, asset idx within comet)
        for (mi, m) in metas.iter().enumerate() {
            let c = IComet::new(m.comet, provider);
            for (ai, a) in assets_by_comet[mi].iter().enumerate() {
                p3_calls.push(call(m.comet, c.getCollateralReserves(a.asset).calldata().clone()));
                p3_calls.push(call(a.asset, IERC20Meta::decimalsCall {}.abi_encode().into()));
                p3_calls.push(call(
                    m.comet,
                    c.quoteCollateral(a.asset, probes[mi]).calldata().clone(),
                ));
                triple_index.push((mi, ai));
            }
        }
        let p3 = self.aggregate(provider, p3_calls).await?;

        let sfpf_offset = 0usize;
        let triples_offset = metas.len();

        let store_front: Vec<U256> = metas
            .iter()
            .enumerate()
            .map(|(mi, _)| decode::<IComet::storeFrontPriceFactorCall>(&p3, sfpf_offset + mi).unwrap_or(U256::ZERO))
            .collect();

        let mut pools: Vec<AnyPool> = Vec::new();
        let mut emitted_per_comet = vec![0usize; metas.len()];

        for (k, (mi, ai)) in triple_index.iter().enumerate() {
            let m = &metas[*mi];
            // Storefront must be OPEN for buyCollateral to work.
            let storefront_open = m.reserves < signed(m.target_reserves);
            if !storefront_open {
                continue;
            }
            if emitted_per_comet[*mi] >= self.max_legs_per_comet {
                continue;
            }

            let base = triples_offset + k * 3;
            let coll_reserves =
                decode::<IComet::getCollateralReservesCall>(&p3, base).unwrap_or(U256::ZERO);
            // Only assets the protocol already holds (buyable now).
            if coll_reserves.is_zero() {
                continue;
            }
            let asset_decimals = decode::<IERC20Meta::decimalsCall>(&p3, base + 1).unwrap_or(18);
            let coll_out = decode::<IComet::quoteCollateralCall>(&p3, base + 2).unwrap_or(U256::ZERO);

            let probe = probes[*mi];
            if probe.is_zero() || coll_out.is_zero() {
                continue;
            }

            // rate_e18 = collateral_out * 1e18 / base_in  (smallest-units rate).
            let rate_e18 = coll_out
                .checked_mul(U256::from(WAD))
                .map(|v| v / probe)
                .unwrap_or(U256::ZERO);
            if rate_e18.is_zero() {
                continue;
            }

            // max_debt_to_cover = base needed to drain the buyable collateral.
            // base = coll_reserves / rate (in collateral terms) => invert rate.
            // base_for_all = coll_reserves * 1e18 / rate_e18.
            let max_debt_to_cover = coll_reserves
                .checked_mul(U256::from(WAD))
                .map(|v| v / rate_e18)
                .unwrap_or(U256::ZERO);
            if max_debt_to_cover.is_zero() {
                continue;
            }

            // DiscountFactor = storeFrontPriceFactor * (1e18 - liquidationFactor) / 1e18
            let a = &assets_by_comet[*mi][*ai];
            let discount_factor = store_front[*mi]
                .checked_mul(U256::from(WAD).saturating_sub(U256::from(a.liquidation_factor)))
                .map(|v| v / U256::from(WAD))
                .unwrap_or(U256::ZERO);
            let bonus_bps = bps_from_wad(discount_factor);

            pools.push(AnyPool::Liquidation(LiquidationPool::new(
                chain,
                m.comet,
                LiquidationProtocol::CometV3,
                Address::ZERO, // storefront leg: no specific account to absorb.
                m.base_token,  // debt-side = base token we SPEND in buyCollateral.
                a.asset,       // collateral we RECEIVE at a discount.
                m.base_decimals,
                asset_decimals,
                max_debt_to_cover,
                rate_e18,
                bonus_bps,
            )));
            emitted_per_comet[*mi] += 1;
        }

        // ---- Optional: surface currently-liquidatable accounts (need absorb first). ----
        // These are speculative: buyCollateral only becomes profitable AFTER an
        // absorb() opens the storefront for that account's collateral. We gate the
        // candidate list with isLiquidatable and emit nothing actionable here
        // unless the operator opts in via env, to avoid phantom legs.
        if std::env::var("LIQ_EMIT_ABSORB_CANDIDATES").ok().as_deref() == Some("1")
            && !self.candidate_accounts.is_empty()
        {
            self.emit_liquidatable_notes(provider, &metas, &mut pools, chain).await.ok();
        }

        Ok(pools)
    }
}

impl CometLiquidationDiscovery {
    /// Derive the probe (in base smallest-units) used for `quoteCollateral`.
    fn probe_for(&self, m: &CometMeta) -> U256 {
        if !self.probe_base.is_zero() {
            return self.probe_base;
        }
        // 1 unit of base in smallest units, capped to something quotable.
        // e.g. 6-dec USDC => 1e6, 18-dec USDS => 1e18.
        let dec = m.base_decimals.min(36) as u32;
        U256::from(10u64).pow(U256::from(dec))
    }

    /// Best-effort: gate `candidate_accounts` via `isLiquidatable`. Currently this
    /// only logs / no-ops on the emitted-pools side because an absorb is required
    /// first; kept as a hook for an absorb-then-buy strategy.
    async fn emit_liquidatable_notes<P: Provider>(
        &self,
        provider: &P,
        metas: &[CometMeta],
        _pools: &mut [AnyPool],
        _chain: Chain,
    ) -> Result<(), ArlandaError> {
        let mut calls = Vec::new();
        let mut idx: Vec<(usize, Address)> = Vec::new();
        for (mi, m) in metas.iter().enumerate() {
            let c = IComet::new(m.comet, provider);
            for &acct in self.candidate_accounts.iter().take(self.max_legs_per_comet) {
                calls.push(call(m.comet, c.isLiquidatable(acct).calldata().clone()));
                idx.push((mi, acct));
            }
        }
        let res = self.aggregate(provider, calls).await?;
        let mut liquidatable = 0usize;
        for (k, (_mi, _acct)) in idx.iter().enumerate() {
            if decode::<IComet::isLiquidatableCall>(&res, k).unwrap_or(false) {
                liquidatable += 1;
            }
        }
        if liquidatable > 0 {
            tracing::info!(
                "Comet: {} candidate account(s) currently liquidatable (require absorb() before buyCollateral)",
                liquidatable
            );
        }
        Ok(())
    }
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

/// Decode the `index`-th multicall result for call type `C`, returning `None` on
/// failure / revert / decode error.
fn decode<C: SolCall>(results: &[IMulticall3::Result], index: usize) -> Option<C::Return> {
    let r = results.get(index)?;
    if !r.success {
        return None;
    }
    C::abi_decode_returns(&r.returnData).ok()
}

/// Convert a discount factor in 1e18-fixed-point to basis points.
fn bps_from_wad(wad_value: U256) -> u32 {
    // bps = wad_value / 1e18 * 10000 = wad_value * 10000 / 1e18
    let bps = wad_value
        .checked_mul(U256::from(10_000u64))
        .map(|v| v / U256::from(WAD))
        .unwrap_or(U256::ZERO);
    bps.min(U256::from(u32::MAX)).to::<u32>()
}

/// Reinterpret a `U256` as a signed `I256` for the `getReserves()` comparison.
fn signed(v: U256) -> I256 {
    I256::try_from(v).unwrap_or(I256::MAX)
}

/// Well-known Comet (Compound V3) market deployments per chain.
/// Source: docs.compound.finance and compound-finance/comet `deployments/`.
fn default_comets(chain: Chain) -> Vec<Address> {
    match chain {
        Chain::Ethereum => vec![
            address!("c3d688B66703497DAA19211EEdff47f25384cdc3"), // cUSDCv3
            address!("A17581A9E3356d9A858b789D68B4d866e593aE94"), // cWETHv3
            address!("5D409e56D886231aDAf00c8775665AD0f9897b56"), // cUSDSv3
            address!("3Afdc9BCA9213A35503b077a6072F3D0d5AB0840"), // cUSDTv3
        ],
        Chain::Arbitrum => vec![
            address!("9c4ec768c28520B0a86df9d3F9B43A3e8AAd6F58"), // cUSDCv3 (native USDC)
            address!("A5EDBDD9646f8dFF606d7448e414884C7d905dCA"), // cUSDCev3 (bridged USDC.e)
            address!("6f7D514bbD4aFf3BcD1140B7344b32f063dEe486"), // cWETHv3
            address!("d98Be00b5D27fc98112BdE293e487f8D4cA57d07"), // cUSDTv3
        ],
        Chain::Base => vec![
            address!("b125E6687d4313864e53df431d5425969c15Eb2F"), // cUSDCv3
            address!("46e6b214b524310239732D51387075E0e70970bf"), // cWETHv3
            address!("784efeB622244d2348d4F2522f8860B96fbEcE89"), // cAEROv3
            address!("2c776041CCFe903071AF44aa147368a9c8EEA518"), // cUSDbCv3
        ],
        Chain::Polygon => vec![
            address!("F25212E676D1F7F89Cd72fFEe66158f541246445"), // cUSDCv3 (USDC.e)
            address!("aeB318360f27748Acb200CE616E389A6C9409a07"), // cUSDTv3
        ],
        // Optimism Comets exist but we leave the explicit list empty so callers
        // pass them in via `new(..)`; returns zero legs rather than guessing.
        Chain::Optimism => vec![
            address!("2e44e174f7D53F0212823acC11C01A11d58c5bCB"), // cUSDCv3
            address!("995E394b8B2437aC8Ce61Ee0bC610D617962B214"), // cUSDTv3
            address!("E36A30D249f7761327fd973001A32010b521b6Fd"), // cWETHv3
        ],
        // Other chains (Monad/Unichain/ZKsync/Kaia/Kava/Tempo/…): no Comet here.
        _ => vec![],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_default_comets_nonempty() {
        // Each supported chain ships at least one known Comet market.
        for chain in [Chain::Ethereum, Chain::Arbitrum, Chain::Base, Chain::Polygon, Chain::Optimism] {
            assert!(!default_comets(chain).is_empty(), "missing Comets for {chain:?}");
        }
    }

    #[test]
    fn test_bps_from_wad() {
        // 5% discount factor (0.05e18) => 500 bps.
        let df = U256::from(WAD) / U256::from(20u64);
        assert_eq!(bps_from_wad(df), 500);
        // 0 => 0 bps.
        assert_eq!(bps_from_wad(U256::ZERO), 0);
    }

    #[test]
    fn test_probe_scales_with_base_decimals() {
        let d = CometLiquidationDiscovery::new(vec![Address::ZERO]);
        let mut m = CometMeta {
            comet: Address::ZERO,
            base_token: Address::ZERO,
            base_decimals: 6,
            num_assets: 0,
            reserves: I256::ZERO,
            target_reserves: U256::ZERO,
        };
        assert_eq!(d.probe_for(&m), U256::from(1_000_000u64)); // 1e6 for 6-dec base
        m.base_decimals = 18;
        assert_eq!(d.probe_for(&m), U256::from(WAD)); // 1e18 for 18-dec base
    }

    #[test]
    fn test_storefront_open_signed_compare() {
        // reserves = -10 (negative => below target) => storefront open vs target 0.
        assert!(I256::try_from(-10i64).unwrap() < signed(U256::ZERO));
        // reserves = 100 >= target 50 => closed.
        assert!(!(signed(U256::from(100u64)) < signed(U256::from(50u64))));
    }
}
