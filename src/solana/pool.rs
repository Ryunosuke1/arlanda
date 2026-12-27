//! Solana pool model: one struct for every venue the adapter surfaces,
//! discriminated by [`SolanaVenue`] + [`SolanaCurve`].
//!
//! Curves reuse the solver core's existing leg shapes — the loop solver /
//! Möbius composition / ranking are chain-agnostic, so a Solana leg only has
//! to present one of:
//! - **ConstantProduct** (Raydium AMM v4 / CPMM): `out = γ·R_out·x/(R_in+γ·x)`,
//!   the exact V2 Möbius form. Reserves are vault balances in base units.
//! - **Concentrated** (Raydium CLMM / Orca Whirlpool): single-range virtual
//!   reserves from on-chain `liquidity` + `sqrt_price` (Q64.64 on Solana,
//!   unlike Uniswap's Q96): `x = L/√P`, `y = L·√P`. Exact within the current
//!   tick range; tick crossings are a confirm-time (simulateTransaction /
//!   Jupiter-oracle) concern, same as every CL venue in this codebase.
//! - **Linear** (LST stake-pool mint leg, e.g. SOL→JitoSOL): `out = rate·x`
//!   up to an input cap — the same capped-linear leg as ERC-4626/PSM
//!   (`pools::linear`). Only the mint direction is atomic; stake-pool redeem
//!   settles over an epoch (or against a thin reserve), so the reverse
//!   direction is suppressed (zero cap) rather than modelled as instant.
//!
//! There is no flash-loan leg on Solana in this adapter: cycles are sized
//! against own capital (the analytic optimum is an upper bound; the caller
//! clamps to balance). Jupiter is deliberately NOT a pool here — it is an
//! aggregator, so putting it in the topology would double-count the very
//! Raydium/Orca liquidity it routes over. It is used only as a validation
//! oracle (see [`super::jupiter`]).

use crate::token_id::TokenId;

/// Which Solana venue a pool belongs to (selects discovery source, fee
/// semantics and the swap-instruction encoder).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum SolanaVenue {
    /// Raydium AMM v4 (legacy, OpenBook-linked) — constant product.
    RaydiumAmmV4,
    /// Raydium CPMM — constant product.
    RaydiumCpmm,
    /// Raydium CLMM — concentrated liquidity.
    RaydiumClmm,
    /// Orca Whirlpool — concentrated liquidity.
    OrcaWhirlpool,
    /// SPL stake-pool LST mint leg (SOL → LST), capped linear.
    StakePoolLst,
}

/// Swap-curve shape, in solver-core terms.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SolanaCurve {
    /// Vault reserves in base units.
    ConstantProduct { reserve_a: u128, reserve_b: u128 },
    /// Active liquidity + sqrt price (raw Q64.64, as stored on-chain).
    Concentrated { liquidity: u128, sqrt_price_x64: u128 },
    /// `rate01` = token_b base units out per token_a base unit in (mint
    /// direction only); `cap_in_a` = max token_a input in base units.
    Linear { rate01: f64, cap_in_a: u128 },
}

/// A Solana pool. `mint_a`/`mint_b` order follows the venue's own ordering
/// (Raydium mintA/mintB, Whirlpool tokenMintA/B, stake-pool [SOL, LST]).
#[derive(Debug, Clone)]
pub struct SolanaPool {
    /// Pool account pubkey (stake-pool account for the LST leg).
    pub id: [u8; 32],
    pub venue: SolanaVenue,
    pub mint_a: [u8; 32],
    pub mint_b: [u8; 32],
    pub decimals_a: u8,
    pub decimals_b: u8,
    /// Swap fee in parts per million (0.25% = 2500). For the linear leg the
    /// rate is already net of the stake-pool deposit fee, so this stays 0.
    pub fee_ppm: u32,
    pub curve: SolanaCurve,
    /// Discovery-reported TVL in USD (0 = unknown). Used for ranking/filter
    /// only, never for quote math.
    pub tvl_usd: f64,
    // ── execution-encoding state (populated from on-chain account reads) ──
    /// Token vaults (CL/CPMM pools), when read from chain.
    pub vault_a: Option<[u8; 32]>,
    pub vault_b: Option<[u8; 32]>,
    /// Tick spacing (CL pools).
    pub tick_spacing: Option<u16>,
    /// Current tick index (CL pools).
    pub tick_current: Option<i32>,
    /// Raydium CLMM observation account / CPMM amm_config + observation,
    /// when read from chain (needed by the swap encoders).
    pub observation: Option<[u8; 32]>,
    pub amm_config: Option<[u8; 32]>,
    /// Token programs owning mint_a / mint_b (SPL Token vs Token-2022),
    /// when read from chain. `None` = assume classic SPL Token.
    pub token_program_a: Option<[u8; 32]>,
    pub token_program_b: Option<[u8; 32]>,
}

impl SolanaPool {
    pub fn tokens(&self) -> [TokenId; 2] {
        [TokenId::solana(self.mint_a), TokenId::solana(self.mint_b)]
    }

    /// Index (0/1) of `token` in this pool, if present.
    pub fn side_of(&self, token: TokenId) -> Option<usize> {
        let m = token.as_solana()?;
        if m == self.mint_a {
            Some(0)
        } else if m == self.mint_b {
            Some(1)
        } else {
            None
        }
    }

    /// Virtual reserves `(r_a, r_b)` in base units (f64), the form topology
    /// and the Möbius composition consume:
    /// - CP: vault balances.
    /// - CL: `x = L/√P`, `y = L·√P` with `√P = sqrt_price_x64 / 2^64`
    ///   (price = token_b base units per token_a base unit).
    /// - Linear: rate-encoding reserves `(cap, cap·rate)` so the spot ratio
    ///   `r_b/r_a` equals the mint rate; depth is the cap (see edge caps).
    pub fn virtual_reserves_f64(&self) -> (f64, f64) {
        match self.curve {
            SolanaCurve::ConstantProduct { reserve_a, reserve_b } => {
                (reserve_a as f64, reserve_b as f64)
            }
            SolanaCurve::Concentrated { liquidity, sqrt_price_x64 } => {
                let l = liquidity as f64;
                let sp = sqrt_price_x64 as f64 / 2.0f64.powi(64);
                if !(l > 0.0 && sp > 0.0 && sp.is_finite()) {
                    return (0.0, 0.0);
                }
                (l / sp, l * sp)
            }
            SolanaCurve::Linear { rate01, cap_in_a } => {
                let cap = (cap_in_a as f64).max(1.0);
                (cap, cap * rate01)
            }
        }
    }

    /// Exact-in quote in base units for swapping `dx` of side `in_idx`
    /// (0 = mint_a, 1 = mint_b) into the other side. Fee applied on input
    /// (Raydium/Orca convention). Returns 0 for degenerate inputs and for
    /// the suppressed linear reverse direction; the linear mint direction
    /// errors-by-zero above its cap instead of clamping (a clamped quote
    /// would fabricate size the venue cannot settle — same rule as
    /// `pools::linear`).
    pub fn quote_out(&self, in_idx: usize, dx: u128) -> u128 {
        if dx == 0 || in_idx > 1 {
            return 0;
        }
        let gamma = 1.0 - self.fee_ppm as f64 / 1_000_000.0;
        if !(gamma > 0.0) {
            return 0;
        }
        match self.curve {
            SolanaCurve::Linear { rate01, cap_in_a } => {
                if in_idx != 0 || dx > cap_in_a {
                    return 0;
                }
                (dx as f64 * rate01).floor() as u128
            }
            _ => {
                let (r_a, r_b) = self.virtual_reserves_f64();
                let (r_in, r_out) = if in_idx == 0 { (r_a, r_b) } else { (r_b, r_a) };
                if !(r_in > 0.0 && r_out > 0.0) {
                    return 0;
                }
                let eff = dx as f64 * gamma;
                let out = r_out * eff / (r_in + eff);
                if out.is_finite() && out > 0.0 {
                    out.floor() as u128
                } else {
                    0
                }
            }
        }
    }

    /// Per-direction input caps `(cap_a→b, cap_b→a)` in input base units.
    /// Only the linear leg is capped; its reverse cap is 0 (redeem is not
    /// atomic — see module docs), which suppresses that topology edge.
    pub fn edge_caps(&self) -> Option<(u128, u128)> {
        match self.curve {
            SolanaCurve::Linear { cap_in_a, .. } => Some((cap_in_a, 0)),
            _ => None,
        }
    }

    /// Per-direction atomicity `(a→b, b→a)`.
    pub fn edge_atomic(&self) -> (bool, bool) {
        match self.curve {
            SolanaCurve::Linear { .. } => (true, false),
            _ => (true, true),
        }
    }

    /// Capped-linear leg parameters `(rate, cap)` for a direction, in the
    /// `AnyPool::linear_leg` convention (rate = out base per in base).
    pub fn linear_leg(&self, in_idx: usize) -> Option<(f64, Option<f64>)> {
        match self.curve {
            SolanaCurve::Linear { rate01, cap_in_a } if in_idx == 0 => {
                Some((rate01, Some(cap_in_a as f64)))
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cp_pool() -> SolanaPool {
        SolanaPool {
            id: [1u8; 32],
            venue: SolanaVenue::RaydiumCpmm,
            mint_a: [2u8; 32],
            mint_b: [3u8; 32],
            decimals_a: 9,
            decimals_b: 6,
            fee_ppm: 2500, // 0.25%
            curve: SolanaCurve::ConstantProduct {
                reserve_a: 1_000_000_000_000, // 1000 SOL
                reserve_b: 150_000_000_000,   // 150k USDC
            },
            tvl_usd: 300_000.0,
            vault_a: None,
            vault_b: None,
            tick_spacing: None,
            tick_current: None,
            observation: None,
            amm_config: None,
            token_program_a: None,
            token_program_b: None,
        }
    }

    #[test]
    fn cp_quote_matches_closed_form() {
        let p = cp_pool();
        // 1 SOL in: eff = 0.9975e9; out = 150e9*eff/(1000e9+eff)
        let out = p.quote_out(0, 1_000_000_000);
        let eff: f64 = 1e9 * 0.9975;
        let expected = (150e9 * eff / (1000e9 + eff)).floor() as u128;
        assert_eq!(out, expected);
        assert!(out > 149_000_000 && out < 150_000_000); // ~149.4 USDC
        // Reverse: 150 USDC in -> ~0.997 SOL out (fee both ways).
        let back = p.quote_out(1, 150_000_000);
        assert!(back > 990_000_000 && back < 1_000_000_000, "back={back}");
        assert_eq!(p.quote_out(0, 0), 0);
        assert_eq!(p.quote_out(2, 1_000), 0);
    }

    #[test]
    fn cl_virtual_reserves_from_q64_sqrt_price() {
        // Price 150 USDC/SOL in base units: P = 150e6/1e9 = 0.15, sqrtP≈0.3873.
        let sp = (0.15f64.sqrt() * 2.0f64.powi(64)) as u128;
        let mut p = cp_pool();
        p.venue = SolanaVenue::OrcaWhirlpool;
        p.fee_ppm = 3000;
        p.curve = SolanaCurve::Concentrated { liquidity: 10_000_000_000_000, sqrt_price_x64: sp };
        let (r_a, r_b) = p.virtual_reserves_f64();
        // Spot ratio r_b/r_a must reproduce P.
        assert!((r_b / r_a - 0.15).abs() < 1e-9, "ratio={}", r_b / r_a);
        let out = p.quote_out(0, 1_000_000_000);
        assert!(out > 140_000_000 && out < 150_000_000, "out={out}");
    }

    #[test]
    fn lst_linear_mint_only_capped() {
        let mut p = cp_pool();
        p.venue = SolanaVenue::StakePoolLst;
        p.fee_ppm = 0;
        // SOL -> JitoSOL at 1/1.319 (both 9 decimals), cap 10k SOL.
        p.curve = SolanaCurve::Linear { rate01: 1.0 / 1.319, cap_in_a: 10_000_000_000_000 };
        let out = p.quote_out(0, 1_319_000_000); // 1.319 SOL -> ~1 JitoSOL
        assert!((out as i128 - 1_000_000_000).abs() <= 2, "out={out}");
        assert_eq!(p.quote_out(1, 1_000_000_000), 0); // redeem suppressed
        assert_eq!(p.quote_out(0, 10_000_000_000_001), 0); // above cap
        assert_eq!(p.edge_caps(), Some((10_000_000_000_000, 0)));
        assert_eq!(p.edge_atomic(), (true, false));
        let (r_a, r_b) = p.virtual_reserves_f64();
        assert!((r_b / r_a - 1.0 / 1.319).abs() < 1e-12);
    }
    #[test]
    fn solver_finds_solana_triangle_and_lst_cycle() {
        use crate::loop_solver::{LoopSolver, LoopSolverConfig};
        use crate::pool::AnyPool;
        let mk = |id: u8, a: u8, b: u8, r_a: u128, r_b: u128, venue: SolanaVenue| {
            AnyPool::Solana(SolanaPool {
                id: [id; 32],
                venue,
                mint_a: [a; 32],
                mint_b: [b; 32],
                decimals_a: 9,
                decimals_b: 9,
                fee_ppm: 2500,
                curve: SolanaCurve::ConstantProduct { reserve_a: r_a, reserve_b: r_b },
                tvl_usd: 1_000_000.0,
                vault_a: None,
                vault_b: None,
                tick_spacing: None,
                tick_current: None,
                observation: None,
                amm_config: None,
                token_program_a: None,
                token_program_b: None,
            })
        };
        let deep: u128 = 1_000_000_000_000_000;
        // Triangle A->B->C->A each leg spot 1.05: profitable cycle.
        let pools = vec![
            mk(1, 10, 11, deep, deep * 105 / 100, SolanaVenue::RaydiumCpmm),
            mk(2, 11, 12, deep, deep * 105 / 100, SolanaVenue::OrcaWhirlpool),
            mk(3, 12, 10, deep, deep * 105 / 100, SolanaVenue::RaydiumClmm),
        ];
        let anchor = TokenId::solana([10u8; 32]);
        let sol = LoopSolver::new(&pools, anchor, LoopSolverConfig::default()).solve();
        assert!(!sol.cycles.is_empty(), "expected Solana triangle candidate");
        let (x, gross) = crate::tx_decomposer::analytic_optimal_input(&sol.cycles[0], &pools)
            .expect("analytic optimum");
        assert!(x > alloy::primitives::U256::ZERO && gross > 0.0, "gross={gross}");

        // LST cycle: SOL -(linear mint @1/1.319)-> JitoSOL -(AMM @1.34)-> SOL.
        let mut lst = match mk(4, 10, 13, deep, deep, SolanaVenue::StakePoolLst) {
            AnyPool::Solana(p) => p,
            _ => unreachable!(),
        };
        lst.fee_ppm = 0;
        lst.curve = SolanaCurve::Linear { rate01: 1.0 / 1.319, cap_in_a: deep };
        let pools2 = vec![
            AnyPool::Solana(lst),
            // JitoSOL(13)/SOL(10) AMM pricing JitoSOL at 1.34 SOL (premium).
            mk(5, 13, 10, deep, deep * 134 / 100, SolanaVenue::OrcaWhirlpool),
        ];
        let sol2 = LoopSolver::new(&pools2, anchor, LoopSolverConfig::default()).solve();
        assert!(!sol2.cycles.is_empty(), "expected LST cycle candidate");
        let (_, gross2) = crate::tx_decomposer::analytic_optimal_input(&sol2.cycles[0], &pools2)
            .expect("analytic optimum for LST cycle");
        assert!(gross2 > 0.0, "gross2={gross2}");
    }

}
