//! Trade instruction type shared between the loop solver, tx decomposer, and engine.

use alloy::primitives::{Address, U256};
use crate::token_id::TokenId;

#[derive(Debug, Clone)]
pub struct TradeInstruction {
    pub pool_id: Address,
    pub token_in: TokenId,
    pub token_out: TokenId,
    pub amount_in: U256,
    pub amount_out: U256,
}
