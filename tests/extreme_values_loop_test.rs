//! Extreme-values test for the loop solver (negative-cycle enumeration + input
//! optimization). Ported from the old MPO `extreme_values_test`: a
//! WETH -> USDC -> PEPE -> WETH triangle with a ~10% arbitrage and extreme
//! nominal token counts (100M PEPE, 1e24-scale reserves). Verifies the loop
//! solver finds, anchors at the profit token, and sizes the cycle without
//! overflow/panic.

use alloy::primitives::{address, U256};
use arlanda::pool::AnyPool;
use arlanda::pools::UniswapV2Pool;
use arlanda::loop_solver::{LoopSolver, LoopSolverConfig};
use arlanda::Chain;

#[test]
fn test_extreme_values_loop_solver() {
    let _ = tracing_subscriber::fmt::try_init();

    let weth = address!("c02aaa39b223fe8d0a0e5c4f27ead9083c756cc2");
    let usdc = address!("a0b86991c6218b36c1d19d4a2e9eb0ce3606eb48");
    let pepe = address!("6982508145454ce325ddbe47a25d4ec3d2311933");
    let e18 = U256::from(10u128.pow(18));

    // Pool 1: WETH-USDC, 1:1.
    let p1 = AnyPool::UniswapV2(UniswapV2Pool::new(
        Chain::Ethereum,
        address!("0000000000000000000000000000000000000010"),
        weth, usdc, 18, 18,
        U256::from(1_000_000u64) * e18,
        U256::from(1_000_000u64) * e18,
    ));
    // Pool 2: USDC-PEPE, 1 USDC = 100 PEPE (PEPE = 0.01 USDC).
    let p2 = AnyPool::UniswapV2(UniswapV2Pool::new(
        Chain::Ethereum,
        address!("0000000000000000000000000000000000000011"),
        usdc, pepe, 18, 18,
        U256::from(1_000_000u64) * e18,
        U256::from(100_000_000u64) * e18,
    ));
    // Pool 3: PEPE-WETH, 100M PEPE : 1.1M WETH (PEPE = 0.011 WETH) — ~10% arb
    // vs the 0.01 WETH implied by pools 1+2.
    let p3 = AnyPool::UniswapV2(UniswapV2Pool::new(
        Chain::Ethereum,
        address!("0000000000000000000000000000000000000012"),
        pepe, weth, 18, 18,
        U256::from(100_000_000u64) * e18,
        U256::from(1_100_000u64) * e18,
    ));

    let pools = vec![p1, p2, p3];
    let weth_id = arlanda::token_id::TokenId::evm(weth);
    let sol = LoopSolver::new(&pools, weth_id, LoopSolverConfig::default()).solve();

    println!("loop solver found {} sized cycle(s)", sol.cycles.len());
    assert!(!sol.cycles.is_empty(), "loop solver should find the WETH triangle arb");

    let cyc = &sol.cycles[0];
    for leg in cyc {
        println!("  {:?} -> {:?} via {:?}: in={} out={}",
            leg.token_in, leg.token_out, leg.pool_id, leg.amount_in, leg.amount_out);
    }

    // Closed loop anchored at the profit token (WETH), seeded with a positive
    // input. The solver only seeds; on-chain profitability is the engine's
    // Quoter search, so we verify the found cycle is a genuine arb by simulating
    // it through the pools here.
    assert_eq!(cyc.first().unwrap().token_in, weth_id);
    assert_eq!(cyc.last().unwrap().token_out, weth_id);
    assert!(cyc[0].amount_in > U256::ZERO, "input should be seeded to a positive amount");

    let mut amt = cyc[0].amount_in;
    for leg in cyc {
        let pool = pools.iter().find(|p| p.metadata().id == leg.pool_id).unwrap();
        amt = pool.quote_swap(leg.token_in.as_evm().unwrap(), leg.token_out.as_evm().unwrap(), amt).unwrap().amount_out;
    }
    println!("round-trip: in={} out={}", cyc[0].amount_in, amt);
    assert!(amt > cyc[0].amount_in, "the cycle the solver found should be a real arb");
}
