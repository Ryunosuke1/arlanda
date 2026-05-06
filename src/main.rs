use arlanda::{Chain, Engine, SkyDiscovery, UniswapV2Discovery};
use arlanda::discovery::AnyDiscovery;
use arlanda::solver::{Solver, SolverConfig};
use arlanda::pools::UniswapV2Pool;
use alloy::primitives::{Address, U256};
use alloy_transport_balancer::{LoadBalancedTransport, Weight};
use alloy::rpc::client::RpcClient;
use reqwest::Url;



fn addr(n: u8) -> Address {
    let mut bytes = [0u8; 20];
    bytes[19] = n;
    Address::from(bytes)
}

async fn legacy_solver_demo() {
    let p1 = arlanda::pool::AnyPool::UniswapV2(UniswapV2Pool::new(Chain::Ethereum, addr(10), addr(1), addr(2), U256::from(1000000u64), U256::from(1000000u64)));
    let p2 = arlanda::pool::AnyPool::UniswapV2(UniswapV2Pool::new(Chain::Ethereum, addr(11), addr(1), addr(2), U256::from(1000000u64), U256::from(1100000u64)));
    let p3 = arlanda::pool::AnyPool::UniswapV2(UniswapV2Pool::new(Chain::Ethereum, addr(12), addr(1), addr(2), U256::from(1000000u64), U256::from(1050000u64)));
    let p4 = arlanda::pool::AnyPool::UniswapV2(UniswapV2Pool::new(Chain::Ethereum, addr(13), addr(1), addr(2), U256::from(1000000u64), U256::from(1080000u64)));

    let solver = Solver::new(vec![p1, p2, p3, p4]).unwrap();
    let prices = solver.newton_raphson(addr(1), SolverConfig::default(), None).await.unwrap();

    println!("[legacy] Optimal prices: {:?}", prices);
    let instructions = solver.extract_arbitrage(&prices);
    println!("[legacy] Trade instructions: {:#?}", instructions);
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt::init();

    // Load Balanced Transport with multiple endpoints
    let transport = LoadBalancedTransport::builder(vec![
        (Url::parse("https://eth-mainnet.g.alchemy.com/v2/scuUU20T7Pi3WXSfgvkrZp1DpdoY1dW5").unwrap(), Weight(100)),
        (Url::parse("https://lb.drpc.live/ethereum/Ag6ugRad9kCbiihkxUOZOMd99pjKwlwR765ZIlZWwHzR").unwrap(), Weight(100)),
        (Url::parse("https://mainnet.gateway.tenderly.co/7hJKhmqTK0aZ4bz9IpBbJl").unwrap(), Weight(100)),
    ]).build();
    
    // Create RPC client
    let client = RpcClient::new(transport, true);
    
    // Create provider
    let provider = alloy::providers::ProviderBuilder::new().connect_client(client);

    let subgraph_url = std::env::var("UNISWAP_V2_SUBGRAPH_URL").unwrap_or_else(|_| {
        "https://gateway.thegraph.com/api/1002e50af6d7c36e73dd4025908b89b7/subgraphs/id/A3Np3RQbaBA6oKJgiwDJeo5T3zrYfGHPWFYayMwtNDum".to_string()
    });
    
    // Default to WETH (0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc2) on Ethereum mainnet
    let weth_address = "0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc2"
        .parse::<Address>()
        .unwrap();
    
    let profit_token = std::env::var("PROFIT_TOKEN")
        .ok()
        .and_then(|s| s.parse::<Address>().ok())
        .unwrap_or(weth_address);

    let mut engine = Engine::new(provider);
    engine.add_discovery(AnyDiscovery::UniswapV2(UniswapV2Discovery::new(&subgraph_url)));
    engine.add_discovery(AnyDiscovery::Sky(SkyDiscovery::new(&subgraph_url)));

    match engine.find_best_route(Chain::Ethereum, profit_token).await {
        Ok(report) => {
            println!("Engine route found. instructions={} estimated_profit={}", report.instructions.len(), report.estimated_net_profit);
            println!("Instructions: {:#?}", report.instructions);
        }
        Err(arlanda::ArlandaError::NoArbitrageFound) => {
            println!("No arbitrage route found for profit token {:?}", profit_token);
        }
        Err(e) => {
            eprintln!("engine flow failed: {}", e);
            eprintln!("falling back to legacy solver demo...");
            legacy_solver_demo().await;
        }
    }
}
