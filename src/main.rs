use arlanda::{Chain, Engine, SkyDiscovery, UniswapV2Discovery, UniswapV3Discovery, constants};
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
    let p1 = arlanda::pool::AnyPool::UniswapV2(UniswapV2Pool::new(Chain::Ethereum, addr(10), addr(1), addr(2), 18, 18, U256::from(1000000u64), U256::from(1000000u64)));
    let p2 = arlanda::pool::AnyPool::UniswapV2(UniswapV2Pool::new(Chain::Ethereum, addr(11), addr(1), addr(2), 18, 18, U256::from(1000000u64), U256::from(1100000u64)));
    let p3 = arlanda::pool::AnyPool::UniswapV2(UniswapV2Pool::new(Chain::Ethereum, addr(12), addr(1), addr(2), 18, 18, U256::from(1000000u64), U256::from(1050000u64)));
    let p4 = arlanda::pool::AnyPool::UniswapV2(UniswapV2Pool::new(Chain::Ethereum, addr(13), addr(1), addr(2), 18, 18, U256::from(1000000u64), U256::from(1080000u64)));

    let mut solver = Solver::new(vec![p1, p2, p3, p4], Chain::Ethereum).unwrap();
    let prices = solver.newton_raphson(addr(1), SolverConfig::default(), None).await.unwrap();

    println!("[legacy] Optimal prices: {:?}", prices);
    let instructions = solver.extract_arbitrage(&prices);
    println!("[legacy] Trade instructions: {:#?}", instructions);
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt::init();

    let chain = std::env::var("CHAIN")
        .ok()
        .map(|s| match s.to_lowercase().as_str() {
            "arbitrum" => Chain::Arbitrum,
            "optimism" => Chain::Optimism,
            "base" => Chain::Base,
            "polygon" => Chain::Polygon,
            _ => Chain::Ethereum,
        })
        .unwrap_or(Chain::Ethereum);

    let config = constants::get_config(chain);

    // Load Balanced Transport with multiple endpoints
    let transport = LoadBalancedTransport::builder(
        config.default_rpc_endpoints
            .iter()
            .map(|&url| (Url::parse(url).unwrap(), Weight(100)))
            .collect(),
    )
    .build();
    
    // Create RPC client
    let client = RpcClient::new(transport, true);
    
    // Create provider
    let provider = alloy::providers::ProviderBuilder::new().connect_client(client);

    let subgraph_url = std::env::var("SUBGRAPH_URL").unwrap_or_else(|_| {
        config.uniswap_v2_subgraph_id
            .map(|id| constants::build_subgraph_url(id, "1002e50af6d7c36e73dd4025908b89b7"))
            .unwrap_or_else(|| constants::UNISWAP_V2_SUBGRAPH_URL.to_string())
    });

    let v3_subgraph_url = std::env::var("V3_SUBGRAPH_URL").unwrap_or_else(|_| {
        config.uniswap_v3_subgraph_id
            .map(|id| constants::build_subgraph_url(id, "1002e50af6d7c36e73dd4025908b89b7"))
            .unwrap_or_else(|| constants::UNISWAP_V3_SUBGRAPH_URL.to_string())
    });
    
    let weth_address = config.weth;
    
    let profit_token = std::env::var("PROFIT_TOKEN")
        .ok()
        .and_then(|s| s.parse::<Address>().ok())
        .unwrap_or(weth_address);

    let mut engine = Engine::new(provider);
    engine.add_discovery(AnyDiscovery::UniswapV2(UniswapV2Discovery::new(&subgraph_url)));
    engine.add_discovery(AnyDiscovery::UniswapV3(UniswapV3Discovery::new(&v3_subgraph_url)));
    engine.add_discovery(AnyDiscovery::Sky(arlanda::SkyDiscovery::new(chain)));

    match engine.find_best_route(chain, profit_token).await {
        Ok(report) => {
            println!("Engine route found. cycles={} estimated_profit={}", report.instructions.len(), report.estimated_net_profit);
            for (i, cycle) in report.instructions.iter().enumerate() {
                println!("Cycle {}: steps={}", i, cycle.len());
                for step in cycle {
                    println!("  - {:?} ({} -> {}) amount_in={} amount_out={}", step.pool_id, step.token_in, step.token_out, step.amount_in, step.amount_out);
                }
            }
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
