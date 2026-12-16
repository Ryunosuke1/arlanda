//! Batch-3 L3 testnet proof: deploy the new DragonArbExecutor runtime
//! (Kinds 9-13) to Sepolia with the dedicated test wallet and execute a
//! real WETH -> USDC -> WETH roundtrip through Uniswap V3 SwapRouter02
//! legs (Kind 12). Testnet only; key read from KEY_ENV_FILE, never printed.
//!
//! Env: RPC_URL, KEY_ENV_FILE (ELYON_WALLET_PRIVATE_KEY=...)

use alloy::network::EthereumWallet;
use alloy::primitives::{Address, Bytes, U256};
use alloy::providers::ProviderBuilder;
use alloy::signers::local::PrivateKeySigner;
use alloy::sol;
use alloy::sol_types::SolCall;

sol! {
    #[sol(rpc)]
    interface IERC20T {
        function balanceOf(address) external view returns (uint256);
        function approve(address, uint256) external returns (bool);
        function deposit() external payable;
    }
    interface IDragon {
        struct Leg { uint8 kind; address router; address tokenIn; address tokenOut; uint24 fee; bytes data; }
        function executeCycle(Leg[] legs, uint256 startAmount, address profitToken, uint256 minOut, uint256 deadline) external returns (uint256);
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let rpc = std::env::var("RPC_URL")?;
    let key_file = std::env::var("KEY_ENV_FILE")?;
    let content = std::fs::read_to_string(&key_file)?;
    let key = content.lines()
        .find_map(|l| l.strip_prefix("ELYON_WALLET_PRIVATE_KEY="))
        .expect("key line").trim().to_string();
    let signer: PrivateKeySigner = key.parse()?;
    let wallet_addr = signer.address();
    println!("wallet={wallet_addr:?}");
    let provider = ProviderBuilder::new()
        .wallet(EthereumWallet::from(signer))
        .connect_http(rpc.parse()?);

    let config = arlanda::constants::get_config(arlanda::Chain::Sepolia);
    let (weth, usdc) = (config.weth, config.usdc);
    let router02 = arlanda::constants::uniswap_v3_router(arlanda::Chain::Sepolia);

    // Deploy Dragon (creation code + WETH constructor arg).
    let creation = arlanda::executor::dragon_init_code_from_artifact(
        "contracts/out/DragonArbExecutor.sol/DragonArbExecutor.json",
        arlanda::Chain::Sepolia,
    )?;
    let deploy_tx = alloy::rpc::types::TransactionRequest::default()
        .with_deploy_code(creation);
    let receipt = provider.send_transaction(deploy_tx).await?.get_receipt().await?;
    let dragon = receipt.contract_address.expect("dragon address");
    println!("dragon={dragon:?} deploy_tx={:?} gas={}", receipt.transaction_hash, receipt.gas_used);

    let amount = U256::from(1_000_000_000_000_000u64); // 0.001 WETH
    let weth_c = IERC20T::new(weth, &provider);
    let bal_before = weth_c.balanceOf(wallet_addr).call().await?;
    if bal_before < amount {
        let r = weth_c.deposit().value(amount).send().await?.get_receipt().await?;
        println!("wrap tx={:?} gas={}", r.transaction_hash, r.gas_used);
    }
    let r = weth_c.approve(dragon, amount).send().await?.get_receipt().await?;
    println!("approve tx={:?} gas={}", r.transaction_hash, r.gas_used);

    let bal_mid = weth_c.balanceOf(wallet_addr).call().await?;
    let legs = vec![
        IDragon::Leg { kind: 12, router: router02, tokenIn: weth, tokenOut: usdc,
            fee: alloy::primitives::Uint::<24, 1>::from(500u32), data: Bytes::new() },
        IDragon::Leg { kind: 12, router: router02, tokenIn: usdc, tokenOut: weth,
            fee: alloy::primitives::Uint::<24, 1>::from(500u32), data: Bytes::new() },
    ];
    let deadline = U256::from(4_000_000_000u64);
    let call = IDragon::executeCycleCall { legs, startAmount: amount, profitToken: weth, minOut: U256::ZERO, deadline };
    // eth_call estimate first.
    let est_tx = alloy::rpc::types::TransactionRequest::default()
        .to(dragon).input(call.abi_encode().into()).from(wallet_addr);
    let est = provider.call(est_tx).await?;
    let est_out = U256::from_be_slice(&est[..32]);
    println!("estimate_out={est_out}");

    let tx = alloy::rpc::types::TransactionRequest::default()
        .to(dragon).input(call.abi_encode().into());
    let receipt = provider.send_transaction(tx).await?.get_receipt().await?;
    println!("execute tx={:?} gas={} status={}", receipt.transaction_hash, receipt.gas_used, receipt.status());
    let bal_after = weth_c.balanceOf(wallet_addr).call().await?;
    let delta = bal_after + amount - bal_mid;
    println!("weth before={bal_mid} after={bal_after} roundtrip_out={delta}");
    println!("estimate_matches_delta={}", est_out == delta);
    assert!(receipt.status());
    assert!(delta > U256::ZERO && delta <= amount);
    println!("[PASS] sepolia dragon kind12 roundtrip");
    Ok(())
}

use alloy::network::TransactionBuilder;
use alloy::providers::Provider;
