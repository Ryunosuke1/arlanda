use ethers::prelude::*;
use std::sync::Arc;

use crate::errors::ArlandaError;
use crate::pool::Pool;
use crate::solver::TradeInstruction;

const BPS_SCALE: u32 = 10_000;

/// Lightweight simulation result for a single instruction.
#[derive(Debug, Clone)]
pub struct SimulationResult {
    pub pool_id: Address,
    pub success: bool,
    pub amount_out: Option<U256>,
    pub fee: Option<U256>,
    pub error: Option<String>,
}

/// A split target for routing a portion of one instruction to a specific pool.
#[derive(Debug, Clone)]
pub struct SplitTarget {
    pub pool_id: Address,
    /// Allocation in basis points. Must sum to 10_000 across all targets.
    pub bps: u16,
}

/// Aggregated simulation outcome for a split route.
#[derive(Debug, Clone)]
pub struct SplitSimulationSummary {
    pub legs: Vec<TradeInstruction>,
    pub leg_results: Vec<SimulationResult>,
    pub total_amount_in: U256,
    pub total_amount_out: U256,
    pub target_amount_out: U256,
    pub meets_target: bool,
}

/// Decompose high-level `TradeInstruction`s into call-specs.
///
/// For now this simply maps instructions to a call-friendly struct. ABI encoding
/// is left to specific pool/routing logic; the simulation step below prefers
/// to use the in-memory `Pool::quote_swap` when the pool object is available.
pub fn decompose_to_calls(instructions: &[TradeInstruction]) -> Vec<TradeInstruction> {
    instructions.to_vec()
}

/// Split one instruction across multiple pools using basis-point allocation.
///
/// Rounding policy:
/// - Every leg except the final one uses floor division.
/// - The final leg receives the remainder so that total equals original amount.
pub fn split_instruction(
    instruction: &TradeInstruction,
    targets: &[SplitTarget],
) -> Result<Vec<TradeInstruction>, ArlandaError> {
    if targets.is_empty() {
        return Err(ArlandaError::InvalidState("split targets cannot be empty".to_string()));
    }

    let total_bps: u32 = targets.iter().map(|t| t.bps as u32).sum();
    if total_bps != BPS_SCALE {
        return Err(ArlandaError::InvalidState(format!(
            "split bps must sum to {}, got {}",
            BPS_SCALE, total_bps
        )));
    }

    let mut legs = Vec::with_capacity(targets.len());
    let mut allocated_in = U256::zero();
    let mut allocated_out = U256::zero();

    for (i, target) in targets.iter().enumerate() {
        let is_last = i + 1 == targets.len();

        let amount_in = if is_last {
            instruction.amount_in.saturating_sub(allocated_in)
        } else {
            instruction.amount_in
                .saturating_mul(U256::from(target.bps))
                / U256::from(BPS_SCALE)
        };

        let amount_out = if is_last {
            instruction.amount_out.saturating_sub(allocated_out)
        } else {
            instruction.amount_out
                .saturating_mul(U256::from(target.bps))
                / U256::from(BPS_SCALE)
        };

        allocated_in = allocated_in.saturating_add(amount_in);
        allocated_out = allocated_out.saturating_add(amount_out);

        legs.push(TradeInstruction {
            pool_id: target.pool_id,
            token_in: instruction.token_in,
            token_out: instruction.token_out,
            amount_in,
            amount_out,
        });
    }

    Ok(legs)
}

/// Simulate the given instructions using `eth_call` semantics.
///
/// Implementation strategy:
/// - If a matching `Pool` object is supplied (same `pool_id`), call its
///   `quote_swap` implementation to deterministically compute the expected
///   `amount_out` (no on-chain submission required).
/// - If no local pool object exists, this function currently returns an error
///   entry for that instruction. Future work can try to ABI-encode a view
///   call and use `provider.call`.
pub async fn simulate_calls(
    _provider: Arc<Provider<Http>>,
    instructions: &[TradeInstruction],
    pools: &[Box<dyn Pool>],
) -> Result<Vec<SimulationResult>, ArlandaError> {
    let mut results = Vec::with_capacity(instructions.len());

    for instr in instructions {
        // find pool by id
        let mut maybe_pool: Option<&Box<dyn Pool>> = None;
        for p in pools {
            let meta = p.metadata();
            if meta.id == instr.pool_id {
                maybe_pool = Some(p);
                break;
            }
        }

        if let Some(pool) = maybe_pool {
            match pool.quote_swap(instr.token_in, instr.token_out, instr.amount_in) {
                Ok(q) => {
                    results.push(SimulationResult {
                        pool_id: instr.pool_id,
                        success: true,
                        amount_out: Some(q.amount_out),
                        fee: Some(q.fee),
                        error: None,
                    });
                }
                Err(e) => {
                    results.push(SimulationResult {
                        pool_id: instr.pool_id,
                        success: false,
                        amount_out: None,
                        fee: None,
                        error: Some(format!("quote_swap error: {}", e)),
                    });
                }
            }
        } else {
            results.push(SimulationResult {
                pool_id: instr.pool_id,
                success: false,
                amount_out: None,
                fee: None,
                error: Some("pool object not available for simulation".to_string()),
            });
        }
    }

    Ok(results)
}

/// Split-route decomposition + simulation + aggregate consistency check.
///
/// This performs `eth_call`-style evaluation only and never broadcasts a tx.
pub async fn simulate_split_route(
    provider: Arc<Provider<Http>>,
    instruction: &TradeInstruction,
    targets: &[SplitTarget],
    pools: &[Box<dyn Pool>],
) -> Result<SplitSimulationSummary, ArlandaError> {
    let legs = split_instruction(instruction, targets)?;
    let leg_results = simulate_calls(provider, &legs, pools).await?;

    let mut total_out = U256::zero();
    for r in &leg_results {
        if r.success {
            total_out = total_out.saturating_add(r.amount_out.unwrap_or_default());
        }
    }

    let total_in = legs.iter().fold(U256::zero(), |acc, leg| acc.saturating_add(leg.amount_in));
    let meets_target = total_out >= instruction.amount_out;

    Ok(SplitSimulationSummary {
        legs,
        leg_results,
        total_amount_in: total_in,
        total_amount_out: total_out,
        target_amount_out: instruction.amount_out,
        meets_target,
    })
}
