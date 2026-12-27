//! Linear mint/redeem leg discovery (ERC-4626 vaults, PSM, LST/LRT wrappers,
//! Aave aTokens) — emits [`LinearPool`] legs.
//!
//! Historically this was the Sky/Spark synthetic-leg discovery emitting
//! `SkyPool`s; it now emits the generalized linear edge (unique venue id,
//! rate-encoding reserves, per-direction caps + atomic flags) and covers:
//! - Ethereum static venues, each on-chain verified 2026-12-15 (symbol /
//!   `asset()` / rate measured via Alchemy eth_call; see constants): sUSDS,
//!   sDAI, LitePSM DAI↔USDC, DaiUsds, nine ERC-4626 savings vaults,
//!   wstETH↔stETH, weETH↔eETH, rETH deposit-pool/burn (sentinel 23),
//!   cbETH rate-only (no on-chain mint/redeem), sUSDe (redeem cooldown
//!   ⇒ non-atomic in that direction).
//! - Aave V3 aToken legs on every chain with a verified Pool address
//!   (`constants::aave_v3_pool`): reserves enumerated on-chain via
//!   `getReservesList` + `getReserveData`, so no aToken address is guessed.
//!   Frozen dust reserves (frozen with supply cap ≤ 1 token) are skipped.
//! - Stablecoin-leg expansion (2026-12-27): Spark PSM3 pair legs on
//!   Base/Arbitrum (USDS/sUSDS/USDC, sentinel 27), Compound III Comet
//!   cUSDCv3↔USDC on Ethereum/Base/Arbitrum (sentinel 28), and LST
//!   primary mint WETH→stETH/frxETH (sentinel 29,
//!   redeem non-atomic). Addresses from primary registries/docs and
//!   verified on-chain; see constants.
//!
//! Pools are emitted stale at par rate; the enumerator refresh measures the
//! real rate/caps before topology prices them.

use alloy::primitives::{Address, U256};
use alloy::providers::Provider;
use futures::future::join_all;

use crate::constants;
use crate::engine::Chain;
use crate::errors::ArlandaError;
use crate::pool::AnyPool;
use crate::pools::linear::{LinearKind, LinearPool, LinearRateSource, StakeMode};
use alloy::sol;

sol! {
    /// Aave V3 Pool (current ReserveData layout; see pools::linear).
    #[sol(rpc)]
    interface IAaveV3Pool {
        struct ReserveConfigurationMap { uint256 data; }
        struct ReserveData {
            ReserveConfigurationMap configuration;
            uint128 liquidityIndex;
            uint128 currentLiquidityRate;
            uint128 variableBorrowIndex;
            uint128 currentVariableBorrowRate;
            uint128 currentStableBorrowRate;
            uint40 lastUpdateTimestamp;
            uint16 id;
            address aTokenAddress;
            address stableDebtTokenAddress;
            address variableDebtTokenAddress;
            address interestRateStrategyAddress;
            uint128 accruedToTreasury;
            uint128 unbacked;
            uint128 isolationModeTotalDebt;
        }
        function getReservesList() external view returns (address[] memory);
        function getReserveData(address asset) external view returns (ReserveData memory);
    }
}
use super::PoolDiscovery;

pub struct SkyDiscovery {
    pub usds_address: Option<Address>,
    pub usdc_address: Option<Address>,
    pub susds_address: Option<Address>,
}

impl SkyDiscovery {
    pub fn new(chain: Chain) -> Self {
        let config = constants::get_config(chain);
        Self {
            usds_address: config.usds,
            usdc_address: Some(config.usdc),
            susds_address: config.susds,
        }
    }

    pub fn with_tokens(usds: Address, usdc: Address, susds: Address) -> Self {
        Self {
            usds_address: Some(usds),
            usdc_address: Some(usdc),
            susds_address: Some(susds),
        }
    }
}

fn erc4626(chain: Chain, vault: Address, asset: Address, dv: u8, da: u8, atomic: [bool; 2]) -> AnyPool {
    AnyPool::Linear(LinearPool::new(
        chain, vault, LinearKind::Erc4626, LinearRateSource::Erc4626Preview,
        vault, asset, dv, da, atomic,
    ))
}

/// Aave V3 aToken legs for `chain`, enumerated on-chain from the verified
/// Pool address. Returns an empty vec on chains without a verified Pool or
/// if the Pool does not answer (discovery of other venues continues).
async fn discover_aave_atokens<P: Provider + Clone>(provider: &P, chain: Chain) -> Vec<AnyPool> {
    let Some(pool_addr) = constants::aave_v3_pool(chain) else {
        return Vec::new();
    };
    let pool = IAaveV3Pool::new(pool_addr, provider);
    let reserves = match pool.getReservesList().call().await {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!("linear: Aave getReservesList failed on {chain:?}: {e}");
            return Vec::new();
        }
    };
    let results = join_all(reserves.iter().map(|&underlying| {
        let pool = IAaveV3Pool::new(pool_addr, provider.clone());
        async move {
            let data = pool.getReserveData(underlying).call().await.ok()?;
            Some((underlying, data))
        }
    }))
    .await;

    let mut out = Vec::new();
    for (underlying, data) in results.into_iter().flatten() {
        let cfg = data.configuration.data;
        let bit = |n: usize| (cfg >> n) & U256::from(1u8) == U256::from(1u8);
        let (active, frozen, paused) = (bit(56), bit(57), bit(60));
        let decimals = ((cfg >> 48usize) & U256::from(0xffu16)).to::<u8>();
        let supply_cap_tokens = (cfg >> 116usize) & ((U256::from(1u8) << 36usize) - U256::from(1u8));
        let atoken = data.aTokenAddress;
        if !active || paused || atoken.is_zero() {
            continue;
        }
        // Frozen with a dust supply cap = wound-down reserve; skip the leg
        // (its redeem liquidity is negligible and it only adds refresh load).
        if frozen && supply_cap_tokens <= U256::from(1u8) {
            continue;
        }
        out.push(AnyPool::Linear(LinearPool::new(
            chain,
            atoken,
            LinearKind::AaveAToken { pool: pool_addr },
            LinearRateSource::Fixed,
            atoken,
            underlying,
            decimals,
            decimals,
            // Supply/withdraw settle atomically on-chain and execute via
            // router sentinel 22 (SWAP_AAVE).
            [true, true],
        )));
    }
    tracing::info!("linear: {} Aave aToken legs on {chain:?}", out.len());
    out
}

impl PoolDiscovery for SkyDiscovery {
    async fn discover<P: Provider + Clone + 'static>(
        &self,
        provider: &P,
        chain: Chain,
    ) -> Result<Vec<AnyPool>, ArlandaError> {
        let mut pools: Vec<AnyPool> = Vec::new();

        // Wrapped-native wrap/unwrap: connects the V4 native-currency
        // node (address(0)) to the wrapped-native node at 1:1. Only on
        // chains with a verified WETH9-style wrapper.
        if let Some(wrapped) = constants::wrapped_native(chain) {
            pools.push(AnyPool::Linear(LinearPool::new(
                chain, wrapped, LinearKind::WrappedNative, LinearRateSource::Fixed,
                wrapped, Address::ZERO, 18, 18, [true, true],
            )));
        }

        // sUSDS/USDS ERC-4626 (chains whose config carries Sky addresses).
        if let (Some(susds), Some(usds)) = (self.susds_address, self.usds_address) {
            pools.push(erc4626(chain, susds, usds, 18, 18, [true, true]));
        }

        if chain == Chain::Ethereum {
            use crate::constants::{
                CBETH_ADDRESS, DAIUSDS_CONVERTER, DAI_ADDRESS, EETH_ADDRESS, FRXETH_ADDRESS,
                FRXUSD_ADDRESS, FRAX_ADDRESS, CRVUSD_ADDRESS, DOLA_ADDRESS, LITEPSM_USDC,
                OUSD_ADDRESS, RETH_ADDRESS, SDAI_ADDRESS, SCRVUSD_ADDRESS, SDOLA_ADDRESS,
                SFRAX_ADDRESS, SFRXETH_ADDRESS, SFRXUSD_ADDRESS, STEAKUSDC_ADDRESS, STETH_ADDRESS,
                STUSD_ADDRESS, SUSDE_ADDRESS, USDA_ADDRESS, USDE_ADDRESS, USDM_ADDRESS,
                WEETH_ADDRESS, WETH_ADDRESS, WOUSD_ADDRESS, WSTETH_ADDRESS, WUSDM_ADDRESS,
            };
            // LitePSM: DAI↔USDC 1:1 (tin/tout measured 0; caps from pocket
            // gem balance and buf on refresh).
            if let Some(usdc) = self.usdc_address {
                pools.push(AnyPool::Linear(LinearPool::new(
                    chain, LITEPSM_USDC, LinearKind::LitePsm, LinearRateSource::Fixed,
                    DAI_ADDRESS, usdc, 18, 6, [true, true],
                )));
            }
            // DaiUsds converter: USDS↔DAI 1:1 mint/burn.
            if let Some(usds) = self.usds_address {
                pools.push(AnyPool::Linear(LinearPool::new(
                    chain, DAIUSDS_CONVERTER, LinearKind::DaiUsds, LinearRateSource::Fixed,
                    usds, DAI_ADDRESS, 18, 18, [true, true],
                )));
            }
            // sDAI ERC-4626 over DAI.
            pools.push(erc4626(chain, SDAI_ADDRESS, DAI_ADDRESS, 18, 18, [true, true]));

            // ERC-4626 savings vaults (vault, asset, vault_dec, asset_dec).
            // All asset()/symbol()/rate verified on-chain 2026-12-15.
            // sfrxUSD previews currently return 0 (paused) — refresh caps
            // both directions to 0 until it revives.
            let vaults_4626: [(Address, Address, u8, u8); 9] = [
                (SFRXETH_ADDRESS, FRXETH_ADDRESS, 18, 18),
                (SCRVUSD_ADDRESS, CRVUSD_ADDRESS, 18, 18),
                (SFRAX_ADDRESS, FRAX_ADDRESS, 18, 18),
                (SFRXUSD_ADDRESS, FRXUSD_ADDRESS, 18, 18),
                (SDOLA_ADDRESS, DOLA_ADDRESS, 18, 18),
                (STUSD_ADDRESS, USDA_ADDRESS, 18, 18),
                (WUSDM_ADDRESS, USDM_ADDRESS, 18, 18),
                (WOUSD_ADDRESS, OUSD_ADDRESS, 18, 18),
                (STEAKUSDC_ADDRESS, constants::USDC_ADDRESS, 18, 6),
            ];
            for (vault, asset, dv, da) in vaults_4626 {
                pools.push(erc4626(chain, vault, asset, dv, da, [true, true]));
            }

            // wstETH↔stETH wrap/unwrap, exact 1-arg views both ways.
            // getStETHByWstETH = 0xbb2952fc, getWstETHByStETH = 0xb0e38900.
            // (The old SkyPool leg used 0x035faf82 = stEthPerToken(), a 0-arg
            // view, so its per-amount quote was wrong.)
            pools.push(AnyPool::Linear(LinearPool::new(
                chain, WSTETH_ADDRESS, LinearKind::Wrap,
                LinearRateSource::OneArg { fwd: [0xbb, 0x29, 0x52, 0xfc], rev: Some([0xb0, 0xe3, 0x89, 0x00]) },
                WSTETH_ADDRESS, STETH_ADDRESS, 18, 18, [true, true],
            )));
            // weETH↔eETH wrap/unwrap; getRate() = 0x679aefce.
            pools.push(AnyPool::Linear(LinearPool::new(
                chain, WEETH_ADDRESS, LinearKind::Wrap,
                LinearRateSource::NoArg([0x67, 0x9a, 0xef, 0xce]),
                WEETH_ADDRESS, EETH_ADDRESS, 18, 18, [true, true],
            )));
            // rETH: mint/redeem ARE atomic on-chain (deposit-pool mint,
            // burn redeem) but need native-ETH value legs, so they execute
            // via sentinel 23, not the wrap sentinel. Refresh nets the
            // 0.05% deposit fee into rate10 and caps burn by liquid
            // collateral (≈0 on 2026-12-15) / mint by getMaximumDepositAmount.
            // Freshly minted rETH transferred in the same block in eth_call
            // simulation (deposit-delay setting reads 0 and no
            // user.deposit.block is set by the current deposit pool).
            pools.push(AnyPool::Linear(LinearPool::new(
                chain, RETH_ADDRESS,
                LinearKind::RocketReth {
                    deposit_pool: constants::ROCKET_DEPOSIT_POOL,
                    settings: constants::ROCKET_SETTINGS_DEPOSIT,
                },
                LinearRateSource::NoArg([0xe6, 0xaa, 0x21, 0x6c]),
                RETH_ADDRESS, WETH_ADDRESS, 18, 18, [true, true],
            )));
            // cbETH: no on-chain mint/redeem exists (Coinbase-minter-only
            // mint/burn, verified by revert) — detection only.
            pools.push(AnyPool::Linear(LinearPool::new(
                chain, CBETH_ADDRESS, LinearKind::RateOnly,
                LinearRateSource::NoArg([0x3b, 0xa0, 0xb9, 0xa9]),
                CBETH_ADDRESS, WETH_ADDRESS, 18, 18, [false, false],
            )));
            // sUSDe ERC-4626: deposit atomic, redeem has the Ethena
            // cooldown ⇒ share→asset direction is non-atomic.
            pools.push(erc4626(chain, SUSDE_ADDRESS, USDE_ADDRESS, 18, 18, [false, true]));
            // LST primary mint: WETH→stETH (Lido submit, 1:1) and
            // WETH→frxETH (frxETHMinter submit, 1:1, no mint fee).
            // Redeem is non-atomic (stETH withdrawal queue; frxETH has no
            // direct redeem) ⇒ atomic = [false, true], mint executes via
            // sentinel 29.
            pools.push(AnyPool::Linear(LinearPool::new(
                chain, STETH_ADDRESS,
                LinearKind::LstMint { minter: Address::ZERO },
                LinearRateSource::Fixed,
                STETH_ADDRESS, WETH_ADDRESS, 18, 18, [false, true],
            )));
            pools.push(AnyPool::Linear(LinearPool::new(
                chain, FRXETH_ADDRESS,
                LinearKind::LstMint { minter: constants::FRXETH_MINTER },
                LinearRateSource::Fixed,
                FRXETH_ADDRESS, WETH_ADDRESS, 18, 18, [false, true],
            )));
            // LST/LRT primary stake at a non-par rate: mETH (Mantle LSP
            // stake) and rsETH (Kelp depositETH). Redeem is a queue in
            // both cases ⇒ atomic = [false, true], mint via sentinel 32.
            pools.push(AnyPool::Linear(LinearPool::new(
                chain, constants::METH_ADDRESS,
                LinearKind::LstStake { staking: constants::METH_STAKING, mode: StakeMode::Mantle },
                LinearRateSource::Fixed,
                constants::METH_ADDRESS, WETH_ADDRESS, 18, 18, [false, true],
            )));
            pools.push(AnyPool::Linear(LinearPool::new(
                chain, constants::RSETH_ADDRESS,
                LinearKind::LstStake { staking: constants::KELP_DEPOSIT_POOL, mode: StakeMode::Kelp },
                LinearRateSource::Fixed,
                constants::RSETH_ADDRESS, WETH_ADDRESS, 18, 18, [false, true],
            )));
        }

        // MetaMorpho USDC vaults on Base (ERC-4626, share 18 / USDC 6).
        // NOTE: no sUSDS ERC-4626 leg on Base/Arbitrum — the L2 sUSDS
        // token is not an ERC-4626 vault (asset()/previewDeposit revert,
        // verified 2026-12-28); the PSM3 pair legs below are the
        // sUSDS mint/redeem path on L2.
        if chain == Chain::Base {
            if let Some(usdc) = self.usdc_address {
                pools.push(erc4626(chain, constants::BASE_STEAKUSDC_VAULT, usdc, 18, 6, [true, true]));
                pools.push(erc4626(
                    chain, constants::BASE_GAUNTLET_USDC_PRIME_VAULT, usdc, 18, 6, [true, true],
                ));
            }
        }

        // Spark PSM3 pair legs (Base / Arbitrum): USDS↔USDC, sUSDS↔USDC,
        // sUSDS↔USDS — 3 legs per chain, all atomic swapExactIn.
        // Addresses: sparkdotfi/spark-address-registry (primary), getters
        // + previews verified on-chain 2026-12-27.
        let psm3 = match chain {
            Chain::Base => Some((
                constants::BASE_PSM3,
                constants::BASE_USDS,
                constants::BASE_SUSDS,
            )),
            Chain::Arbitrum => Some((
                constants::ARB_PSM3,
                constants::ARB_USDS,
                constants::ARB_SUSDS,
            )),
            _ => None,
        };
        if let (Some((psm, usds, susds)), Some(usdc)) = (psm3, self.usdc_address) {
            for (t0, t1, d0, d1) in [
                (usds, usdc, 18u8, 6u8),
                (susds, usdc, 18, 6),
                (susds, usds, 18, 18),
            ] {
                // Synthetic per-pair pool id: engine dedupe is by pool
                // id, so the 3 pair legs cannot share the PSM3 address.
                let mut preimage = Vec::with_capacity(60);
                preimage.extend_from_slice(psm.as_slice());
                preimage.extend_from_slice(t0.as_slice());
                preimage.extend_from_slice(t1.as_slice());
                let id = Address::from_slice(&alloy::primitives::keccak256(&preimage)[..20]);
                pools.push(AnyPool::Linear(LinearPool::new(
                    chain, id, LinearKind::Psm3 { psm }, LinearRateSource::Fixed,
                    t0, t1, d0, d1, [true, true],
                )));
            }
        }

        // Compound III Comet USDC markets (Ethereum / Base / Arbitrum):
        // cUSDCv3↔USDC 1:1 present-value supply/withdraw.
        let comet = match chain {
            Chain::Ethereum => Some(constants::ETH_COMET_USDC),
            Chain::Base => Some(constants::BASE_COMET_USDC),
            Chain::Arbitrum => Some(constants::ARB_COMET_USDC),
            _ => None,
        };
        if let (Some(comet), Some(usdc)) = (comet, self.usdc_address) {
            pools.push(AnyPool::Linear(LinearPool::new(
                chain, comet, LinearKind::Comet, LinearRateSource::Fixed,
                comet, usdc, 6, 6, [true, true],
            )));
        }

        // Aave aToken legs (all chains with a verified Pool).
        pools.extend(discover_aave_atokens(provider, chain).await);

        Ok(pools)
    }
}
