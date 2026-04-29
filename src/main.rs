use arlanda::solver::{Solver, SolverConfig};
use arlanda::pools::UniswapV2Pool;
use ethers::prelude::*;

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt::init();

    let rpc_url = std::env::var("RPC_URL").unwrap_or_else(|_| "http://localhost:8545".to_string());
    let _provider = Provider::<Http>::try_from(rpc_url).ok();

    println!("Arlanda Marginal Price Optimizer CLI");

    fn addr(n: u8) -> Address {
        let mut bytes = [0u8; 20];
        bytes[19] = n;
        Address::from(bytes)
    }

    let p1 = Box::new(UniswapV2Pool::new(addr(10), addr(1), addr(2), 1000000.into(), 1000000.into()));
    let p2 = Box::new(UniswapV2Pool::new(addr(11), addr(1), addr(2), 1000000.into(), 1100000.into()));
    let p3 = Box::new(UniswapV2Pool::new(addr(12), addr(1), addr(2), 1000000.into(), 1050000.into()));
    let p4 = Box::new(UniswapV2Pool::new(addr(13), addr(1), addr(2), 1000000.into(), 1080000.into()));

    let solver = Solver::new(vec![p1, p2, p3, p4]).unwrap();
    let prices = solver.newton_raphson(addr(1), SolverConfig::default()).unwrap();

    println!("Optimal prices: {:?}", prices);
    let instructions = solver.extract_arbitrage(&prices);
    println!("Trade instructions: {:#?}", instructions);
}
