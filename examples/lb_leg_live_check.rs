//! Live (read-only) probe for Liquidity Book execution-leg wiring:
//! router<->factory cross-checks + flagship pair discovery + `getSwapOut`
//! both directions, per wired LB deployment. eth_call only, no transactions.
//! Usage: RPC_URL=<url> CHAIN=avalanche|arbitrum|bsc|mantle \
//!   cargo run --example lb_leg_live_check

use alloy::primitives::{Address, U256};
use alloy::providers::ProviderBuilder;
use alloy::sol;
use arlanda::constants;

sol! {
    #[sol(rpc)]
    interface ILBRouterProbe {
        function getFactory() external view returns (address);
        function getFactoryV2_1() external view returns (address);
        function getFactoryV2_2() external view returns (address);
        function getLegacyFactory() external view returns (address);
        struct Path { uint256[] pairBinSteps; uint8[] versions; address[] tokenPath; }
        function swapExactTokensForTokens(uint256 amountIn, uint256 amountOutMin, Path calldata path, address to, uint256 deadline) external returns (uint256);
    }
    #[sol(rpc)]
    interface ILBFactoryProbe {
        struct LBPairInformation { uint16 binStep; address LBPair; bool createdByOwner; bool ignoredForRouting; }
        function getAllLBPairs(address tokenX, address tokenY) external view returns (LBPairInformation[] memory);
        function getNumberOfLBPairs() external view returns (uint256);
        function getLBPairAtIndex(uint256 index) external view returns (address);
    }
    #[sol(rpc)]
    interface ILBPairProbe {
        function getTokenX() external view returns (address);
        function getTokenY() external view returns (address);
        function getFactory() external view returns (address);
        function getBinStep() external view returns (uint16);
        function getActiveId() external view returns (uint24);
        function getReserves() external view returns (uint128, uint128);
        function getSwapOut(uint128 amountIn, bool swapForY) external view returns (uint128, uint128, uint128);
    }
    #[sol(rpc)]
    interface IERC20Probe {
        function decimals() external view returns (uint8);
        function symbol() external view returns (string);
    }
}

#[tokio::main]
async fn main() {
    let rpc = std::env::var("RPC_URL").expect("RPC_URL env");
    let chain = std::env::var("CHAIN").unwrap_or_else(|_| "avalanche".into());
    let provider = ProviderBuilder::new().connect_http(rpc.parse().expect("RPC_URL parse"));

    // (label, factory, router, wrapped-native, usdc)
    let deployments: Vec<(&str, Address, Address, Address, Address)> = match chain.as_str() {
        "avalanche" => vec![
            ("LFJ V2.2", constants::LFJ_LB_V22_FACTORY, constants::LFJ_LB_V22_ROUTER, constants::AVAX_WAVAX, constants::AVAX_USDC),
            ("LFJ V2.1", constants::LFJ_LB_V21_FACTORY, constants::LFJ_LB_V21_ROUTER, constants::AVAX_WAVAX, constants::AVAX_USDC),
        ],
        "arbitrum" => vec![
            ("LFJ V2.2", constants::LFJ_LB_V22_FACTORY, constants::LFJ_LB_V22_ROUTER, constants::ARBITRUM_CONFIG.weth, constants::ARBITRUM_CONFIG.usdc),
            ("LFJ V2.1", constants::LFJ_LB_V21_FACTORY, constants::LFJ_LB_V21_ROUTER, constants::ARBITRUM_CONFIG.weth, constants::ARBITRUM_CONFIG.usdc),
        ],
        "bsc" => vec![
            ("LFJ V2.1", constants::LFJ_LB_V21_FACTORY, constants::LFJ_LB_V21_ROUTER, constants::BSC_WBNB, constants::BSC_USDC),
        ],
        "mantle" => vec![
            ("Merchant Moe", constants::MERCHANT_MOE_LB_FACTORY, constants::MERCHANT_MOE_LB_ROUTER, constants::MANTLE_WMNT, constants::MANTLE_USDC),
        ],
        other => panic!("unknown CHAIN {other}"),
    };

    for (label, factory, router, wrapped, usdc) in deployments {
        println!("== {chain} {label}: factory={factory:?} router={router:?}");
        let r = ILBRouterProbe::new(router, &provider);
        println!("   router.getFactory()      = {:?}", r.getFactory().call().await.map(|a| format!("{a:?}")));
        println!("   router.getFactoryV2_1()  = {:?}", r.getFactoryV2_1().call().await.map(|a| format!("{a:?}")).map_err(|e| e.to_string()));
        println!("   router.getFactoryV2_2()  = {:?}", r.getFactoryV2_2().call().await.map(|a| format!("{a:?}")).map_err(|e| e.to_string()));
        println!("   router.getLegacyFactory()= {:?}", r.getLegacyFactory().call().await.map(|a| format!("{a:?}")).map_err(|e| e.to_string()));
        let f = ILBFactoryProbe::new(factory, &provider);
        println!("   factory.getNumberOfLBPairs() = {:?}", f.getNumberOfLBPairs().call().await);
        if std::env::var("LB_SCAN").is_ok() {
            // Find live pairs (both reserves > 0) by factory index scan.
            let count = f.getNumberOfLBPairs().call().await.unwrap_or(U256::ZERO);
            let n = count.to::<u64>().min(400);
            let mut live = 0;
            for i in 0..n {
                let Ok(pair) = f.getLBPairAtIndex(U256::from(i)).call().await else { continue };
                let p = ILBPairProbe::new(pair, &provider);
                let Ok(res) = p.getReserves().call().await else { continue };
                if res._0 > 0 && res._1 > 0 {
                    live += 1;
                    if live <= 20 {
                        println!("   live[{i}] pair={pair:?} binStep={:?} tokenX={:?} tokenY={:?} reserves=({},{})",
                            p.getBinStep().call().await, p.getTokenX().call().await,
                            p.getTokenY().call().await, res._0, res._1);
                    }
                }
            }
            println!("   scan: {live} live of {n} scanned");
            continue;
        }
        let pairs = f.getAllLBPairs(wrapped, usdc).call().await.expect("getAllLBPairs");
        // Version-enum probe: eth_call (simulation only, amountIn=1, no
        // balance/allowance) — the revert point distinguishes which
        // Version value routes to this factory: wrong version reverts in
        // pair lookup (zero/other factory), right version gets as far as
        // the transferFrom of tokenPath[0].
        if let Some(first) = pairs.first() {
            for v in [2u8, 3u8] {
                let path = ILBRouterProbe::Path {
                    pairBinSteps: vec![U256::from(first.binStep)],
                    versions: vec![v],
                    tokenPath: vec![wrapped, usdc],
                };
                let res = r.swapExactTokensForTokens(U256::from(1u64), U256::ZERO, path, router, U256::from(4_000_000_000u64)).call().await;
                println!("   swapExactTokensForTokens eth_call version={v} binStep={} -> {:?}", first.binStep,
                    res.map(|o| o.to_string()).map_err(|e| e.to_string()));
            }
        }
        println!("   getAllLBPairs(wrapped,usdc): {} pair(s)", pairs.len());
        for info in &pairs {
            let p = ILBPairProbe::new(info.LBPair, &provider);
            let (tx, ty) = (p.getTokenX().call().await, p.getTokenY().call().await);
            let reserves = p.getReserves().call().await.map(|r| (r._0, r._1));
            println!(
                "   pair={:?} binStep={} ignored={} tokenX={:?} tokenY={:?} pairFactory={:?} activeId={:?} reserves={:?}",
                info.LBPair, info.binStep, info.ignoredForRouting, tx, ty,
                p.getFactory().call().await, p.getActiveId().call().await, reserves,
            );
            if let (Ok(tx), Ok(ty)) = (tx, ty) {
                for (tok, name) in [(tx, "X"), (ty, "Y")] {
                    let t = IERC20Probe::new(tok, &provider);
                    println!("     token{name} {tok:?} symbol={:?} decimals={:?}",
                        t.symbol().call().await, t.decimals().call().await);
                }
                // getSwapOut both directions at 1 whole tokenX / tokenY (approx via decimals).
                let dec_x = IERC20Probe::new(tx, &provider).decimals().call().await.unwrap_or(18);
                let dec_y = IERC20Probe::new(ty, &provider).decimals().call().await.unwrap_or(18);
                let amt_x: u128 = 10u128.pow(dec_x as u32);
                let amt_y: u128 = 10u128.pow(dec_y as u32) * 100;
                println!("     getSwapOut(1 X, swapForY=true)  = {:?}", p.getSwapOut(amt_x, true).call().await.map(|r| (r._0, r._1, r._2)));
                println!("     getSwapOut(100 Y, swapForY=false)= {:?}", p.getSwapOut(amt_y, false).call().await.map(|r| (r._0, r._1, r._2)));
                let _ = U256::ZERO;
            }
        }
    }
}
