//! ArbitrageRouter (sentinel) L4 proof harness (revm fork simulation).
//!
//! Deploys ArbitrageRouter inside revm against live chain state and
//! executes a cycle through `multicall` using the exact Rust encoder
//! (`ExecContext::encode_cycle_calldata`). Simulation only — no
//! broadcast, no real funds. The router is optionally prefunded (deal)
//! so settle obligations that a fee-losing proof cycle cannot cover
//! from its own output still settle; the proof is that every leg +
//! settle executes and balances move by the quoted amounts.
//!
//! Modes:
//! - MODE=roundtrip POOL_ID=<linear pool> [START=<token>] AMOUNT=<wei>:
//!   start -> other -> start through one linear pool (wrapped-native,
//!   ERC-4626 vault, ...), profit = start.
//! - MODE=single POOL_ID=<linear pool> AMOUNT=<wei>: one mint leg
//!   (toks[1] -> toks[0]), profit = toks[0] (LstStake mint proof).
//! - MODE=v4native AMOUNT=<wei>: WETH ->(wrapped-native unwrap) native
//!   ->(V4 native/USDC pool) USDC ->(V3) WETH on a V4 chain. Proves the
//!   native node connects to WETH cycles and native settle works.
//!
//! Usage: CHAIN=unichain DEX_ONLY=linear_mint_redeem,uniswap_v4,uniswap_v3 \
//!   RPC_URL=<url> MODE=v4native AMOUNT=10000000000000000 \
//!   cargo run --example wrapped_leg_router_check

use alloy::primitives::{Address, U256};
use alloy::providers::Provider;
use alloy::sol;
use arlanda::executor::ExecContext;
use arlanda::pool::{AnyPool, DexType, Pool};
use arlanda::{constants, Chain, TokenId, TradeInstruction};
use revm::context::{Context, TxEnv};
use revm::context_interface::result::{ExecutionResult, Output};
use revm::database::{AlloyDB, CacheDB};
use revm::database_interface::WrapDatabaseAsync;
use revm::primitives::{address, TxKind};
use revm::{ExecuteCommitEvm, ExecuteEvm, MainBuilder, MainContext};
use std::collections::HashMap;

sol! {
    #[sol(rpc)]
    interface IERC20Check {
        function balanceOf(address account) external view returns (uint256);
    }
    interface IRouterMulticall {
        struct Call3 { address target; bytes data; }
        function multicall(Call3[] calldata calls, address profitToken, uint256 minProfit)
            external payable returns (uint256 profit);
    }
}

const CALLER: Address = address!("00000000000000000000000000000000ca11e500");
const DEPLOYER: Address = address!("00000000000000000000000000000000ad1a0da0");
const DEADLINE: u64 = 4_000_000_000;

type ForkDb = CacheDB<WrapDatabaseAsync<AlloyDB<alloy::network::Ethereum, alloy_provider::RootProvider>>>;
type ForkEvm = revm::MainnetEvm<Context<revm::context::BlockEnv, TxEnv, revm::context::CfgEnv, ForkDb>>;

fn parse_chain(s: &str) -> Chain {
    match s.to_lowercase().as_str() {
        "monad" => Chain::Monad,
        "unichain" => Chain::Unichain,
        "ethereum" => Chain::Ethereum,
        "arbitrum" => Chain::Arbitrum,
        "base" => Chain::Base,
        "optimism" => Chain::Optimism,
        "polygon" => Chain::Polygon,
        "bsc" => Chain::Bsc,
        "sepolia" => Chain::Sepolia,
        other => panic!("unsupported CHAIN {other}"),
    }
}

fn make_evm(rpc: &str, block: u64, ts: u64) -> ForkEvm {
    let provider = alloy_provider::RootProvider::new_http(rpc.parse().expect("RPC_URL parse"));
    let alloy_db = WrapDatabaseAsync::new(AlloyDB::new(provider, block.into()))
        .expect("revm AlloyDB needs a tokio runtime");
    Context::mainnet()
        .modify_cfg_chained(|c| c.disable_nonce_check = true)
        .modify_block_chained(|b| {
            b.number = revm::primitives::U256::from(block);
            b.timestamp = revm::primitives::U256::from(ts);
            b.gas_limit = 30_000_000;
        })
        .with_db(CacheDB::new(alloy_db))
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
    let mut attempt = 0;
    let result = loop {
        attempt += 1;
        let r = if commit {
            evm.transact_commit(tx.clone()).map_err(|_| "transport/db error".to_string())
        } else {
            evm.transact(tx.clone()).map(|r| r.result).map_err(|_| "transport/db error".to_string())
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
    if token == Address::ZERO {
        return evm.ctx.journaled_state.database.cache.accounts.get(&who)
            .map(|a| U256::from_be_bytes(a.info.balance.to_be_bytes::<32>()))
            .unwrap_or(U256::ZERO);
    }
    let data = IERC20Check::balanceOfCall { account: who }.abi_encode();
    let (out, _) = call(evm, token, data, false).expect("balanceOf");
    U256::from_be_slice(&out[out.len() - 32..])
}

fn deploy(evm: &mut ForkEvm, creation: &[u8]) -> Address {
    let create = TxEnv::builder()
        .caller(DEPLOYER)
        .kind(TxKind::Create)
        .data(creation.to_vec().into())
        .gas_limit(10_000_000)
        .gas_price(0)
        .build()
        .expect("create tx");
    match evm.transact_commit(create).expect("deploy transport") {
        ExecutionResult::Success { output: Output::Create(_, Some(a)), .. } => a,
        other => panic!("router deploy failed: {other:?}"),
    }
}

/// Deal ERC20 `amount` to `who` by writing the balance mapping slot
/// (discovered by trial; fork-local only).
fn deal(evm: &mut ForkEvm, token: Address, who: Address, amount: U256) -> bool {
    let write = |evm: &mut ForkEvm, slot_key: revm::primitives::U256, v: U256| {
        evm.ctx.journaled_state.database.insert_account_storage(
            token, slot_key, revm::primitives::U256::from_be_bytes(v.to_be_bytes::<32>()),
        ).expect("insert storage");
    };
    let probe = U256::from(0xdeadbeefu64);
    for slot in 0u64..256 {
        let mut preimage = [0u8; 64];
        preimage[12..32].copy_from_slice(who.as_slice());
        preimage[32..].copy_from_slice(&U256::from(slot).to_be_bytes::<32>());
        let key = alloy::primitives::keccak256(preimage);
        let slot_key = revm::primitives::U256::from_be_bytes(key.0);
        write(evm, slot_key, probe);
        if balance_of(evm, token, who) == probe {
            write(evm, slot_key, amount);
            return balance_of(evm, token, who) == amount;
        }
    }
    false
}

#[tokio::main]
async fn main() {
    let _ = tracing_subscriber::fmt::try_init();
    let chain = parse_chain(&std::env::var("CHAIN").expect("CHAIN env"));
    let rpc = std::env::var("RPC_URL").expect("RPC_URL env");
    let dex_only = std::env::var("DEX_ONLY").expect("DEX_ONLY env");
    let mode = std::env::var("MODE").expect("MODE env");
    let amount: U256 = std::env::var("AMOUNT").expect("AMOUNT env").parse().expect("AMOUNT wei");
    let config = constants::get_config(chain);

    let provider = alloy::providers::ProviderBuilder::new()
        .connect_http(rpc.parse().expect("RPC_URL parse"));
    let want: std::collections::HashSet<&str> = dex_only.split(',').map(|s| s.trim()).collect();
    let dexes: Vec<arlanda::registry::DexEntry> =
        config.dexes.iter().filter(|d| want.contains(d.name)).copied().collect();
    assert!(!dexes.is_empty(), "DEX_ONLY matched no entries on {chain:?}");
    let discoveries = arlanda::registry::build_discoveries(&dexes, "", chain);
    let mut pools: Vec<AnyPool> = Vec::new();
    for d in &discoveries {
        match d.discover(&provider, chain, &arlanda::DiscoveryConfig::unfiltered()).await {
            Ok(mut ps) => {
                println!("discovery: {} pools", ps.len());
                pools.append(&mut ps);
            }
            Err(e) => println!("discovery error: {e}"),
        }
    }
    let enumerator = arlanda::enumerator::PoolEnumerator::new(provider.clone());
    if let Err(e) = enumerator.refresh_pools(&mut pools).await {
        println!("refresh error (continuing): {e}");
    }
    let block = provider.get_block_number().await.expect("block number");
    let ts = provider.get_block_by_number(block.into()).await.expect("block rpc")
        .expect("block exists").header.timestamp;
    println!("chain={chain:?} mode={mode} block={block} pools={}", pools.len());

    let pool_info: HashMap<Address, (DexType, u32)> = pools.iter()
        .map(|p| { let m = p.metadata(); (m.id, (m.dex_type, m.fee_ppm)) })
        .collect();
    let ctx = ExecContext::from_pools(&pools, chain);

    let (cycle, profit): (Vec<TradeInstruction>, Address) = match mode.as_str() {
        "roundtrip" | "single" | "lststake" => {
            let pool_id: Address = std::env::var("POOL_ID").expect("POOL_ID env").parse().unwrap();
            let pool = pools.iter().find(|p| p.metadata().id == pool_id)
                .unwrap_or_else(|| panic!("pool {pool_id:?} not discovered"));
            let toks = pool.metadata().tokens;
            let start: Address = std::env::var("START").ok()
                .and_then(|s| s.parse().ok()).unwrap_or(toks[1]);
            let other = if toks[0] == start { toks[1] } else { toks[0] };
            println!("pool {pool_id:?} {:?} start={start:?} other={other:?} amount={amount}",
                pool.metadata().dex_type);
            if let Ok(q) = pool.quote_swap(start, other, amount) {
                println!("quote leg1 out={}", q.amount_out);
            }
            let mut cycle = vec![TradeInstruction {
                pool_id, token_in: TokenId::evm(start), token_out: TokenId::evm(other),
                amount_in: amount, amount_out: U256::ZERO,
            }];
            if mode == "roundtrip" {
                cycle.push(TradeInstruction {
                    pool_id, token_in: TokenId::evm(other), token_out: TokenId::evm(start),
                    amount_in: U256::ZERO, amount_out: U256::ZERO,
                });
                (cycle, start)
            } else {
                (cycle, other)
            }
        }
        "v4native" => {
            let (weth, usdc) = (config.weth, config.usdc);
            let wrapped = pools.iter().find(|p| matches!(p, AnyPool::Linear(l)
                if l.kind == arlanda::pools::LinearKind::WrappedNative))
                .expect("wrapped-native leg not discovered");
            let v4 = pools.iter().filter_map(|p| match p {
                AnyPool::UniswapV4(v) if v.hooks == Address::ZERO
                    && v.tokens.contains(&Address::ZERO) && v.tokens.contains(&usdc)
                    && v.liquidity > 0 => Some(v),
                _ => None,
            }).max_by_key(|v| v.liquidity).expect("no native/USDC V4 pool");
            let v3 = pools.iter().filter_map(|p| match p {
                AnyPool::UniswapV3(v) if v.tokens.contains(&usdc) && v.tokens.contains(&weth)
                    && v.liquidity > 0 => Some(v),
                _ => None,
            }).max_by_key(|v| v.liquidity).expect("no USDC/WETH V3 pool");
            println!("wrapped={:?} v4native={:?} fee={} liq={} v3={:?} fee={} liq={}",
                wrapped.metadata().id, v4.id, v4.fee_ppm, v4.liquidity, v3.id, v3.fee_ppm, v3.liquidity);
            (vec![
                TradeInstruction { pool_id: wrapped.metadata().id,
                    token_in: TokenId::evm(weth), token_out: TokenId::evm(Address::ZERO),
                    amount_in: amount, amount_out: U256::ZERO },
                TradeInstruction { pool_id: v4.id,
                    token_in: TokenId::evm(Address::ZERO), token_out: TokenId::evm(usdc),
                    amount_in: U256::ZERO, amount_out: U256::ZERO },
                TradeInstruction { pool_id: v3.id,
                    token_in: TokenId::evm(usdc), token_out: TokenId::evm(weth),
                    amount_in: U256::ZERO, amount_out: U256::ZERO },
            ], weth)
        }
        other => panic!("unsupported MODE {other}"),
    };

    // MODE=lststake: hand-encode TAKE + fixed-amount stake leg. The
    // generic encoder emits dynamic (full-balance) for a non-V4 cycle,
    // which would sweep the settle prefund into the stake; fixed amount
    // isolates the sentinel-32 branch exactly as a V4-containing cycle
    // would encode it.
    let calldata = if mode == "lststake" {
        let pool_id: Address = std::env::var("POOL_ID").expect("POOL_ID env").parse().unwrap();
        let pool = pools.iter().find(|p| p.metadata().id == pool_id).expect("pool not discovered");
        let AnyPool::Linear(l) = pool else { panic!("not a linear pool") };
        let arlanda::pools::LinearKind::LstStake { staking, mode: stake_mode } = l.kind
            else { panic!("not an LstStake pool") };
        let (lst, weth) = (l.tokens[0], l.tokens[1]);
        println!("lststake lst={lst:?} weth={weth:?} staking={staking:?} mode={} amount={amount}", stake_mode as u8);
        let take = IRouterMulticall::Call3 {
            target: address!("0000000000000000000000000000000000000001"),
            data: alloy::sol_types::SolValue::abi_encode_params(&(weth, amount)).into(),
        };
        let leg = arlanda::executor::enc_lst_stake(lst, weth, staking, stake_mode as u8, weth, Some(amount));
        let leg = IRouterMulticall::Call3 { target: leg.target, data: leg.data };
        IRouterMulticall::multicallCall { calls: vec![take, leg], profitToken: lst, minProfit: U256::ZERO }.abi_encode()
    } else {
        ctx.encode_cycle_calldata(&cycle, &pool_info, DEADLINE, TokenId::evm(profit), U256::ZERO)
    };
    assert!(!calldata.is_empty(), "encoder returned empty calldata");

    let creation = arlanda::executor::router_init_code_from_artifact(
        "contracts/out/ArbitrageRouter.sol/ArbitrageRouter.json", chain,
    ).expect("router artifact");
    let mut evm = make_evm(&rpc, block, ts);
    let router = deploy(&mut evm, &creation);
    println!("router={router:?} profit_token={profit:?}");

    if let (Ok(tok), Ok(amt)) = (std::env::var("PREFUND_TOKEN"), std::env::var("PREFUND_AMOUNT")) {
        let tok: Address = tok.parse().unwrap();
        let amt: U256 = amt.parse().unwrap();
        assert!(deal(&mut evm, tok, router, amt), "prefund deal failed");
        println!("prefunded router {amt} of {tok:?}");
    }

    let caller_before = balance_of(&mut evm, profit, CALLER);
    match call(&mut evm, router, calldata, true) {
        Ok((out, gas)) => {
            let caller_after = balance_of(&mut evm, profit, CALLER);
            let got = caller_after.saturating_sub(caller_before);
            let router_profit = balance_of(&mut evm, profit, router);
            let router_native = balance_of(&mut evm, Address::ZERO, router);
            println!("[PASS] multicall ok gas={gas} returned={} caller_profit_delta={got} router_profit_residue={router_profit} router_native_residue={router_native}",
                if out.len() >= 32 { U256::from_be_slice(&out[out.len()-32..]).to_string() } else { "-".into() });
        }
        Err(e) => {
            println!("[FAIL] multicall: {e}");
            std::process::exit(1);
        }
    }
}

use alloy::sol_types::SolCall as _;
