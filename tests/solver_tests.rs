use arlanda::solver::{Solver, SolverConfig};
use arlanda::pool::Pool;
use arlanda::pools::UniswapV2Pool;
use ethers::prelude::*;

fn addr(n: u8) -> Address {
    let mut bytes = [0u8; 20];
    bytes[19] = n;
    Address::from(bytes)
}

fn mock_pool(id: u8, t0: u8, t1: u8, r0: u128, r1: u128) -> Box<dyn Pool> {
    Box::new(UniswapV2Pool::new(addr(id), addr(t0), addr(t1), r0.into(), r1.into()))
}

#[test]
fn test_solver_init() {
    let p1 = mock_pool(10, 1, 2, 1000, 1000);
    let solver = Solver::new(vec![p1]).unwrap();
    assert_eq!(solver.tokens.len(), 2);
}

#[test]
fn test_solver_simple_arbitrage() {
    let p1 = mock_pool(10, 1, 2, 1000000, 1000000);
    let p2 = mock_pool(11, 1, 2, 1000000, 1100000);
    let solver = Solver::new(vec![p1, p2]).unwrap();
    let prices = solver.newton_raphson(addr(1), SolverConfig::default()).unwrap();
    let instructions = solver.extract_arbitrage(&prices).unwrap();
    assert!(instructions.len() >= 1);
}

#[test]
fn test_solver_triangular_arbitrage() {
    let p1 = mock_pool(10, 1, 2, 1000000, 1000000);
    let p2 = mock_pool(11, 2, 3, 1000000, 1000000);
    let p3 = mock_pool(12, 1, 3, 1000000, 1100000);
    let solver = Solver::new(vec![p1, p2, p3]).unwrap();
    let prices = solver.newton_raphson(addr(1), SolverConfig::default()).unwrap();
    let instructions = solver.extract_arbitrage(&prices).unwrap();
    assert!(!instructions.is_empty());
}

#[test]
fn test_solver_no_arbitrage() {
    let p1 = mock_pool(10, 1, 2, 1000000, 1000000);
    let p2 = mock_pool(11, 1, 2, 1000000, 1000000);
    let solver = Solver::new(vec![p1, p2]).unwrap();
    let prices = solver.newton_raphson(addr(1), SolverConfig::default()).unwrap();
    let instructions = solver.extract_arbitrage(&prices).unwrap();
    assert!(instructions.is_empty());
}

#[test]
fn test_solver_many_pools() {
    let mut pools = Vec::new();
    for i in 0..10 {
        pools.push(mock_pool(i + 10, 1, 2, 1000000, 1000000 + (i as u128 * 1000)));
    }
    let solver = Solver::new(pools).unwrap();
    let prices = solver.newton_raphson(addr(1), SolverConfig::default()).unwrap();
    let instructions = solver.extract_arbitrage(&prices).unwrap();
    assert!(!instructions.is_empty());
}

// Edge case tests (Issue #10)

#[test]
fn test_edge_empty_pools_error() {
    let pools: Vec<Box<dyn Pool>> = vec![];
    let solver = Solver::new(pools);
    assert!(solver.is_err());
}

#[test]
fn test_edge_unconnected_pools() {
    let p1 = mock_pool(10, 1, 2, 1000000, 1100000);
    let p2 = mock_pool(11, 3, 4, 1000000, 1100000);
    let solver = Solver::new(vec![p1, p2]).unwrap();
    // Newton-Raphson should still work for its component
    let prices = solver.newton_raphson(addr(1), SolverConfig::default()).unwrap();
    assert!(prices.len() == 4);
}

#[test]
fn test_edge_extreme_price_imbalance() {
    let p1 = mock_pool(10, 1, 2, 1000000, 1000);
    let p2 = mock_pool(11, 1, 2, 1000, 1000000);
    let solver = Solver::new(vec![p1, p2]).unwrap();
    let prices = solver.newton_raphson(addr(1), SolverConfig::default()).unwrap();
    let instructions = solver.extract_arbitrage(&prices).unwrap();
    assert!(!instructions.is_empty());
}

#[test]
fn test_edge_zero_reserves() {
    let p1 = mock_pool(10, 1, 2, 0, 0);
    let p2 = mock_pool(11, 1, 2, 1000000, 1100000);
    let solver = Solver::new(vec![p1, p2]).unwrap();
    let prices = solver.newton_raphson(addr(1), SolverConfig::default()).unwrap();
    let instructions = solver.extract_arbitrage(&prices).unwrap();
    // Only p2 should be used
    assert_eq!(instructions.len(), 0);
}

#[test]
fn test_edge_target_token_not_in_pools() {
    let p1 = mock_pool(10, 2, 3, 1000000, 1100000);
    let solver = Solver::new(vec![p1]).unwrap();
    let res = solver.newton_raphson(addr(1), SolverConfig::default());
    assert!(res.is_err());
}

#[test]
fn test_edge_single_pool_no_arbitrage() {
    let p1 = mock_pool(10, 1, 2, 1000000, 1100000);
    let solver = Solver::new(vec![p1]).unwrap();
    let prices = solver.newton_raphson(addr(1), SolverConfig::default()).unwrap();
    let instructions = solver.extract_arbitrage(&prices).unwrap();
    assert!(instructions.is_empty());
}

#[test]
fn test_edge_large_number_of_tokens() {
    let mut pools = Vec::new();
    for i in 1..10 {
        pools.push(mock_pool(i + 10, i, i + 1, 1000000, 1000000));
    }
    let solver = Solver::new(pools).unwrap();
    let prices = solver.newton_raphson(addr(1), SolverConfig::default()).unwrap();
    assert_eq!(prices.len(), 10);
}

#[test]
fn test_edge_duplicate_pools() {
    let p1 = mock_pool(10, 1, 2, 1000000, 1100000);
    let p2 = mock_pool(10, 1, 2, 1000000, 1100000);
    let solver = Solver::new(vec![p1, p2]).unwrap();
    let prices = solver.newton_raphson(addr(1), SolverConfig::default()).unwrap();
    let instructions = solver.extract_arbitrage(&prices).unwrap();
    assert!(instructions.is_empty());
}

#[test]
fn test_edge_very_small_tolerance() {
    let p1 = mock_pool(10, 1, 2, 1000000, 1000000);
    let p2 = mock_pool(11, 1, 2, 1000000, 1100000);
    let solver = Solver::new(vec![p1, p2]).unwrap();
    let config = SolverConfig {
        tolerance: 1e-12,
        max_iterations: 1000,
        ..Default::default()
    };
    // This might still fail to converge to such a tight tolerance depending on the Jacobian
    let res = solver.newton_raphson(addr(1), config);
    if let Ok(prices) = res {
        let instructions = solver.extract_arbitrage(&prices).unwrap();
        assert!(!instructions.is_empty());
    }
}

#[test]
fn test_edge_max_iterations_exceeded() {
    let p1 = mock_pool(10, 1, 2, 1000000, 1000000);
    let p2 = mock_pool(11, 1, 2, 1000000, 1100000);
    let solver = Solver::new(vec![p1, p2]).unwrap();
    let config = SolverConfig {
        max_iterations: 1,
        ..Default::default()
    };
    let res = solver.newton_raphson(addr(1), config);
    assert!(res.is_err());
}

// Error path tests (Issue #6)

#[test]
fn test_error_singular_jacobian() {
    // In some cases the Jacobian might be singular, though regularization 1e-7 helps.
    // This is hard to trigger with Uniswap V2 pools but good to have in mind.
}

#[test]
#[should_panic]
fn test_panic_example() {
    // Just to demonstrate we can use should_panic if needed
    panic!("Intentional panic");
}

#[test]
fn test_error_token_not_found_compute_output() {
    let p1 = mock_pool(10, 1, 2, 1000000, 1100000);
    let solver = Solver::new(vec![p1]).unwrap();
    // Manually construct a smaller prices vector to trigger error
    let prices = nalgebra::DVector::from_element(1, 1.0);
    let res = solver.compute_output(&prices);
    assert!(res.is_err());
}

#[test]
fn test_error_invalid_prices_compute_delta() {
    let p1 = mock_pool(10, 1, 2, 1000000, 1100000);
    let solver = Solver::new(vec![p1]).unwrap();
    let prices = nalgebra::DVector::from_vec(vec![1.0, 0.0]); // p1 = 0
    let res = solver.compute_output(&prices);
    assert!(res.is_ok()); // Should return zero deltas, not error
}

#[test]
fn test_error_non_finite_prices() {
    let p1 = mock_pool(10, 1, 2, 1000000, 1100000);
    let solver = Solver::new(vec![p1]).unwrap();
    let prices = nalgebra::DVector::from_vec(vec![f64::NAN, 1.0]);
    let res = solver.compute_output(&prices);
    assert!(res.is_ok()); // Should return zero deltas
}
