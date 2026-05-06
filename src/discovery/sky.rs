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
    async fn discover<P: Provider>(&self, provider: &P, chain: Chain) -> Result<Vec<AnyPool>, ArlandaError> {
        let mut pools: Vec<AnyPool> = Vec::new();

        let mut tokens = Vec::new();
        if let Some(usds) = self.usds_address { tokens.push(usds); }
        if let Some(usdc) = self.usdc_address { tokens.push(usdc); }
        if let Some(susds) = self.susds_address { tokens.push(susds); }

        if tokens.is_empty() {
            return Ok(pools);
        }

        let mut multicall = provider.multicall().dynamic();
        for &token in &tokens {
            multicall = multicall.add_dynamic(IERC20::new(token, provider).decimals());
        }

        let decimals_results = multicall.aggregate().await.map_err(|e| ArlandaError::RpcError(e.to_string()))?;
        let mut token_decimals = std::collections::HashMap::new();
        for (&token, dec) in tokens.iter().zip(decimals_results) {
            token_decimals.insert(token, dec);
        }

        // 1. USDS/USDC 1:1 pair (fixed rate)
        if let (Some(usds), Some(usdc)) = (self.usds_address, self.usdc_address) {
            let usds_dec = *token_decimals.get(&usds).unwrap_or(&18);
            let usdc_dec = *token_decimals.get(&usdc).unwrap_or(&6);
            pools.push(AnyPool::Sky(SkyPool::usds_usdc_pair(chain, usds, usdc, usds_dec, usdc_dec)));
        }

        // 2. sUSDS/USDS variable rate pair
        if let (Some(susds), Some(usds)) = (self.susds_address, self.usds_address) {
            let susds_dec = *token_decimals.get(&susds).unwrap_or(&18);
            let usds_dec = *token_decimals.get(&usds).unwrap_or(&18);
            // Initial rate is set to 1.0 RAY. It will be updated by refresh() via RPC.
            // We use susds as token0 so refresh() can call convertToAssets on it.
            pools.push(AnyPool::Sky(SkyPool::susds_usds_pair(chain, susds, usds, susds_dec, usds_dec, U256::from(RAY))));
        }

        Ok(pools)
    }
}
