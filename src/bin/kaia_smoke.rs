//! Live smoke test for Kaia on-chain discovery. Run:
//!   cargo run --bin kaia_smoke
//! V2 = full factory enumeration (DragonSwap, ~232 pairs).
//! V3 = PoolCreated scan over a recent window (env V3_FROM, default head-2M)
//!      to keep the smoke test quick; production scans from the deploy block.

use alloy::providers::{Provider, ProviderBuilder};
use arlanda::Chain;
use arlanda::discovery::PoolDiscovery;
use arlanda::discovery::onchain_v2::UniswapV2FactoryDiscovery;
use arlanda::discovery::onchain_v3::UniswapV3FactoryDiscovery;
use arlanda::constants::{DRAGONSWAP_V2_FACTORY, DRAGONSWAP_V3_FACTORY, DRAGONSWAP_V3_QUOTER_V2};

#[tokio::main]
async fn main() {
    let _ = tracing_subscriber::fmt::try_init();
    let url = std::env::var("KAIA_RPC").unwrap_or_else(|_| "https://public-en.node.kaia.io".to_string());
    let provider = ProviderBuilder::new().connect_http(url.parse().unwrap());

    let head = provider.get_block_number().await.unwrap();
    println!("Kaia head block: {}", head);

    // --- Generic V2 factory probe (any chain) — set V2_FACTORY ---
    if let Ok(fac) = std::env::var("V2_FACTORY") {
        let f: alloy::primitives::Address = fac.parse().unwrap();
        let ps = UniswapV2FactoryDiscovery::new(f).discover(&provider, Chain::Kaia).await.expect("v2 discover");
        println!("V2 factory {:?}: discovered {} pools", f, ps.len());
        for p in ps.iter().take(4) { let m = p.metadata(); println!("  {:?} {:?}/{:?} dec {}/{}", m.id, m.tokens[0], m.tokens[1], m.token0_decimals, m.token1_decimals); }
        return;
    }

    // --- Equilibre (Solidly) probe (Kava) — runs first; DragonSwap probes below
    //     assume Kaia addresses and would fail on other chains. ---
    if let Ok(fac) = std::env::var("EQUILIBRE_FACTORY") {
        use arlanda::discovery::onchain_solidly::SolidlySwapFactoryDiscovery;
        let f: alloy::primitives::Address = fac.parse().unwrap();
        match SolidlySwapFactoryDiscovery::new(f).discover(&provider, Chain::Kava).await {
            Ok(ps) => {
                let (mut vol, mut stb) = (0, 0);
                for p in &ps { match p { arlanda::pool::AnyPool::VelodromeV2Stable(_) => stb += 1, _ => vol += 1 } }
                println!("Equilibre: {} pools above dust ({} volatile, {} stable)", ps.len(), vol, stb);
                for p in ps.iter().take(4) {
                    let m = p.metadata();
                    println!("  EQ {:?} {:?}/{:?} fee {} dec {}/{}", m.id, m.tokens[0], m.tokens[1], m.fee_ppm, m.token0_decimals, m.token1_decimals);
                }
            }
            Err(e) => println!("Equilibre discovery FAILED: {}", e),
        }
        return;
    }

    // --- V2 ---
    let v2 = UniswapV2FactoryDiscovery::new(DRAGONSWAP_V2_FACTORY);
    let v2_pools = v2.discover(&provider, Chain::Kaia).await.expect("v2 discover");
    println!("DragonSwap V2: discovered {} pools", v2_pools.len());
    for p in v2_pools.iter().take(3) {
        let m = p.metadata();
        println!("  V2 {:?}  {:?}/{:?}  dec {}/{}", m.id, m.tokens[0], m.tokens[1], m.token0_decimals, m.token1_decimals);
    }

    // --- V3 (recent window for speed) ---
    let from = std::env::var("V3_FROM").ok().and_then(|s| s.parse().ok())
        .unwrap_or_else(|| head.saturating_sub(2_000_000));
    println!("V3 scan window: [{}, {}]", from, head);
    let v3 = UniswapV3FactoryDiscovery::new(DRAGONSWAP_V3_FACTORY, DRAGONSWAP_V3_QUOTER_V2, from);
    let v3_pools = v3.discover(&provider, Chain::Kaia).await.expect("v3 discover");
    println!("DragonSwap V3: discovered {} pools in window", v3_pools.len());
    for p in v3_pools.iter().take(3) {
        let m = p.metadata();
        println!("  V3 {:?}  {:?}/{:?}  fee {}  dec {}/{}", m.id, m.tokens[0], m.tokens[1], m.fee_ppm, m.token0_decimals, m.token1_decimals);
    }

    // --- KLAYswap ---
    use arlanda::discovery::klayswap::KlaySwapDiscovery;
    use arlanda::constants::KLAYSWAP_FACTORY;
    let ks = KlaySwapDiscovery::new(KLAYSWAP_FACTORY);
    match ks.discover(&provider, Chain::Kaia).await {
        Ok(ks_pools) => {
            println!("KLAYswap: discovered {} pools above dust", ks_pools.len());
            for p in ks_pools.iter().take(3) {
                let m = p.metadata();
                println!("  KS {:?}  {:?}/{:?}  fee {}  dec {}/{}", m.id, m.tokens[0], m.tokens[1], m.fee_ppm, m.token0_decimals, m.token1_decimals);
            }
            if let Some(p) = ks_pools.first() {
                let m = p.metadata();
                let amt = alloy::primitives::U256::from(10u128).pow(alloy::primitives::U256::from(m.token0_decimals as u32));
                match p.eth_call_quote(&provider, m.tokens[0], m.tokens[1], amt).await {
                    Ok(q) => println!("KLAYswap estimatePos quote: 1.0 t0 -> {} t1 (raw)", q.amount_out),
                    Err(e) => println!("KLAYswap quote FAILED: {}", e),
                }
            }
        }
        Err(e) => println!("KLAYswap discovery FAILED: {}", e),
    }

    // --- Validate DragonSwap QuoterV2 wiring: quote a small swap on a V3 pool ---
    if let Some(p) = v3_pools.first() {
        let m = p.metadata();
        let amt = alloy::primitives::U256::from(10u128).pow(alloy::primitives::U256::from(m.token0_decimals as u32));
        match p.eth_call_quote(&provider, m.tokens[0], m.tokens[1], amt).await {
            Ok(q) => println!("V3 quote via DragonSwap QuoterV2: 1.0 token0 -> {} token1 (raw)", q.amount_out),
            Err(e) => println!("V3 quote FAILED (quoter wiring?): {}", e),
        }
    }
    println!("OK");
}
