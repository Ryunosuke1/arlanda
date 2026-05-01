use std::sync::Arc;

use arlanda::pool::Pool;
use arlanda::pools::UniswapV2Pool;
use arlanda::solver::TradeInstruction;
use arlanda::tx_decomposer::{simulate_split_route, split_instruction, SplitTarget};
use ethers::prelude::*;

fn addr(n: u8) -> Address {
    let mut bytes = [0u8; 20];
    bytes[19] = n;
    Address::from(bytes)
}

fn mock_pool(id: u8, t0: u8, t1: u8, r0: u128, r1: u128) -> Box<dyn Pool> {
    Box::new(UniswapV2Pool::new(addr(id), addr(t0), addr(t1), r0.into(), r1.into()))
}

#[test]
fn split_instruction_preserves_total_amounts() {
    let instruction = TradeInstruction {
        pool_id: addr(10),
        token_in: addr(1),
        token_out: addr(2),
        amount_in: U256::from(1_000u64),
        amount_out: U256::from(900u64),
    };

    let targets = vec![
        SplitTarget {
            pool_id: addr(10),
            bps: 3_000,
        },
        SplitTarget {
            pool_id: addr(11),
            bps: 7_000,
        },
    ];

    let legs = split_instruction(&instruction, &targets).unwrap();
    assert_eq!(legs.len(), 2);

    let total_in = legs
        .iter()
        .fold(U256::zero(), |acc, x| acc.saturating_add(x.amount_in));
    let total_out = legs
        .iter()
        .fold(U256::zero(), |acc, x| acc.saturating_add(x.amount_out));

    assert_eq!(total_in, instruction.amount_in);
    assert_eq!(total_out, instruction.amount_out);
    assert_eq!(legs[0].pool_id, addr(10));
    assert_eq!(legs[1].pool_id, addr(11));
}

#[test]
fn split_instruction_rejects_invalid_bps_sum() {
    let instruction = TradeInstruction {
        pool_id: addr(10),
        token_in: addr(1),
        token_out: addr(2),
        amount_in: U256::from(1_000u64),
        amount_out: U256::from(900u64),
    };

    let targets = vec![
        SplitTarget {
            pool_id: addr(10),
            bps: 4_000,
        },
        SplitTarget {
            pool_id: addr(11),
            bps: 4_000,
        },
    ];

    let err = split_instruction(&instruction, &targets).unwrap_err();
    assert!(format!("{}", err).contains("split bps must sum"));
}

#[tokio::test]
async fn simulate_split_route_aggregates_outputs() {
    let instruction = TradeInstruction {
        pool_id: addr(10),
        token_in: addr(1),
        token_out: addr(2),
        amount_in: U256::from(1_000u64),
        amount_out: U256::from(500u64),
    };

    let targets = vec![
        SplitTarget {
            pool_id: addr(10),
            bps: 5_000,
        },
        SplitTarget {
            pool_id: addr(11),
            bps: 5_000,
        },
    ];

    let pools: Vec<Box<dyn Pool>> = vec![
        mock_pool(10, 1, 2, 1_000_000, 1_000_000),
        mock_pool(11, 1, 2, 1_000_000, 1_050_000),
    ];

    // simulate_calls currently uses in-memory pool quote path, so this provider is not contacted.
    let provider = Arc::new(Provider::<Http>::try_from("http://localhost:8545").unwrap());

    let summary = simulate_split_route(provider, &instruction, &targets, &pools)
        .await
        .unwrap();

    assert_eq!(summary.legs.len(), 2);
    assert_eq!(summary.leg_results.len(), 2);
    assert_eq!(summary.total_amount_in, U256::from(1_000u64));
    assert!(summary.total_amount_out > U256::zero());
    assert!(summary.meets_target);
}

#[test]
fn find_and_reconstruct_cycle() {
    // Build a triangular set of instructions A->B, B->C, C->A
    let instrs = vec![
        TradeInstruction { pool_id: addr(10), token_in: addr(1), token_out: addr(2), amount_in: U256::from(100u64), amount_out: U256::from(95u64) },
        TradeInstruction { pool_id: addr(11), token_in: addr(2), token_out: addr(3), amount_in: U256::from(95u64), amount_out: U256::from(90u64) },
        TradeInstruction { pool_id: addr(12), token_in: addr(3), token_out: addr(1), amount_in: U256::from(90u64), amount_out: U256::from(105u64) },
    ];

    let cycles = arlanda::tx_decomposer::find_cycles_from_instructions(&instrs, 4);
    assert!(!cycles.is_empty());

    let pools: Vec<Box<dyn Pool>> = vec![
        mock_pool(10, 1, 2, 1_000_000, 1_000_000),
        mock_pool(11, 2, 3, 1_000_000, 1_000_000),
        mock_pool(12, 3, 1, 1_000_000, 1_100_000),
    ];

    let target_instr = TradeInstruction { pool_id: addr(10), token_in: addr(1), token_out: addr(2), amount_in: U256::from(1000u64), amount_out: U256::from(900u64) };
    let reconstructed = arlanda::tx_decomposer::reconstruct_instruction_from_cycles(&target_instr, &cycles, &pools).unwrap();
    // reconstructed legs should be non-empty if any cycle is usable
    assert!(!reconstructed.is_empty());
}

#[test]
fn reconstruct_with_nnls() {
    let instrs = vec![
        TradeInstruction { pool_id: addr(10), token_in: addr(1), token_out: addr(2), amount_in: U256::from(100u64), amount_out: U256::from(95u64) },
        TradeInstruction { pool_id: addr(11), token_in: addr(2), token_out: addr(3), amount_in: U256::from(95u64), amount_out: U256::from(90u64) },
        TradeInstruction { pool_id: addr(12), token_in: addr(3), token_out: addr(1), amount_in: U256::from(90u64), amount_out: U256::from(105u64) },
    ];
    let cycles = arlanda::tx_decomposer::find_cycles_from_instructions(&instrs, 4);
    let pools: Vec<Box<dyn Pool>> = vec![
        mock_pool(10, 1, 2, 1_000_000, 1_000_000),
        mock_pool(11, 2, 3, 1_000_000, 1_000_000),
        mock_pool(12, 3, 1, 1_000_000, 1_100_000),
    ];
    let target_instr = TradeInstruction { pool_id: addr(10), token_in: addr(1), token_out: addr(2), amount_in: U256::from(1000u64), amount_out: U256::from(900u64) };
    let reconstructed = arlanda::tx_decomposer::reconstruct_instruction_nnls(&target_instr, &cycles, &pools, 500).unwrap();
    assert!(!reconstructed.is_empty());
}
