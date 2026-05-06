use alloy::primitives::{Address, U256};
use alloy::sol;
use alloy::providers::Provider;
use crate::engine::Chain;
use crate::pool::{Pool, PoolMetadata, DexType, PoolType, QuoteResponse};
use crate::errors::ArlandaError;

sol! {
    #[sol(rpc)]
    interface ISkyPool {
        function getRate(address asset) external view returns (uint256);
        function totalSupply(address asset) external view returns (uint256);
    }
}

#[derive(Debug, Clone)]
pub struct SkyPool {
    pub chain: Chain,
    pub id: Address,
    pub token0: Address,
    pub token1: Address,
    pub reserve0: U256,
    pub reserve1: U256,
    pub fee_bps: u32,
    pub stale: bool,
    /// Rate for variable-rate pairs (e.g., sUSDS/USDS)
    /// Represented as RAY (1 RAY = 1e27)
    pub rate: Option<U256>,
}

const RAY: u128 = 1_000_000_000_000_000_000_000_000_000u128;

impl SkyPool {
    pub fn new(chain: Chain, id: Address, token0: Address, token1: Address, reserve0: U256, reserve1: U256, fee_bps: u32) -> Self {
        Self { chain, id, token0, token1, reserve0, reserve1, fee_bps, stale: false, rate: None }
    }

    /// Create a 1:1 USDS/USDC pair
    pub fn usds_usdc_pair(chain: Chain, token0: Address, token1: Address) -> Self {
        Self {
            chain,
            id: Address::ZERO,
            token0,
            token1,
            reserve0: U256::MAX,
            reserve1: U256::MAX,
            fee_bps: 0,
            stale: false,
            rate: None,
        }
    }

    /// Create a sUSDS/USDS pair with variable rate
    pub fn susds_usds_pair(chain: Chain, susds: Address, usds: Address, rate: U256) -> Self {
        Self {
            chain,
            id: Address::ZERO,
            token0: susds,
            token1: usds,
            reserve0: U256::MAX,
            reserve1: U256::MAX,
            fee_bps: 0,
            stale: false,
            rate: Some(rate),
        }
    }

    pub async fn refresh_many<P: Provider>(_provider: &P, pools: &mut [&mut Self]) -> Result<(), ArlandaError> {
        if pools.is_empty() {
            return Ok(());
        }

        for pool in pools.iter_mut() {
            pool.stale = false;
        }

        Ok(())
    }

    pub async fn refresh<P: Provider>(&mut self, _provider: &P) -> Result<(), ArlandaError> {
        self.stale = false;
        Ok(())
    }

    pub async fn balance_of<P: Provider>(&self, _provider: &P, token: Address) -> Result<U256, ArlandaError> {
        if token == self.token0 { Ok(self.reserve0) }
        else if token == self.token1 { Ok(self.reserve1) }
        else { Err(ArlandaError::UnsupportedPair(token, Address::ZERO)) }
    }
}

impl Pool for SkyPool {
    fn quote_swap(&self, token_in: Address, token_out: Address, amount_in: U256) -> Result<QuoteResponse, ArlandaError> {
        if !self.supports_pair(token_in, token_out) {
            return Err(ArlandaError::Internal("Token pair not supported in this pool".to_string()));
        }

        let fee = U256::ZERO;

        if let Some(rate) = self.rate {
            // sUSDS/USDS variable rate swap
            // rate is in RAY (1 RAY = 1e27)
            let amount_out = if token_in == self.token0 {
                // sUSDS -> USDS: divide by rate (sUSDS amount / rate = USDS amount)
                (amount_in * U256::from(RAY)) / rate
            } else {
                // USDS -> sUSDS: multiply by rate (USDS amount * rate = sUSDS amount)
                (amount_in * rate) / U256::from(RAY)
            };

            return Ok(QuoteResponse {
                amount_out,
                fee,
                price_impact_bps: 0,
            });
        }

        Ok(QuoteResponse {
            amount_out: amount_in,
            fee,
            price_impact_bps: 0,
        })
    }

    fn supports_pair(&self, token_in: Address, token_out: Address) -> bool {
        (token_in == self.token0 && token_out == self.token1) ||
        (token_in == self.token1 && token_out == self.token0)
    }

    fn metadata(&self) -> PoolMetadata {
        PoolMetadata {
            id: self.id,
            dex_type: DexType::Sky,
            token0: self.token0,
            token1: self.token1,
            fee_bps: self.fee_bps,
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
        (p1 - p0, (p1 - p0) / p0)
    }
}
