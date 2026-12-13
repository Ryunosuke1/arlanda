use arlanda::{ArlandaError, Chain, CurveDiscovery, Engine, TradeInstruction, UniswapV2Discovery, UniswapV3Discovery, constants};
use arlanda::discovery::{AnyDiscovery, liquidity_book::LiquidityBookDiscovery, velodrome_v2::VelodromeDiscovery};
use arlanda::solver::{Solver, SolverConfig};
use arlanda::pool::DexType;
use arlanda::pools::UniswapV2Pool;
use alloy::primitives::{Address, U256, Bytes, TxKind};
use alloy::rpc::types::{TransactionRequest, TransactionInput, BlockId};
use alloy::sol;
use alloy::sol_types::{SolCall, SolValue};
use alloy::providers::Provider;
use alloy_transport_balancer::{LoadBalancedTransport, Weight};
use alloy::rpc::client::RpcClient;
use reqwest::Url;
use std::collections::HashMap;



fn addr(n: u8) -> Address {
    let mut bytes = [0u8; 20];
    bytes[19] = n;
    Address::from(bytes)
}

async fn legacy_solver_demo() {
    let p1 = arlanda::pool::AnyPool::UniswapV2(UniswapV2Pool::new(Chain::Ethereum, addr(10), addr(1), addr(2), 18, 18, U256::from(1000000u64), U256::from(1000000u64)));
    let p2 = arlanda::pool::AnyPool::UniswapV2(UniswapV2Pool::new(Chain::Ethereum, addr(11), addr(1), addr(2), 18, 18, U256::from(1000000u64), U256::from(1100000u64)));
    let p3 = arlanda::pool::AnyPool::UniswapV2(UniswapV2Pool::new(Chain::Ethereum, addr(12), addr(1), addr(2), 18, 18, U256::from(1000000u64), U256::from(1050000u64)));
    let p4 = arlanda::pool::AnyPool::UniswapV2(UniswapV2Pool::new(Chain::Ethereum, addr(13), addr(1), addr(2), 18, 18, U256::from(1000000u64), U256::from(1080000u64)));

    let mut solver = Solver::new(vec![p1, p2, p3, p4], Chain::Ethereum).unwrap();
    let prices = solver.newton_raphson(addr(1), SolverConfig::default(), None).await.unwrap();

    println!("[legacy] Optimal prices: {:?}", prices);
    let instructions = solver.extract_arbitrage(&prices, 0.0);
    println!("[legacy] Trade instructions: {:#?}", instructions);
}

// ---------------------------------------------------------------------------
// Arbitrage Router Interface (Uniswap V4 flash accounting)
// ---------------------------------------------------------------------------
// The contract uses V4 PoolManager flash accounting:
//   1. take() tokens from the first pool in the callback
//   2. swap through intermediate pools
//   3. settle() back — the net delta must be >= 0
// Profit = what remains after settling.
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// DEX swap interfaces
// ---------------------------------------------------------------------------

sol! {
    interface IUniswapV2Router {
        function swapExactTokensForTokens(
            uint256 amountIn,
            uint256 amountOutMin,
            address[] calldata path,
            address to,
            uint256 deadline
        ) external returns (uint256[] memory amounts);
    }
}

sol! {
    struct ExactInputSingleParams {
        address tokenIn;
        address tokenOut;
        uint24 fee;
        address recipient;
        uint256 deadline;
        uint256 amountIn;
        uint256 amountOutMin;
        uint160 sqrtPriceLimitX96;
    }

    interface IUniswapV3Router {
        function exactInputSingle(ExactInputSingleParams calldata params)
            external payable returns (uint256 amountOut);
    }
}

// ERC20 approve
sol! {
    interface IERC20 {
        function approve(address spender, uint256 amount) external returns (bool);
        function transfer(address to, uint256 amount) external returns (bool);
    }

    interface ILiquidityBookPairRouter {
        function swap(bool swapForY, address to) external returns (bytes32 amountsOut);
    }
}

// ---------------------------------------------------------------------------
// Arbitrage Router Interface (Uniswap V4 flash accounting)
// ---------------------------------------------------------------------------

sol! {
    /// Multicall3-style interface.
    /// The contract wraps all calls in Uniswap V4 flash accounting.
    #[sol(rpc)]
    interface IArbitrageRouter {
        struct Call3 {
            address target;
            bytes data;
        }

        function multicall(
            Call3[] calldata calls,
            address profitToken,
            uint256 minProfit
        ) external payable returns (uint256 profit);
    }
}

/// Sentinel address: target == THIS means "take tokens from V4".
/// The contract will call poolManager.take(currency, address(this), amount).
fn take_sentinel() -> Address {
    let mut b = [0u8; 20];
    b[19] = 1;
    Address::new(b)
}


/// Resolve the arbitrage router address from the `ARBITRAGE_ROUTER` env var.
fn resolve_arbitrage_router() -> Option<Address> {
    std::env::var("ARBITRAGE_ROUTER").ok().and_then(|s| s.parse::<Address>().ok())
}

async fn contract_code_len(provider: &impl Provider, address: Address) -> Result<usize, ArlandaError> {
    let code = provider
        .get_code_at(address)
        .await
        .map_err(|e| ArlandaError::RpcError(format!("get_code_at failed for {:?}: {}", address, e)))?;
    Ok(code.len())
}

/// Encode a single arbitrage cycle into `multicall` calldata.
///
/// The first leg's token_in is taken from V4 via take().
/// Each swap leg then sends approve + swap calldata.
fn encode_cycle_calldata(
    cycle: &[TradeInstruction],
    pool_info: &HashMap<Address, (DexType, u32)>,
    pool_tokens: &HashMap<Address, [Address; 2]>,
    router: Address,
    block_deadline: u64,
    profit_token: Address,
    min_profit: U256,
) -> Vec<u8> {
    let mut calls: Vec<IArbitrageRouter::Call3> = Vec::new();

    // First leg: take tokenIn from V4 first
    if !cycle.is_empty() {
        let first_leg = &cycle[0];
        let take_data = (first_leg.token_in, first_leg.amount_in).abi_encode_params();
        calls.push(IArbitrageRouter::Call3 {
            target: take_sentinel(),
            data: take_data.into(),
        });
    }

    for leg in cycle.iter() {
        let (dex_type, fee_bps) = match pool_info.get(&leg.pool_id) {
            Some(&v) => v,
            None => {
                eprintln!("WARN: pool {:?} not in pool_info — defaulting to V2", leg.pool_id);
                (DexType::UniswapV2, 0)
            }
        };

        match dex_type {
            DexType::UniswapV2 => {
                // 1. Approve V2 Router to spend tokenIn (max, since actual
                //    output from previous swap is unknown at encoding time)
                let approve = IERC20::approveCall {
                    spender: constants::UNISWAP_V2_ROUTER,
                    amount: U256::MAX,
                };
                calls.push(IArbitrageRouter::Call3 {
                    target: leg.token_in,
                    data: approve.abi_encode().into(),
                });

                // 2. swapExactTokensForTokens via V2 Router
                let path = vec![leg.token_in, leg.token_out];
                let swap = IUniswapV2Router::swapExactTokensForTokensCall {
                    amountIn: leg.amount_in,
                    amountOutMin: U256::from(1),
                    path: path.into(),
                    to: router,
                    deadline: U256::from(block_deadline),
                };
                calls.push(IArbitrageRouter::Call3 {
                    target: constants::UNISWAP_V2_ROUTER,
                    data: swap.abi_encode().into(),
                });
            }

            DexType::UniswapV3 => {
                // V3 via V2 Router (exactInputSingle fails if pool doesn't exist)
                let approve = IERC20::approveCall {
                    spender: constants::UNISWAP_V3_ROUTER,
                    amount: U256::MAX,
                };
                calls.push(IArbitrageRouter::Call3 {
                    target: leg.token_in,
                    data: approve.abi_encode().into(),
                });
                // u32::MAX = 4294967295, safe for any uint deadline width
                let deadline = U256::from(4_294_967_295u64);
                let params = ExactInputSingleParams {
                    tokenIn: leg.token_in,
                    tokenOut: leg.token_out,
                    fee: alloy::primitives::Uint::<24, 1>::from(fee_bps),
                    recipient: router,
                    deadline: U256::from(block_deadline),
                    amountIn: leg.amount_in,
                    amountOutMin: U256::ZERO,
                    sqrtPriceLimitX96: alloy::primitives::Uint::ZERO,
                };
                let swap = IUniswapV3Router::exactInputSingleCall { params };
                calls.push(IArbitrageRouter::Call3 {
                    target: constants::UNISWAP_V3_ROUTER,
                    data: swap.abi_encode().into(),
                });
            }

            DexType::LiquidityBook => {
                let transfer = IERC20::transferCall {
                    to: leg.pool_id,
                    amount: leg.amount_in,
                };
                calls.push(IArbitrageRouter::Call3 {
                    target: leg.token_in,
                    data: transfer.abi_encode().into(),
                });
                let swap = ILiquidityBookPairRouter::swapCall {
                    swapForY: pool_tokens
                        .get(&leg.pool_id)
                        .is_some_and(|tokens| leg.token_in == tokens[0]),
                    to: router,
                };
                calls.push(IArbitrageRouter::Call3 {
                    target: leg.pool_id,
                    data: swap.abi_encode().into(),
                });
            }

            _ => {
                let swap_data: Vec<u8> = (
                    leg.token_in,
                    leg.token_out,
                    leg.amount_in,
                    leg.amount_out,
                ).abi_encode_params();
                calls.push(IArbitrageRouter::Call3 {
                    target: leg.pool_id,
                    data: swap_data.into(),
                });
            }
        }
    }

        let call = IArbitrageRouter::multicallCall {
        calls: calls.into(),
        profitToken: profit_token,
        minProfit: min_profit,
    };

    call.abi_encode()
}

/// Send an **eth_call** to simulate the arbitrage cycle on-chain.
/// The router contract uses Uniswap V4 flash accounting (take/settle),
/// so no ETH value is needed.
async fn simulate_cycle_onchain(
    provider: &impl Provider,
    router: Address,
    cycle: &[TradeInstruction],
    pool_info: &HashMap<Address, (DexType, u32)>,
    pool_tokens: &HashMap<Address, [Address; 2]>,
    profit_token: Address,
    min_profit: U256,
) -> Result<U256, ArlandaError> {
    let router_code_len = contract_code_len(provider, router).await?;
    if router_code_len == 0 {
        return Err(ArlandaError::InvalidState(format!(
            "router {:?} has no code at the current RPC endpoint; use a forked or seeded chain",
            router
        )));
    }

    let block = provider
        .get_block_by_number(alloy::eips::BlockNumberOrTag::Latest)
        .await
        .map_err(|e| ArlandaError::RpcError(format!("get_block failed: {}", e)))?
        .ok_or_else(|| ArlandaError::RpcError("block not found".into()))?;
    let block_ts: u64 = block.header.timestamp;
    let deadline = block_ts + 3600; // +1 hour
    let data = encode_cycle_calldata(
        cycle,
        pool_info,
        pool_tokens,
        router,
        deadline,
        profit_token,
        min_profit,
    );

    let tx = TransactionRequest {
        to: Some(TxKind::Call(router)),
        input: TransactionInput::new(data.into()),
        gas: Some(10_000_000),
        ..Default::default()
    };

    let result: Bytes = provider
        .call(tx).block(BlockId::latest())
        .await
        .map_err(|e| ArlandaError::RpcError(format!("eth_call failed: {}", e)))?;

    let profit: U256 = IArbitrageRouter::multicallCall::abi_decode_returns(&result)
        .map_err(|e| ArlandaError::RpcError(format!("decode returns failed: {}", e)))?;

    Ok(profit)
}

// ---------------------------------------------------------------------------
// Main
// ---------------------------------------------------------------------------

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt::init();

    let chain = std::env::var("CHAIN")
        .ok()
        .and_then(|value| Chain::parse(&value))
        .unwrap_or(Chain::Ethereum);

    let config = constants::get_config(chain);

    // Load Balanced Transport with multiple endpoints.
    // If RPC_URL is set, use it directly (for anvil/local testing).
    let provider = if let Ok(rpc_url) = std::env::var("RPC_URL") {
        let url = Url::parse(&rpc_url).expect("invalid RPC_URL");
        alloy::providers::ProviderBuilder::new()
            .connect_http(url)
    } else {
        let transport = LoadBalancedTransport::builder(
            config.default_rpc_endpoints
                .iter()
                .map(|&url| (Url::parse(url).unwrap(), Weight(100)))
                .collect(),
        )
        .build();
        let client = RpcClient::new(transport, true);
        alloy::providers::ProviderBuilder::new().connect_client(client)
    };

    let chainlink_provider = if let Ok(rpc_url) = std::env::var("CHAINLINK_RPC_URL") {
        let url = Url::parse(&rpc_url).expect("invalid CHAINLINK_RPC_URL");
        alloy::providers::ProviderBuilder::new()
            .connect_http(url)
    } else {
        provider.clone()
    };

    // Clone provider before moving it into Engine — we need it for eth_call later.
    let provider_for_tx = provider.clone();

    let subgraph_url = std::env::var("SUBGRAPH_URL").unwrap_or_else(|_| {
        config.uniswap_v2_subgraph_id
            .map(|id| constants::build_subgraph_url(id, "1002e50af6d7c36e73dd4025908b89b7"))
            .unwrap_or_default()
    });

    let v3_subgraph_url = std::env::var("V3_SUBGRAPH_URL").unwrap_or_else(|_| {
        config.uniswap_v3_subgraph_id
            .map(|id| constants::build_subgraph_url(id, "1002e50af6d7c36e73dd4025908b89b7"))
            .unwrap_or_default()
    });
    
    let velodrome_subgraph_url = std::env::var("VELODROME_SUBGRAPH_URL").unwrap_or_else(|_| {
        config.velodrome_subgraph_id
            .map(|id| constants::build_subgraph_url(id, "1002e50af6d7c36e73dd4025908b89b7"))
            .unwrap_or_default()
    });
    
    let weth_address = config.weth;
    
    let profit_token: Address = std::env::var("PROFIT_TOKEN")
        .ok()
        .and_then(|s| s.parse::<Address>().ok())
        .unwrap_or(weth_address);

    let mut engine = Engine::new(provider);
    if !subgraph_url.is_empty() {
        engine.add_discovery(AnyDiscovery::UniswapV2(UniswapV2Discovery::new(&subgraph_url)));
    }
    if !v3_subgraph_url.is_empty() {
        engine.add_discovery(AnyDiscovery::UniswapV3(UniswapV3Discovery::new(&v3_subgraph_url)));
    }
    engine.add_discovery(AnyDiscovery::LiquidityBook(LiquidityBookDiscovery::new()));
    
    if !velodrome_subgraph_url.is_empty() {
        engine.add_discovery(AnyDiscovery::Velodrome(VelodromeDiscovery::new(&velodrome_subgraph_url)));
    }

    match engine.find_best_route(chain, profit_token, &chainlink_provider).await {
        Ok(report) => {
            println!("Engine route found. cycles={} estimated_profit={}", report.instructions.len(), report.estimated_net_profit);
            for (i, cycle) in report.instructions.iter().enumerate() {
                println!("Cycle {}: steps={}", i, cycle.len());
                for step in cycle {
                    println!("  - {:?} ({} -> {}) amount_in={} amount_out={}", step.pool_id, step.token_in, step.token_out, step.amount_in, step.amount_out);
                }
            }

            // --- Debug: print pool_info for all cycles ---
            println!("\n--- Pool Info Diagnostic ---");
            for (i, cycle) in report.instructions.iter().enumerate() {
                println!("Cycle {}: {} steps", i, cycle.len());
                for (j, step) in cycle.iter().enumerate() {
                    let (dex_type, fee_bps) = report.pool_info
                        .get(&step.pool_id)
                        .map(|&v| v)
                        .unwrap_or_else(|| {
                            eprintln!("WARN: cycle {} step {} pool {:?} not in pool_info", i, j, step.pool_id);
                            (DexType::UniswapV2, 0)
                        });
                    println!("  Step {}: pool={:?} dex_type={:?} fee_bps={} tokens={}→{}", j, step.pool_id, dex_type, fee_bps, step.token_in, step.token_out);
                }
            }

            // --- On-chain simulation via eth_call ---
            if let Some(router_addr) = resolve_arbitrage_router() {
                println!("\n--- On-chain simulation (eth_call) ---");
                println!("Router contract: {:?}", router_addr);

                match contract_code_len(&provider_for_tx, router_addr).await {
                    Ok(0) => {
                        println!("WARN: router has no deployed code on the current RPC endpoint");
                        println!("WARN: if this is a blank local anvil node, fork or seed mainnet state before running eth_call");
                    }
                    Ok(len) => {
                        println!("Router code size: {} bytes", len);
                    }
                    Err(e) => {
                        println!("WARN: could not inspect router code: {}", e);
                    }
                }

                let min_profit = U256::from(1_000_000_000_000_000u128); // 0.001 ETH floor

                let pool_info = &report.pool_info;
                let pool_tokens = &report.pool_tokens;
                for (i, cycle) in report.instructions.iter().enumerate() {
                    match simulate_cycle_onchain(
                        &provider_for_tx,
                        router_addr,
                        cycle,
                        pool_info,
                        pool_tokens,
                        report.profit_token,
                        min_profit,
                    )
                    .await
                    {
                        Ok(profit) => {
                            println!(
                                "Cycle {}: on-chain profit = {} (estimated = {})",
                                i, profit, report.estimated_net_profit
                            );
                            if profit > U256::ZERO {
                                println!("  => PROFITABLE! Ready for submission.");
                                // TODO: Replace eth_call with eth_sendRawTransaction:
                                //   1. Sign the tx with a local wallet
                                //   2. provider.send_transaction(tx).await?;
                                //   3. monitor receipt
                            } else {
                                println!("  => Not profitable on-chain.");
                            }
                        }
                        Err(e) => {
                            println!("Cycle {}: eth_call failed: {}", i, e);
                        }
                    }
                }
            } else {
                println!("\nTip: Set ARBITRAGE_ROUTER=<contract_address> to simulate on-chain via eth_call");
            }
        }
        Err(e) => {
            eprintln!("Engine flow failed: {}", e);
        }
    }
}
