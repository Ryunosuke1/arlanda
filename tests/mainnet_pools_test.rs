use arlanda::pool::AnyPool;
use arlanda::pools::{UniswapV2Pool, UniswapV3Pool, CurvePool};
use arlanda::solver::{Solver, SolverConfig};
use arlanda::engine::Chain;
use arlanda::constants;
use alloy::primitives::{Address, U256};

#[tokio::test]
async fn test_solver_mainnet_pools_converges() {
    let _ = tracing_subscriber::fmt::try_init();
    let raw = include_str!("pools.json");
    let dump: SolverDump = serde_json::from_str(raw).expect("invalid solver dump JSON");
    let pools = load_pools(dump.pools());
    let mut solver = Solver::new(pools, Chain::Ethereum).unwrap();
    let weth = constants::WETH_ADDRESS;
    let n_total = solver.tokens.len();
    let mut init = nalgebra::DVector::zeros(n_total - 1);
    let mut price_idx = 0usize;
    for token in &solver.tokens {
        if *token == weth { continue; }
        init[price_idx] = (1.0f64 / 2322.0f64).ln();
        price_idx += 1;
    }
    let mut config = SolverConfig::default();
    config.tolerance = 8e-8;
    config.max_iterations = 3000;
    let log_prices = solver.solve_marginal_prices(weth, config, Some(&init)).await.expect("solver must converge");
    assert!(
        solver.diagnostics.as_ref().is_some_and(|d| d.converged),
        "solver diagnostics must report converged=true"
    );
    let target_idx = solver.token_to_idx[&weth];
    let full_prices = solver.get_full_prices(&log_prices, target_idx);
    let residuals = solver.compute_residuals(&full_prices, target_idx).await.unwrap();
    let rms = (residuals.norm() * residuals.norm() / (solver.tokens.len() - 1) as f64).sqrt();
    assert!(rms < 8e-8, "RMS residual {:.4e} exceeds tolerance 8e-8", rms);
}

#[derive(serde::Deserialize)]
#[serde(untagged)]
enum SolverDump {
    Full { pools: Vec<PoolEntry> },
    PoolsOnly(Vec<PoolEntry>),
}
impl SolverDump {
    fn pools(&self) -> &[PoolEntry] {
        match self {
            SolverDump::Full { pools, .. } => pools,
            SolverDump::PoolsOnly(pools) => pools,
        }
    }
}
#[derive(serde::Deserialize)]
struct PoolEntry {
    dex: String, id: String, t0: String, t1: String, d0: u8, d1: u8,
    #[serde(default)] r0: Option<String>, #[serde(default)] r1: Option<String>,
    #[serde(default)] sp: Option<String>, #[serde(default)] liq: Option<String>,
    #[serde(default)] tick: Option<String>, #[serde(default)] fee: Option<u32>,
    #[serde(default)] amp: Option<u64>,
}
fn parse_addr(s: &str) -> Address { s.trim().parse().expect("invalid address") }
fn parse_u256(s: &Option<String>) -> U256 {
    match s {
        Some(v) => v.split('[').next().unwrap_or(v).trim().parse::<U256>().expect("invalid u256"),
        None => U256::ZERO,
    }
}
fn load_pools(entries: &[PoolEntry]) -> Vec<AnyPool> {
    entries.iter().map(|e| {
        let id = parse_addr(&e.id); let t0 = parse_addr(&e.t0); let t1 = parse_addr(&e.t1);
        match e.dex.as_str() {
            "V2" => AnyPool::UniswapV2(UniswapV2Pool::new(Chain::Ethereum, id, t0, t1, e.d0, e.d1, parse_u256(&e.r0), parse_u256(&e.r1))),
            "V3" => AnyPool::UniswapV3(UniswapV3Pool::new(Chain::Ethereum, id, t0, t1, e.d0, e.d1, parse_u256(&e.sp), parse_u256(&e.liq).as_limbs()[0] as u128, e.tick.as_deref().unwrap_or("0").parse::<i32>().unwrap_or(0), e.fee.unwrap_or(3000))),
            "Curve" => AnyPool::Curve(CurvePool::new(Chain::Ethereum, id, t0, t1, e.d0, e.d1, parse_u256(&e.r0), parse_u256(&e.r1), e.amp.unwrap_or(100), 0)),
            _ => panic!("unknown dex type: {}", e.dex),
        }
    }).collect()
}
