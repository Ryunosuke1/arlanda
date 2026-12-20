use alloy::primitives::{Address, U256};
use alloy::sol;
use alloy::providers::Provider;
use crate::engine::Chain;
use crate::pool::{Pool, PoolMetadata, DexType, PoolType, QuoteResponse};
use crate::errors::ArlandaError;

sol! {
    #[sol(rpc)]
    interface IUniswapV2Pair {
        function getReserves() external view returns (uint112 reserve0, uint112 reserve1);
        function token0() external view returns (address);
        function token1() external view returns (address);
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct UniswapV2Pool {
    pub chain: Chain,
    pub id: Address,
    pub tokens: [Address; 2],
    pub token0_decimals: u8,
    pub token1_decimals: u8,
    pub reserve0: U256,
    pub reserve1: U256,
    pub stale: bool,
    /// Swap router for the execution leg. `None` = the chain's default UniswapV2
    /// router; V2 forks (SushiSwap V2 etc.) set their own via
    /// [`with_router`](Self::with_router) so the arb leg hits the right pool.
    pub router: Option<Address>,
}

const MULTICALL_BATCH_SIZE: usize = 128;

impl UniswapV2Pool {
    #[allow(clippy::too_many_arguments)] // pool constructor needs all fields; a builder would add indirection without clarity gain
    pub fn new(chain: Chain, id: Address, token0: Address, token1: Address, token0_decimals: u8, token1_decimals: u8, reserve0: U256, reserve1: U256) -> Self {
        Self { chain, id, tokens: [token0, token1], token0_decimals, token1_decimals, reserve0, reserve1, stale: false, router: None }
    }

    /// Override the swap router (for V2 forks like SushiSwap V2).
    pub fn with_router(mut self, router: Address) -> Self {
        self.router = Some(router);
        self
    }

    pub async fn refresh_many<P: Provider + Clone>(provider: &P, pools: &mut [&mut Self]) -> Result<(), ArlandaError> {
        if pools.is_empty() {
            return Ok(());
        }

        // Run the per-batch `getReserves` multicalls concurrently (bounded) rather
        // than one wave at a time: with thousands of V2 pools (e.g. SushiSwap's
        // ~4.6k on Ethereum) a sequential pass blows the refresh timeout. We read
        // concurrently, then assign back by index. A batch that fails (transient
        // RPC/429) marks just its pools stale instead of aborting the whole refresh.
        use futures::stream::{self, StreamExt};
        const CONCURRENCY: usize = 8;

        let ids: Vec<Address> = pools.iter().map(|p| p.id).collect();
        let mut batches: Vec<(usize, Vec<Address>)> = Vec::new();
        let mut start = 0;
        while start < ids.len() {
            let end = (start + MULTICALL_BATCH_SIZE).min(ids.len());
            batches.push((start, ids[start..end].to_vec()));
            start = end;
        }

        let results = stream::iter(batches)
            .map(|(start, batch_ids)| {
                let provider = provider.clone();
                async move {
                    let n = batch_ids.len();
                    let mut mc = provider.multicall().dynamic();
                    for id in &batch_ids {
                        mc = mc.add_dynamic(IUniswapV2Pair::new(*id, &provider).getReserves());
                    }
                    let res = mc.aggregate().await.map_err(|e| ArlandaError::RpcError(e.to_string()));
                    (start, n, res)
                }
            })
            .buffer_unordered(CONCURRENCY)
            .collect::<Vec<_>>()
            .await;

        let mut failed = 0usize;
        for (start, n, res) in results {
            match res {
                Ok(reserves) => {
                    for (k, r) in reserves.into_iter().enumerate() {
                        let pool = &mut *pools[start + k];
                        pool.reserve0 = U256::from(r.reserve0);
                        pool.reserve1 = U256::from(r.reserve1);
                        pool.stale = false;
                    }
                }
                Err(_) => {
                    failed += n;
                    for k in 0..n { pools[start + k].stale = true; }
                }
            }
        }
        if failed > 0 {
            tracing::warn!("UniswapV2 refresh: {} pool(s) marked stale after batch RPC failure", failed);
        }

        Ok(())
    }

    pub async fn refresh<P: Provider>(&mut self, provider: &P) -> Result<(), ArlandaError> {
        let (res,) = provider
            .multicall()
            .add(IUniswapV2Pair::new(self.id, provider).getReserves())
            .aggregate()
            .await
            .map_err(|e| ArlandaError::RpcError(e.to_string()))?;
        self.reserve0 = U256::from(res.reserve0);
        self.reserve1 = U256::from(res.reserve1);
        self.stale = false;
        Ok(())
    }
    pub async fn balance_of<P: Provider>(&self, _provider: &P, token: Address) -> Result<U256, ArlandaError> {
        if token == self.tokens[0] { Ok(self.reserve0) }
        else if token == self.tokens[1] { Ok(self.reserve1) }
        else { Err(ArlandaError::UnsupportedPair(token, Address::ZERO)) }
    }
}

impl UniswapV2Pool {
    pub async fn eth_call_quote<P: Provider>(&self, provider: &P, token_in: Address, _token_out: Address, amount_in: U256) -> Result<QuoteResponse, ArlandaError> {
        let pool = IUniswapV2Pair::new(self.id, provider);
        let reserves = pool.getReserves().call().await.map_err(|e| ArlandaError::RpcError(e.to_string()))?;
        let (r_in, r_out) = if token_in == self.tokens[0] {
            (U256::from(reserves.reserve0), U256::from(reserves.reserve1))
        } else {
            (U256::from(reserves.reserve1), U256::from(reserves.reserve0))
        };
        if r_in.is_zero() || r_out.is_zero() { return Err(ArlandaError::InsufficientLiquidity); }
        let amount_in_with_fee = amount_in.checked_mul(U256::from(997u32)).ok_or(ArlandaError::InsufficientLiquidity)?;
        let numerator = amount_in_with_fee.checked_mul(r_out).ok_or(ArlandaError::InsufficientLiquidity)?;
        let denominator = r_in.checked_mul(U256::from(1000u32)).and_then(|v| v.checked_add(amount_in_with_fee)).ok_or(ArlandaError::InsufficientLiquidity)?;
        let amount_out = numerator / denominator;
        let fee = amount_in.checked_mul(U256::from(3u32)).map(|v| v / U256::from(1000u32)).unwrap_or(U256::ZERO);
        Ok(QuoteResponse { amount_out, fee, price_impact_bps: 0 })
    }
}

impl Pool for UniswapV2Pool {
    fn tokens(&self) -> Vec<crate::token_id::TokenId> { self.tokens.iter().map(|t| crate::token_id::TokenId::evm(*t)).collect() }
    fn quote_swap(&self, token_in: Address, token_out: Address, amount_in: U256) -> Result<QuoteResponse, ArlandaError> {
        if !self.supports_pair(token_in, token_out) { return Err(ArlandaError::UnsupportedPair(token_in, token_out)); }
        if self.stale { return Err(ArlandaError::InvalidState("stale".into())); }
        let (r_in, r_out) = if token_in == self.tokens[0] { (self.reserve0, self.reserve1) } else { (self.reserve1, self.reserve0) };
        if r_in.is_zero() || r_out.is_zero() { return Err(ArlandaError::InsufficientLiquidity); }
        let amount_in_with_fee = amount_in.checked_mul(U256::from(997u32)).ok_or(ArlandaError::InsufficientLiquidity)?;
        let numerator = amount_in_with_fee.checked_mul(r_out).ok_or(ArlandaError::InsufficientLiquidity)?;
        let denominator = r_in.checked_mul(U256::from(1000u32)).and_then(|v| v.checked_add(amount_in_with_fee)).ok_or(ArlandaError::InsufficientLiquidity)?;
        let amount_out = numerator / denominator;
        let fee = amount_in.checked_mul(U256::from(3u32)).map(|v| v / U256::from(1000u32)).unwrap_or(U256::ZERO);
        Ok(QuoteResponse { amount_out, fee, price_impact_bps: 0 })
    }
    fn supports_pair(&self, token_in: Address, token_out: Address) -> bool { (token_in == self.tokens[0] && token_out == self.tokens[1]) || (token_in == self.tokens[1] && token_out == self.tokens[0]) }
    fn metadata(&self) -> PoolMetadata { PoolMetadata { id: self.id, dex_type: DexType::UniswapV2, tokens: [self.tokens[0], self.tokens[1]], token0_decimals: self.token0_decimals, token1_decimals: self.token1_decimals, fee_ppm: 3000 } }
    fn pool_type(&self) -> PoolType { PoolType::AMM }
    fn is_stale(&self) -> bool { self.stale }
    fn reserves(&self) -> (U256, U256) { (self.reserve0, self.reserve1) }
    fn compute_delta(&self, p0: f64, p1: f64) -> (f64, f64) {
        let r0 = crate::pool::u256_to_f64(self.reserve0);
        let r1 = crate::pool::u256_to_f64(self.reserve1);
        if r0 == 0.0 || r1 == 0.0 || !p0.is_finite() || !p1.is_finite() || p1 <= 0.0 { return (0.0, 0.0); }
        let target = (p0 / p1) * 10.0f64.powi(self.token1_decimals as i32 - self.token0_decimals as i32);
        if !target.is_finite() || target <= 0.0 { return (0.0, 0.0); }
        let current = r1 / r0;
        let gamma = 0.997;
        if target < gamma * current {
            let next_r0 = (gamma * r0 * r1 / target).sqrt();
            let d0 = (next_r0 - r0) / gamma;
            let d1 = (r0 * r1 / (r0 + gamma * d0)) - r1;
            (d0, d1)
        } else if target > current / gamma {
            let next_r1 = (target * gamma * r0 * r1).sqrt();
            let d1 = (next_r1 - r1) / gamma;
            let d0 = (r0 * r1 / (r1 + gamma * d1)) - r0;
            (d0, d1)
        } else { (0.0, 0.0) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::Chain;
    use alloy::primitives::address;

    #[test]
    fn test_uniswap_v2_quote_swap() {
        let t0 = crate::constants::WETH_ADDRESS;
        let t1 = crate::constants::USDC_ADDRESS;
        let pool = UniswapV2Pool::new(
            Chain::Ethereum, Address::ZERO, t0, t1, 18, 18,
            U256::from(1000) * U256::from(10u128.pow(18)),
            U256::from(1000) * U256::from(10u128.pow(18))
        );

        // Swap 1 token (1e18)
        let amount_in = U256::from(10u128.pow(18));
        let res = pool.quote_swap(t0, t1, amount_in).unwrap();

        // Output should be approx 0.997 / (1000 + 0.997) * 1000 = 0.996003...
        assert!(res.amount_out > U256::from(990) * U256::from(10u128.pow(15)));
        assert!(res.amount_out < amount_in);
    }

    #[test]
    fn test_uniswap_v2_compute_delta() {
        let t0 = crate::constants::WETH_ADDRESS;
        let t1 = crate::constants::USDC_ADDRESS;
        let pool = UniswapV2Pool::new(
            Chain::Ethereum, Address::ZERO, t0, t1, 18, 18,
            U256::from(1000) * U256::from(10u128.pow(18)),
            U256::from(1000) * U256::from(10u128.pow(18))
        );

        // Current price ratio is 1.0. Target is 1.1 (token0 is 10% more valuable).
        // We should buy token0 (provide token1).
        let (d0, d1) = pool.compute_delta(1.1, 1.0);
        assert!(d0 < 0.0); // token0 flow out
        assert!(d1 > 0.0); // token1 flow in
    }

    #[test]
    fn test_uniswap_v2_fee_ppm() {
        // Pins the hardcoded 30-bps → 3000-ppm constant against accidental changes.
        use alloy::primitives::Address;
        let pool = UniswapV2Pool {
            id: Address::ZERO,
            tokens: [Address::ZERO, Address::ZERO],
            reserve0: U256::from(1_000_000u64),
            reserve1: U256::from(1_000_000u64),
            token0_decimals: 18,
            token1_decimals: 18,
            chain: crate::engine::Chain::Ethereum,
            stale: false,
            router: None,
        };
        assert_eq!(pool.metadata().fee_ppm, 3000, "UniswapV2 fee should be 3000 ppm (0.3%)");
    }

    #[test]
    fn test_uniswap_v2_shitcoin() {
        let t0 = crate::constants::WETH_ADDRESS;
        let t1 = address!("6982508145454ce325ddbe47a25d4ec3d2311933"); // PEPE

        // Very low liquidity shitcoin pool
        let pool = UniswapV2Pool::new(
            Chain::Ethereum, Address::ZERO, t0, t1, 18, 18,
            U256::from(10) * U256::from(10u128.pow(18)), // 10 Token0
            U256::from(1_000_000) * U256::from(10u128.pow(18)) // 1M Shitcoin
        );

        // Buying a lot of shitcoin should have massive price impact
        let amount_in = U256::from(10u128.pow(18)); // 1 Token0
        let res = pool.quote_swap(t0, t1, amount_in).unwrap();

        // Ideal price is 100k per 1. With 10% pool size in, we expect less than 100k.
        assert!(res.amount_out < U256::from(100_000) * U256::from(10u128.pow(18)));
        assert!(res.amount_out > U256::from(80_000) * U256::from(10u128.pow(18)));
    }
}
