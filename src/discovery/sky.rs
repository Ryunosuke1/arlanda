use alloy::primitives::{Address, U256};
use alloy::providers::Provider;
use alloy::sol;
use crate::errors::ArlandaError;
use crate::engine::Chain;
use crate::pool::AnyPool;
use crate::pools::SkyPool;
use super::PoolDiscovery;

use crate::constants;

sol! {
    #[sol(rpc)]
    interface IERC20 {
        function decimals() external view returns (uint8);
    }
}

const RAY: u128 = 1_000_000_000_000_000_000_000_000_000u128;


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

impl PoolDiscovery for SkyDiscovery {
    async fn discover<P: Provider + Clone + 'static>(&self, _provider: &P, chain: Chain) -> Result<Vec<AnyPool>, ArlandaError> {
        let mut pools: Vec<AnyPool> = Vec::new();
        let (usdc_dec, usds_dec, susds_dec) = (6u8, 18u8, 18u8); // Default decimals

        // 1. (USDS↔USDC is routed via USDS↔DAI [DaiUsds] + DAI↔USDC [litePSM],
        //     both executable 1:1 legs below — no direct edge needed.)

        // 2. sUSDS/USDS variable rate pair
        if let (Some(susds), Some(usds)) = (self.susds_address, self.usds_address) {
            // Initial rate is set to 1.0 RAY. It will be updated by refresh() via RPC.
            // We use susds as token0 so refresh() can call convertToAssets on it.
            pools.push(AnyPool::Sky(SkyPool::susds_usds_pair(chain, susds, usds, susds_dec, usds_dec, U256::from(RAY))));
        }

        // 3. Spark + Maker (Ethereum only): DAI bridges into the stable graph via
        //    the litePSM (DAI↔USDC 1:1) and DaiUsds converter (USDS↔DAI 1:1), and
        //    sDAI is an ERC-4626 savings vault over DAI (variable rate, like sUSDS).
        if chain == Chain::Ethereum {
            use crate::constants::{DAI_ADDRESS, SDAI_ADDRESS};
            if let Some(usdc) = self.usdc_address {
                // litePSM: DAI (18) ↔ USDC (6), 1:1, fee 0.
                pools.push(AnyPool::Sky(SkyPool::usds_usdc_pair(chain, DAI_ADDRESS, usdc, 18, usdc_dec)));
            }
            if let Some(usds) = self.usds_address {
                // DaiUsds converter: USDS (18) ↔ DAI (18), 1:1.
                pools.push(AnyPool::Sky(SkyPool::usds_usdc_pair(chain, usds, DAI_ADDRESS, 18, 18)));
            }
            // sDAI (18) ↔ DAI (18), ERC-4626 variable rate (sDAI as token0).
            pools.push(AnyPool::Sky(SkyPool::susds_usds_pair(chain, SDAI_ADDRESS, DAI_ADDRESS, 18, 18, U256::from(RAY))));

            // 4. Tier-1 mint/redeem legs. ERC-4626 savings vaults (rate via
            //    convertToAssets) — each connects a savings token to its heavily
            //    DEX-traded underlying, so peg/NAV dislocations become arbitrable.
            use crate::constants::{
                SFRXETH_ADDRESS, FRXETH_ADDRESS, SCRVUSD_ADDRESS, CRVUSD_ADDRESS,
                SFRAX_ADDRESS, FRAX_ADDRESS, SFRXUSD_ADDRESS, FRXUSD_ADDRESS,
                SDOLA_ADDRESS, DOLA_ADDRESS, STUSD_ADDRESS, USDA_ADDRESS,
                WUSDM_ADDRESS, USDM_ADDRESS, WOUSD_ADDRESS, OUSD_ADDRESS,
                STEAKUSDC_ADDRESS, WSTETH_ADDRESS, STETH_ADDRESS, WEETH_ADDRESS, EETH_ADDRESS,
                RETH_ADDRESS, CBETH_ADDRESS, SUSDE_ADDRESS, USDE_ADDRESS, WETH_ADDRESS,
            };
            let ray = U256::from(RAY);
            // (vault, underlying, vault_dec, underlying_dec) — all 18/18 unless noted.
            let vaults_4626: [(Address, Address, u8, u8); 9] = [
                (SFRXETH_ADDRESS, FRXETH_ADDRESS, 18, 18),
                (SCRVUSD_ADDRESS, CRVUSD_ADDRESS, 18, 18),
                (SFRAX_ADDRESS,   FRAX_ADDRESS,   18, 18),
                (SFRXUSD_ADDRESS, FRXUSD_ADDRESS, 18, 18),
                (SDOLA_ADDRESS,   DOLA_ADDRESS,   18, 18),
                (STUSD_ADDRESS,   USDA_ADDRESS,   18, 18),
                (WUSDM_ADDRESS,   USDM_ADDRESS,   18, 18),
                (WOUSD_ADDRESS,   OUSD_ADDRESS,   18, 18),
                (STEAKUSDC_ADDRESS, crate::constants::USDC_ADDRESS, 18, 6), // 6-dec underlying
            ];
            for (vault, asset, dv, da) in vaults_4626 {
                pools.push(AnyPool::Sky(SkyPool::susds_usds_pair(chain, vault, asset, dv, da, ray)));
            }

            // LST wrappers with non-4626 rate views (rate-kind override):
            //   wstETH: getStETHByWstETH(uint256) (sel 0x035faf82) — exact per-amount.
            //   weETH:  getRate() (sel 0x679aefce) — 0-arg, cached rate.
            pools.push(AnyPool::Sky(
                SkyPool::susds_usds_pair(chain, WSTETH_ADDRESS, STETH_ADDRESS, 18, 18, ray)
                    .with_rate_kind(crate::pools::sky::RateKind::OneArg([0x03, 0x5f, 0xaf, 0x82])),
            ));
            pools.push(AnyPool::Sky(
                SkyPool::susds_usds_pair(chain, WEETH_ADDRESS, EETH_ADDRESS, 18, 18, ray)
                    .with_rate_kind(crate::pools::sky::RateKind::NoArg([0x67, 0x9a, 0xef, 0xce])),
            ));
            // More LSTs vs WETH (rate view exact; redeem NOT atomic → detection-side):
            //   rETH:  getExchangeRate() (sel 0xe6aa216c) — ETH per rETH, 0-arg.
            //   cbETH: exchangeRate()    (sel 0x3ba0b9a9) — ETH per cbETH, 0-arg.
            pools.push(AnyPool::Sky(
                SkyPool::susds_usds_pair(chain, RETH_ADDRESS, WETH_ADDRESS, 18, 18, ray)
                    .with_rate_kind(crate::pools::sky::RateKind::NoArg([0xe6, 0xaa, 0x21, 0x6c])),
            ));
            pools.push(AnyPool::Sky(
                SkyPool::susds_usds_pair(chain, CBETH_ADDRESS, WETH_ADDRESS, 18, 18, ray)
                    .with_rate_kind(crate::pools::sky::RateKind::NoArg([0x3b, 0xa0, 0xb9, 0xa9])),
            ));
            // sUSDe ↔ USDe — ERC-4626 (convertToAssets); deposit is atomic, redeem has
            // an Ethena cooldown (detection-side for the redeem direction).
            pools.push(AnyPool::Sky(SkyPool::susds_usds_pair(chain, SUSDE_ADDRESS, USDE_ADDRESS, 18, 18, ray)));
        }

        Ok(pools)
    }
}
