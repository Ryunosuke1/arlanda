//! Balancer V2 weighted-pool discovery from Vault `PoolRegistered` logs.

use std::{collections::HashSet, time::Duration};

use alloy::primitives::{Address, B256, U256, keccak256};
use alloy::providers::Provider;
use alloy::rpc::types::{Filter, Log};
use alloy::sol;
use futures::future::join_all;

use crate::engine::Chain;
use crate::errors::ArlandaError;
use crate::pool::AnyPool;
use crate::pools::BalancerPool;

use super::PoolDiscovery;

sol! {
    #[sol(rpc)]
    interface IBalancerDiscoveryVault {
        function getPoolTokens(bytes32 poolId) external view returns (
            address[] tokens,
            uint256[] balances,
            uint256 lastChangeBlock
        );
    }

    #[sol(rpc)]
    interface IBalancerWeightedPool {
        function getNormalizedWeights() external view returns (uint256[] weights);
        function getSwapFeePercentage() external view returns (uint256 fee);
    }

    #[sol(rpc)]
    interface IERC20Decimals {
        function decimals() external view returns (uint8);
    }
}

const LOG_PAGE_SIZE: u64 = 10_000;
const LOG_CONCURRENCY: usize = 6;
const METADATA_BATCH_SIZE: usize = 50;
const MAX_LOG_ATTEMPTS: usize = 5;
const WAD: u128 = 1_000_000_000_000_000_000;

fn block_ranges(from_block: u64, latest_block: u64) -> Vec<(u64, u64)> {
    if from_block > latest_block {
        return Vec::new();
    }
    (from_block..=latest_block)
        .step_by(LOG_PAGE_SIZE as usize)
        .map(|from| {
            (
                from,
                from.saturating_add(LOG_PAGE_SIZE - 1).min(latest_block),
            )
        })
        .collect()
}

#[derive(Clone, Copy, Debug)]
struct RegisteredPool {
    pool_id: B256,
    pool_address: Address,
}

pub struct BalancerDiscovery {
    /// Balancer V2 Vault singleton.
    pub vault: Address,
    /// Default scan start; `BALANCER_FROM_BLOCK` overrides this at runtime.
    pub from_block: u64,
}

impl BalancerDiscovery {
    pub fn new(vault: Address) -> Self {
        Self {
            vault,
            from_block: 0,
        }
    }

    pub fn with_from_block(mut self, from_block: u64) -> Self {
        self.from_block = from_block;
        self
    }

    fn resolve_from_block(&self) -> Result<u64, ArlandaError> {
        Self::parse_from_block(
            std::env::var("BALANCER_FROM_BLOCK").ok().as_deref(),
            self.from_block,
        )
    }

    fn parse_from_block(value: Option<&str>, fallback: u64) -> Result<u64, ArlandaError> {
        value
            .map(|value| {
                value.parse::<u64>().map_err(|error| {
                    ArlandaError::InvalidState(format!("invalid BALANCER_FROM_BLOCK: {error}"))
                })
            })
            .unwrap_or(Ok(fallback))
    }

    async fn scan_window<P: Provider + Clone>(
        provider: &P,
        vault: Address,
        from_block: u64,
        to_block: u64,
    ) -> Option<Vec<Log>> {
        let filter = Filter::new()
            .address(vault)
            .event_signature(keccak256("PoolRegistered(bytes32,address,uint8)"))
            .from_block(from_block)
            .to_block(to_block);

        for attempt in 0..MAX_LOG_ATTEMPTS {
            match provider.get_logs(&filter).await {
                Ok(logs) => return Some(logs),
                Err(error) if attempt + 1 < MAX_LOG_ATTEMPTS => {
                    tokio::time::sleep(Duration::from_millis(40 * (attempt as u64 + 1))).await;
                    tracing::debug!(
                        from_block,
                        to_block,
                        attempt = attempt + 1,
                        %error,
                        "Balancer log query failed; retrying"
                    );
                }
                Err(error) => {
                    tracing::warn!(
                        from_block,
                        to_block,
                        %error,
                        "Skipping failed Balancer log window"
                    );
                }
            }
        }
        None
    }

    async fn registered_pools<P: Provider + Clone>(
        &self,
        provider: &P,
        from_block: u64,
        latest_block: u64,
    ) -> Vec<RegisteredPool> {
        let mut registrations = Vec::new();
        for window_batch in block_ranges(from_block, latest_block).chunks(LOG_CONCURRENCY) {
            let results = join_all(
                window_batch
                    .iter()
                    .map(|&(from, to)| Self::scan_window(provider, self.vault, from, to)),
            )
            .await;
            for logs in results.into_iter().flatten() {
                for log in logs {
                    let topics = log.inner.topics();
                    if topics.len() < 3 {
                        continue;
                    }
                    registrations.push(RegisteredPool {
                        pool_id: topics[1],
                        pool_address: Address::from_slice(&topics[2].as_slice()[12..]),
                    });
                }
            }
        }
        registrations.sort_by_key(|pool| pool.pool_id);
        registrations.dedup_by_key(|pool| pool.pool_id);
        registrations
    }

    async fn discover_pool<P: Provider + Clone + 'static>(
        &self,
        provider: &P,
        chain: Chain,
        registration: RegisteredPool,
    ) -> Option<Vec<AnyPool>> {
        let vault = IBalancerDiscoveryVault::new(self.vault, provider);
        let (token_data,) = provider
            .multicall()
            .add(vault.getPoolTokens(registration.pool_id))
            .aggregate()
            .await
            .ok()?;
        let tokens = token_data.tokens;
        let balances = token_data.balances;
        if tokens.len() < 2
            || tokens.len() != balances.len()
            || tokens.contains(&Address::ZERO)
            || tokens.iter().copied().collect::<HashSet<_>>().len() != tokens.len()
        {
            return None;
        }

        let weighted_pool = IBalancerWeightedPool::new(registration.pool_address, provider);
        let (weights, swap_fee) = provider
            .multicall()
            .add(weighted_pool.getNormalizedWeights())
            .add(weighted_pool.getSwapFeePercentage())
            .aggregate()
            .await
            .ok()?;
        if weights.len() != tokens.len() || weights.iter().any(U256::is_zero) {
            return None;
        }
        let weight_sum = weights
            .iter()
            .try_fold(U256::ZERO, |sum, weight| sum.checked_add(*weight))?;
        if weight_sum != U256::from(WAD) || swap_fee >= U256::from(WAD) {
            return None;
        }

        let mut decimals_calls = provider.multicall().dynamic();
        for token in &tokens {
            decimals_calls =
                decimals_calls.add_dynamic(IERC20Decimals::new(*token, provider).decimals());
        }
        let decimals = decimals_calls.aggregate().await.ok()?;
        if decimals.len() != tokens.len() || decimals.iter().any(|decimals| *decimals > 18) {
            return None;
        }

        let mut pools = Vec::new();
        for i in 0..tokens.len() {
            for j in i + 1..tokens.len() {
                if balances[i].is_zero() || balances[j].is_zero() {
                    continue;
                }
                pools.push(AnyPool::Balancer(BalancerPool::new(
                    chain,
                    self.vault,
                    registration.pool_id,
                    registration.pool_address,
                    tokens[i],
                    tokens[j],
                    decimals[i],
                    decimals[j],
                    balances[i],
                    balances[j],
                    weights[i],
                    weights[j],
                    swap_fee,
                )));
            }
        }
        (!pools.is_empty()).then_some(pools)
    }

    pub async fn discover_from_block<P: Provider + Clone + 'static>(
        &self,
        provider: &P,
        chain: Chain,
        from_block: u64,
    ) -> Result<Vec<AnyPool>, ArlandaError> {
        let latest_block = provider
            .get_block_number()
            .await
            .map_err(|error| ArlandaError::RpcError(format!("get_block_number: {error}")))?;
        let registrations = self
            .registered_pools(provider, from_block, latest_block)
            .await;
        let mut pools = Vec::new();

        for batch in registrations.chunks(METADATA_BATCH_SIZE) {
            let discovered = join_all(
                batch
                    .iter()
                    .map(|registration| self.discover_pool(provider, chain, *registration)),
            )
            .await;
            pools.extend(discovered.into_iter().flatten().flatten());
        }
        Ok(pools)
    }
}

impl PoolDiscovery for BalancerDiscovery {
    async fn discover<P: Provider + Clone + 'static>(
        &self,
        provider: &P,
        chain: Chain,
    ) -> Result<Vec<AnyPool>, ArlandaError> {
        self.discover_from_block(provider, chain, self.resolve_from_block()?)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn block_windows_are_inclusive_and_capped_at_ten_thousand_blocks() {
        assert_eq!(
            block_ranges(0, 20_004),
            vec![(0, 9_999), (10_000, 19_999), (20_000, 20_004)]
        );
        assert!(block_ranges(2, 1).is_empty());
    }

    #[test]
    fn from_block_override_is_a_decimal_u64() {
        assert_eq!(
            BalancerDiscovery::parse_from_block(Some("123456"), 0).unwrap(),
            123456
        );
        assert_eq!(
            BalancerDiscovery::parse_from_block(None, 123456).unwrap(),
            123456
        );
        assert!(BalancerDiscovery::parse_from_block(Some("not-a-block"), 0).is_err());
    }

    #[test]
    fn vault_and_flagship_token_slots_are_nonzero_and_distinct() {
        for chain in [Chain::Ethereum, Chain::Arbitrum, Chain::Polygon] {
            let config = crate::constants::get_config(chain);
            assert_ne!(config.weth, Address::ZERO);
            assert_ne!(config.usdc, Address::ZERO);
            assert_ne!(config.weth, config.usdc);
            let names: HashSet<_> = config.dexes.iter().map(|dex| dex.name).collect();
            assert_eq!(names.len(), config.dexes.len());
        }
        assert_ne!(crate::constants::BALANCER_V2_VAULT, Address::ZERO);
    }
}
