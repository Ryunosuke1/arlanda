//! Live discovery reads `getAllLBPairs` directly; no event range or `from_block` is used.

use alloy::primitives::{Address, U256};
use alloy::providers::{Provider, ProviderBuilder};
use alloy::sol;
use alloy::sol_types::SolCall;
use arlanda::constants::get_config;
use arlanda::discovery::PoolDiscovery;
use arlanda::discovery::liquidity_book::LiquidityBookDiscovery;
use arlanda::engine::Chain;
use arlanda::pool::Pool;
use reqwest::Url;
use serde_json::{Value, json};
use std::time::Duration;

const MAX_EXACT_EXECUTION_ERROR_BPS: u32 = 10;
const MAX_ACTIVE_BIN_ERROR_BPS: u32 = 100;

sol! {
    #[sol(rpc)]
    interface ILiveLbToken {
        function deposit() external payable;
        function transfer(address to, uint256 amount) external returns (bool);
        function balanceOf(address account) external view returns (uint256);
    }

    interface ILiveLbPair {
        function swap(bool swapForY, address to) external returns (bytes32 amountsOut);
    }
}

fn live_rpc_url(chain: Chain) -> String {
    let variable = match chain {
        Chain::Avalanche => "LB_AVALANCHE_RPC_URL",
        Chain::Mantle => "LB_MANTLE_RPC_URL",
        _ => unreachable!(),
    };
    std::env::var(variable)
        .unwrap_or_else(|_| get_config(chain).default_rpc_endpoints[0].to_owned())
}

fn probe_amount(decimals: u8) -> U256 {
    if decimals == 18 {
        U256::from(1_000_000_000_000_000u64)
    } else {
        U256::from(1_000u64)
    }
}

fn is_local_fork_url(url: &Url) -> bool {
    url.scheme() == "http"
        && url.username().is_empty()
        && url.password().is_none()
        && url
            .host_str()
            .and_then(|host| {
                let host = host
                    .strip_prefix('[')
                    .and_then(|host| host.strip_suffix(']'))
                    .unwrap_or(host);
                host.parse::<std::net::IpAddr>().ok()
            })
            .is_some_and(|address| address.is_loopback())
}

#[test]
fn fork_rpc_url_must_use_loopback_ip_literal() {
    for url in [
        "http://127.0.0.1:8545",
        "http://[::1]:8545",
        "http://127.42.0.1:8545",
    ] {
        assert!(is_local_fork_url(&Url::parse(url).unwrap()), "{url}");
    }

    for url in [
        "http://localhost:8545",
        "https://127.0.0.1:8545",
        "http://192.168.1.2:8545",
        "http://rpc.example:8545",
    ] {
        assert!(!is_local_fork_url(&Url::parse(url).unwrap()), "{url}");
    }
}

async fn assert_live_quotes<P: Provider>(provider: &P, chain: Chain) {
    let config = get_config(chain);
    let code = provider
        .get_code_at(config.liquidity_book_factory.unwrap())
        .await
        .expect("factory code query");
    assert!(!code.is_empty(), "LBFactory has no code on {chain:?}");
    for token in [config.weth, config.usdc] {
        let token_code = provider.get_code_at(token).await.expect("token code query");
        assert!(
            !token_code.is_empty(),
            "configured token {token:?} has no code"
        );
    }

    let pools = LiquidityBookDiscovery::new()
        .discover(provider, chain)
        .await
        .expect("LBFactory discovery");
    assert!(
        !pools.is_empty(),
        "no configured flagship LB pools on {chain:?}"
    );
    for pool in &pools {
        let code = provider
            .get_code_at(pool.metadata().id)
            .await
            .expect("LB pair code query");
        assert!(!code.is_empty(), "LB pair has no code");
    }

    let pool = match &pools[0] {
        arlanda::pool::AnyPool::LiquidityBook(pool) => pool,
        _ => unreachable!(),
    };
    let amount_x = probe_amount(pool.token0_decimals);
    let amount_y = probe_amount(pool.token1_decimals);
    let quote_xy = pool
        .eth_call_quote(provider, pool.tokens[0], pool.tokens[1], amount_x)
        .await
        .expect("X-to-Y LB quote");
    let quote_yx = pool
        .eth_call_quote(provider, pool.tokens[1], pool.tokens[0], amount_y)
        .await
        .expect("Y-to-X LB quote");
    assert!(!quote_xy.amount_out.is_zero());
    assert!(!quote_yx.amount_out.is_zero());
    assert!(quote_xy.fee < amount_x);
    assert!(quote_yx.fee < amount_y);

    let round_trip = pool
        .eth_call_quote(
            provider,
            pool.tokens[1],
            pool.tokens[0],
            quote_xy.amount_out,
        )
        .await
        .expect("LB round-trip quote");
    assert!(!round_trip.amount_out.is_zero());
    let round_trip_loss = amount_x.saturating_sub(round_trip.amount_out);
    assert!(
        round_trip_loss * U256::from(100) <= amount_x * U256::from(5),
        "round-trip loss exceeded the 5% fee/slippage bound"
    );

    let local_quote = pool
        .quote_swap(pool.tokens[0], pool.tokens[1], amount_x)
        .expect("active-bin solver approximation");
    let error = relative_error_bps(local_quote.amount_out, quote_xy.amount_out);
    eprintln!("{chain:?} local active-bin quote error: {error} bps");
    assert!(
        error <= MAX_ACTIVE_BIN_ERROR_BPS,
        "active-bin approximation error {error} bps exceeded the 1% bound"
    );
}

fn relative_error_bps(local: U256, exact: U256) -> u32 {
    if exact.is_zero() {
        return u32::MAX;
    }
    let diff = local.abs_diff(exact);
    (diff.checked_mul(U256::from(10_000)).unwrap_or(U256::MAX) / exact)
        .min(U256::from(u32::MAX))
        .as_limbs()[0] as u32
}

#[tokio::test]
#[ignore = "requires Avalanche and Mantle read-only RPC endpoints"]
async fn liquidity_book_live_discovery_and_quotes() {
    for chain in [Chain::Avalanche, Chain::Mantle] {
        let url = Url::parse(&live_rpc_url(chain)).expect("valid LB RPC URL");
        let provider = ProviderBuilder::new().connect_http(url);
        let chain_id = provider.get_chain_id().await.expect("chain ID query");
        let expected = match chain {
            Chain::Avalanche => 43_114,
            Chain::Mantle => 5_000,
            _ => unreachable!(),
        };
        assert_eq!(chain_id, expected, "RPC is connected to the wrong chain");
        assert_live_quotes(&provider, chain).await;
    }
}

async fn local_rpc(client: &reqwest::Client, url: &str, method: &str, params: Value) -> Value {
    let result: Value = client
        .post(url)
        .json(&json!({"jsonrpc":"2.0","id":1,"method":method,"params":params}))
        .send()
        .await
        .expect("local fork RPC request")
        .error_for_status()
        .expect("local fork RPC status")
        .json()
        .await
        .expect("local fork RPC response");
    assert!(result.get("error").is_none(), "{method} failed: {result}");
    result["result"].clone()
}

async fn send_fork_transaction(
    client: &reqwest::Client,
    url: &str,
    from: &str,
    to: Address,
    data: Vec<u8>,
    value: U256,
) {
    let tx = json!({
        "from": from,
        "to": to,
        "data": alloy::primitives::Bytes::from(data),
        "value": format!("0x{value:x}"),
        "gas": "0x989680"
    });
    let hash = local_rpc(client, url, "eth_sendTransaction", json!([tx]))
        .await
        .as_str()
        .expect("transaction hash")
        .to_owned();
    for _ in 0..60 {
        let receipt = local_rpc(client, url, "eth_getTransactionReceipt", json!([hash])).await;
        if !receipt.is_null() {
            assert_eq!(receipt["status"], "0x1", "fork transaction reverted");
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("fork transaction was not mined");
}

#[tokio::test]
#[ignore = "requires an Avalanche Anvil fork; sends transactions only to loopback"]
async fn liquidity_book_fork_swap_matches_solver_quote() {
    let url =
        std::env::var("LB_FORK_RPC_URL").expect("set LB_FORK_RPC_URL to local Avalanche Anvil");
    let parsed = Url::parse(&url).expect("valid fork RPC URL");
    assert!(
        is_local_fork_url(&parsed),
        "refusing to send simulation transactions to a non-loopback HTTP RPC without credentials"
    );
    let provider = ProviderBuilder::new().connect_http(parsed);
    let chain = Chain::Avalanche;
    assert_eq!(
        provider.get_chain_id().await.expect("fork chain ID"),
        43_114,
        "fork must be Avalanche"
    );
    let pools = LiquidityBookDiscovery::new()
        .discover(&provider, chain)
        .await
        .expect("fork factory discovery");
    let pool = pools
        .iter()
        .find_map(|pool| match pool {
            arlanda::pool::AnyPool::LiquidityBook(pool) => Some(pool),
            _ => None,
        })
        .expect("flagship LB pair");
    let token_in = get_config(chain).weth;
    let token_out = get_config(chain).usdc;
    let input_decimals = if pool.tokens[0] == token_in {
        pool.token0_decimals
    } else {
        pool.token1_decimals
    };
    let amount_in = probe_amount(input_decimals);
    let solver_quote = pool
        .quote_swap(token_in, token_out, amount_in)
        .expect("local solver quote");
    let exact_quote = pool
        .eth_call_quote(&provider, token_in, token_out, amount_in)
        .await
        .expect("pair quote");
    let local_error = relative_error_bps(solver_quote.amount_out, exact_quote.amount_out);
    assert!(
        local_error <= MAX_ACTIVE_BIN_ERROR_BPS,
        "solver quote error was {local_error} bps"
    );

    let account = "0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266";
    let client = reqwest::Client::new();
    local_rpc(
        &client,
        &url,
        "anvil_setBalance",
        json!([account, "0x8ac7230489e80000"]),
    )
    .await;

    let deposit = ILiveLbToken::depositCall {}.abi_encode();
    send_fork_transaction(&client, &url, account, token_in, deposit, amount_in).await;

    let output_before = ILiveLbToken::new(token_out, &provider)
        .balanceOf(account.parse::<Address>().unwrap())
        .call()
        .await
        .expect("read output balance");
    let transfer = ILiveLbToken::transferCall {
        to: pool.id,
        amount: amount_in,
    }
    .abi_encode();
    send_fork_transaction(&client, &url, account, token_in, transfer, U256::ZERO).await;

    let swap = ILiveLbPair::swapCall {
        swapForY: token_in == pool.tokens[0],
        to: account.parse::<Address>().unwrap(),
    }
    .abi_encode();
    send_fork_transaction(&client, &url, account, pool.id, swap, U256::ZERO).await;

    let output_after = ILiveLbToken::new(token_out, &provider)
        .balanceOf(account.parse::<Address>().unwrap())
        .call()
        .await
        .expect("read output balance");
    let executed_out = output_after - output_before;
    let exact_execution_error = relative_error_bps(executed_out, exact_quote.amount_out);
    let solver_execution_error = relative_error_bps(executed_out, solver_quote.amount_out);
    eprintln!(
        "fork swap execution error vs exact quote: {exact_execution_error} bps; vs active-bin quote: {solver_execution_error} bps"
    );
    assert!(
        exact_execution_error <= MAX_EXACT_EXECUTION_ERROR_BPS,
        "fork execution differed from exact pair quote by {exact_execution_error} bps"
    );
    assert!(
        solver_execution_error <= MAX_ACTIVE_BIN_ERROR_BPS,
        "fork execution differed from active-bin approximation by {solver_execution_error} bps"
    );
}
