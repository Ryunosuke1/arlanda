use alloy::primitives::{Address, U256};
use alloy::providers::{Provider, ProviderBuilder};
use alloy::sol;
use arlanda::constants;
use arlanda::discovery::PoolDiscovery;
use arlanda::discovery::onchain_v3::UniswapV3FactoryDiscovery;
use arlanda::engine::Chain;
use arlanda::pool::AnyPool;
use arlanda::registry::DexFamily;
use std::collections::HashSet;

sol! {
    #[sol(rpc)]
    interface ISonicQuoterV2 {
        function factory() external view returns (address);
    }

    #[sol(rpc)]
    interface IERC20Decimals {
        function decimals() external view returns (uint8);
    }
}

#[test]
fn sonic_config_registers_verified_v3_dex_and_uses_thin_chain_tvl_floor() {
    let config = constants::get_config(Chain::Sonic);
    assert_eq!(config.chain, Chain::Sonic);
    assert_ne!(config.weth, Address::ZERO);
    assert_ne!(config.usdc, Address::ZERO);
    assert_ne!(config.weth, config.usdc);
    assert_eq!(config.dexes.len(), 1);
    assert_eq!(constants::default_min_tvl_usd(Chain::Sonic), 1);
    assert_eq!(config.default_rpc_endpoints[0], "https://sonic-rpc.publicnode.com");

    let dex = config.dexes[0];
    assert_eq!(dex.name, "uniswap_v3");
    assert_eq!(dex.family, DexFamily::UniswapV3);
    assert_eq!(dex.factory, Some(constants::SONIC_UNISWAP_V3_FACTORY));
    assert_eq!(dex.quoter, Some(constants::SONIC_UNISWAP_V3_QUOTER_V2));
    assert_eq!(dex.from_block, 1_693_557);
    assert!(dex.subgraph_id.is_empty());
    assert!(config.dexes.iter().all(|entry| !entry.name.is_empty()));
    let names: HashSet<_> = config.dexes.iter().map(|entry| entry.name).collect();
    assert_eq!(names.len(), config.dexes.len());

    let discoveries = arlanda::registry::build_discoveries(config.dexes, "", Chain::Sonic);
    assert_eq!(discoveries.len(), 1);
    assert!(matches!(
        discoveries.first(),
        Some(arlanda::discovery::AnyDiscovery::UniswapV3Factory(_))
    ));
}

#[tokio::test]
#[ignore = "requires live Sonic RPC; only read-only chain calls are made"]
async fn sonic_uniswap_v3_live_smoke_test() {
    let config = constants::get_config(Chain::Sonic);
    let dex = config.dexes.iter().find(|dex| dex.name == "uniswap_v3").unwrap();
    let factory = dex.factory.expect("Sonic V3 factory configured");
    let quoter = dex.quoter.expect("Sonic V3 QuoterV2 configured");
    let rpc_url =
        std::env::var("SONIC_RPC_URL").unwrap_or_else(|_| config.default_rpc_endpoints[0].to_owned());
    let provider = ProviderBuilder::new().connect_http(rpc_url.parse().expect("valid Sonic RPC URL"));

    assert_eq!(provider.get_chain_id().await.unwrap(), 146);
    for contract in [factory, quoter] {
        assert!(
            !provider.get_code_at(contract).await.unwrap().is_empty(),
            "contract has no bytecode: {contract}"
        );
    }

    let quoter_factory = ISonicQuoterV2::new(quoter, &provider)
        .factory()
        .call()
        .await
        .expect("QuoterV2.factory() call succeeds");
    assert_eq!(quoter_factory, factory);

    let ws_decimals = IERC20Decimals::new(config.weth, &provider)
        .decimals()
        .call()
        .await
        .expect("wS decimals() call succeeds");
    let usdc_decimals = IERC20Decimals::new(config.usdc, &provider)
        .decimals()
        .call()
        .await
        .expect("native USDC decimals() call succeeds");
    assert_eq!(ws_decimals, 18);
    assert_eq!(usdc_decimals, 6);

    // The verified first PoolCreated block contains the wS/USDC pool. Scan only
    // that bounded block range rather than the factory's entire deployment history.
    let discovery = UniswapV3FactoryDiscovery::new(factory, quoter, dex.from_block)
        .with_block_range(dex.from_block, dex.from_block);
    let discovered = discovery
        .discover(&provider, Chain::Sonic)
        .await
        .expect("bounded PoolCreated discovery succeeds");
    assert!(!discovered.is_empty(), "bounded discovery returned no pools");

    let mut pool = discovered
        .into_iter()
        .find(|pool| pool.supports_pair(config.weth, config.usdc))
        .expect("bounded discovery includes a wS/USDC pool");
    pool.refresh(&provider).await.expect("pool state refresh succeeds");
    let (pool_address, liquidity) = match &pool {
        AnyPool::UniswapV3(pool) => (pool.id, pool.liquidity),
        _ => unreachable!("V3 factory discovery returns UniswapV3 pools"),
    };
    assert_ne!(pool_address, Address::ZERO);
    assert!(liquidity > 0, "wS/USDC pool has no active liquidity");

    let amount_in = U256::from(100_000_000_000_000_000u128); // 0.1 wS
    let ws_to_usdc = pool
        .eth_call_quote(&provider, config.weth, config.usdc, amount_in)
        .await
        .expect("wS-to-USDC QuoterV2 quote succeeds");
    assert!(ws_to_usdc.amount_out > U256::ZERO);
    let usdc_to_ws = pool
        .eth_call_quote(&provider, config.usdc, config.weth, U256::from(1_000_000u64))
        .await
        .expect("USDC-to-wS QuoterV2 quote succeeds");
    assert!(usdc_to_ws.amount_out > U256::ZERO);

    let round_trip = pool
        .eth_call_quote(&provider, config.usdc, config.weth, ws_to_usdc.amount_out)
        .await
        .expect("round-trip QuoterV2 quote succeeds");
    assert!(round_trip.amount_out > U256::ZERO);
    assert!(round_trip.amount_out <= amount_in, "round trip unexpectedly returned a profit");
    let loss_bps =
        amount_in.saturating_sub(round_trip.amount_out) * U256::from(10_000u64) / amount_in;
    let max_loss_bps = 2 * pool.metadata().fee_ppm as u64 * 10_000 / 1_000_000 + 40;
    assert!(
        loss_bps <= U256::from(max_loss_bps),
        "round-trip loss {loss_bps} bps exceeds fee/rounding allowance {max_loss_bps} bps"
    );
}
