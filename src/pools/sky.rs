use alloy::primitives::{Address, TxKind, U256};
use alloy::providers::Provider;
use alloy::rpc::types::{TransactionRequest, TransactionInput};
use futures::future::join_all;
use crate::engine::Chain;
use crate::pool::{Pool, PoolMetadata, DexType, PoolType, QuoteResponse};
use crate::errors::ArlandaError;

/// How a variable-rate Sky-style pool reads its share→asset rate. All variants
/// resolve to "assets per 1e18 shares" (then RAY-scaled). `token0` is the
/// vault/wrapper, `token1` the underlying asset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum RateKind {
    /// ERC-4626 `convertToAssets(shares)` (sel 0x07a2d13a). Exact per-amount.
    ConvertToAssets,
    /// A 1-arg view `f(shares) -> assets` (e.g. Lido `getStETHByWstETH`). Exact.
    OneArg([u8; 4]),
    /// A 0-arg view `f() -> rate` (1e18-scaled assets/1e18 shares, e.g. ether.fi
    /// `getRate`). Quotes use the cached rate (no per-amount exact view).
    NoArg([u8; 4]),
}

impl RateKind {
    /// (4-byte selector, whether it takes a uint256 shares argument).
    fn selector_and_arg(&self) -> ([u8; 4], bool) {
        match self {
            RateKind::ConvertToAssets => ([0x07, 0xa2, 0xd1, 0x3a], true),
            RateKind::OneArg(s) => (*s, true),
            RateKind::NoArg(s) => (*s, false),
        }
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct SkyPool {
    pub chain: Chain,
    pub id: Address,
    pub tokens: [Address; 2],
    pub token0_decimals: u8,
    pub token1_decimals: u8,
    pub reserve0: U256,
    pub reserve1: U256,
    pub fee_ppm: u32,
    pub stale: bool,
    /// Rate for variable-rate pairs (e.g., sUSDS/USDS)
    /// Represented as RAY (1 RAY = 1e27)
    pub rate: Option<U256>,
    /// Which on-chain view supplies the rate (ERC-4626 by default).
    pub rate_kind: RateKind,
}

const RAY: u128 = 1_000_000_000_000_000_000_000_000_000u128;
const ONE_E18: u128 = 1_000_000_000_000_000_000u128;

impl SkyPool {
    #[allow(clippy::too_many_arguments)] // pool constructor needs all fields; a builder would add indirection without clarity gain
    pub fn new(chain: Chain, id: Address, token0: Address, token1: Address, token0_decimals: u8, token1_decimals: u8, reserve0: U256, reserve1: U256, fee_ppm: u32) -> Self {
        Self { chain, id, tokens: [token0, token1], token0_decimals, token1_decimals, reserve0, reserve1, fee_ppm, stale: false, rate: None, rate_kind: RateKind::ConvertToAssets }
    }

    /// Create a 1:1 USDS/USDC pair
    pub fn usds_usdc_pair(chain: Chain, token0: Address, token1: Address, token0_decimals: u8, token1_decimals: u8) -> Self {
        Self { chain, id: Address::ZERO, tokens: [token0, token1],
            token0_decimals,
            token1_decimals,
            reserve0: U256::MAX,
            reserve1: U256::MAX,
            fee_ppm: 0,
            stale: false,
            rate: None,
            rate_kind: RateKind::ConvertToAssets,
        }
    }

    /// Create a sUSDS/USDS-style variable-rate pair. `token0` (the vault/wrapper)
    /// supplies the rate; defaults to ERC-4626 `convertToAssets` — override with
    /// [`with_rate_kind`](Self::with_rate_kind) for non-4626 wrappers (wstETH, etc.).
    pub fn susds_usds_pair(chain: Chain, susds: Address, usds: Address, susds_decimals: u8, usds_decimals: u8, rate: U256) -> Self {
        Self {
            chain,
            id: Address::ZERO,
            tokens: [susds, usds],
            token0_decimals: susds_decimals,
            token1_decimals: usds_decimals,
            reserve0: U256::MAX,
            reserve1: U256::MAX,
            fee_ppm: 0,
            stale: false,
            rate: Some(rate),
            rate_kind: RateKind::ConvertToAssets,
        }
    }

    /// Override the rate-view (for non-ERC-4626 wrappers like wstETH/weETH).
    pub fn with_rate_kind(mut self, rate_kind: RateKind) -> Self {
        self.rate_kind = rate_kind;
        self
    }

    /// Raw eth_call of a vault's rate view. For arg-taking views (4626 / OneArg)
    /// `shares` is the input; for NoArg views it's ignored. Returns the raw
    /// uint256 output.
    async fn rate_view_call<P: Provider>(provider: &P, vault: Address, kind: RateKind, shares: U256) -> Result<U256, ArlandaError> {
        let (sel, has_arg) = kind.selector_and_arg();
        let mut data = sel.to_vec();
        if has_arg {
            data.extend_from_slice(&shares.to_be_bytes::<32>());
        }
        let tx = TransactionRequest {
            to: Some(TxKind::Call(vault)),
            input: TransactionInput::new(data.into()),
            ..Default::default()
        };
        let out = provider.call(tx).await
            .map_err(|e| ArlandaError::RpcError(format!("Sky rate view {:?}: {}", vault, e)))?;
        if out.len() < 32 {
            return Err(ArlandaError::RpcError("Sky rate view returned < 32 bytes".into()));
        }
        Ok(U256::from_be_slice(&out[..32]))
    }

    async fn call_rate_view<P: Provider>(&self, provider: &P, shares: U256) -> Result<U256, ArlandaError> {
        Self::rate_view_call(provider, self.tokens[0], self.rate_kind, shares).await
    }

    pub async fn refresh_many<P: Provider>(provider: &P, pools: &mut [&mut Self]) -> Result<(), ArlandaError> {
        if pools.is_empty() {
            return Ok(());
        }
        // Each variable-rate pool's rate view may be a different selector
        // (convertToAssets / getStETHByWstETH / getRate / …), so we issue
        // per-pool raw eth_calls concurrently rather than one typed multicall.
        // Snapshot (index, token0, rate_kind) read-only, then assign back by index.
        let jobs: Vec<(usize, Address, RateKind)> = pools.iter().enumerate()
            .filter(|(_, p)| p.rate.is_some())
            .map(|(i, p)| (i, p.tokens[0], p.rate_kind))
            .collect();

        if !jobs.is_empty() {
            let results = join_all(jobs.iter().map(|&(i, addr, kind)| async move {
                (i, Self::rate_view_call(provider, addr, kind, U256::from(ONE_E18)).await)
            })).await;
            for (i, r) in results {
                match r {
                    Ok(raw) => { pools[i].rate = Some(raw * U256::from(1_000_000_000u128)); pools[i].stale = false; }
                    Err(_) => { pools[i].stale = true; }
                }
            }
        }

        // Fixed-rate pools are always fresh.
        for pool in pools.iter_mut() {
            if pool.rate.is_none() {
                pool.stale = false;
            }
        }
        Ok(())
    }

    pub async fn refresh<P: Provider>(&mut self, provider: &P) -> Result<(), ArlandaError> {
        if self.rate.is_some() {
            match self.call_rate_view(provider, U256::from(ONE_E18)).await {
                Ok(raw) => {
                    self.rate = Some(raw * U256::from(1_000_000_000u128));
                    self.stale = false;
                }
                Err(e) => {
                    tracing::warn!("Failed to refresh Sky rate for {:?}: {:?}", self.tokens[0], e);
                    self.stale = true;
                }
            }
        } else {
            self.stale = false;
        }
        Ok(())
    }

    pub async fn balance_of<P: Provider>(&self, _provider: &P, token: Address) -> Result<U256, ArlandaError> {
        if token == self.tokens[0] { Ok(self.reserve0) }
        else if token == self.tokens[1] { Ok(self.reserve1) }
        else { Err(ArlandaError::UnsupportedPair(token, Address::ZERO)) }
    }
}

impl SkyPool {
    pub async fn eth_call_quote<P: Provider>(&self, provider: &P, token_in: Address, _token_out: Address, amount_in: U256) -> Result<QuoteResponse, ArlandaError> {
        let fee = U256::ZERO;
        if let Some(rate) = self.rate {
            let (_, has_arg) = self.rate_kind.selector_and_arg();
            let amount_out = if token_in == self.tokens[0] {
                // shares -> assets. Arg-taking views (4626/OneArg) give an exact
                // per-amount quote; NoArg views fall back to the cached rate.
                if has_arg {
                    self.call_rate_view(provider, amount_in).await?
                } else {
                    (amount_in * rate) / U256::from(RAY)
                }
            } else {
                // assets -> shares: inverse of the cached rate (no exact view).
                (amount_in * U256::from(RAY)) / rate
            };
            return Ok(QuoteResponse { amount_out, fee, price_impact_bps: 0 });
        }
        let amount_out = if token_in == self.tokens[0] {
            if self.token0_decimals >= self.token1_decimals {
                amount_in / U256::from(10u128.pow((self.token0_decimals - self.token1_decimals) as u32))
            } else {
                amount_in * U256::from(10u128.pow((self.token1_decimals - self.token0_decimals) as u32))
            }
        } else {
            if self.token1_decimals >= self.token0_decimals {
                amount_in / U256::from(10u128.pow((self.token1_decimals - self.token0_decimals) as u32))
            } else {
                amount_in * U256::from(10u128.pow((self.token0_decimals - self.token1_decimals) as u32))
            }
        };
        Ok(QuoteResponse { amount_out, fee, price_impact_bps: 0 })
    }
}

impl Pool for SkyPool {
    fn tokens(&self) -> Vec<crate::token_id::TokenId> { self.tokens.iter().map(|t| crate::token_id::TokenId::evm(*t)).collect() }
    fn quote_swap(&self, token_in: Address, token_out: Address, amount_in: U256) -> Result<QuoteResponse, ArlandaError> {
        if !self.supports_pair(token_in, token_out) {
            return Err(ArlandaError::Internal("Token pair not supported in this pool".to_string()));
        }

        let fee = U256::ZERO;

        if let Some(rate) = self.rate {
            // sUSDS/USDS variable rate swap
            // rate is in RAY (1 RAY = 1e27)
            let amount_out = if token_in == self.tokens[0] {
                // sUSDS -> USDS: (sUSDS amount * rate) / 1e27 = USDS amount
                // Actually Sky rate is usually Assets per Share.
                // convertToAssets(shares) = shares * rate / 1e18 (if decimals are 18)
                // In my refresh(): self.rate = resp * 1e9, where resp is convertToAssets(1e18).
                // So self.rate is assets per 1e18 shares, scaled by 1e9 to be RAY.
                // amount_out = amount_in * rate / RAY
                (amount_in * rate) / U256::from(RAY)
            } else {
                // USDS -> sUSDS: (USDS amount * 1e27) / rate = sUSDS amount
                (amount_in * U256::from(RAY)) / rate
            };

            return Ok(QuoteResponse {
                amount_out,
                fee,
                price_impact_bps: 0,
            });
        }

        // 1:1 pair (USDS/USDC)
        let amount_out = if token_in == self.tokens[0] {
            // token0 -> token1 (e.g. USDS 18 dec -> USDC 6 dec)
            if self.token0_decimals >= self.token1_decimals {
                amount_in / U256::from(10u128.pow((self.token0_decimals - self.token1_decimals) as u32))
            } else {
                amount_in * U256::from(10u128.pow((self.token1_decimals - self.token0_decimals) as u32))
            }
        } else {
            // token1 -> token0 (e.g. USDC 6 dec -> USDS 18 dec)
            if self.token1_decimals >= self.token0_decimals {
                amount_in / U256::from(10u128.pow((self.token1_decimals - self.token0_decimals) as u32))
            } else {
                amount_in * U256::from(10u128.pow((self.token0_decimals - self.token1_decimals) as u32))
            }
        };

        Ok(QuoteResponse {
            amount_out,
            fee,
            price_impact_bps: 0,
        })
    }

    fn supports_pair(&self, token_in: Address, token_out: Address) -> bool {
        (token_in == self.tokens[0] && token_out == self.tokens[1]) ||
        (token_in == self.tokens[1] && token_out == self.tokens[0])
    }

    fn metadata(&self) -> PoolMetadata {
        PoolMetadata {
            id: self.id,
            dex_type: DexType::Sky,
            tokens: [self.tokens[0], self.tokens[1]],
            token0_decimals: self.token0_decimals,
            token1_decimals: self.token1_decimals,
            fee_ppm: self.fee_ppm,
        }
    }

    fn pool_type(&self) -> PoolType {
        PoolType::AMM
    }

    fn is_stale(&self) -> bool {
        self.stale
    }

    fn reserves(&self) -> (U256, U256) {
        (self.reserve0, self.reserve1)
    }

    fn compute_delta(&self, p0: f64, p1: f64) -> (f64, f64) {
        let target_rate = if let Some(rate) = self.rate {
            // sUSDS/USDS. rate is assets per share in RAY.
            crate::pool::u256_to_f64(rate) / (RAY as f64)
        } else {
            // USDS/USDC. 1:1 in terms of "human" units.
            10.0f64.powi(self.token1_decimals as i32 - self.token0_decimals as i32)
        };

        if !p0.is_finite() || !p1.is_finite() || p1 <= 0.0 { return (0.0, 0.0); }
        let current_rate = p0 / p1;
        
        // SkyPool is a fixed-rate bridge. Modeling it as an AMM with finite liquidity
        // helps the solver converge, but it must be small enough to avoid unrealistic trades.
        // We use a small virtual liquidity (e.g., 10 tokens) to ensure it stays near the target rate.
        let virtual_liquidity = 10.0 * 10.0f64.powi(self.token0_decimals as i32); 
        
        let ratio = target_rate / current_rate;
        // Use a linear approximation for small deviations to improve stability
        let delta_x = virtual_liquidity * (ratio - 1.0);
        let delta_y = -delta_x * target_rate;

        if delta_x.abs() > 1e25 {
            tracing::warn!("SkyPool extreme delta: id={:?}, p0={:.4e}, p1={:.4e}, target={:.4e}, dx={:.4e}, dy={:.4e}", 
                self.id, p0, p1, target_rate, delta_x, delta_y);
        }

        (delta_x, delta_y)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::Chain;

    #[test]
    fn test_sky_usds_usdc_quote() {
        let usds = crate::constants::USDS_ADDRESS;
        let usdc = crate::constants::USDC_ADDRESS;
        let pool = SkyPool::usds_usdc_pair(Chain::Ethereum, usds, usdc, 18, 6);

        // 1 USDS (18 dec) -> USDC (6 dec)
        let amount_in = U256::from(10u128.pow(18));
        let res = pool.quote_swap(usds, usdc, amount_in).unwrap();
        assert_eq!(res.amount_out, U256::from(10u128.pow(6)));

        // 1 USDC (6 dec) -> USDS (18 dec)
        let amount_in_2 = U256::from(10u128.pow(6));
        let res_2 = pool.quote_swap(usdc, usds, amount_in_2).unwrap();
        assert_eq!(res_2.amount_out, U256::from(10u128.pow(18)));
    }

    #[test]
    fn test_sky_susds_usds_quote() {
        let susds = crate::constants::SUSDS_ADDRESS;
        let usds = crate::constants::USDS_ADDRESS;

        // Rate: 1.1 USDS per sUSDS
        let rate = U256::from(11) * U256::from(RAY) / U256::from(10);
        let pool = SkyPool::susds_usds_pair(Chain::Ethereum, susds, usds, 18, 18, rate);

        // 1 sUSDS -> 1.1 USDS
        let amount_in = U256::from(10u128.pow(18));
        let res = pool.quote_swap(susds, usds, amount_in).unwrap();
        assert_eq!(res.amount_out, U256::from(11) * U256::from(10u128.pow(17)));
    }
}
