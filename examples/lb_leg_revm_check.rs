//! Revm fork simulation of the Liquidity Book execution leg
//! (contracts/src/LiquidityBookLeg.sol) against live chain state.
//! Simulation only — no broadcast, no real funds: the harness contract is
//! deployed inside revm and funded by writing the token balance slot in
//! the fork cache ("deal"), then the exact Rust-encoded sentinel-19 leg
//! data (`executor::enc_liquidity_book`) and the Dragon kind-4 entry are
//! executed against the real LBRouter/LBPair at a pinned block. Outputs
//! are compared with the pair's `getSwapOut` eth_call at the same block.
//!
//! The harness creation bytecode is the solc output of a test-only
//! contract inheriting LiquidityBookLeg:
//!   contract LiquidityBookLegHarness is LiquidityBookLeg {
//!       function execSentinel(bytes calldata d) external { _execLiquidityBookSwap(d); }
//!       function execDragon(address r, address i, address o, uint24 f, uint256 dl)
//!           external { _execDragonLiquidityBookLeg(r, i, o, f, dl); }
//!   }
//! Usage: RPC_URL=<url> LB_ROUTER=0x.. LB_PAIR=0x.. LB_VERSION=2|3 \
//!   LB_HARNESS_JSON=<path to {"creation": "<hex>"}> \
//!   cargo run --example lb_leg_revm_check

use alloy::primitives::{Address, U256};
use alloy::providers::Provider;
use alloy::sol;
use alloy::sol_types::SolCall;
use arlanda::executor::{enc_liquidity_book, LbExec};
use revm::context::{Context, TxEnv};
use revm::context_interface::result::{ExecutionResult, Output};
use revm::database::{AlloyDB, CacheDB};
use revm::database_interface::WrapDatabaseAsync;
use revm::primitives::{address, TxKind};
use revm::{ExecuteCommitEvm, ExecuteEvm, MainBuilder, MainContext};

sol! {
    #[sol(rpc)]
    interface ILBPairCheck {
        function getTokenX() external view returns (address);
        function getTokenY() external view returns (address);
        function getBinStep() external view returns (uint16);
        function getReserves() external view returns (uint128, uint128);
        function getSwapOut(uint128 amountIn, bool swapForY) external view returns (uint128, uint128, uint128);
    }
    #[sol(rpc)]
    interface IERC20Check {
        function balanceOf(address account) external view returns (uint256);
        function decimals() external view returns (uint8);
    }
    interface ILbHarness {
        function execSentinel(bytes calldata data) external;
        function execDragon(address lbRouter, address tokenIn, address tokenOut, uint24 packedFee, uint256 deadline) external;
    }
}

const CALLER: Address = address!("00000000000000000000000000000000ca11e500");
const DEPLOYER: Address = address!("00000000000000000000000000000000ad1a0da0");
const DEADLINE: u64 = 4_000_000_000;

type ForkDb = CacheDB<WrapDatabaseAsync<AlloyDB<alloy::network::Ethereum, alloy_provider::RootProvider>>>;
type ForkEvm = revm::MainnetEvm<Context<revm::context::BlockEnv, TxEnv, revm::context::CfgEnv, ForkDb>>;

fn make_evm(rpc: &str, block: u64, ts: u64, cache: Option<revm::database::Cache>) -> ForkEvm {
    let provider = alloy_provider::RootProvider::new_http(rpc.parse().expect("RPC_URL parse"));
    let alloy_db = WrapDatabaseAsync::new(AlloyDB::new(provider, block.into()))
        .expect("revm AlloyDB needs a tokio runtime");
    let mut cache_db = CacheDB::new(alloy_db);
    if let Some(c) = cache {
        cache_db.cache = c;
    }
    Context::mainnet()
        .modify_cfg_chained(|c| c.disable_nonce_check = true)
        .modify_block_chained(|b| {
            b.number = revm::primitives::U256::from(block);
            b.timestamp = revm::primitives::U256::from(ts);
            b.gas_limit = 30_000_000;
        })
        .with_db(cache_db)
        .build_mainnet()
}

fn call(evm: &mut ForkEvm, to: Address, data: Vec<u8>, commit: bool) -> Result<(Vec<u8>, u64), String> {
    let tx = TxEnv::builder()
        .caller(CALLER)
        .kind(TxKind::Call(to))
        .data(data.into())
        .gas_limit(15_000_000)
        .gas_price(0)
        .build()
        .map_err(|e| format!("tx build: {e:?}"))?;
    // Lazy AlloyDB fetches ride a flaky egress tunnel; a transport error
    // mid-execution commits nothing, so retrying the whole call is safe.
    let mut attempt = 0;
    let result = loop {
        attempt += 1;
        let r = if commit {
            evm.transact_commit(tx.clone()).map_err(|_| "transact transport/db error".to_string())
        } else {
            evm.transact(tx.clone()).map(|r| r.result).map_err(|_| "transact transport/db error".to_string())
        };
        match r {
            Ok(res) => break res,
            Err(e) if attempt < 8 => {
                eprintln!("retry {attempt}: {e}");
                std::thread::sleep(std::time::Duration::from_secs(3));
            }
            Err(e) => return Err(e),
        }
    };
    let gas = result.tx_gas_used();
    match result {
        ExecutionResult::Success { output: Output::Call(b), .. } => Ok((b.to_vec(), gas)),
        ExecutionResult::Success { .. } => Ok((Vec::new(), gas)),
        other => Err(format!("revert/halt: {other:?}")),
    }
}

fn balance_of(evm: &mut ForkEvm, token: Address, who: Address) -> U256 {
    let data = IERC20Check::balanceOfCall { account: who }.abi_encode();
    let (out, _) = call(evm, token, data, false).expect("balanceOf");
    U256::from_be_slice(&out[out.len() - 32..])
}

/// Deploy the harness in-revm (CREATE from a fixed deployer, so the
/// harness address is identical in every scenario fork).
fn deploy(evm: &mut ForkEvm, creation: &[u8]) -> Address {
    let create = TxEnv::builder()
        .caller(DEPLOYER)
        .kind(TxKind::Create)
        .data(creation.to_vec().into())
        .gas_limit(10_000_000)
        .gas_price(0)
        .build()
        .expect("create tx");
    let mut attempt = 0;
    let deployed = loop {
        attempt += 1;
        match evm.transact_commit(create.clone()) {
            Ok(r) => break r,
            Err(_) if attempt < 8 => std::thread::sleep(std::time::Duration::from_secs(3)),
            Err(_) => panic!("deploy transport/db error"),
        }
    };
    match deployed {
        ExecutionResult::Success { output: Output::Create(_, Some(a)), .. } => a,
        other => panic!("harness deploy failed: {other:?}"),
    }
}

/// Deal `amount` of `token` to `who` by writing the ERC20 balance mapping
/// slot (discovered by trial once per token, then cached: wrong-slot
/// writes land in unused mapping entries — all inside the fork).
fn deal(
    evm: &mut ForkEvm,
    token: Address,
    who: Address,
    amount: U256,
    slots: &mut std::collections::HashMap<Address, revm::primitives::U256>,
) {
    let write = |evm: &mut ForkEvm, slot_key: revm::primitives::U256, v: U256| {
        // insert_account_storage loads the account over RPC first.
        for attempt in 0..8 {
            match evm.ctx.journaled_state.database.insert_account_storage(
                token, slot_key, revm::primitives::U256::from_be_bytes(v.to_be_bytes::<32>()),
            ) {
                Ok(()) => return,
                Err(_) if attempt < 7 => std::thread::sleep(std::time::Duration::from_secs(3)),
                Err(_) => panic!("insert storage transport/db error"),
            }
        }
    };
    if let Some(&slot_key) = slots.get(&token) {
        write(evm, slot_key, amount);
    } else {
        let probe = U256::from(0xdeadbeefu64);
        let mut found = false;
        for slot in 0u64..256 {
            // Mapping entry slot: keccak256(abi.encode(who, slot)).
            let mut preimage = [0u8; 64];
            preimage[12..32].copy_from_slice(who.as_slice());
            preimage[32..].copy_from_slice(&U256::from(slot).to_be_bytes::<32>());
            let key = alloy::primitives::keccak256(preimage);
            let slot_key = revm::primitives::U256::from_be_bytes(key.0);
            write(evm, slot_key, probe);
            if balance_of(evm, token, who) == probe {
                slots.insert(token, slot_key);
                write(evm, slot_key, amount);
                found = true;
                break;
            }
        }
        assert!(found, "balance slot not found for token {token:?}");
    }
    let bal = balance_of(evm, token, who);
    assert_eq!(bal, amount, "deal token={token:?} who={who:?} bal={bal} amount={amount}");
}

#[tokio::main]
async fn main() {
    let rpc = std::env::var("RPC_URL").expect("RPC_URL env");
    let lb_router: Address = std::env::var("LB_ROUTER").expect("LB_ROUTER").parse().expect("LB_ROUTER addr");
    let pair: Address = std::env::var("LB_PAIR").expect("LB_PAIR").parse().expect("LB_PAIR addr");
    let version: u8 = std::env::var("LB_VERSION").expect("LB_VERSION").parse().expect("LB_VERSION u8");
    let harness_json = std::env::var("LB_HARNESS_JSON").expect("LB_HARNESS_JSON path");
    let creation_hex = {
        let raw = std::fs::read_to_string(&harness_json).expect("read harness json");
        let v: serde_json::Value = serde_json::from_str(&raw).expect("harness json");
        v["creation"].as_str().expect("creation hex").trim_start_matches("0x").to_string()
    };
    let creation = alloy::hex::decode(&creation_hex).expect("creation hex decode");

    let provider = alloy::providers::ProviderBuilder::new()
        .connect_http(rpc.parse().expect("RPC_URL parse"));
    let block = provider.get_block_number().await.unwrap_or_else(|_| panic!("block number rpc error"));
    let ts = provider
        .get_block_by_number(block.into())
        .await.unwrap_or_else(|_| panic!("block rpc error")).expect("block exists").header.timestamp;
    let at = alloy::rpc::types::BlockId::number(block);

    let p = ILBPairCheck::new(pair, &provider);
    let token_x = p.getTokenX().block(at).call().await.unwrap_or_else(|_| panic!("getTokenX rpc error"));
    let token_y = p.getTokenY().block(at).call().await.unwrap_or_else(|_| panic!("getTokenY rpc error"));
    let bin_step = p.getBinStep().block(at).call().await.unwrap_or_else(|_| panic!("getBinStep rpc error"));
    let reserves = p.getReserves().block(at).call().await.unwrap_or_else(|_| panic!("getReserves rpc error"));
    let dec_x = IERC20Check::new(token_x, &provider).decimals().block(at).call().await.unwrap_or(18);
    let dec_y = IERC20Check::new(token_y, &provider).decimals().block(at).call().await.unwrap_or(18);
    println!("block={block} ts={ts} pair={pair:?} binStep={bin_step} version={version}");
    println!("tokenX={token_x:?} dec={dec_x} reserveX={} | tokenY={token_y:?} dec={dec_y} reserveY={}",
        reserves._0, reserves._1);

    // (label, tokenIn, tokenOut, amountIn, swapForY, mode)
    // mode: 0 = sentinel fixed, 1 = sentinel dynamic (full balance),
    //       2 = Dragon kind-4 (full balance), 3 = sentinel oversize clamp
    let amt_x = U256::from(10u128.pow(dec_x as u32)); // 1 whole X
    let amt_y = U256::from(10u128.pow(dec_y as u32)) * U256::from(100u64); // 100 whole Y
    let scenarios: Vec<(&str, Address, Address, U256, bool, u8)> = vec![
        ("sentinel X->Y fixed", token_x, token_y, amt_x, true, 0),
        ("sentinel Y->X dynamic", token_y, token_x, amt_y, false, 1),
        ("dragon   X->Y full-balance", token_x, token_y, amt_x, true, 2),
        ("sentinel X->Y oversize clamp", token_x, token_y, U256::from(reserves._0) * U256::from(10u64), true, 3),
    ];

    // Base fork: deploy once, warm the state cache with a non-committed
    // dry run of the first scenario, then clone the cache per scenario so
    // lazy AlloyDB fetches (serial, tunnel-flaky) happen once, not 4x.
    let mut slots: std::collections::HashMap<Address, revm::primitives::U256> = Default::default();
    let (base_cache, harness) = {
        let mut evm = make_evm(&rpc, block, ts, None);
        let harness = deploy(&mut evm, &creation);
        deal(&mut evm, token_x, harness, amt_x, &mut slots);
        deal(&mut evm, token_y, harness, U256::ZERO, &mut slots);
        let leg = enc_liquidity_book(
            Some(LbExec { router: lb_router, bin_step, version }),
            pair, token_x, token_y, Some(amt_x), DEADLINE,
        ).expect("encode LB leg");
        let dry = ILbHarness::execSentinelCall { data: leg.data }.abi_encode();
        let _ = call(&mut evm, harness, dry, false); // warm only
        (evm.ctx.journaled_state.database.cache.clone(), harness)
    };

    let mut failures = 0;
    for (label, token_in, token_out, amount_in, swap_for_y, mode) in scenarios {
        // Trusted quote at the pinned block.
        let quote = p.getSwapOut(u128::try_from(amount_in).unwrap_or(u128::MAX), swap_for_y)
            .block(at).call().await.unwrap_or_else(|_| panic!("getSwapOut rpc error"));
        let (q_left, q_out, q_fee) = (quote._0, quote._1, quote._2);

        // Harness already deployed in the base cache (same address);
        // re-dealing overwrites its balances for this scenario.
        let mut evm = make_evm(&rpc, block, ts, Some(base_cache.clone()));
        deal(&mut evm, token_in, harness, amount_in, &mut slots.clone());
        deal(&mut evm, token_out, harness, U256::ZERO, &mut slots.clone());
        let data = match mode {
            2 => ILbHarness::execDragonCall {
                lbRouter: lb_router,
                tokenIn: token_in,
                tokenOut: token_out,
                packedFee: alloy::primitives::Uint::<24, 1>::from(
                    (bin_step as u32) | ((version as u32) << 16)),
                deadline: U256::from(DEADLINE),
            }.abi_encode(),
            _ => {
                let amt = if mode == 0 { Some(amount_in) } else { None };
                let leg = enc_liquidity_book(
                    Some(LbExec { router: lb_router, bin_step, version }),
                    pair, token_in, token_out, amt, DEADLINE,
                ).expect("encode LB leg");
                assert_eq!(leg.target.as_slice()[19], 19, "sentinel 19");
                ILbHarness::execSentinelCall { data: leg.data }.abi_encode()
            }
        };
        match call(&mut evm, harness, data, true) {
            Ok((_, gas)) => {
                let bal_in = balance_of(&mut evm, token_in, harness);
                let bal_out = balance_of(&mut evm, token_out, harness);
                let expect_in = U256::from(q_left);
                let expect_out = U256::from(q_out);
                let ok = bal_in == expect_in && bal_out == expect_out;
                if !ok { failures += 1; }
                println!(
                    "[{}] {label}: amountIn={amount_in} quote(left={q_left} out={q_out} fee={q_fee}) \
                     executed(balInLeft={bal_in} balOut={bal_out}) gas={gas}",
                    if ok { "PASS" } else { "FAIL" },
                );
            }
            Err(e) => {
                failures += 1;
                println!("[FAIL] {label}: execution reverted: {e} (quote left={q_left} out={q_out})");
            }
        }
    }
    println!("failures={failures}");
    std::process::exit(if failures == 0 { 0 } else { 1 });
}
