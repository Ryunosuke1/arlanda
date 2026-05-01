use std::sync::Arc;

use arlanda::engine::{Engine, Chain};
use arlanda::discovery::PoolDiscovery;
use arlanda::pool::{Pool, PoolMetadata, DexType, PoolType, QuoteResponse};
use ethers::prelude::*;

struct MockDiscovery {
    specs: Vec<(u8, u8, u8, u128, u128)>,
}

// Lightweight test pool that implements Pool but has a no-op refresh so tests do not
// require a live RPC provider.
#[derive(Clone)]
struct TestPool {
    id: Address,
    token0: Address,
    token1: Address,
    reserve0: U256,
    reserve1: U256,
}

#[async_trait::async_trait]
impl Pool for TestPool {
    fn quote_swap(&self, token_in: Address, token_out: Address, amount_in: U256) -> Result<QuoteResponse, arlanda::errors::ArlandaError> {
        // same logic as UniswapV2Pool::quote_swap
        let (reserve_in, reserve_out) = if token_in == self.token0 { (self.reserve0, self.reserve1) } else { (self.reserve1, self.reserve0) };
        if reserve_in.is_zero() || reserve_out.is_zero() { return Err(arlanda::errors::ArlandaError::InsufficientLiquidity); }
        let amount_in_with_fee = amount_in.checked_mul(U256::from(997u32)).ok_or_else(|| arlanda::errors::ArlandaError::Internal("overflow".to_string()))?;
        let numerator = amount_in_with_fee.checked_mul(reserve_out).ok_or_else(|| arlanda::errors::ArlandaError::Internal("overflow".to_string()))?;
        let denominator = reserve_in.checked_mul(U256::from(1000u32)).and_then(|v| v.checked_add(amount_in_with_fee)).ok_or_else(|| arlanda::errors::ArlandaError::Internal("overflow".to_string()))?;
        let amount_out = numerator / denominator;
        if amount_out.is_zero() || amount_out > reserve_out { return Err(arlanda::errors::ArlandaError::InsufficientLiquidity); }
        let fee = amount_in.checked_mul(U256::from(3u32)).map(|v| v / U256::from(1000u32)).unwrap_or(U256::zero());
        let price_impact_bps = if !reserve_in.is_zero() { let impact = amount_in.saturating_mul(U256::from(10_000u32)) / reserve_in; impact.min(U256::from(u32::MAX)).as_u32() } else { 0 };
        Ok(QuoteResponse { amount_out, fee, price_impact_bps })
    }

    async fn balance_of(&self, _provider: Arc<Provider<Http>>, token: Address) -> Result<U256, arlanda::errors::ArlandaError> {
        if token == self.token0 { Ok(self.reserve0) } else if token == self.token1 { Ok(self.reserve1) } else { Err(arlanda::errors::ArlandaError::UnsupportedPair(token, Address::zero())) }
    }

    fn supports_pair(&self, token_in: Address, token_out: Address) -> bool { (token_in == self.token0 && token_out == self.token1) || (token_in == self.token1 && token_out == self.token0) }

    fn metadata(&self) -> arlanda::pool::PoolMetadata { PoolMetadata { id: self.id, dex_type: DexType::UniswapV2, token0: self.token0, token1: self.token1, fee_bps: 30 } }

    fn pool_type(&self) -> PoolType { PoolType::AMM }

    fn is_stale(&self) -> bool { false }

    async fn refresh(&mut self, _provider: Arc<Provider<Http>>) -> Result<(), arlanda::errors::ArlandaError> { Ok(()) }

    fn reserves(&self) -> (U256, U256) { (self.reserve0, self.reserve1) }

    fn compute_delta(&self, _p0: f64, _p1: f64) -> (f64, f64) { (0.0, 0.0) }
}

#[async_trait::async_trait]
impl PoolDiscovery for MockDiscovery {
    async fn discover(&self, _provider: Arc<Provider<Http>>) -> Result<Vec<Box<dyn Pool>>, arlanda::errors::ArlandaError> {
        let mut pools: Vec<Box<dyn Pool>> = Vec::new();
        for (id, t0, t1, r0, r1) in &self.specs {
            pools.push(Box::new(TestPool { id: addr(*id), token0: addr(*t0), token1: addr(*t1), reserve0: U256::from(*r0), reserve1: U256::from(*r1) }));
        }
        Ok(pools)
    }
}

fn addr(n: u8) -> Address {
    let mut bytes = [0u8; 20];
    bytes[19] = n;
    Address::from(bytes)
}

#[tokio::test]
async fn engine_reconstruction_integration() {
    // provider used only for signatures; pools are local mocks
    let provider = Arc::new(Provider::<Http>::try_from("http://localhost:8545").unwrap());
    let mut engine = Engine::new(provider.clone());

    // Create a small triangular arbitrage opportunity
    // Specs tuned to create a profitable triangular cycle 1->2->3->1
    let specs = vec![
        // pool 10: 1 -> 2 (slightly unfavorable)
        (10u8, 1u8, 2u8, 1_000_000u128, 950_000u128),
        // pool 11: 2 -> 3 (slightly unfavorable)
        (11u8, 2u8, 3u8, 1_000_000u128, 950_000u128),
        // pool 12: 3 -> 1 (strong favorable rate to enable arbitrage)
        (12u8, 3u8, 1u8, 1_000_000u128, 1_400_000u128),
    ];

    // Obtain pools directly from the mock discovery and verify a profitable cycle.
    let discovery = MockDiscovery { specs: specs.clone() };
    let pools = discovery.discover(provider.clone()).await.unwrap();

    // Build a set of template instructions to enumerate cycles (amount fields not used).
    use arlanda::solver::TradeInstruction;
    let instrs = vec![
        TradeInstruction { pool_id: addr(10), token_in: addr(1), token_out: addr(2), amount_in: U256::zero(), amount_out: U256::zero() },
        TradeInstruction { pool_id: addr(11), token_in: addr(2), token_out: addr(3), amount_in: U256::zero(), amount_out: U256::zero() },
        TradeInstruction { pool_id: addr(12), token_in: addr(3), token_out: addr(1), amount_in: U256::zero(), amount_out: U256::zero() },
    ];

    let cycles = arlanda::tx_decomposer::find_cycles_from_instructions(&instrs, 4);
    assert!(!cycles.is_empty(), "expected at least one cycle");

    // Probe a modest input amount and ensure the cycle yields output > input.
    let probe = U256::from(10_000u64);
    let out = arlanda::tx_decomposer::simulate_cycle_amount(probe, &cycles[0], &pools).unwrap();
    println!("Cycle probe: in={} out={}", probe, out);
    assert!(out > probe, "expected cycle output > input for profitable specs");
}
