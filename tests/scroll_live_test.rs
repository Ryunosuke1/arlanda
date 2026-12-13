use alloy::primitives::{Address, Bytes, U256};
use alloy::providers::{Provider, ProviderBuilder};
use alloy::rpc::types::{TransactionInput, TransactionRequest};
use alloy::sol;
use alloy::sol_types::SolCall;
use alloy::transports::TransportResult;
use arlanda::{Chain, constants};

sol! {
    struct QuoteExactInputSingleParams {
        address tokenIn;
        address tokenOut;
        uint256 amountIn;
        uint24 fee;
        uint160 sqrtPriceLimitX96;
    }

    interface IScrollV3Factory {
        function getPool(address tokenA, address tokenB, uint24 fee) external view returns (address pool);
    }

    interface IScrollV3Pool {
        function liquidity() external view returns (uint128);
    }

    interface IScrollQuoterV2 {
        function quoteExactInputSingle(QuoteExactInputSingleParams calldata params)
            external
            returns (
                uint256 amountOut,
                uint160 sqrtPriceX96After,
                uint32 initializedTicksCrossed,
                uint256 gasEstimate
            );
    }

    interface IScrollTokenMetadata {
        function decimals() external view returns (uint8);
    }
}

fn scroll_provider() -> impl Provider + Clone {
    let rpc_url = std::env::var("SCROLL_RPC_URL")
        .expect("set SCROLL_RPC_URL to run ignored Scroll mainnet tests");
    ProviderBuilder::new().connect_http(rpc_url.parse().expect("invalid SCROLL_RPC_URL"))
}

async fn eth_call<P: Provider>(
    provider: &P,
    to: Address,
    input: Vec<u8>,
) -> TransportResult<Bytes> {
    provider
        .call(TransactionRequest {
            to: Some(alloy::primitives::TxKind::Call(to)),
            input: TransactionInput::new(input.into()),
            ..Default::default()
        })
        .await
}

async fn quote_exact_input<P: Provider>(
    provider: &P,
    quoter: Address,
    fee: u32,
    token_in: Address,
    token_out: Address,
    amount_in: U256,
) -> U256 {
    let result = eth_call(
        provider,
        quoter,
        IScrollQuoterV2::quoteExactInputSingleCall {
            params: QuoteExactInputSingleParams {
                tokenIn: token_in,
                tokenOut: token_out,
                amountIn: amount_in,
                fee: alloy::primitives::Uint::<24, 1>::from(fee as u64),
                sqrtPriceLimitX96: alloy::primitives::Uint::ZERO,
            },
        }
        .abi_encode(),
    )
    .await
    .unwrap();
    IScrollQuoterV2::quoteExactInputSingleCall::abi_decode_returns(&result)
        .unwrap()
        .amountOut
}

#[tokio::test]
#[ignore = "requires SCROLL_RPC_URL and live Scroll mainnet"]
async fn scroll_v3_contracts_and_token_metadata_exist() {
    let provider = scroll_provider();
    assert_eq!(
        provider.get_chain_id().await.unwrap(),
        Chain::Scroll.chain_id()
    );
    let config = constants::get_config(Chain::Scroll);
    let factory = config.uniswap_v3_factory.unwrap();
    let quoter = config.uniswap_v3_quoter.unwrap();

    for address in [config.weth, config.usdc, factory, quoter] {
        assert!(
            !provider.get_code_at(address).await.unwrap().is_empty(),
            "expected deployed bytecode at {address}"
        );
    }

    let weth_decimals = eth_call(
        &provider,
        config.weth,
        IScrollTokenMetadata::decimalsCall {}.abi_encode(),
    )
    .await
    .unwrap();
    let usdc_decimals = eth_call(
        &provider,
        config.usdc,
        IScrollTokenMetadata::decimalsCall {}.abi_encode(),
    )
    .await
    .unwrap();
    assert_eq!(
        IScrollTokenMetadata::decimalsCall::abi_decode_returns(&weth_decimals).unwrap(),
        18
    );
    assert_eq!(
        IScrollTokenMetadata::decimalsCall::abi_decode_returns(&usdc_decimals).unwrap(),
        6
    );
}

#[tokio::test]
#[ignore = "requires SCROLL_RPC_URL and live Scroll mainnet"]
async fn scroll_v3_bounded_pair_discovery_and_quote_round_trip() {
    let provider = scroll_provider();
    let config = constants::get_config(Chain::Scroll);
    let factory = config.uniswap_v3_factory.unwrap();
    let quoter = config.uniswap_v3_quoter.unwrap();
    let fee_tiers = [100u32, 500, 3000, 10000];
    let mut active_pools = Vec::new();

    for fee in fee_tiers {
        let result = eth_call(
            &provider,
            factory,
            IScrollV3Factory::getPoolCall {
                tokenA: config.weth,
                tokenB: config.usdc,
                fee: alloy::primitives::Uint::<24, 1>::from(fee as u64),
            }
            .abi_encode(),
        )
        .await
        .unwrap();
        let pool = IScrollV3Factory::getPoolCall::abi_decode_returns(&result).unwrap();
        if pool == Address::ZERO {
            continue;
        }

        let liquidity = eth_call(
            &provider,
            pool,
            IScrollV3Pool::liquidityCall {}.abi_encode(),
        )
        .await
        .unwrap();
        let liquidity = IScrollV3Pool::liquidityCall::abi_decode_returns(&liquidity).unwrap();
        if liquidity != 0 {
            active_pools.push((fee, pool, liquidity));
        }
    }

    assert!(
        !active_pools.is_empty(),
        "bounded discovery found no active WETH/USDC.e Uniswap V3 pools"
    );

    let (fee, _, _) = active_pools
        .iter()
        .max_by_key(|(_, _, liquidity)| liquidity)
        .copied()
        .unwrap();
    let amount_in = U256::from(100_000_000_000_000u64);
    let usdc_out =
        quote_exact_input(&provider, quoter, fee, config.weth, config.usdc, amount_in).await;
    assert!(
        usdc_out > U256::ZERO,
        "WETH -> USDC.e quote should be non-zero"
    );
    let weth_back =
        quote_exact_input(&provider, quoter, fee, config.usdc, config.weth, usdc_out).await;
    assert!(
        weth_back > U256::ZERO,
        "USDC.e -> WETH quote should be non-zero"
    );
    assert!(weth_back < amount_in, "round trip should include swap fees");
    let round_trip_loss_ppm = (amount_in - weth_back) * U256::from(1_000_000u64) / amount_in;
    let max_round_trip_loss_ppm = fee * 2 + 5_000;
    assert!(
        round_trip_loss_ppm <= U256::from(max_round_trip_loss_ppm),
        "round-trip loss {round_trip_loss_ppm} ppm exceeded the {max_round_trip_loss_ppm} ppm fee-plus-impact bound for tier {fee}"
    );
}
