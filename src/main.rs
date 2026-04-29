use arlanda::{Chain, Engine, UniswapV2Discovery};
use arlanda::solver::{Solver, SolverConfig};
use arlanda::pools::UniswapV2Pool;
use ethers::prelude::*;

fn addr(n: u8) -> Address {
    let mut bytes = [0u8; 20];
    bytes[19] = n;
    Address::from(bytes)
}

async fn legacy_solver_demo() {
    let p1 = Box::new(UniswapV2Pool::new(addr(10), addr(1), addr(2), 1000000.into(), 1000000.into()));
    let p2 = Box::new(UniswapV2Pool::new(addr(11), addr(1), addr(2), 1000000.into(), 1100000.into()));
    let p3 = Box::new(UniswapV2Pool::new(addr(12), addr(1), addr(2), 1000000.into(), 1050000.into()));
    let p4 = Box::new(UniswapV2Pool::new(addr(13), addr(1), addr(2), 1000000.into(), 1080000.into()));

    let solver = Solver::new(vec![p1, p2, p3, p4]).unwrap();
    let prices = solver.newton_raphson(addr(1), SolverConfig::default(), None).unwrap();

    println!("[legacy] Optimal prices: {:?}", prices);
    let instructions = solver.extract_arbitrage(&prices);
    println!("[legacy] Trade instructions: {:#?}", instructions);
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt::init();

    let rpc_url = std::env::var("RPC_URL").unwrap_or_else(|_| "http://localhost:8545".to_string());
    let provider = match Provider::<Http>::try_from(rpc_url) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("failed to create provider: {}", e);
            return;
        }
    };

    let subgraph_url = std::env::var("UNISWAP_V2_SUBGRAPH_URL").unwrap_or_else(|_| {
        "https://gateway.thegraph.com/api/1002e50af6d7c36e73dd4025908b89b7/subgraphs/id/A3Np3RQbaBA6oKJgiwDJeo5T3zrYfGHPWFYayMwtNDum".to_string()
    });
    let profit_token = std::env::var("PROFIT_TOKEN")
        .ok()
        .and_then(|s| s.parse::<Address>().ok())
        .unwrap_or_else(|| addr(1));

    let mut engine = Engine::new(std::sync::Arc::new(provider));
    engine.add_discovery(Box::new(UniswapV2Discovery::new(&subgraph_url)));

    match engine.find_best_route(Chain::Ethereum, profit_token).await {
        Ok(report) => {
            println!("Engine route found. instructions={} estimated_profit={}", report.instructions.len(), report.estimated_net_profit);
            println!("Instructions: {:#?}", report.instructions);
        }
        Err(e) => {
            eprintln!("engine flow failed: {}", e);
            eprintln!("falling back to legacy solver demo...");
            legacy_solver_demo().await;
        }
    }
}
