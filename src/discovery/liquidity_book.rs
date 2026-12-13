use super::PoolDiscovery;
use crate::constants::get_config;
use crate::engine::Chain;
use crate::errors::ArlandaError;
use crate::pool::AnyPool;
use crate::registry::DexFamily;
use crate::pools::LiquidityBookPool;
use alloy::providers::Provider;
use alloy::sol;

sol! {
    struct LBPairInformation {
        uint16 binStep;
        address LBPair;
        bool createdByOwner;
        bool ignoredForRouting;
    }

    #[sol(rpc)]
    interface ILiquidityBookFactory {
        function getAllLBPairs(address tokenX, address tokenY)
            external view returns (LBPairInformation[] memory lbPairsAvailable);
    }
}

pub struct LiquidityBookDiscovery {
    pub max_pairs: usize,
    factory: Option<alloy::primitives::Address>,
}

impl LiquidityBookDiscovery {
    pub fn new() -> Self {
        Self {
            max_pairs: 16,
            factory: None,
        }
    }

    pub fn with_factory(factory: alloy::primitives::Address) -> Self {
        Self {
            max_pairs: 16,
            factory: Some(factory),
        }
    }
}

impl Default for LiquidityBookDiscovery {
    fn default() -> Self {
        Self::new()
    }
}

impl PoolDiscovery for LiquidityBookDiscovery {
    async fn discover<P: Provider + Clone + 'static>(
        &self,
        provider: &P,
        chain: Chain,
    ) -> Result<Vec<AnyPool>, ArlandaError> {
        let config = get_config(chain);
        let factory_address = self.factory.or_else(|| {
            config
                .dexes
                .iter()
                .find(|dex| dex.family == DexFamily::LiquidityBook)
                .and_then(|dex| dex.factory)
        });
        let Some(factory_address) = factory_address else {
            return Ok(Vec::new());
        };
        if config.weth.is_zero() || config.usdc.is_zero() || config.weth == config.usdc {
            return Err(ArlandaError::InvalidState(
                "invalid Liquidity Book token configuration".into(),
            ));
        }

        let pairs = ILiquidityBookFactory::new(factory_address, provider)
            .getAllLBPairs(config.weth, config.usdc)
            .call()
            .await
            .map_err(|e| ArlandaError::RpcError(e.to_string()))?;
        let mut pools = Vec::new();
        for info in pairs.into_iter().take(self.max_pairs) {
            if info.ignoredForRouting || info.LBPair.is_zero() {
                continue;
            }
            let pair = crate::pools::liquidity_book::ILiquidityBookPair::new(info.LBPair, provider);
            let token_x = pair
                .getTokenX()
                .call()
                .await
                .map_err(|e| ArlandaError::RpcError(e.to_string()))?;
            let token_y = pair
                .getTokenY()
                .call()
                .await
                .map_err(|e| ArlandaError::RpcError(e.to_string()))?;
            let (decimals_x, decimals_y) = match (token_x, token_y) {
                (x, y) if x == config.weth && y == config.usdc => (18, 6),
                (x, y) if x == config.usdc && y == config.weth => (6, 18),
                _ => continue,
            };
            let mut pool = LiquidityBookPool::new(
                chain,
                info.LBPair,
                token_x,
                token_y,
                decimals_x,
                decimals_y,
                info.binStep,
            );
            pool.refresh(provider).await?;
            if pool.reserve_x.is_zero() && pool.reserve_y.is_zero() {
                continue;
            }
            pools.push(AnyPool::LiquidityBook(pool));
        }
        Ok(pools)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn liquidity_book_configs_have_distinct_tokens_and_factories() {
        for chain in [Chain::Avalanche, Chain::Mantle] {
            let config = get_config(chain);
            assert!(!config.weth.is_zero());
            assert!(!config.usdc.is_zero());
            assert_ne!(config.weth, config.usdc);
            let factory = config.dexes.iter()
                .find(|dex| dex.family == DexFamily::LiquidityBook)
                .and_then(|dex| dex.factory);
            assert!(factory.is_some_and(|factory| !factory.is_zero()));
        }
        let factory_for = |chain| get_config(chain).dexes.iter()
            .find(|dex| dex.family == DexFamily::LiquidityBook)
            .and_then(|dex| dex.factory);
        assert_ne!(factory_for(Chain::Avalanche), factory_for(Chain::Mantle));
    }
}
