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

        // 1. USDS/USDC 1:1 pair (fixed rate)
        if let (Some(usds), Some(usdc)) = (self.usds_address, self.usdc_address) {
            pools.push(AnyPool::Sky(SkyPool::usds_usdc_pair(chain, usds, usdc, usds_dec, usdc_dec)));
        }

        // 2. sUSDS/USDS variable rate pair
        if let (Some(susds), Some(usds)) = (self.susds_address, self.usds_address) {
            // Initial rate is set to 1.0 RAY. It will be updated by refresh() via RPC.
            // We use susds as token0 so refresh() can call convertToAssets on it.
            pools.push(AnyPool::Sky(SkyPool::susds_usds_pair(chain, susds, usds, susds_dec, usds_dec, U256::from(RAY))));
        }

        Ok(pools)
    }
}
