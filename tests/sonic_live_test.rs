use alloy::primitives::{Address, keccak256};
use arlanda::constants::{self, ChainConfig, DexEntry};
use serde_json::{Value, json};
use std::str::FromStr;

fn selector(signature: &str) -> String {
    format!("{:x}", keccak256(signature.as_bytes()))[..8].to_string()
}

fn word(value: u128) -> String {
    format!("{value:064x}")
}

fn address_word(address: Address) -> String {
    format!("{:0>64}", address.to_string().trim_start_matches("0x"))
}

async fn rpc(url: &str, method: &str, params: Value) -> Value {
    let response: Value = reqwest::Client::new()
        .post(url)
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": method,
            "params": params,
        }))
        .send()
        .await
        .expect("Sonic RPC request failed")
        .json()
        .await
        .expect("invalid Sonic RPC JSON response");

    assert!(
        response.get("error").is_none(),
        "{method} returned RPC error: {response}"
    );
    response["result"].clone()
}

async fn eth_call(url: &str, to: Address, data: String) -> String {
    rpc(
        url,
        "eth_call",
        json!([{ "to": to, "data": data }, "latest"]),
    )
    .await
    .as_str()
    .expect("eth_call result should be hex")
    .to_owned()
}

fn address_from_word(value: &str) -> Address {
    let value = value.trim_start_matches("0x");
    Address::from_str(&format!("0x{}", &value[value.len() - 40..])).expect("invalid address word")
}

fn u128_from_word(value: &str) -> u128 {
    let value = value.trim_start_matches("0x");
    u128::from_str_radix(&value[value.len() - 32..], 16).expect("invalid uint128 word")
}

async fn quote(
    url: &str,
    quoter: Address,
    token_in: Address,
    token_out: Address,
    amount_in: u128,
    fee: u32,
) -> u128 {
    let data = format!(
        "0x{}{}{}{}{}{}",
        selector("quoteExactInputSingle((address,address,uint256,uint24,uint160))"),
        address_word(token_in),
        address_word(token_out),
        word(amount_in),
        word(fee as u128),
        word(0),
    );
    let result = eth_call(url, quoter, data).await;
    assert!(
        result.len() >= 66,
        "quoter returned malformed output: {result}"
    );
    u128_from_word(&result[2..66])
}

fn dex_entry(config: &ChainConfig) -> DexEntry {
    *config
        .dex_entries
        .iter()
        .find(|dex| dex.name == "uniswap-v3")
        .expect("Sonic Uniswap V3 DexEntry is configured")
}

#[tokio::test]
#[ignore = "requires a live Sonic RPC; read-only eth_call and eth_getLogs only"]
async fn sonic_uniswap_v3_live_smoke_test() {
    let config = constants::get_config(arlanda::Chain::Sonic);
    let dex = dex_entry(config);
    let rpc_url = std::env::var("SONIC_RPC_URL")
        .unwrap_or_else(|_| config.default_rpc_endpoints[0].to_owned());

    let chain_id = rpc(&rpc_url, "eth_chainId", json!([])).await;
    assert_eq!(
        u64::from_str_radix(chain_id.as_str().unwrap().trim_start_matches("0x"), 16).unwrap(),
        146
    );

    for contract in [dex.factory, dex.quoter] {
        let code = rpc(&rpc_url, "eth_getCode", json!([contract, "latest"])).await;
        let code = code.as_str().expect("eth_getCode result should be hex");
        assert!(code.len() > 2, "contract has no bytecode: {contract}");
    }

    let factory_data = format!("0x{}", selector("factory()"));
    let factory = address_from_word(&eth_call(&rpc_url, dex.quoter, factory_data).await);
    assert_eq!(factory, dex.factory, "QuoterV2.factory() mismatch");

    let latest = rpc(&rpc_url, "eth_blockNumber", json!([])).await;
    let latest =
        u64::from_str_radix(latest.as_str().unwrap().trim_start_matches("0x"), 16).unwrap();
    let end_block = latest.min(dex.from_block + 10_000);
    let pool_created_topic = format!(
        "0x{:x}",
        keccak256("PoolCreated(address,address,uint24,int24,address)".as_bytes())
    );
    let logs = rpc(
        &rpc_url,
        "eth_getLogs",
        json!([{
            "address": dex.factory,
            "fromBlock": format!("0x{:x}", dex.from_block),
            "toBlock": format!("0x{:x}", end_block),
            "topics": [pool_created_topic],
        }]),
    )
    .await;
    let logs = logs.as_array().expect("eth_getLogs should return an array");
    assert!(
        !logs.is_empty(),
        "no PoolCreated logs in the bounded window"
    );

    let mut matching_pool = None;
    for log in logs {
        let topics = log["topics"].as_array().expect("log topics missing");
        if topics.len() != 4 {
            continue;
        }
        let token0 = address_from_word(topics[1].as_str().unwrap());
        let token1 = address_from_word(topics[2].as_str().unwrap());
        if !((token0 == config.weth && token1 == config.usdc)
            || (token0 == config.usdc && token1 == config.weth))
        {
            continue;
        }
        let fee_topic = topics[3].as_str().unwrap();
        let fee = u32::from_str_radix(&fee_topic[fee_topic.len() - 6..], 16)
            .expect("invalid fee tier in PoolCreated topic");
        let data = log["data"].as_str().unwrap().trim_start_matches("0x");
        let pool = address_from_word(&data[data.len() - 64..]);
        matching_pool = Some((pool, fee));
        break;
    }
    let (pool, fee) = matching_pool.expect("wS/USDC PoolCreated event not found");

    let liquidity = eth_call(&rpc_url, pool, format!("0x{}", selector("liquidity()"))).await;
    assert!(
        u128_from_word(&liquidity) > 0,
        "wS/USDC pool has no liquidity"
    );

    let amount_in = 100_000_000_000_000_000u128;
    let usdc_out = quote(
        &rpc_url,
        dex.quoter,
        config.weth,
        config.usdc,
        amount_in,
        fee,
    )
    .await;
    assert!(usdc_out > 0, "wS-to-USDC quote returned zero");
    let ws_out = quote(
        &rpc_url,
        dex.quoter,
        config.usdc,
        config.weth,
        1_000_000,
        fee,
    )
    .await;
    assert!(ws_out > 0, "USDC-to-wS quote returned zero");

    let round_trip = quote(
        &rpc_url,
        dex.quoter,
        config.usdc,
        config.weth,
        usdc_out,
        fee,
    )
    .await;
    assert!(round_trip > 0, "round-trip quote returned zero");
    assert!(
        round_trip <= amount_in,
        "round trip unexpectedly returned a profit"
    );
    let loss_bps = amount_in.saturating_sub(round_trip) * 10_000 / amount_in;
    let max_loss_bps = (2u64 * fee as u64 * 10_000 / 1_000_000) + 40;
    assert!(
        loss_bps <= max_loss_bps as u128,
        "round-trip loss {loss_bps} bps exceeds fee/rounding allowance {max_loss_bps} bps"
    );
}
