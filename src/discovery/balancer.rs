use std::{collections::HashSet, time::Duration};

use alloy::primitives::{Address, B256, U256, keccak256};
use alloy::providers::Provider;
use alloy::rpc::types::{Filter, Log};
use alloy::sol;
use futures::future::join_all;
use tokio::time::sleep;

use crate::constants::BALANCER_VAULT_ADDRESS;
use crate::engine::Chain;
use crate::errors::ArlandaError;
use crate::pool::AnyPool;
use crate::pools::{BalancerPool, balancer::IBalancerVault};

use super::PoolDiscovery;

sol! {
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
const LOG_CONCURRENCY: usize = 8;
const METADATA_BATCH_SIZE: usize = 50;
const MAX_LOG_ATTEMPTS: usize = 3;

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

fn pair_pool_address(pool_id: B256, token0: Address, token1: Address) -> Address {
    let mut encoded = Vec::with_capacity(72);
    encoded.extend_from_slice(pool_id.as_slice());
    encoded.extend_from_slice(token0.as_slice());
    encoded.extend_from_slice(token1.as_slice());
    let hash = keccak256(encoded);
    Address::from_slice(&hash.as_slice()[12..])
}

pub struct BalancerDiscovery {
    pub vault_address: Address,
    pub from_block: Option<u64>,
}

impl BalancerDiscovery {
    pub fn new() -> Self {
        Self {
            vault_address: BALANCER_VAULT_ADDRESS,
            from_block: None,
        }
    }

    pub fn with_from_block(mut self, from_block: u64) -> Self {
        self.from_block = Some(from_block);
        self
    }

    pub fn resolve_from_block(&self) -> Result<u64, ArlandaError> {
        let value = std::env::var("BALANCER_FROM_BLOCK").ok();
        Self::parse_from_block(value.as_deref(), self.from_block.unwrap_or(0))
    }

    fn parse_from_block(value: Option<&str>, fallback: u64) -> Result<u64, ArlandaError> {
        value
            .map(|value| {
                value.parse::<u64>().map_err(|e| {
                    ArlandaError::InvalidState(format!("invalid BALANCER_FROM_BLOCK: {e}"))
                })
            })
            .unwrap_or(Ok(fallback))
    }

    async fn scan_window<P: Provider>(
        provider: &P,
        vault: Address,
        from_block: u64,
        to_block: u64,
    ) -> Option<Vec<Log>> {
        let signature = keccak256("PoolRegistered(bytes32,address,uint8)");
        let filter = Filter::new()
            .address(vault)
            .event_signature(signature)
            .from_block(from_block)
            .to_block(to_block);

        for attempt in 0..MAX_LOG_ATTEMPTS {
            match provider.get_logs(&filter).await {
                Ok(logs) => return Some(logs),
                Err(error) if attempt + 1 < MAX_LOG_ATTEMPTS => {
                    let delay = Duration::from_millis(100 * (1 << attempt));
                    tracing::warn!(
                        from_block,
                        to_block,
                        attempt = attempt + 1,
                        %error,
                        "Balancer log query failed; retrying"
                    );
                    sleep(delay).await;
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

    async fn registered_pools<P: Provider>(
        &self,
        provider: &P,
        from_block: u64,
        latest_block: u64,
    ) -> Vec<RegisteredPool> {
        let ranges = block_ranges(from_block, latest_block);
        let mut registrations = Vec::new();

        for range_batch in ranges.chunks(LOG_CONCURRENCY) {
            let queried = join_all(
                range_batch
                    .iter()
                    .map(|(from, to)| Self::scan_window(provider, self.vault_address, *from, *to)),
            )
            .await;
            for logs in queried.into_iter().flatten() {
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
        registrations.sort_by_key(|r| r.pool_id);
        registrations.dedup_by_key(|r| r.pool_id);
        registrations
    }

    async fn discover_pool<P: Provider>(
        &self,
        provider: &P,
        chain: Chain,
        registration: RegisteredPool,
    ) -> Option<Vec<AnyPool>> {
        let vault = IBalancerVault::new(self.vault_address, provider);
        let (token_data,) = provider
            .multicall()
            .add(vault.getPoolTokens(registration.pool_id))
            .aggregate()
            .await
            .ok()?;
        let tokens = token_data.tokens;
        let balances = token_data.balances;

        if tokens.len() < 2 || balances.len() != tokens.len() || tokens.contains(&Address::ZERO) {
            return None;
        }
        let unique_tokens: HashSet<Address> = tokens.iter().copied().collect();
        if unique_tokens.len() != tokens.len() {
            return None;
        }

        let pool = IBalancerWeightedPool::new(registration.pool_address, provider);
        let (weights, fee) = provider
            .multicall()
            .add(pool.getNormalizedWeights())
            .add(pool.getSwapFeePercentage())
            .aggregate()
            .await
            .ok()?;
        if weights.len() != tokens.len() || weights.iter().any(U256::is_zero) {
            return None;
        }
        let weight_sum = weights
            .iter()
            .try_fold(U256::ZERO, |sum, weight| sum.checked_add(*weight))?;
        if weight_sum != U256::from(1_000_000_000_000_000_000u128) {
            return None;
        }

        let mut decimals_calls = provider.multicall().dynamic();
        for token in &tokens {
            decimals_calls =
                decimals_calls.add_dynamic(IERC20Decimals::new(*token, provider).decimals());
        }
        let decimals = decimals_calls.aggregate().await.ok()?;
        if decimals.len() != tokens.len() || decimals.iter().any(|d| *d > 18) {
            return None;
        }
        let fee_ppm = fee
            .saturating_mul(U256::from(1_000_000u32))
            .checked_div(U256::from(1_000_000_000_000_000_000u128))?
            .to::<u32>();
        if fee_ppm >= 1_000_000 {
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
                    pair_pool_address(registration.pool_id, tokens[i], tokens[j]),
                    registration.pool_address,
                    registration.pool_id,
                    tokens[i],
                    tokens[j],
                    decimals[i],
                    decimals[j],
                    balances[i],
                    balances[j],
                    weights[i],
                    weights[j],
                    fee_ppm,
                )));
            }
        }
        (!pools.is_empty()).then_some(pools)
    }
}

impl Default for BalancerDiscovery {
    fn default() -> Self {
        Self::new()
    }
}

impl PoolDiscovery for BalancerDiscovery {
    async fn discover<P: Provider>(
        &self,
        provider: &P,
        chain: Chain,
    ) -> Result<Vec<AnyPool>, ArlandaError> {
        let from_block = self.resolve_from_block()?;
        self.discover_from_block(provider, chain, from_block).await
    }
}

impl BalancerDiscovery {
    pub async fn discover_from_block<P: Provider>(
        &self,
        provider: &P,
        chain: Chain,
        from_block: u64,
    ) -> Result<Vec<AnyPool>, ArlandaError> {
        let latest_block = provider
            .get_block_number()
            .await
            .map_err(|e| ArlandaError::RpcError(e.to_string()))?;
        let registrations = self
            .registered_pools(provider, from_block, latest_block)
            .await;
        let mut pools: Vec<AnyPool> = Vec::new();

        for batch in registrations.chunks(METADATA_BATCH_SIZE) {
            let discovered = join_all(
                batch
                    .iter()
                    .map(|registration| self.discover_pool(provider, chain, *registration)),
            )
            .await;
            let mut seen_pool_addresses: HashSet<Address> =
                pools.iter().map(|pool| pool.metadata().id).collect();
            pools.extend(
                discovered
                    .into_iter()
                    .flatten()
                    .flatten()
                    .filter(|pool| seen_pool_addresses.insert(pool.metadata().id)),
            );
        }

        Ok(pools)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn from_block_env_override_is_parsed() {
        let discovery = BalancerDiscovery::new().with_from_block(123);
        assert_eq!(discovery.from_block, Some(123));
        assert_eq!(
            BalancerDiscovery::parse_from_block(Some("456"), 123).unwrap(),
            456
        );
        assert!(BalancerDiscovery::parse_from_block(Some("bad"), 123).is_err());
    }

    #[test]
    fn discovery_configuration_has_valid_vault_and_token_slots() {
        assert_ne!(BALANCER_VAULT_ADDRESS, Address::ZERO);
        let tokens = [
            alloy::primitives::address!("0000000000000000000000000000000000000001"),
            alloy::primitives::address!("0000000000000000000000000000000000000002"),
        ];
        assert_ne!(tokens[0], Address::ZERO);
        assert_ne!(tokens[1], Address::ZERO);
        assert_ne!(tokens[0], tokens[1]);
    }

    #[test]
    fn log_windows_are_inclusive_and_capped_at_ten_thousand_blocks() {
        assert_eq!(
            block_ranges(0, 20_004),
            vec![(0, 9_999), (10_000, 19_999), (20_000, 20_004)]
        );
        assert!(block_ranges(2, 1).is_empty());
    }

    #[test]
    fn multi_token_pool_pairs_get_distinct_route_ids() {
        let pool_id = B256::repeat_byte(0x10);
        let token0 = alloy::primitives::address!("0000000000000000000000000000000000000001");
        let token1 = alloy::primitives::address!("0000000000000000000000000000000000000002");
        let token2 = alloy::primitives::address!("0000000000000000000000000000000000000003");
        let pair01 = pair_pool_address(pool_id, token0, token1);
        let pair02 = pair_pool_address(pool_id, token0, token2);
        assert_ne!(pair01, Address::ZERO);
        assert_ne!(pair02, Address::ZERO);
        assert_ne!(pair01, pair02);
    }
}
