use alloy::primitives::{Address, U256};
use alloy::providers::Provider;
use crate::engine::Chain;
use crate::pool::{Pool, PoolMetadata, DexType, PoolType, QuoteResponse};
use crate::errors::ArlandaError;

/// A liquidatable lending position, modeled as a ONE-DIRECTIONAL, CAPPED, fixed-rate
/// synthetic leg (a cousin of [`SkyPool`](crate::pools::SkyPool)): repay up to
/// `max_debt_to_cover` of `debt` and receive `collateral` at `(1 + bonus) × oracle
/// price`. The loop-solver composes it with a DEX leg (collateral → debt) to close a
/// flash-funded liquidation cycle:
///   `flash(debt) → liquidationCall(debt→collateral) → DEX(collateral→debt) → repay`.
///
/// `tokens = [debt, collateral]`. The leg only quotes `debt → collateral` (the reverse
/// returns 0, so the topology's reverse edge is naturally dead). `rate_e18` is the
/// collateral-out (in collateral smallest-units) per 1e18 debt smallest-units, with the
/// liquidation bonus and the oracle price already baked in by the discovery — so the
/// quote is a single capped multiply, off the true block state.
/// Which lending protocol a liquidation leg belongs to — selects the execution call
/// shape (Aave/Spark `liquidationCall`, Morpho `liquidate`, Compound `buyCollateral`,
/// Venus `liquidateBorrow`). The contract address is resolved per-chain at execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum LiquidationProtocol {
    AaveV3,
    Spark,
    MorphoBlue,
    CometV3,
    Venus,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct LiquidationPool {
    pub chain: Chain,
    /// Synthetic id for keying/dedup (e.g. truncated keccak(protocol ++ user ++ pair)).
    pub id: Address,
    /// Which lending protocol this position is on (selects the execution call shape).
    pub protocol: LiquidationProtocol,
    /// The borrower being liquidated.
    pub user: Address,
    /// `[debt, collateral]`.
    pub tokens: [Address; 2],
    pub debt_decimals: u8,
    pub collateral_decimals: u8,
    /// Close-factor × debt (in debt smallest-units) — the max repayable this call.
    pub max_debt_to_cover: U256,
    /// Collateral-out (collateral units) per 1e18 debt-in units, incl. bonus + oracle.
    pub rate_e18: U256,
    /// Liquidation bonus in bps (e.g. 500 = 5%), for reporting.
    pub bonus_bps: u32,
    pub stale: bool,
}

const ONE_E18: u128 = 1_000_000_000_000_000_000;

impl LiquidationPool {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        chain: Chain,
        id: Address,
        protocol: LiquidationProtocol,
        user: Address,
        debt: Address,
        collateral: Address,
        debt_decimals: u8,
        collateral_decimals: u8,
        max_debt_to_cover: U256,
        rate_e18: U256,
        bonus_bps: u32,
    ) -> Self {
        Self {
            chain, id, protocol, user, tokens: [debt, collateral],
            debt_decimals, collateral_decimals, max_debt_to_cover, rate_e18, bonus_bps,
            stale: false,
        }
    }

    /// State (rate/cap) is supplied by the discovery from the latest oracle + position
    /// read; nothing per-pool to refresh here.
    pub async fn refresh<P: Provider>(&mut self, _provider: &P) -> Result<(), ArlandaError> {
        Ok(())
    }

    pub async fn eth_call_quote<P: Provider>(&self, _provider: &P, token_in: Address, token_out: Address, amount_in: U256) -> Result<QuoteResponse, ArlandaError> {
        self.quote_swap(token_in, token_out, amount_in)
    }

    pub async fn balance_of<P: Provider>(&self, _provider: &P, token: Address) -> Result<U256, ArlandaError> {
        if token == self.tokens[0] { Ok(self.max_debt_to_cover) }
        else if token == self.tokens[1] { Ok(U256::MAX) }
        else { Err(ArlandaError::UnsupportedPair(token, Address::ZERO)) }
    }
}

impl Pool for LiquidationPool {
    fn tokens(&self) -> Vec<crate::token_id::TokenId> { self.tokens.iter().map(|t| crate::token_id::TokenId::evm(*t)).collect() }

    fn quote_swap(&self, token_in: Address, token_out: Address, amount_in: U256) -> Result<QuoteResponse, ArlandaError> {
        // Only debt -> collateral. Reverse is a dead edge (0 out).
        if token_in != self.tokens[0] || token_out != self.tokens[1] {
            return Ok(QuoteResponse { amount_out: U256::ZERO, fee: U256::ZERO, price_impact_bps: 0 });
        }
        let capped = amount_in.min(self.max_debt_to_cover);
        let amount_out = capped.saturating_mul(self.rate_e18) / U256::from(ONE_E18);
        Ok(QuoteResponse { amount_out, fee: U256::ZERO, price_impact_bps: 0 })
    }

    fn supports_pair(&self, token_in: Address, token_out: Address) -> bool {
        (token_in == self.tokens[0] && token_out == self.tokens[1])
            || (token_in == self.tokens[1] && token_out == self.tokens[0])
    }

    fn metadata(&self) -> PoolMetadata {
        PoolMetadata {
            id: self.id,
            dex_type: DexType::Liquidation,
            tokens: [self.tokens[0], self.tokens[1]],
            token0_decimals: self.debt_decimals,
            token1_decimals: self.collateral_decimals,
            fee_ppm: 0,
        }
    }

    fn pool_type(&self) -> PoolType { PoolType::AMM }
    fn is_stale(&self) -> bool { self.stale }
    fn reserves(&self) -> (U256, U256) { (self.max_debt_to_cover, U256::MAX) }

    fn compute_delta(&self, _p0: f64, _p1: f64) -> (f64, f64) {
        // Candidate seeding is driven by quote_swap (the bonus makes debt->collateral
        // favorable up to the cap); no AMM-style price-target delta here.
        (0.0, 0.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_liquidation_quote_capped_and_bonus() {
        // 1 USDC (6dec) debt -> WETH (18dec) collateral, 5% bonus, rate encodes oracle.
        // Say 1 USDC repays for collateral worth $1.05; if WETH=$2100, that's
        // 0.0005 WETH per USDC -> rate_e18 = 0.0005e18 * (1e18/1e6 decimal scale)... we
        // store rate_e18 directly as collateral-units per 1e18 debt-units.
        let debt = Address::repeat_byte(1);
        let coll = Address::repeat_byte(2);
        // rate_e18 = 5e8 means 0.5 collateral-unit (1e18-scaled coll) per 1e18 debt? keep
        // it abstract: 1e18 debt-in -> rate_e18 collateral-out.
        let rate_e18 = U256::from(500_000_000_000_000u128); // 5e14
        let cap = U256::from(1_000_000u128); // 1 USDC
        let p = LiquidationPool::new(Chain::Ethereum, Address::ZERO, LiquidationProtocol::AaveV3, Address::ZERO,
            debt, coll, 6, 18, cap, rate_e18, 500);

        // debt -> collateral, under cap
        let r = p.quote_swap(debt, coll, U256::from(1_000_000u128)).unwrap();
        assert_eq!(r.amount_out, cap.saturating_mul(rate_e18) / U256::from(ONE_E18));
        // over cap is clamped to cap
        let r2 = p.quote_swap(debt, coll, U256::from(5_000_000u128)).unwrap();
        assert_eq!(r2.amount_out, r.amount_out, "over-cap clamps to max_debt_to_cover");
        // reverse is a dead edge
        let r3 = p.quote_swap(coll, debt, U256::from(10u128.pow(18))).unwrap();
        assert_eq!(r3.amount_out, U256::ZERO);
    }
}
