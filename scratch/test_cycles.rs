use alloy::primitives::{Address, U256};
use arlanda::solver::TradeInstruction;
use arlanda::tx_decomposer::find_cycles_from_instructions;

fn addr(n: u8) -> Address {
    let mut bytes = [0u8; 20];
    bytes[19] = n;
    Address::from(bytes)
}

fn main() {
    let instr = vec![
        TradeInstruction {
            pool_id: addr(101),
            token_in: addr(1),
            token_out: addr(2),
            amount_in: U256::from(100),
            amount_out: U256::from(90),
        },
        TradeInstruction {
            pool_id: addr(102),
            token_in: addr(2),
            token_out: addr(1),
            amount_in: U256::from(90),
            amount_out: U256::from(110),
        },
    ];

    let cycles = find_cycles_from_instructions(&instr, 10);
    println!("Found {} cycles", cycles.len());
    for (i, c) in cycles.iter().enumerate() {
        println!("Cycle {}: length {}", i, c.len());
        for leg in c {
            println!("  {:?} -> {:?}", leg.token_in, leg.token_out);
        }
    }
}
