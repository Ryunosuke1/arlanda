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
    interface IScrollQuoterV2 {
        function factory() external view returns (address);
    }

    #[sol(rpc)]
    interface IERC20Decimals {
        function decimals() external view returns (uint8);
    }
}

#[test]
fn scroll_config_registers_verified_v3_dex_and_uses_thin_chain_tvl_floor() {
    let config = constants::get_config(Chain::Scroll);
    assert_eq!(config.chain, Chain::Scroll);
    assert_ne!(config.weth, Address::ZERO);
    // usdc slot holds bridged USDC.e (no native Circle USDC on Scroll).
    assert_eq!(config.usdc, constants::SCROLL_USDC_E);
    assert_eq!(config.dexes.len(), 1);
    assert_eq!(constants::default_min_tvl_usd(Chain::Scroll), 1);
    assert_eq!(config.default_rpc_endpoints[0], "https://scroll-rpc.publicnode.com");

    let dex = config.dexes[0];
    assert_eq!(dex.name, "uniswap_v3");
    assert_eq!(dex.family, DexFamily::UniswapV3);
    assert_eq!(dex.factory, Some(constants::SCROLL_UNISWAP_V3_FACTORY));
    assert_eq!(dex.quoter, Some(constants::SCROLL_UNISWAP_V3_QUOTER_V2));
    assert_eq!(dex.from_block, 1_326_628);
    assert_eq!(dex.block_page, 50_000);
    assert!(dex.subgraph_id.is_empty());
    let names: HashSet<_> = config.dexes.iter().map(|entry| entry.name).collect();
    assert_eq!(names.len(), config.dexes.len());

    let discoveries = arlanda::registry::build_discoveries(config.dexes, "", Chain::Scroll);
    assert_eq!(discoveries.len(), 1);
    assert!(matches!(
        discoveries.first(),
        Some(arlanda::discovery::AnyDiscovery::UniswapV3Factory(_))
    ));
}

#[tokio::test]
#[ignore = "requires live Scroll RPC; only read-only chain calls are made"]
async fn scroll_uniswap_v3_live_smoke_test() {
    let config = constants::get_config(Chain::Scroll);
    let dex = config.dexes.iter().find(|dex| dex.name == "uniswap_v3").unwrap();
    let factory = dex.factory.expect("Scroll V3 factory configured");
    let quoter = dex.quoter.expect("Scroll V3 QuoterV2 configured");
    let rpc_url =
        std::env::var("SCROLL_RPC_URL").unwrap_or_else(|_| config.default_rpc_endpoints[0].to_owned());
    let provider = ProviderBuilder::new().connect_http(rpc_url.parse().expect("valid Scroll RPC URL"));

    assert_eq!(provider.get_chain_id().await.unwrap(), 534352);
    for contract in [factory, quoter] {
        assert!(
            !provider.get_code_at(contract).await.unwrap().is_empty(),
            "contract has no bytecode: {contract}"
        );
    }

    let quoter_factory = IScrollQuoterV2::new(quoter, &provider)
        .factory()
        .call()
        .await
        .expect("QuoterV2.factory() call succeeds");
    assert_eq!(quoter_factory, factory);

    let weth_decimals = IERC20Decimals::new(config.weth, &provider)
        .decimals()
        .call()
        .await
        .expect("WETH decimals() call succeeds");
    let usdc_decimals = IERC20Decimals::new(config.usdc, &provider)
        .decimals()
        .call()
        .await
        .expect("USDC.e decimals() call succeeds");
    assert_eq!(weth_decimals, 18);
    assert_eq!(usdc_decimals, 6);

    // The first PoolCreated block holds a USDC.e pool. Scan only that
    // bounded block rather than the factory's entire history.
    let discovery = UniswapV3FactoryDiscovery::new(factory, quoter, dex.from_block)
        .with_block_range(dex.from_block, dex.from_block);
    let discovered = discovery
        .discover(&provider, Chain::Scroll)
        .await
        .expect("bounded PoolCreated discovery succeeds");
    assert!(!discovered.is_empty(), "bounded discovery returned no pools");

    let mut pool = discovered
        .into_iter()
        .find(|pool| pool.metadata().tokens.contains(&config.usdc))
        .expect("bounded discovery includes a USDC.e pool");
    pool.refresh(&provider).await.expect("pool state refresh succeeds");
    let (pool_address, liquidity) = match &pool {
        AnyPool::UniswapV3(pool) => (pool.id, pool.liquidity),
        _ => unreachable!("V3 factory discovery returns UniswapV3 pools"),
    };
    assert_ne!(pool_address, Address::ZERO);
    assert!(liquidity > 0, "USDC.e pool has no active liquidity");

    let tokens = pool.metadata().tokens;
    let (token_in, token_out) = if tokens[0] == config.usdc {
        (tokens[0], tokens[1])
    } else {
        (tokens[1], tokens[0])
    };
    let amount_in = U256::from(1_000_000u64); // 1 USDC.e
    let forward = pool
        .eth_call_quote(&provider, token_in, token_out, amount_in)
        .await
        .expect("forward QuoterV2 quote succeeds");
    assert!(forward.amount_out > U256::ZERO);
    let round_trip = pool
        .eth_call_quote(&provider, token_out, token_in, forward.amount_out)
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
