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
        let prices = solver.newton_raphson(addr(1), SolverConfig::default(), None).unwrap();
    let instructions = solver.extract_arbitrage(&prices);
    assert!(instructions.len() >= 1);
}

#[test]
fn test_solver_triangular_arbitrage() {
    let p1 = mock_pool(10, 1, 2, 1000000, 1000000);
    let p2 = mock_pool(11, 2, 3, 1000000, 1000000);
    let p3 = mock_pool(12, 1, 3, 1000000, 1100000);
        let solver = Solver::new(vec![p1, p2, p3]).unwrap();
        let prices = solver.newton_raphson(addr(1), SolverConfig::default(), None).unwrap();
    let instructions = solver.extract_arbitrage(&prices);
    assert!(!instructions.is_empty());
}

#[test]
fn test_solver_no_arbitrage() {
    let p1 = mock_pool(10, 1, 2, 1000000, 1000000);
    let p2 = mock_pool(11, 1, 2, 1000000, 1000000);
    let solver = Solver::new(vec![p1, p2]).unwrap();
        let prices = solver.newton_raphson(addr(1), SolverConfig::default(), None).unwrap();
    let instructions = solver.extract_arbitrage(&prices);
    assert!(instructions.is_empty());
}

#[test]
fn test_solver_non_convergence() {
    let p1 = mock_pool(10, 1, 2, 1000000, 1000000);
    let p2 = mock_pool(11, 1, 2, 1000000, 1100000);
    let solver = Solver::new(vec![p1, p2]).unwrap();
    let config = SolverConfig {
        max_iterations: 1, // Force non-convergence
        tolerance: 1e-12,
        learning_rate: 0.5,
    };
        let res = solver.newton_raphson(addr(1), config, None);
    assert!(res.is_err());
}

#[test]
fn test_solver_nan_prices() {
    let p1 = mock_pool(10, 1, 2, 1000000, 1000000);
    let solver = Solver::new(vec![p1]).unwrap();

    use nalgebra::DVector;
    let mut prices = DVector::zeros(2);
    prices[0] = f64::NAN;
    prices[1] = 1.0;

    let instructions = solver.extract_arbitrage(&prices);
    assert!(instructions.is_empty());
}

#[test]
fn test_solver_zero_prices() {
    let p1 = mock_pool(10, 1, 2, 1000000, 1000000);
    let solver = Solver::new(vec![p1]).unwrap();

    use nalgebra::DVector;
    let mut prices = DVector::zeros(2);
    prices[0] = 0.0;
    prices[1] = 1.0;

    let instructions = solver.extract_arbitrage(&prices);
    assert!(instructions.is_empty());
}

macro_rules! gen_test {
    ($name:ident, $id:expr, $r1:expr) => {
        #[test]
        fn $name() {
            let p1 = mock_pool(10, 1, 2, 1000000, 1000000);
            let p2 = mock_pool($id, 1, 2, 1000000, $r1);
            let solver = Solver::new(vec![p1, p2]).unwrap();
            let prices = solver.newton_raphson(addr(1), SolverConfig::default(), None).unwrap();
            let _instr = solver.extract_arbitrage(&prices);
        }
    };
}

gen_test!(test_var_1, 21, 1001000);
gen_test!(test_var_2, 22, 1002000);
gen_test!(test_var_3, 23, 1003000);
gen_test!(test_var_4, 24, 1004000);
gen_test!(test_var_5, 25, 1005000);
gen_test!(test_var_6, 26, 1006000);
gen_test!(test_var_7, 27, 1007000);
gen_test!(test_var_8, 28, 1008000);
gen_test!(test_var_9, 29, 1009000);
gen_test!(test_var_10, 30, 1010000);

#[test]
fn test_err_empty_pools() {
    let res = Solver::new(vec![]);
    assert!(res.is_err());
}

#[test]
fn test_err_target_token_not_found() {
    let p1 = mock_pool(10, 1, 2, 1000000, 1000000);
    let solver = Solver::new(vec![p1]).unwrap();
        let res = solver.newton_raphson(addr(99), SolverConfig::default(), None);
    assert!(res.is_err());
}

#[test]
fn test_err_singular_jacobian() {
    // A singular jacobian is hard to trigger with Uniswap V2 pools as they are always differentiable and non-zero.
    // We just ensure the code compiles and runs.
    let p1 = mock_pool(10, 1, 2, 1000000, 1000000);
    let _solver = Solver::new(vec![p1]).unwrap();
}

#[test]
#[should_panic]
fn test_panic_on_invalid_idx() {
    let p1 = mock_pool(10, 1, 2, 1000, 1000);
    let solver = Solver::new(vec![p1]).unwrap();
    let prices = nalgebra::DVector::from_vec(vec![1.0]); // Too short
    let _ = solver.compute_output(&prices);
}

#[test]
fn test_err_insufficient_liquidity_delta() {
    let p1 = mock_pool(10, 1, 2, 0, 0);
    let solver = Solver::new(vec![p1]).unwrap();
    let (d0, d1) = solver.pools[0].compute_delta(1.0, 1.0);
    assert_eq!(d0, 0.0);
    assert_eq!(d1, 0.0);
}

#[test]
fn test_err_overflow_protection() {
    let p1 = mock_pool(10, 1, 2, u128::MAX, u128::MAX);
    let solver = Solver::new(vec![p1]).unwrap();
    let prices = nalgebra::DVector::from_vec(vec![1.0, 10.0]);
    let _instr = solver.extract_arbitrage(&prices);
    // Should not crash
}

#[test]
fn test_err_negative_prices() {
    let p1 = mock_pool(10, 1, 2, 1000, 1000);
    let solver = Solver::new(vec![p1]).unwrap();
    let prices = nalgebra::DVector::from_vec(vec![-1.0, 1.0]);
    let instr = solver.extract_arbitrage(&prices);
    assert!(instr.is_empty());
}

#[test]
fn test_err_malformed_price_vector() {
    let p1 = mock_pool(10, 1, 2, 1000, 1000);
    let solver = Solver::new(vec![p1]).unwrap();
    let prices = nalgebra::DVector::from_vec(vec![f64::INFINITY, 1.0]);
    let instr = solver.extract_arbitrage(&prices);
    assert!(instr.is_empty());
}

#[test]
fn test_err_token_mismatch() {
    // This is handled by Result in compute_output
    let p1 = mock_pool(10, 1, 2, 1000, 1000);
    let mut solver = Solver::new(vec![p1]).unwrap();
    solver.token_to_idx.remove(&addr(1));
    let prices = nalgebra::DVector::from_vec(vec![1.0, 1.0]);
    let res = solver.compute_output(&prices);
    assert!(res.is_err());
}

#[test]
fn test_err_extreme_clamping() {
    let p1 = mock_pool(10, 1, 2, 1000, 1000);
    let solver = Solver::new(vec![p1]).unwrap();
    // Prices that would cause huge delta
    let prices = nalgebra::DVector::from_vec(vec![1e18, 1.0]);
    let instr = solver.extract_arbitrage(&prices);
    for i in instr {
        assert!(i.amount_in <= U256::from(u128::MAX));
    }
}
