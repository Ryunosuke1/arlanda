//! On-chain Uniswap-V3-fork pool discovery via `PoolCreated` event scan.
//!
//! For V3-fork DEXes without a usable subgraph (DragonSwap V3 on Kaia), there is
//! no `allPools`/length enumeration, so we scan the factory's `PoolCreated` logs
//! from its deploy block to head, paged under the chain's `eth_getLogs` block-
//! range cap (Kaia: 10k blocks/request). Each event carries token0/token1/fee/
//! pool; we read the tokens' decimals and attach the fork's QuoterV2 so on-chain
//! quotes hit the right contract. slot0/liquidity are filled by later refresh.

use alloy::primitives::{Address, U256};
use alloy::providers::Provider;
use alloy::rpc::types::Filter;
use alloy::sol;
use alloy::sol_types::SolEvent;
use futures::future::join_all;
use std::collections::HashMap;

use crate::engine::Chain;
use crate::errors::ArlandaError;
use crate::pool::AnyPool;
use crate::pools::UniswapV3Pool;
use super::PoolDiscovery;

sol! {
    /// Uniswap/Pancake V3 factory event emitted on each pool creation.
    event PoolCreated(
        address indexed token0,
        address indexed token1,
        uint24 indexed fee,
        int24 tickSpacing,
        address pool
    );
    #[sol(rpc)]
    interface IERC20Dec3 {
        function decimals() external view returns (uint8);
    }
}

/// Discovers all pools of a Uniswap-V3-fork factory via PoolCreated event scan.
pub struct UniswapV3FactoryDiscovery {
    pub factory: Address,
    /// QuoterV2 address attached to every discovered pool (fork-specific).
    pub quoter: Address,
    /// Block the factory was deployed at — scan starts here. Scanning from 0 on
    /// a high-block chain would be thousands of paged requests.
    pub from_block: u64,
    /// Max blocks per `eth_getLogs` request (provider/chain cap; Kaia = 10_000).
    pub block_page: u64,
}

impl UniswapV3FactoryDiscovery {
    pub fn new(factory: Address, quoter: Address, from_block: u64) -> Self {
        Self { factory, quoter, from_block, block_page: 10_000 }
    }
}

impl PoolDiscovery for UniswapV3FactoryDiscovery {
    async fn discover<P: Provider + Clone + 'static>(&self, provider: &P, chain: Chain) -> Result<Vec<AnyPool>, ArlandaError> {
        let latest = provider
            .get_block_number()
            .await
            .map_err(|e| ArlandaError::RpcError(format!("get_block_number: {}", e)))?;

        // Build the list of [from,to] windows (each <= block_page), then fetch
        // them with bounded concurrency — a 70M-block range at 10k/page is ~7k
        // requests, far too slow sequentially. Dedup defensively by pool addr.
        let mut windows: Vec<(u64, u64)> = Vec::new();
        let mut from = self.from_block;
        while from <= latest {
            let to = (from + self.block_page - 1).min(latest);
            windows.push((from, to));
            from = to + 1;
        }
        const CONCURRENCY: usize = 12;
        let mut seen: HashMap<Address, (Address, Address, u32)> = HashMap::new();
        for batch in windows.chunks(CONCURRENCY) {
            let results = join_all(batch.iter().map(|&(f, t)| {
                let provider = provider.clone();
                let factory = self.factory;
                async move {
                    let filter = Filter::new()
                        .address(factory)
                        .event_signature(PoolCreated::SIGNATURE_HASH)
                        .from_block(f)
                        .to_block(t);
                    provider.get_logs(&filter).await.map_err(|e| (f, t, e))
                }
            }))
            .await;
            for r in results {
                let logs = r.map_err(|(f, t, e)| ArlandaError::RpcError(format!("get_logs PoolCreated [{},{}]: {}", f, t, e)))?;
                for log in &logs {
                    if let Ok(ev) = PoolCreated::decode_log_data(log.data()) {
                        let fee: u32 = ev.fee.try_into().unwrap_or(0);
                        seen.insert(ev.pool, (ev.token0, ev.token1, fee));
                    }
                }
            }
        }
        if seen.is_empty() {
            // Most likely `from_block` is past the factory deploy (so the scan
            // missed every PoolCreated), not that the DEX is empty. Warn loudly —
            // a silent empty result looks like "no pools" but is a config bug.
            tracing::warn!(
                "onchain_v3: factory {:?} produced ZERO pools scanning [{}, {}] — check from_block ({}) is at/before the factory deploy",
                self.factory, self.from_block, latest, self.from_block
            );
            return Ok(vec![]);
        }
        tracing::info!("onchain_v3: factory {:?} -> {} pools from PoolCreated scan", self.factory, seen.len());

        // decimals per unique token. A failed decimals() is treated as a hard
        // error for that token: we DROP pools using it rather than defaulting to
        // 18, which would misprice any non-18-dec token (e.g. 6-dec USDT) by
        // orders of magnitude and poison cycle ranking.
        let mut unique: Vec<Address> = seen.values().flat_map(|(a, b, _)| [*a, *b]).collect();
        unique.sort_unstable();
        unique.dedup();
        let dec_results = join_all(unique.iter().map(|&t| {
            let provider = provider.clone();
            async move { (t, IERC20Dec3::new(t, &provider).decimals().call().await.ok()) }
        }))
        .await;
        let decimals: HashMap<Address, Option<u8>> = dec_results.into_iter().collect();

        let mut pools = Vec::with_capacity(seen.len());
        let mut dropped = 0usize;
        for (pool, (t0, t1, fee)) in seen {
            let (Some(d0), Some(d1)) = (
                decimals.get(&t0).copied().flatten(),
                decimals.get(&t1).copied().flatten(),
            ) else {
                dropped += 1;
                continue;
            };
            pools.push(AnyPool::UniswapV3(
                UniswapV3Pool::new(chain, pool, t0, t1, d0, d1, U256::ZERO, 0, 0, fee)
                    .with_quoter(self.quoter),
            ));
        }
        if dropped > 0 {
            tracing::warn!("onchain_v3: dropped {} pool(s) whose token decimals() failed", dropped);
        }
        Ok(pools)
    }
}
