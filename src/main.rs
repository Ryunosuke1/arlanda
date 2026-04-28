use arlanda::{Enumerator, Solver};
use ethers::providers::{Provider, Http};
use ethers_core::types::{Address, U256};
use std::sync::Arc;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let rpc_url = std::env::var("RPC_URL").unwrap_or_else(|_| "http://localhost:8545".to_string());
    let provider = Arc::new(Provider::<Http>::try_from(rpc_url)?);

    println!("Starting Arlanda Phase 1b...");

    let enumerator = Enumerator::new(provider.clone());

    // Example: Discover first 5 pools from Uniswap V2 Factory on Ethereum
    let factory_address: Address = "0x5C69bEe701ef814a2B6a3EDD4B1652CB9cc5aA6f".parse()?;

    println!("Discovering pools from factory {:?}...", factory_address);
    // In a real scenario, this would call on-chain.
    // For Phase 1b demo, we might skip actual on-chain calls if no RPC is provided.
    if std::env::var("RPC_URL").is_err() {
        println!("RPC_URL not set, skipping live discovery.");
        return Ok(());
    }

    let pools = enumerator.discover_uniswap_v2_pools(factory_address, 0, 5).await?;
    println!("Discovered {} pools.", pools.len());

    let mut boxed_pools: Vec<Box<dyn arlanda::Pool>> = pools.into_iter()
        .map(|p| Box::new(p) as Box<dyn arlanda::Pool>)
        .collect();

    println!("Refreshing pool states...");
    enumerator.fetch_reserves_batch(&mut boxed_pools).await?;

    let arc_pools: Vec<Arc<dyn arlanda::Pool>> = boxed_pools.into_iter()
        .map(Arc::from)
        .collect();

    let solver = Solver::new(arc_pools);

    // WETH address on Ethereum
    let weth: Address = "0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2".parse()?;

    println!("Finding arbitrage cycles for WETH...");
    let cycles = solver.find_cycles(weth, 3);
    println!("Found {} potential cycles.", cycles.len());

    for path in cycles {
        match solver.simulate_path(&path, U256::from(10u128.pow(18))) {
            Ok(amount_out) => {
                if amount_out > U256::from(10u128.pow(18)) {
                    println!("PROFITABLE PATH FOUND: {:?}", path);
                    println!("Output: {}", amount_out);
                }
            }
            Err(e) => println!("Simulation failed for path: {}", e),
        }
    }

    Ok(())
}
