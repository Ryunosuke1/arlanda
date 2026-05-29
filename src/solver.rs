//! Trade instruction type shared between the loop solver, tx decomposer, and engine.

use alloy::primitives::{Address, U256};

#[derive(Debug, Clone)]
pub struct TradeInstruction {
    pub pool_id: Address,
    pub token_in: Address,
    pub token_out: Address,
    pub amount_in: U256,
    pub amount_out: U256,
}
