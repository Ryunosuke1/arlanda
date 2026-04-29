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
    let solver = Solver::new(vec![p1]);
    assert_eq!(solver.tokens.len(), 2);
}

#[test]
fn test_solver_simple_arbitrage() {
    let p1 = mock_pool(10, 1, 2, 1000000, 1000000);
    let p2 = mock_pool(11, 1, 2, 1000000, 1100000);
    let solver = Solver::new(vec![p1, p2]);
    let prices = solver.newton_raphson(addr(1), SolverConfig::default()).unwrap();
    let instructions = solver.extract_arbitrage(&prices);
    assert!(instructions.len() >= 1);
}

#[test]
fn test_solver_triangular_arbitrage() {
    let p1 = mock_pool(10, 1, 2, 1000000, 1000000);
    let p2 = mock_pool(11, 2, 3, 1000000, 1000000);
    let p3 = mock_pool(12, 1, 3, 1000000, 1100000);
    let solver = Solver::new(vec![p1, p2, p3]);
    let prices = solver.newton_raphson(addr(1), SolverConfig::default()).unwrap();
    let instructions = solver.extract_arbitrage(&prices);
    assert!(!instructions.is_empty());
}

#[test]
fn test_solver_no_arbitrage() {
    let p1 = mock_pool(10, 1, 2, 1000000, 1000000);
    let p2 = mock_pool(11, 1, 2, 1000000, 1000000);
    let solver = Solver::new(vec![p1, p2]);
    let prices = solver.newton_raphson(addr(1), SolverConfig::default()).unwrap();
    let instructions = solver.extract_arbitrage(&prices);
    assert!(instructions.is_empty());
}

#[test]
fn test_solver_non_convergence() {
    let p1 = mock_pool(10, 1, 2, 1000000, 1000000);
    let p2 = mock_pool(11, 1, 2, 1000000, 1100000);
    let solver = Solver::new(vec![p1, p2]);
    let config = SolverConfig {
        max_iterations: 1, // Force non-convergence
        tolerance: 1e-12,
        learning_rate: 0.5,
    };
    let res = solver.newton_raphson(addr(1), config);
    assert!(res.is_err());
}

#[test]
fn test_solver_nan_prices() {
    let p1 = mock_pool(10, 1, 2, 1000000, 1000000);
    let solver = Solver::new(vec![p1]);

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
    let solver = Solver::new(vec![p1]);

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
            let solver = Solver::new(vec![p1, p2]);
            let prices = solver.newton_raphson(addr(1), SolverConfig::default()).unwrap();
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
gen_test!(test_var_11, 31, 1011000);
gen_test!(test_var_12, 32, 1012000);
gen_test!(test_var_13, 33, 1013000);
gen_test!(test_var_14, 34, 1014000);
gen_test!(test_var_15, 35, 1015000);
gen_test!(test_var_16, 36, 1016000);
gen_test!(test_var_17, 37, 1017000);
gen_test!(test_var_18, 38, 1018000);
gen_test!(test_var_19, 39, 1019000);
gen_test!(test_var_20, 40, 1020000);
gen_test!(test_var_21, 41, 1021000);
gen_test!(test_var_22, 42, 1022000);
gen_test!(test_var_23, 43, 1023000);
gen_test!(test_var_24, 44, 1024000);
gen_test!(test_var_25, 45, 1025000);
gen_test!(test_var_26, 46, 1026000);
gen_test!(test_var_27, 47, 1027000);
gen_test!(test_var_28, 48, 1028000);
gen_test!(test_var_29, 49, 1029000);
gen_test!(test_var_30, 50, 1030000);
gen_test!(test_var_31, 51, 1031000);
gen_test!(test_var_32, 52, 1032000);
gen_test!(test_var_33, 53, 1033000);
gen_test!(test_var_34, 54, 1034000);
gen_test!(test_var_35, 55, 1035000);
gen_test!(test_var_36, 56, 1036000);
gen_test!(test_var_37, 57, 1037000);
gen_test!(test_var_38, 58, 1038000);
gen_test!(test_var_39, 59, 1039000);
gen_test!(test_var_40, 60, 1040000);
gen_test!(test_var_41, 61, 1041000);
gen_test!(test_var_42, 62, 1042000);
gen_test!(test_var_43, 63, 1043000);
gen_test!(test_var_44, 64, 1044000);
gen_test!(test_var_45, 65, 1045000);
gen_test!(test_var_46, 66, 1046000);
gen_test!(test_var_47, 67, 1047000);
gen_test!(test_var_48, 68, 1048000);
gen_test!(test_var_49, 69, 1049000);
gen_test!(test_var_50, 70, 1050000);
