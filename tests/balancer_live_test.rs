use alloy::primitives::{Address, TxKind, U256};
use alloy::providers::{Provider, ProviderBuilder};
use alloy::rpc::types::{TransactionInput, TransactionRequest};
use alloy::sol;
use alloy::sol_types::{SolCall, SolError};
use arlanda::constants::{BALANCER_VAULT_ADDRESS, get_config};
use arlanda::discovery::balancer::BalancerDiscovery;
use arlanda::pool::AnyPool;
use arlanda::{Chain, Pool};
use serde_json::Value;

sol! {
    interface IBalancerQuery {
        enum SwapKind { GIVEN_IN, GIVEN_OUT }

        struct BatchSwapStep {
            bytes32 poolId;
            uint256 assetInIndex;
            uint256 assetOutIndex;
            uint256 amount;
            bytes userData;
        }

        struct SingleSwap {
            bytes32 poolId;
            SwapKind kind;
            address assetIn;
            address assetOut;
            uint256 amount;
            bytes userData;
        }

        struct FundManagement {
            address sender;
            bool fromInternalBalance;
            address recipient;
            bool toInternalBalance;
        }

        function queryBatchSwap(
            SwapKind kind,
            BatchSwapStep[] swaps,
            address[] assets,
            FundManagement funds
        ) external returns (int256[] assetDeltas);

        function swap(
            SingleSwap singleSwap,
            FundManagement funds,
            uint256 limit,
            uint256 deadline
        ) external returns (uint256 amountCalculated);

        error QueryBatchSwapResult(int256[] assetDeltas);
    }
}

fn find_error_data(value: &Value) -> Option<&str> {
    match value {
        Value::Object(object) => object
            .get("data")
            .and_then(|data| data.as_str().or_else(|| find_error_data(data)))
            .or_else(|| object.values().find_map(find_error_data)),
        Value::Array(values) => values.iter().find_map(find_error_data),
        Value::String(value) if value.starts_with("0x") && value.len() > 10 => Some(value),
        _ => None,
    }
}

async fn query_batch_swap(
    rpc_url: &str,
    pool_id: alloy::primitives::B256,
    token_in: Address,
    token_out: Address,
    amount_in: U256,
) -> U256 {
    let call = IBalancerQuery::queryBatchSwapCall {
        kind: IBalancerQuery::SwapKind::GIVEN_IN,
        swaps: vec![IBalancerQuery::BatchSwapStep {
            poolId: pool_id,
            assetInIndex: U256::ZERO,
            assetOutIndex: U256::from(1),
            amount: amount_in,
            userData: Default::default(),
        }]
        .into(),
        assets: vec![token_in, token_out].into(),
        funds: IBalancerQuery::FundManagement {
            sender: Address::ZERO,
            fromInternalBalance: false,
            recipient: Address::ZERO,
            toInternalBalance: false,
        },
    };
    let response: Value = reqwest::Client::new()
        .post(rpc_url)
        .json(&serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "eth_call",
            "params": [{
                "to": format!("{BALANCER_VAULT_ADDRESS:?}"),
                "data": format!("0x{}", alloy::hex::encode(call.abi_encode())),
            }, "latest"]
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    let revert_data = find_error_data(&response["error"])
        .expect("queryBatchSwap should return its result in revert data");
    let bytes = alloy::hex::decode(revert_data.trim_start_matches("0x")).unwrap();
    let deltas = IBalancerQuery::QueryBatchSwapResult::abi_decode(&bytes)
        .expect("decode queryBatchSwap revert result")
        .assetDeltas;
    assert!(deltas[1].is_negative());
    (-deltas[1]).into_raw()
}

async fn assert_live_discovery_and_quotes(chain: Chain, rpc_env: &str, from_block_env: &str) {
    let rpc_url = std::env::var(rpc_env).expect("RPC environment variable is required");
    let from_block = std::env::var(from_block_env)
        .expect("bounded start block environment variable is required")
        .parse::<u64>()
        .expect("start block must be a decimal u64");
    let url = rpc_url.parse().expect("RPC URL should be valid");
    let provider = ProviderBuilder::new().connect_http(url);
    assert!(
        !provider
            .get_code_at(BALANCER_VAULT_ADDRESS)
            .await
            .unwrap()
            .is_empty(),
        "Balancer Vault must have deployed bytecode"
    );
    let config = get_config(chain);
    for token in [config.weth, config.usdc] {
        assert!(
            !provider.get_code_at(token).await.unwrap().is_empty(),
            "configured flagship token must have deployed bytecode"
        );
    }

    let pools = BalancerDiscovery::new()
        .discover_from_block(&provider, chain, from_block)
        .await
        .unwrap();
    let flagship = pools.iter().find_map(|pool| match pool {
        AnyPool::Balancer(pool)
            if pool.supports_pair(config.weth, config.usdc)
                && !pool.reserve0.is_zero()
                && !pool.reserve1.is_zero() =>
        {
            Some(pool)
        }
        _ => None,
    });
    let pool = flagship.expect("discovery should include a liquid WETH/USDC pool");
    assert!(
        !provider
            .get_code_at(pool.pool_address)
            .await
            .unwrap()
            .is_empty(),
        "discovered pool must have deployed bytecode"
    );

    for (token_in, token_out) in [(config.weth, config.usdc), (config.usdc, config.weth)] {
        let reserve_in = if token_in == pool.tokens[0] {
            pool.reserve0
        } else {
            pool.reserve1
        };
        let amount_in = reserve_in / U256::from(10_000u32);
        assert!(!amount_in.is_zero());
        let local = pool.quote_swap(token_in, token_out, amount_in).unwrap();
        let vault_quote =
            query_batch_swap(&rpc_url, pool.pool_id, token_in, token_out, amount_in).await;
        let difference = if local.amount_out > vault_quote {
            local.amount_out - vault_quote
        } else {
            vault_quote - local.amount_out
        };
        assert!(
            difference * U256::from(10_000u32) / vault_quote <= U256::from(100u32),
            "local quote must be within 1% of Vault queryBatchSwap"
        );

        let round_trip = pool
            .quote_swap(token_out, token_in, local.amount_out)
            .unwrap()
            .amount_out;
        assert!(round_trip <= amount_in);
        let loss_ppm = (amount_in - round_trip) * U256::from(1_000_000u32) / amount_in;
        let allowed_loss_ppm = U256::from(pool.fee_ppm.saturating_mul(2) + 10_000);
        assert!(
            loss_ppm <= allowed_loss_ppm,
            "round-trip loss exceeds two fees plus 1%"
        );
    }
}

#[tokio::test]
#[ignore = "requires BALANCER_ARBITRUM_RPC_URL and BALANCER_ARBITRUM_FROM_BLOCK"]
async fn arbitrum_balancer_discovery_and_quotes() {
    assert_live_discovery_and_quotes(
        Chain::Arbitrum,
        "BALANCER_ARBITRUM_RPC_URL",
        "BALANCER_ARBITRUM_FROM_BLOCK",
    )
    .await;
}

#[tokio::test]
#[ignore = "requires BALANCER_POLYGON_RPC_URL and BALANCER_POLYGON_FROM_BLOCK"]
async fn polygon_balancer_discovery_and_quotes() {
    assert_live_discovery_and_quotes(
        Chain::Polygon,
        "BALANCER_POLYGON_RPC_URL",
        "BALANCER_POLYGON_FROM_BLOCK",
    )
    .await;
}

#[tokio::test]
#[ignore = "requires BALANCER_AVALANCHE_RPC_URL and BALANCER_AVALANCHE_FROM_BLOCK"]
async fn avalanche_balancer_discovery_and_quotes() {
    assert_live_discovery_and_quotes(
        Chain::Avalanche,
        "BALANCER_AVALANCHE_RPC_URL",
        "BALANCER_AVALANCHE_FROM_BLOCK",
    )
    .await;
}

#[tokio::test]
#[ignore = "requires a Balancer-enabled fork, a funded/approved BALANCER_SWAP_SENDER, and RPC/start-block env"]
async fn forked_balancer_swap_eth_call_matches_local_quote() {
    let rpc_url = std::env::var("BALANCER_FORK_RPC_URL").expect("fork RPC URL is required");
    let from_block = std::env::var("BALANCER_ARBITRUM_FROM_BLOCK")
        .expect("bounded start block is required")
        .parse::<u64>()
        .expect("start block must be a decimal u64");
    let sender = std::env::var("BALANCER_SWAP_SENDER")
        .expect("funded and Vault-approved sender is required")
        .parse::<Address>()
        .expect("sender must be an address");
    let amount_in = std::env::var("BALANCER_SWAP_AMOUNT_IN")
        .expect("input amount in token base units is required")
        .parse::<U256>()
        .expect("input amount must be a decimal U256");
    let provider = ProviderBuilder::new().connect_http(rpc_url.parse().unwrap());
    let pools = BalancerDiscovery::new()
        .discover_from_block(&provider, Chain::Arbitrum, from_block)
        .await
        .unwrap();
    let config = get_config(Chain::Arbitrum);
    let pool = pools
        .iter()
        .find_map(|pool| match pool {
            AnyPool::Balancer(pool) if pool.supports_pair(config.weth, config.usdc) => Some(pool),
            _ => None,
        })
        .expect("discovery should include a WETH/USDC pool");
    let local_quote = pool
        .quote_swap(config.weth, config.usdc, amount_in)
        .unwrap()
        .amount_out;
    let block = provider
        .get_block_by_number(alloy::eips::BlockNumberOrTag::Latest)
        .await
        .unwrap()
        .expect("latest block should exist");
    let call = IBalancerQuery::swapCall {
        singleSwap: IBalancerQuery::SingleSwap {
            poolId: pool.pool_id,
            kind: IBalancerQuery::SwapKind::GIVEN_IN,
            assetIn: config.weth,
            assetOut: config.usdc,
            amount: amount_in,
            userData: Default::default(),
        },
        funds: IBalancerQuery::FundManagement {
            sender,
            fromInternalBalance: false,
            recipient: sender,
            toInternalBalance: false,
        },
        limit: U256::from(1),
        deadline: U256::from(block.header.timestamp + 3600),
    };
    let transaction = TransactionRequest {
        from: Some(sender),
        to: Some(TxKind::Call(BALANCER_VAULT_ADDRESS)),
        input: TransactionInput::new(call.abi_encode().into()),
        ..Default::default()
    };
    let result = provider.call(transaction).await.unwrap();
    let fork_quote = IBalancerQuery::swapCall::abi_decode_returns(&result).unwrap();
    let difference = if local_quote > fork_quote {
        local_quote - fork_quote
    } else {
        fork_quote - local_quote
    };
    assert!(
        difference * U256::from(10_000u32) / fork_quote <= U256::from(100u32),
        "forked Vault swap eth_call must be within 1% of the local quote"
    );
}
