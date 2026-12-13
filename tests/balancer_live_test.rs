use alloy::primitives::{Address, TxKind, U256};
use alloy::providers::{Provider, ProviderBuilder};
use alloy::rpc::types::{TransactionInput, TransactionRequest};
use alloy::sol;
use alloy::sol_types::{SolCall, SolError};
use arlanda::constants::{BALANCER_V2_VAULT, get_config};
use arlanda::discovery::balancer::BalancerDiscovery;
use arlanda::pool::AnyPool;
use arlanda::pools::BalancerPool;
use arlanda::{Chain, Pool};
use serde_json::Value;

sol! {
    interface IBalancerVaultCalls {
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
        error QueryError(int256[] deltas);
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
    pool: &BalancerPool,
    token_in: Address,
    token_out: Address,
    amount_in: U256,
) -> U256 {
    let call = IBalancerVaultCalls::queryBatchSwapCall {
        kind: IBalancerVaultCalls::SwapKind::GIVEN_IN,
        swaps: vec![IBalancerVaultCalls::BatchSwapStep {
            poolId: pool.pool_id,
            assetInIndex: U256::ZERO,
            assetOutIndex: U256::from(1u8),
            amount: amount_in,
            userData: Default::default(),
        }]
        .into(),
        assets: vec![token_in, token_out].into(),
        funds: IBalancerVaultCalls::FundManagement {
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
                "to": format!("{BALANCER_V2_VAULT:?}"),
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
    let deltas = IBalancerVaultCalls::QueryError::abi_decode(&bytes)
        .expect("decode queryBatchSwap result")
        .deltas;
    assert!(deltas[1].is_negative());
    (-deltas[1]).into_raw()
}

async fn assert_live_discovery_and_quotes(chain: Chain, rpc_env: &str, from_block_env: &str) {
    let rpc_url = std::env::var(rpc_env).expect("RPC environment variable is required");
    let from_block = std::env::var(from_block_env)
        .expect("bounded start block environment variable is required")
        .parse::<u64>()
        .expect("start block must be a decimal u64");
    let provider = ProviderBuilder::new().connect_http(rpc_url.parse().unwrap());
    let config = get_config(chain);

    for address in [BALANCER_V2_VAULT, config.weth, config.usdc] {
        assert!(
            !provider.get_code_at(address).await.unwrap().is_empty(),
            "configured Balancer Vault and flagship tokens must have bytecode"
        );
    }

    let pools = BalancerDiscovery::new(BALANCER_V2_VAULT)
        .with_from_block(from_block)
        .discover_from_block(&provider, chain, from_block)
        .await
        .unwrap();
    assert!(!pools.is_empty(), "bounded discovery should return pools");

    let pool = pools.iter().find_map(|pool| match pool {
        AnyPool::Balancer(pool)
            if pool.supports_pair(config.weth, config.usdc)
                && !pool.balance0.is_zero()
                && !pool.balance1.is_zero() =>
        {
            Some(pool)
        }
        _ => None,
    });
    let pool = pool.expect("discovery should include a liquid WETH/USDC pool");
    assert!(
        !provider.get_code_at(pool.id).await.unwrap().is_empty(),
        "discovered Balancer pool must have deployed bytecode"
    );

    for (token_in, token_out) in [(config.weth, config.usdc), (config.usdc, config.weth)] {
        let reserve_in = if token_in == pool.tokens[0] {
            pool.balance0
        } else {
            pool.balance1
        };
        let amount_in = reserve_in / U256::from(10_000u32);
        assert!(!amount_in.is_zero());
        let local = pool.quote_swap(token_in, token_out, amount_in).unwrap();
        let vault_quote = query_batch_swap(&rpc_url, pool, token_in, token_out, amount_in).await;
        let difference = local.amount_out.abs_diff(vault_quote);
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
        assert!(
            loss_ppm <= U256::from(pool.metadata().fee_ppm.saturating_mul(2) + 10_000),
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
#[ignore = "requires a fork, funded/approved BALANCER_SWAP_SENDER, and Balancer RPC/start-block env"]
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
    let pools = BalancerDiscovery::new(BALANCER_V2_VAULT)
        .with_from_block(from_block)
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
    let call = IBalancerVaultCalls::swapCall {
        singleSwap: IBalancerVaultCalls::SingleSwap {
            poolId: pool.pool_id,
            kind: IBalancerVaultCalls::SwapKind::GIVEN_IN,
            assetIn: config.weth,
            assetOut: config.usdc,
            amount: amount_in,
            userData: Default::default(),
        },
        funds: IBalancerVaultCalls::FundManagement {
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
        to: Some(TxKind::Call(BALANCER_V2_VAULT)),
        input: TransactionInput::new(call.abi_encode().into()),
        ..Default::default()
    };
    let result = provider.call(transaction).await.unwrap();
    let fork_quote = IBalancerVaultCalls::swapCall::abi_decode_returns(&result).unwrap();
    let difference = local_quote.abs_diff(fork_quote);
    assert!(
        difference * U256::from(10_000u32) / fork_quote <= U256::from(100u32),
        "forked Vault swap eth_call must be within 1% of the local quote"
    );
}
