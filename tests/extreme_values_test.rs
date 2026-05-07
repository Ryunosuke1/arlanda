use arlanda::pool::AnyPool;
use arlanda::pools::UniswapV2Pool;
use arlanda::solver::{Solver, SolverConfig, TradeInstruction};
use arlanda::tx_decomposer;
use arlanda::Chain;
use alloy::primitives::{Address, U256};
use nalgebra::DVector;

fn addr(n: u8) -> Address {
    let mut bytes = [0u8; 20];
    bytes[19] = n;
    Address::from(bytes)
}

#[tokio::test]
async fn test_extreme_values_decomposition() {
    let token_a = addr(1);
    let token_b = addr(2);
    let token_c = addr(3);

    // Pool 1: A-B, normal liquidity
    let p1 = AnyPool::UniswapV2(UniswapV2Pool::new(
        Chain::Ethereum,
        addr(10),
        token_a,
        token_b,
        18,
        18,
        U256::from(1_000_000_000_000_000_000_000u128), // 1000 A
        U256::from(1_000_000_000_000_000_000_000u128), // 1000 B
    ));

    // Pool 2: B-C, extremely low liquidity (shitcoin C)
    let p2 = AnyPool::UniswapV2(UniswapV2Pool::new(
        Chain::Ethereum,
        addr(11),
        token_b,
        token_c,
        18,
        18,
        U256::from(1_000_000_000_000_000_000u128), // 1 B
        U256::from(1_000_000_000_000_000_000_000_000u128), // 1,000,000 C
    ));

    // Pool 3: C-A, arbitrage opportunity with extreme price
    let p3 = AnyPool::UniswapV2(UniswapV2Pool::new(
        Chain::Ethereum,
        addr(12),
        token_c,
        token_a,
        18,
        18,
        U256::from(1_000_000_000_000_000_000_000_000u128), // 1,000,000 C
        U256::from(2_000_000_000_000_000_000_000u128), // 2,000 A
    ));

    let pools = vec![p1, p2, p3];
    let mut solver = Solver::new(pools.clone(), Chain::Ethereum).unwrap();

    // Target token is A
    let config = SolverConfig::default();
    let prices = solver.newton_raphson(token_a, config, None).await.unwrap();

    println!("Optimal prices: {:?}", prices);

    // Test with a HUGE instruction to trigger the overflow/probe issue
    let huge_instruction = TradeInstruction {
        pool_id: addr(10),
        token_in: token_a,
        token_out: token_b,
        amount_in: U256::from_str_radix("1000000000000000000000000000000000000", 10).unwrap(), // 10^36
        amount_out: U256::from_str_radix("1000000000000000000000000000000000000", 10).unwrap(),
    };
    let instructions = solver.extract_arbitrage(&prices);
    println!("Extracted {} instructions", instructions.len());
    for (i, inst) in instructions.iter().enumerate() {
        println!("  Instruction {}: pool={:?}, in={:?}, out={:?}, amount_in={}, amount_out={}",
            i, inst.pool_id, inst.token_in, inst.token_out, inst.amount_in, inst.amount_out);
    }

    assert!(!instructions.is_empty(), "Should extract instructions");

    let cycles = tx_decomposer::find_cycles_from_instructions(&instructions, 16);
    println!("Found {} cycles", cycles.len());

    println!("Testing with huge instruction...");
    let huge_reconstructed = tx_decomposer::reconstruct_instruction_nnls(&huge_instruction, &cycles, &pools, 500).unwrap();
    println!("Huge reconstructed cycles: {}", huge_reconstructed.len());

    let mut reconstructed_cycles: Vec<Vec<TradeInstruction>> = Vec::new();
    for instr in &instructions {
        if let Ok(mut legs_list) = tx_decomposer::reconstruct_instruction_nnls(instr, &cycles, &solver.pools, 500) {
            reconstructed_cycles.append(&mut legs_list);
        }
    }

    println!("Reconstructed {} cycles", reconstructed_cycles.len());
    assert!(!reconstructed_cycles.is_empty(), "Should reconstruct at least one cycle");
}
