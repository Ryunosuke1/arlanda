//! Fluid DEX pool discovery via DexReservesResolver.getAllPoolsReserves().
//!
//! One `eth_call` returns every T1 pool with tokens, fee (ppm), and
//! collateral/debt imaginary reserves — no subgraph or event scan needed.
//! Native-token pools (`0xEeee…EEeE`) are mapped to the chain's wrapped
//! native so they join the profit-token graph component (quote correctness
//! is unaffected: `estimateSwapIn` keys on pool + direction only). A pool
//! that collapses to wrapped/wrapped after mapping is skipped.

use alloy::primitives::Address;
use alloy::providers::Provider;
use alloy::sol;
use futures::future::join_all;
use std::collections::HashMap;

use crate::engine::Chain;
use crate::errors::ArlandaError;
use crate::pool::AnyPool;
use crate::pools::fluid::{IFluidDexReservesResolver, FLUID_NATIVE_TOKEN};
use crate::pools::FluidPool;
use super::PoolDiscovery;

sol! {
    #[sol(rpc)]
    interface IERC20DecFluid {
        function decimals() external view returns (uint8);
    }
}

pub struct FluidDiscovery {
    /// DexReservesResolver (pool list + reserves + estimateSwapIn).
    pub resolver: Address,
    /// Wrapped native for mapping the `0xEeee…EEeE` sentinel.
    pub wrapped_native: Address,
}

impl FluidDiscovery {
    pub fn new(resolver: Address, wrapped_native: Address) -> Self {
        Self { resolver, wrapped_native }
    }
}

impl PoolDiscovery for FluidDiscovery {
    async fn discover<P: Provider + Clone + 'static>(&self, provider: &P, chain: Chain) -> Result<Vec<AnyPool>, ArlandaError> {
        let rows = IFluidDexReservesResolver::new(self.resolver, provider)
            .getAllPoolsReserves().call().await
            .map_err(|e| ArlandaError::RpcError(format!("Fluid getAllPoolsReserves: {e}")))?;
        tracing::info!("fluid: resolver {:?} -> {} pools", self.resolver, rows.len());

        let map_token = |t: Address| if t == FLUID_NATIVE_TOKEN { self.wrapped_native } else { t };

        // Decimals per unique (mapped) token; native sentinel is 18 by
        // definition and its mapped wrapped native answers decimals() itself.
        let mut unique: Vec<Address> = rows.iter()
            .flat_map(|r| [map_token(r.token0), map_token(r.token1)])
            .collect();
        unique.sort_unstable();
        unique.dedup();
        let dec_results = join_all(unique.iter().map(|&t| {
            let provider = provider.clone();
            async move { (t, IERC20DecFluid::new(t, &provider).decimals().call().await.ok()) }
        })).await;
        let decimals: HashMap<Address, Option<u8>> = dec_results.into_iter().collect();

        let mut pools = Vec::with_capacity(rows.len());
        let mut dropped = 0usize;
        for row in &rows {
            let token0 = map_token(row.token0);
            let token1 = map_token(row.token1);
            if token0 == token1 {
                dropped += 1;
                continue;
            }
            let (Some(d0), Some(d1)) = (
                decimals.get(&token0).copied().flatten(),
                decimals.get(&token1).copied().flatten(),
            ) else {
                dropped += 1;
                continue;
            };
            let (reserve0, reserve1) = FluidPool::imaginary_reserves(row);
            let mut pool = FluidPool::new(
                chain, row.pool, token0, token1, d0, d1,
                reserve0, reserve1,
                row.fee.try_into().unwrap_or(0),
                self.resolver,
            );
            // Keep the raw pair (native sentinel unmapped) for execution.
            pool.raw_tokens = [row.token0, row.token1];
            pools.push(AnyPool::Fluid(pool));
        }
        if dropped > 0 {
            tracing::warn!("fluid: dropped {} pool(s) (collapsed pair or decimals() failure)", dropped);
        }
        Ok(pools)
    }
}
