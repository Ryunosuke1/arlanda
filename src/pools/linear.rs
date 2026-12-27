//! Generalized linear-rate (mint/redeem) edge: ERC-4626 vaults, PSM 1:1
//! converters, LST/LRT wrappers, Aave aTokens.
//!
//! A linear leg is the degenerate Möbius transform `out = rate · x` (q = 0 in
//! `out = p·x/(q·x + r)`), bounded by a per-direction input cap and annotated
//! with a per-direction atomicity flag (whether the leg settles inside one
//! transaction — e.g. an ERC-4626 deposit does, an Ethena sUSDe redeem with
//! its cooldown does not). The cycle optimizer composes it exactly like the
//! capped [`LiquidationPool`](crate::pools::LiquidationPool) leg and evaluates
//! cap-boundary candidates (see `tx_decomposer::analytic_optimal_input`):
//! cycle profit is concave piecewise in the input, with kinks where a linear
//! leg saturates, so the optimum is the interior stationary point or a cap
//! boundary.
//!
//! This generalizes the older synthetic legs:
//! - [`SkyPool`](crate::pools::SkyPool) modelled the same venues but with
//!   `reserves = (MAX, MAX)` (so topology saw a 1:1 spot regardless of the
//!   vault rate), a shared pool id of `0x0` for every leg (so pool-id lookups
//!   resolved to the first Sky leg), no caps, and no atomicity. `LinearPool`
//!   carries a unique id (the venue contract), rate-encoding virtual
//!   reserves, caps, and atomic flags. `SkyPool` remains for compatibility
//!   but discovery now emits `LinearPool`.
//! - [`IdentityPool`](crate::pools::IdentityPool) is the rate = 1 special
//!   case with balance caps; a PSM leg is that plus fees and venue caps.
//! - [`LiquidationPool`](crate::pools::LiquidationPool) is the one-directional
//!   capped special case (reverse rate 0).
//!
//! Rate convention: `rate01_e18` is token1 base units out per 1e18 token0
//! base units in (so `out = in · rate01_e18 / 1e18` at any decimals), and
//! symmetrically for `rate10_e18`. Rates are NET of venue fees (measured via
//! `previewDeposit`/`previewRedeem` where available), so `fee_ppm` stays 0
//! and topology must not apply a second fee.
//!
//! Cap convention: `cap_in[0]` is the max token0 input for the 0→1 direction
//! in token0 base units (`U256::MAX` = uncapped/unknown). A quote above the
//! cap ERRORS (`InsufficientLiquidity`) rather than clamping: real venues
//! revert above `maxDeposit`/available liquidity, and a clamped quote would
//! fabricate profit at sizes the venue cannot settle. The analytic optimizer
//! sizes at or below the boundary instead.

use alloy::primitives::{Address, TxKind, U256};
use alloy::providers::Provider;
use alloy::rpc::types::{TransactionInput, TransactionRequest};
use alloy::sol;
use futures::future::join_all;

use crate::engine::Chain;
use crate::errors::ArlandaError;
use crate::pool::{DexType, Pool, PoolMetadata, PoolType, QuoteResponse};

sol! {
    #[sol(rpc)]
    interface IERC4626 {
        function convertToAssets(uint256 shares) external view returns (uint256);
        function convertToShares(uint256 assets) external view returns (uint256);
        function previewDeposit(uint256 assets) external view returns (uint256);
        function previewRedeem(uint256 shares) external view returns (uint256);
        function maxDeposit(address receiver) external view returns (uint256);
        function totalAssets() external view returns (uint256);
        function totalSupply() external view returns (uint256);
    }
    #[sol(rpc)]
    interface IERC20 {
        function balanceOf(address account) external view returns (uint256);
        function totalSupply() external view returns (uint256);
    }
    #[sol(rpc)]
    interface ILitePsm {
        function tin() external view returns (uint256);
        function tout() external view returns (uint256);
        function buf() external view returns (uint256);
        function pocket() external view returns (address);
    }
    /// Aave V3 Pool (current ReserveData layout: `id` precedes the token
    /// addresses and three accounting fields trail — 15 words total).
    #[sol(rpc)]
    interface IAaveV3Pool {
        struct ReserveConfigurationMap { uint256 data; }
        struct ReserveData {
            ReserveConfigurationMap configuration;
            uint128 liquidityIndex;
            uint128 currentLiquidityRate;
            uint128 variableBorrowIndex;
            uint128 currentVariableBorrowRate;
            uint128 currentStableBorrowRate;
            uint40 lastUpdateTimestamp;
            uint16 id;
            address aTokenAddress;
            address stableDebtTokenAddress;
            address variableDebtTokenAddress;
            address interestRateStrategyAddress;
            uint128 accruedToTreasury;
            uint128 unbacked;
            uint128 isolationModeTotalDebt;
        }
        function getReservesList() external view returns (address[] memory);
        function getReserveData(address asset) external view returns (ReserveData memory);
    }
    /// Rocket Pool rETH token (rate + burn collateral).
    #[sol(rpc)]
    interface IRocketTokenReth {
        function getExchangeRate() external view returns (uint256);
        function getTotalCollateral() external view returns (uint256);
    }
    /// Rocket Pool deposit pool + DAO deposit settings.
    #[sol(rpc)]
    interface IRocketDepositPool {
        function getMaximumDepositAmount() external view returns (uint256);
    }
    #[sol(rpc)]
    interface IRocketSettingsDeposit {
        function getDepositFee() external view returns (uint256);
        function getDepositEnabled() external view returns (bool);
    }
    /// Spark PSM3 (L2 Peg Stability Module): swaps among USDS / sUSDS /
    /// USDC at the SSR-accrued rate, no explicit fee. `previewSwapExactIn`
    /// is the exact quote; USDC sits in `pocket`, USDS/sUSDS in the PSM3
    /// contract itself.
    #[sol(rpc)]
    interface IPsm3 {
        function previewSwapExactIn(address assetIn, address assetOut, uint256 amountIn)
            external view returns (uint256 amountOut);
        function pocket() external view returns (address);
    }
    /// Compound III Comet (single-base-asset market). The Comet token
    /// balance is present value: supply(base, x) credits x of balance,
    /// withdraw(base, x) debits x — a 1:1 nominal leg like an aToken.
    #[sol(rpc)]
    interface IComet {
        function isSupplyPaused() external view returns (bool);
        function isWithdrawPaused() external view returns (bool);
    }
    /// Mantle LSP staking (mETH): rate views on the staking contract.
    #[sol(rpc)]
    interface IMantleStaking {
        function ethToMETH(uint256 ethAmount) external view returns (uint256);
        function mETHToETH(uint256 mETHAmount) external view returns (uint256);
    }
    /// Kelp LRTDepositPool (rsETH): mint quote; the native-ETH asset key
    /// is the `0xEeee…EEeE` pseudo-address (verified on-chain
    /// 2026-12-28: `getRsETHAmountToMint(0xEeee…, 1e18)` answers,
    /// `address(0)` reverts AssetOracleNotSupported).
    #[sol(rpc)]
    interface IKelpDepositPool {
        function getRsETHAmountToMint(address asset, uint256 amount)
            external view returns (uint256);
    }
}

/// Kelp's native-ETH asset key in `getRsETHAmountToMint`.
pub const KELP_ETH_ASSET: Address =
    alloy::primitives::address!("EeeeeEeeeEeEeeEeEeEeeEEEeeeeEeeeeeeeEEeE");

pub const ONE_E18: u128 = 1_000_000_000_000_000_000;

/// What venue a linear leg wraps — selects refresh reads and the execution
/// encoding. `tokens[0]` is the share/wrapper/aToken side and `tokens[1]`
/// the underlying/asset side, except PSM/converter legs where the order is
/// documented per variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum LinearKind {
    /// ERC-4626 vault: tokens = [share, asset], id = vault.
    Erc4626,
    /// Wrap/unwrap token with a custom rate view (wstETH, weETH):
    /// tokens = [wrapper, underlying], id = wrapper. Executable via the
    /// router's wrap sentinel.
    Wrap,
    /// LST/LRT rate known from a view but mint/redeem is NOT on-chain
    /// executable at all (cbETH: mint/burn are Coinbase-minter-only, no
    /// deposit/redemption function, contract holds no ETH): detection only,
    /// atomic = [false, false]. tokens = [lst, underlying], id = lst.
    RateOnly,
    /// Rocket Pool rETH: tokens = [rETH, WETH], id = rETH. Mint is NOT on
    /// the token (no wrap/deposit selector): WETH.withdraw → native ETH →
    /// `deposit_pool.deposit{value}` (deposit fee + min/max from `settings`);
    /// redeem is `rETH.burn` → native ETH → WETH.deposit, bounded by
    /// `getTotalCollateral`. Executable via router sentinel 23
    /// (SWAP_ROCKET_RETH); the wrap sentinel (9) cannot express the
    /// native-ETH value legs (Call3 carries no value).
    RocketReth { deposit_pool: Address, settings: Address },
    /// Maker/Sky LitePSM: tokens = [DAI, gem], id = PSM contract.
    LitePsm,
    /// Sky DaiUsds 1:1 converter: tokens = [USDS, DAI], id = converter.
    DaiUsds,
    /// Aave V3 aToken: tokens = [aToken, underlying], id = aToken.
    /// Supply (`Pool.supply(underlying, amt, router, 0)`, needs approval) /
    /// withdraw (`Pool.withdraw(underlying, amt, router)`, burns the
    /// router's aTokens) via router sentinel 22 (SWAP_AAVE). NOTE scaled-
    /// balance rounding: supplying `amt` can mint `amt - 1` wei of aToken
    /// balance, so the router withdraws `min(amountIn, balance)` (fixed) /
    /// `type(uint256).max` (dynamic) — an exact-amount withdraw reverts
    /// (measured on mainnet aWETH, 2026-12-15).
    AaveAToken { pool: Address },
    /// Spark PSM3 pair leg: tokens = [assetA, assetB] (any two of
    /// USDS/sUSDS/USDC). One LinearPool per pair (3 per chain); the pool
    /// id is a synthetic per-pair hash (engine dedupe is by pool id, so
    /// sharing the PSM3 contract as id would drop 2 of 3 legs) and the
    /// contract address rides in the variant. Rate from
    /// `previewSwapExactIn` (SSR accrual for sUSDS pairs, par for
    /// USDS↔USDC); cap from the output asset actually held by PSM3 +
    /// pocket. Executable via router sentinel 27 (SWAP_PSM3).
    Psm3 { psm: Address },
    /// Compound III Comet base-asset leg: tokens = [comet, baseToken],
    /// id = comet (the cToken IS the Comet contract). 1:1 present-value
    /// nominal; withdraw cap = min(totalSupply, base liquidity held),
    /// supply uncapped unless paused. Executable via router sentinel 28
    /// (SWAP_COMET): supply(base, amt) / withdraw(base, amt).
    Comet,
    /// LST primary mint (stETH `submit`, frxETH via frxETHMinter
    /// `submit`): tokens = [lst, WETH], id = lst. Mint is 1:1 and atomic
    /// (WETH.withdraw → submit{value}); redeem is NOT atomic (stETH
    /// withdrawal queue; frxETH has no direct redeem), so atomic =
    /// [false, true] and the lst→WETH direction is detection-only at par.
    /// `minter` = ZERO means submit lives on the lst token itself (stETH,
    /// `submit(address)`); otherwise `minter.submit()` (frxETH).
    /// Executable via router sentinel 29 (SWAP_LST_MINT), mint only.
    LstMint { minter: Address },
    /// Wrapped-native wrap/unwrap (WETH9-style `deposit()`/`withdraw()`):
    /// tokens = [wrapped, address(0) native], id = wrapped. This is the
    /// leg that connects V4 native-currency pools (currency0 = address(0)
    /// in the graph) to wrapped-native pools — without it the native
    /// node only reaches other native pools and no WETH-start cycle can
    /// include a native pool. 1:1 both ways, atomic both ways; unwrap
    /// cap = native balance held by the wrapper contract, wrap uncapped.
    /// Executable via router sentinel 31 (SWAP_WRAPPED_NATIVE) /
    /// Dragon Kind 20. Only emitted on chains whose wrapper is verified
    /// WETH9-style (`constants::wrapped_native`).
    WrappedNative,
    /// LST/LRT primary stake at a non-par rate (mETH via Mantle LSP
    /// `stake{value}(min)`, rsETH via Kelp `depositETH{value}(min, "")`):
    /// tokens = [lst, WETH], id = lst. Mint rate is measured from the
    /// staking contract's own quote views (`ethToMETH`/`mETHToETH`,
    /// `getRsETHAmountToMint(0xEeee…, ·)`); redeem is NOT atomic
    /// (unstake/withdrawal queue), so atomic = [false, true] and the
    /// lst→WETH direction is detection-only at the measured rate.
    /// Executable via router sentinel 32 (SWAP_LST_STAKE) / Dragon
    /// Kind 21, mint only.
    LstStake { staking: Address, mode: StakeMode },
}

/// Which staking-contract mint interface a [`LinearKind::LstStake`] leg
/// uses. The discriminant is the on-chain payload mode (sentinel 32 /
/// Dragon Kind 21 data), keep in sync with both contracts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[repr(u8)]
pub enum StakeMode {
    /// Mantle LSP: `staking.stake{value}(0)`, rate views
    /// `ethToMETH(uint256)` / `mETHToETH(uint256)` on the staking contract.
    Mantle = 0,
    /// Kelp: `staking.depositETH{value}(0, "")`, mint quote
    /// `getRsETHAmountToMint(0xEeee…EEeE, uint256)` on the deposit pool.
    Kelp = 1,
}

/// How the share→asset rate is read on refresh.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum LinearRateSource {
    /// Rate is fixed by construction (PSM 1:1 modulo tin/tout, DaiUsds 1:1,
    /// aToken 1:1 nominal). Refresh only updates caps (and PSM fees).
    Fixed,
    /// ERC-4626 `previewRedeem`/`previewDeposit` (fee-inclusive), falling
    /// back to `convertToAssets`/`convertToShares` for the rate when a
    /// preview returns 0 (paused vault — cap is then 0 in that direction).
    Erc4626Preview,
    /// 1-arg views `f(amount) -> amount` in each direction (wstETH
    /// `getStETHByWstETH` / `getWstETHByStETH`). Exact per-amount quotes.
    OneArg { fwd: [u8; 4], rev: Option<[u8; 4]> },
    /// 0-arg view `f() -> rate` (1e18-scaled asset per 1e18 shares; weETH
    /// `getRate`, rETH `getExchangeRate`, cbETH `exchangeRate`).
    NoArg([u8; 4]),
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct LinearPool {
    pub chain: Chain,
    /// Unique venue id: vault / wrapper / PSM / converter / aToken address.
    pub id: Address,
    pub kind: LinearKind,
    pub rate_source: LinearRateSource,
    pub tokens: [Address; 2],
    pub token0_decimals: u8,
    pub token1_decimals: u8,
    /// Token1 base out per 1e18 token0 base in (net of fees).
    pub rate01_e18: U256,
    /// Token0 base out per 1e18 token1 base in (net of fees).
    pub rate10_e18: U256,
    /// Max input per direction in that direction's input-token base units:
    /// `cap_in[0]` bounds 0→1, `cap_in[1]` bounds 1→0. `U256::MAX` = uncapped.
    pub cap_in: [U256; 2],
    /// Whether each direction settles atomically in one tx:
    /// `atomic[0]` for 0→1, `atomic[1]` for 1→0.
    pub atomic: [bool; 2],
    pub stale: bool,
}

/// `10^dec` as U256 (dec ≤ 36 in practice; saturates beyond).
fn unit(dec: u8) -> U256 {
    U256::from(10u128).pow(U256::from(dec.min(36)))
}

/// Scale a measured `out` for `unit_in` input into the per-1e18 rate:
/// `rate_e18 = out · 1e18 / unit_in`, computed divide-first when the unit is
/// large to avoid overflow (units here are ≤ 1e18, so the multiply is safe
/// for any realistic `out`).
fn rate_e18(out: U256, unit_in: U256) -> U256 {
    if unit_in.is_zero() {
        return U256::ZERO;
    }
    out.saturating_mul(U256::from(ONE_E18)) / unit_in
}

/// rETH mint rate (WETH→rETH, per-1e18) net of the Rocket Pool deposit
/// fee: `rate10 = (1e36 / rate01) · (1 − fee)`, fee 1e18-scaled
/// (measured 0.0005e18 = 5bps on 2026-12-15; a 0.1 ETH deposit minted
/// exactly `0.1·(1−fee)/rate01` rETH in eth_call simulation). The old
/// RateOnly reciprocal overstated mint output by the fee.
fn rocket_mint_rate_e18(rate01_e18: U256, deposit_fee_e18: U256) -> U256 {
    if rate01_e18.is_zero() {
        return U256::ZERO;
    }
    let wad = U256::from(ONE_E18);
    let gross = wad.saturating_mul(wad) / rate01_e18;
    gross.saturating_mul(wad.saturating_sub(deposit_fee_e18.min(wad))) / wad
}

/// Max rETH burnable against `collateral_eth` of liquid ETH:
/// `cap = collateral · 1e18 / rate01` (both 18-dec). Collateral was 19 wei
/// on 2026-12-15 ⇒ cap ≈ 16 wei — the redeem direction is correctly
/// suppressed by cap until collateral returns, not by a missing sentinel.
fn rocket_burn_cap(collateral_eth: U256, rate01_e18: U256) -> U256 {
    if rate01_e18.is_zero() {
        return U256::ZERO;
    }
    collateral_eth.saturating_mul(U256::from(ONE_E18)) / rate01_e18
}

/// Max input (in-token base units) whose linear output fits in
/// `avail_out` of output-token base units at `rate_e18`:
/// `cap = avail_out · 1e18 / rate`. Zero rate ⇒ zero cap.
fn cap_from_avail(avail_out: U256, rate_e18: U256) -> U256 {
    if rate_e18.is_zero() {
        return U256::ZERO;
    }
    avail_out.saturating_mul(U256::from(ONE_E18)) / rate_e18
}

/// 1:1 human-unit rate between two decimal scales, as (rate01_e18, rate10_e18).
fn par_rates(dec0: u8, dec1: u8) -> (U256, U256) {
    // out1_base per 1e18 in0_base at par = 1e18 · 10^(dec1-dec0).
    let r01 = rate_e18(unit(dec1), unit(dec0));
    let r10 = rate_e18(unit(dec0), unit(dec1));
    (r01, r10)
}

impl LinearPool {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        chain: Chain,
        id: Address,
        kind: LinearKind,
        rate_source: LinearRateSource,
        token0: Address,
        token1: Address,
        token0_decimals: u8,
        token1_decimals: u8,
        atomic: [bool; 2],
    ) -> Self {
        // Seed at par; the pool is stale until the first refresh measures the
        // real rate/caps, so topology never prices off the seed.
        let (rate01_e18, rate10_e18) = par_rates(token0_decimals, token1_decimals);
        Self {
            chain,
            id,
            kind,
            rate_source,
            tokens: [token0, token1],
            token0_decimals,
            token1_decimals,
            rate01_e18,
            rate10_e18,
            cap_in: [U256::MAX, U256::MAX],
            atomic,
            stale: true,
        }
    }

    /// Direction index for a token pair: 0 for token0→token1, 1 for reverse.
    fn direction(&self, token_in: Address, token_out: Address) -> Option<usize> {
        if token_in == self.tokens[0] && token_out == self.tokens[1] {
            Some(0)
        } else if token_in == self.tokens[1] && token_out == self.tokens[0] {
            Some(1)
        } else {
            None
        }
    }

    /// (rate_e18, cap_in, atomic) for a direction index.
    pub fn leg(&self, dir: usize) -> (U256, U256, bool) {
        if dir == 0 {
            (self.rate01_e18, self.cap_in[0], self.atomic[0])
        } else {
            (self.rate10_e18, self.cap_in[1], self.atomic[1])
        }
    }

    /// Linear-leg parameters for `token_in → token_out` as f64
    /// (out_base per in_base, cap in in_base units if finite).
    pub fn leg_f64(&self, token_in: Address, token_out: Address) -> Option<(f64, Option<f64>)> {
        let dir = self.direction(token_in, token_out)?;
        let (rate, cap, _) = self.leg(dir);
        let rate_f = crate::pool::u256_to_f64(rate) / 1e18;
        if !(rate_f.is_finite() && rate_f > 0.0) {
            return None;
        }
        let cap_f = if cap == U256::MAX {
            None
        } else {
            Some(crate::pool::u256_to_f64(cap))
        };
        Some((rate_f, cap_f))
    }

    fn quote_dir(&self, dir: usize, amount_in: U256) -> Result<QuoteResponse, ArlandaError> {
        let (rate, cap, _) = self.leg(dir);
        if amount_in > cap {
            return Err(ArlandaError::InsufficientLiquidity);
        }
        if rate.is_zero() {
            return Err(ArlandaError::InsufficientLiquidity);
        }
        let amount_out = amount_in.saturating_mul(rate) / U256::from(ONE_E18);
        Ok(QuoteResponse { amount_out, fee: U256::ZERO, price_impact_bps: 0 })
    }

    /// Raw eth_call of a rate view on `target`; returns the first word.
    async fn raw_view<P: Provider>(
        provider: &P,
        target: Address,
        selector: [u8; 4],
        arg: Option<U256>,
    ) -> Result<U256, ArlandaError> {
        let mut data = selector.to_vec();
        if let Some(a) = arg {
            data.extend_from_slice(&a.to_be_bytes::<32>());
        }
        let tx = TransactionRequest {
            to: Some(TxKind::Call(target)),
            input: TransactionInput::new(data.into()),
            ..Default::default()
        };
        let out = provider
            .call(tx)
            .await
            .map_err(|e| ArlandaError::RpcError(format!("linear rate view {target:?}: {e}")))?;
        if out.len() < 32 {
            return Err(ArlandaError::RpcError("linear rate view returned < 32 bytes".into()));
        }
        Ok(U256::from_be_slice(&out[..32]))
    }

    /// Refresh rate + caps from chain state. On any RPC failure the pool is
    /// marked stale (topology drops it) rather than pricing off old state.
    pub async fn refresh<P: Provider>(&mut self, provider: &P) -> Result<(), ArlandaError> {
        match self.refresh_inner(provider).await {
            Ok(()) => {
                self.stale = false;
                Ok(())
            }
            Err(e) => {
                self.stale = true;
                Err(e)
            }
        }
    }

    async fn refresh_inner<P: Provider>(&mut self, provider: &P) -> Result<(), ArlandaError> {
        let rpc = |e: &dyn std::fmt::Display| ArlandaError::RpcError(e.to_string());
        match self.kind {
            LinearKind::Erc4626 => {
                let vault = IERC4626::new(self.id, provider);
                let (u0, u1) = (unit(self.token0_decimals), unit(self.token1_decimals));
                // Sentinel receiver for maxDeposit: some vaults (scrvUSD)
                // return 0 for the zero address / themselves but MAX for a
                // generic receiver; a fresh receiver also sees the full
                // per-user cap headroom. maxRedeem/maxWithdraw are
                // balance-based (≈0 for any non-holder), so the redeem cap
                // uses totalSupply as the protocol-total bound instead —
                // an upper bound, not a liquidity guarantee.
                let sentinel = Address::repeat_byte(1);
                let (prev_red, prev_dep, conv_assets, conv_shares, max_dep, total_supply) =
                    provider
                        .multicall()
                        .add(vault.previewRedeem(u0))
                        .add(vault.previewDeposit(u1))
                        .add(vault.convertToAssets(u0))
                        .add(vault.convertToShares(u1))
                        .add(vault.maxDeposit(sentinel))
                        .add(vault.totalSupply())
                        .aggregate()
                        .await
                        .map_err(|e| rpc(&e))?;
                // A zero preview means that direction is paused/disabled
                // (measured: sfrxUSD previews 0 both ways while convert*
                // still answers) — cap it to 0 but keep the convert rate so
                // the leg revives automatically when unpaused.
                self.rate01_e18 = rate_e18(if prev_red.is_zero() { conv_assets } else { prev_red }, u0);
                self.rate10_e18 = rate_e18(if prev_dep.is_zero() { conv_shares } else { prev_dep }, u1);
                self.cap_in[0] = if prev_red.is_zero() { U256::ZERO } else { total_supply };
                self.cap_in[1] = if prev_dep.is_zero() { U256::ZERO } else { max_dep };
                Ok(())
            }
            LinearKind::Wrap | LinearKind::RateOnly => {
                match self.rate_source {
                    LinearRateSource::OneArg { fwd, rev } => {
                        let u0 = unit(self.token0_decimals);
                        let out = Self::raw_view(provider, self.id, fwd, Some(u0)).await?;
                        self.rate01_e18 = rate_e18(out, u0);
                        if let Some(rev_sel) = rev {
                            let u1 = unit(self.token1_decimals);
                            let back = Self::raw_view(provider, self.id, rev_sel, Some(u1)).await?;
                            self.rate10_e18 = rate_e18(back, u1);
                        } else if !self.rate01_e18.is_zero() {
                            // Reciprocal: rate10 = 1e36 / rate01.
                            self.rate10_e18 =
                                U256::from(ONE_E18).saturating_mul(U256::from(ONE_E18)) / self.rate01_e18;
                        }
                    }
                    LinearRateSource::NoArg(sel) => {
                        // Rate is asset base per 1e18 share base already
                        // (both sides 18-dec for the wired LSTs; scale by
                        // decimals for generality).
                        let raw = Self::raw_view(provider, self.id, sel, None).await?;
                        let (par01, _) = par_rates(self.token0_decimals, self.token1_decimals);
                        self.rate01_e18 = raw.saturating_mul(par01) / U256::from(ONE_E18);
                        if !self.rate01_e18.is_zero() {
                            self.rate10_e18 =
                                U256::from(ONE_E18).saturating_mul(U256::from(ONE_E18)) / self.rate01_e18;
                        }
                    }
                    _ => {}
                }
                // Wrapper mint/redeem caps are protocol-internal (stETH
                // pooled ether, ether.fi liquidity) and far above arb size;
                // leave uncapped. RateOnly legs are detection-only anyway.
                self.cap_in = [U256::MAX, U256::MAX];
                Ok(())
            }
            LinearKind::RocketReth { deposit_pool, settings } => {
                // tokens = [rETH, WETH], both 18-dec. rate01 is the gross
                // burn rate (no burn fee); rate10 is net of the deposit
                // fee. Caps are real venue bounds, unlike Wrap: burn is
                // bounded by liquid collateral, mint by the deposit-pool
                // maximum (0 when deposits are disabled). The 0.01 ETH
                // minimum deposit has no linear-model expression — a
                // sub-minimum mint leg reverts at execution and is filtered
                // by whole-cycle eth_call validation.
                let reth = IRocketTokenReth::new(self.id, provider);
                let pool = IRocketDepositPool::new(deposit_pool, provider);
                let cfg = IRocketSettingsDeposit::new(settings, provider);
                let (rate, collateral, max_deposit, fee, enabled) = provider
                    .multicall()
                    .add(reth.getExchangeRate())
                    .add(reth.getTotalCollateral())
                    .add(pool.getMaximumDepositAmount())
                    .add(cfg.getDepositFee())
                    .add(cfg.getDepositEnabled())
                    .aggregate()
                    .await
                    .map_err(|e| rpc(&e))?;
                self.rate01_e18 = rate;
                self.rate10_e18 = rocket_mint_rate_e18(rate, fee);
                self.cap_in[0] = rocket_burn_cap(collateral, rate);
                self.cap_in[1] = if enabled { max_deposit } else { U256::ZERO };
                Ok(())
            }
            LinearKind::LitePsm => {
                let psm = ILitePsm::new(self.id, provider);
                let (tin, tout, buf, pocket) = provider
                    .multicall()
                    .add(psm.tin())
                    .add(psm.tout())
                    .add(psm.buf())
                    .add(psm.pocket())
                    .aggregate()
                    .await
                    .map_err(|e| rpc(&e))?;
                // tokens = [DAI(18), gem(6)]: sellGem (gem→DAI) pays
                // 1/(1+tin)… Maker semantics: tin is the fee on selling gem
                // (DAI out = gem·(1−tin) at wad scale), tout on buying gem
                // (gem out = DAI/(1+tout)). Both measured 0 on mainnet.
                let wad = U256::from(ONE_E18);
                let (par01, par10) = par_rates(self.token0_decimals, self.token1_decimals);
                self.rate01_e18 = par01.saturating_mul(wad) / (wad + tout);
                self.rate10_e18 = par10.saturating_mul(wad.saturating_sub(tin.min(wad))) / wad;
                // buyGem (DAI→gem) is bounded by the gem actually sitting in
                // the pocket; sellGem (gem→DAI) mints DAI against the ilk
                // ceiling — `buf` (the target DAI buffer) is the conservative
                // observable bound for one-shot size.
                let gem_bal = IERC20::new(self.tokens[1], provider)
                    .balanceOf(pocket)
                    .call()
                    .await
                    .map_err(|e| rpc(&e))?;
                // cap_in[0]: DAI in such that gem out ≤ pocket balance.
                self.cap_in[0] = if self.rate01_e18.is_zero() {
                    U256::ZERO
                } else {
                    gem_bal.saturating_mul(U256::from(ONE_E18)) / self.rate01_e18
                };
                // cap_in[1]: gem in such that DAI out ≤ buf.
                self.cap_in[1] = if self.rate10_e18.is_zero() {
                    U256::ZERO
                } else {
                    buf.saturating_mul(U256::from(ONE_E18)) / self.rate10_e18
                };
                Ok(())
            }
            LinearKind::DaiUsds => {
                // 1:1 mint/burn converter; balances sit ≈0 by design (it
                // mints/burns through the Vat), so no observable balance cap.
                let (r01, r10) = par_rates(self.token0_decimals, self.token1_decimals);
                self.rate01_e18 = r01;
                self.rate10_e18 = r10;
                self.cap_in = [U256::MAX, U256::MAX];
                Ok(())
            }
            LinearKind::AaveAToken { pool } => {
                let aave = IAaveV3Pool::new(pool, provider);
                let reserve = aave.getReserveData(self.tokens[1]).call().await.map_err(|e| rpc(&e))?;
                let cfg = reserve.configuration.data;
                let active = (cfg >> 56usize) & U256::from(1u8) == U256::from(1u8);
                let frozen = (cfg >> 57usize) & U256::from(1u8) == U256::from(1u8);
                let paused = (cfg >> 60usize) & U256::from(1u8) == U256::from(1u8);
                // supplyCap: bits 116..152, in whole underlying tokens; 0 = no cap.
                let supply_cap_tokens = (cfg >> 116usize) & ((U256::from(1u8) << 36usize) - U256::from(1u8));
                let (a_supply, underlying_bal) = provider
                    .multicall()
                    .add(IERC20::new(self.tokens[0], provider).totalSupply())
                    .add(IERC20::new(self.tokens[1], provider).balanceOf(self.tokens[0]))
                    .aggregate()
                    .await
                    .map_err(|e| rpc(&e))?;
                // aToken ↔ underlying is 1:1 nominal (rebasing balance).
                let (r01, r10) = par_rates(self.token0_decimals, self.token1_decimals);
                self.rate01_e18 = r01;
                self.rate10_e18 = r10;
                // Redeem (aToken→underlying) bounded by pool liquidity.
                self.cap_in[0] = if active && !paused { underlying_bal } else { U256::ZERO };
                // Supply (underlying→aToken) bounded by supply-cap headroom;
                // frozen reserves reject new supply but allow withdraw.
                self.cap_in[1] = if !active || frozen || paused {
                    U256::ZERO
                } else if supply_cap_tokens.is_zero() {
                    U256::MAX
                } else {
                    let cap_base = supply_cap_tokens.saturating_mul(unit(self.token1_decimals));
                    cap_base.saturating_sub(a_supply)
                };
                Ok(())
            }
            LinearKind::Psm3 { psm: psm_addr } => {
                let psm = IPsm3::new(psm_addr, provider);
                let (t0, t1) = (self.tokens[0], self.tokens[1]);
                let (u0, u1) = (unit(self.token0_decimals), unit(self.token1_decimals));
                let (out01, out10, pocket) = provider
                    .multicall()
                    .add(psm.previewSwapExactIn(t0, t1, u0))
                    .add(psm.previewSwapExactIn(t1, t0, u1))
                    .add(psm.pocket())
                    .aggregate()
                    .await
                    .map_err(|e| rpc(&e))?;
                self.rate01_e18 = rate_e18(out01, u0);
                self.rate10_e18 = rate_e18(out10, u1);
                // Output-side availability: USDC is held in `pocket`,
                // USDS/sUSDS in the PSM3 contract; summing both balances
                // per token is exact for the held asset and 0 for the
                // other location. A zero preview (paused/empty side) caps
                // that direction to 0 via the zero rate.
                let (bal0_psm, bal1_psm, bal0_pocket, bal1_pocket) = provider
                    .multicall()
                    .add(IERC20::new(t0, provider).balanceOf(psm_addr))
                    .add(IERC20::new(t1, provider).balanceOf(psm_addr))
                    .add(IERC20::new(t0, provider).balanceOf(pocket))
                    .add(IERC20::new(t1, provider).balanceOf(pocket))
                    .aggregate()
                    .await
                    .map_err(|e| rpc(&e))?;
                let avail0 = bal0_psm.saturating_add(if pocket == psm_addr { U256::ZERO } else { bal0_pocket });
                let avail1 = bal1_psm.saturating_add(if pocket == psm_addr { U256::ZERO } else { bal1_pocket });
                self.cap_in[0] = cap_from_avail(avail1, self.rate01_e18);
                self.cap_in[1] = cap_from_avail(avail0, self.rate10_e18);
                Ok(())
            }
            LinearKind::Comet => {
                let comet = IComet::new(self.id, provider);
                let (supply_paused, withdraw_paused, total_supply, base_held) = provider
                    .multicall()
                    .add(comet.isSupplyPaused())
                    .add(comet.isWithdrawPaused())
                    .add(IERC20::new(self.tokens[0], provider).totalSupply())
                    .add(IERC20::new(self.tokens[1], provider).balanceOf(self.id))
                    .aggregate()
                    .await
                    .map_err(|e| rpc(&e))?;
                // Present-value balance: 1:1 nominal both ways (decimals
                // of cToken and base match on the wired markets).
                let (r01, r10) = par_rates(self.token0_decimals, self.token1_decimals);
                self.rate01_e18 = r01;
                self.rate10_e18 = r10;
                // Withdraw (comet→base) bounded by supplied total and by
                // base liquidity actually held (the rest is borrowed out).
                self.cap_in[0] = if withdraw_paused {
                    U256::ZERO
                } else {
                    cap_from_avail(base_held.min(total_supply), r01)
                };
                // Supply (base→comet): Comet has no supply cap.
                self.cap_in[1] = if supply_paused { U256::ZERO } else { U256::MAX };
                Ok(())
            }
            LinearKind::LstMint { .. } => {
                // Mint is 1:1 (stETH submit credits the ETH amount as
                // balance; frxETHMinter mints 1:1, no mint fee). The
                // lst→WETH par rate is detection-only (atomic[0] = false:
                // withdrawal queue / no direct redeem). totalSupply read
                // proves the token answers; it bounds the detection cap.
                let total_supply = IERC20::new(self.tokens[0], provider)
                    .totalSupply()
                    .call()
                    .await
                    .map_err(|e| rpc(&e))?;
                let (r01, r10) = par_rates(self.token0_decimals, self.token1_decimals);
                self.rate01_e18 = r01;
                self.rate10_e18 = r10;
                self.cap_in[0] = total_supply;
                self.cap_in[1] = U256::MAX;
                Ok(())
            }
            LinearKind::WrappedNative => {
                // 1:1 both ways by construction. Unwrap (wrapped→native,
                // direction 0) is bounded by the native balance the
                // wrapper actually holds; wrap (native→wrapped) mints
                // against the deposit itself, uncapped. The totalSupply
                // read proves the wrapper answers as an ERC20 (a chain
                // whose config weth is not a wrapper fails here and the
                // leg stays stale instead of pricing a phantom 1:1).
                let (total_supply, held) = futures::join!(
                    async { IERC20::new(self.tokens[0], provider).totalSupply().call().await },
                    async { provider.get_balance(self.tokens[0]).await },
                );
                let _ = total_supply.map_err(|e| rpc(&e))?;
                let held = held.map_err(|e| rpc(&e))?;
                let (r01, r10) = par_rates(self.token0_decimals, self.token1_decimals);
                self.rate01_e18 = r01;
                self.rate10_e18 = r10;
                self.cap_in[0] = held;
                self.cap_in[1] = U256::MAX;
                Ok(())
            }
            LinearKind::LstStake { staking, mode } => {
                // Mint rate from the staking contract's own quote view;
                // redeem rate is the measured inverse view (Mantle) or
                // the reciprocal of the mint quote (Kelp has no redeem
                // quote — direction 0 is detection-only anyway).
                let u = unit(self.token1_decimals);
                let (mint_out, redeem_out) = match mode {
                    StakeMode::Mantle => {
                        let s = IMantleStaking::new(staking, provider);
                        let (m, r) = provider
                            .multicall()
                            .add(s.ethToMETH(u))
                            .add(s.mETHToETH(unit(self.token0_decimals)))
                            .aggregate()
                            .await
                            .map_err(|e| rpc(&e))?;
                        (m, Some(r))
                    }
                    StakeMode::Kelp => {
                        let m = IKelpDepositPool::new(staking, provider)
                            .getRsETHAmountToMint(KELP_ETH_ASSET, u)
                            .call()
                            .await
                            .map_err(|e| rpc(&e))?;
                        (m, None)
                    }
                };
                if mint_out.is_zero() {
                    // Paused/disabled staking: cap mint to 0, keep the
                    // par seed rate so the leg revives on unpause.
                    self.cap_in[1] = U256::ZERO;
                    self.cap_in[0] = U256::ZERO;
                    return Ok(());
                }
                self.rate10_e18 = rate_e18(mint_out, u);
                self.rate01_e18 = match redeem_out {
                    Some(r) if !r.is_zero() => rate_e18(r, unit(self.token0_decimals)),
                    _ if !self.rate10_e18.is_zero() => {
                        U256::from(ONE_E18).saturating_mul(U256::from(ONE_E18)) / self.rate10_e18
                    }
                    _ => U256::ZERO,
                };
                // Mint uncapped (protocol-internal limits are far above
                // arb size; a violating leg reverts at execution and is
                // filtered by whole-cycle validation). Redeem cap is
                // the detection bound only (atomic[0] = false).
                let total_supply = IERC20::new(self.tokens[0], provider)
                    .totalSupply()
                    .call()
                    .await
                    .map_err(|e| rpc(&e))?;
                self.cap_in[0] = total_supply;
                self.cap_in[1] = U256::MAX;
                Ok(())
            }
        }
    }

    pub async fn refresh_many<P: Provider + Clone>(
        provider: &P,
        pools: &mut [&mut Self],
    ) -> Result<(), ArlandaError> {
        if pools.is_empty() {
            return Ok(());
        }
        // Per-pool refreshes are independent eth_call batches; run them
        // concurrently and tolerate individual failures (stale flag), like
        // SkyPool::refresh_many.
        let mut owned: Vec<LinearPool> = pools.iter().map(|p| (**p).clone()).collect();
        let results = join_all(owned.iter_mut().map(|p| {
            let provider = provider.clone();
            async move { p.refresh(&provider).await }
        }))
        .await;
        for (dst, src) in pools.iter_mut().zip(owned) {
            **dst = src;
        }
        let _ = results;
        Ok(())
    }

    pub async fn balance_of<P: Provider>(&self, _provider: &P, token: Address) -> Result<U256, ArlandaError> {
        // Venue-side available output per direction, in output-token units.
        if token == self.tokens[0] {
            Ok(self.cap_in[1].saturating_mul(self.rate10_e18) / U256::from(ONE_E18))
        } else if token == self.tokens[1] {
            Ok(self.cap_in[0].saturating_mul(self.rate01_e18) / U256::from(ONE_E18))
        } else {
            Err(ArlandaError::UnsupportedPair(token, Address::ZERO))
        }
    }

    /// Exact on-chain quote where the venue exposes one (ERC-4626 previews,
    /// 1-arg rate views); otherwise the refreshed linear model. Cap is
    /// enforced before the call so over-cap probes fail like the venue would.
    pub async fn eth_call_quote<P: Provider>(
        &self,
        provider: &P,
        token_in: Address,
        token_out: Address,
        amount_in: U256,
    ) -> Result<QuoteResponse, ArlandaError> {
        let dir = self
            .direction(token_in, token_out)
            .ok_or(ArlandaError::UnsupportedPair(token_in, token_out))?;
        let (_, cap, _) = self.leg(dir);
        if amount_in > cap {
            return Err(ArlandaError::InsufficientLiquidity);
        }
        let rpc = |e: &dyn std::fmt::Display| ArlandaError::RpcError(e.to_string());
        let amount_out = match (self.kind, self.rate_source) {
            (LinearKind::Erc4626, _) => {
                let vault = IERC4626::new(self.id, provider);
                if dir == 0 {
                    vault.previewRedeem(amount_in).call().await.map_err(|e| rpc(&e))?
                } else {
                    vault.previewDeposit(amount_in).call().await.map_err(|e| rpc(&e))?
                }
            }
            (LinearKind::Psm3 { psm }, _) => {
                IPsm3::new(psm, provider)
                    .previewSwapExactIn(token_in, token_out, amount_in)
                    .call()
                    .await
                    .map_err(|e| rpc(&e))?
            }
            (_, LinearRateSource::OneArg { fwd, rev }) => {
                let sel = if dir == 0 { Some(fwd) } else { rev };
                match sel {
                    Some(s) => Self::raw_view(provider, self.id, s, Some(amount_in)).await?,
                    None => return self.quote_dir(dir, amount_in),
                }
            }
            _ => return self.quote_dir(dir, amount_in),
        };
        if amount_out.is_zero() && !amount_in.is_zero() {
            return Err(ArlandaError::InsufficientLiquidity);
        }
        Ok(QuoteResponse { amount_out, fee: U256::ZERO, price_impact_bps: 0 })
    }
}

impl Pool for LinearPool {
    fn tokens(&self) -> Vec<crate::token_id::TokenId> {
        self.tokens.iter().map(|t| crate::token_id::TokenId::evm(*t)).collect()
    }

    fn quote_swap(&self, token_in: Address, token_out: Address, amount_in: U256) -> Result<QuoteResponse, ArlandaError> {
        let dir = self
            .direction(token_in, token_out)
            .ok_or(ArlandaError::UnsupportedPair(token_in, token_out))?;
        self.quote_dir(dir, amount_in)
    }

    fn supports_pair(&self, token_in: Address, token_out: Address) -> bool {
        self.direction(token_in, token_out).is_some()
    }

    fn metadata(&self) -> PoolMetadata {
        PoolMetadata {
            id: self.id,
            dex_type: DexType::Linear,
            tokens: self.tokens,
            token0_decimals: self.token0_decimals,
            token1_decimals: self.token1_decimals,
            // Rates are measured net of venue fees; no second fee in topology.
            fee_ppm: 0,
        }
    }

    fn pool_type(&self) -> PoolType {
        PoolType::Identity
    }

    fn is_stale(&self) -> bool {
        self.stale
    }

    /// Virtual reserves encoding the 0→1 spot rate for topology:
    /// `r1/r0 · 10^(dec0−dec1)` must equal the human-unit rate, i.e.
    /// `r1 = r0 · rate01_e18 / 1e18`. `r0` is scaled to the direction cap
    /// (clamped to a sane magnitude) so reserve-based dust/liquidity screens
    /// see roughly the settleable size. A zero cap in one direction still
    /// yields nonzero reserves — topology suppresses that direction via
    /// `AnyPool::edge_caps`, keeping the reverse edge alive.
    fn reserves(&self) -> (U256, U256) {
        let human = unit(self.token0_decimals);
        let mut r0 = human.saturating_mul(U256::from(1_000_000u64)); // 1M human units
        if self.cap_in[0] != U256::MAX && !self.cap_in[0].is_zero() {
            r0 = r0.min(self.cap_in[0]);
        }
        if r0.is_zero() {
            r0 = human;
        }
        let r1 = r0.saturating_mul(self.rate01_e18) / U256::from(ONE_E18);
        (r0, if r1.is_zero() { U256::from(1u8) } else { r1 })
    }

    fn compute_delta(&self, _p0: f64, _p1: f64) -> (f64, f64) {
        // Sized by the loop solver / analytic cap-boundary evaluation, not by
        // an AMM price-target delta.
        (0.0, 0.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pool(dec0: u8, dec1: u8) -> LinearPool {
        let mut p = LinearPool::new(
            Chain::Ethereum,
            Address::repeat_byte(9),
            LinearKind::Erc4626,
            LinearRateSource::Erc4626Preview,
            Address::repeat_byte(1),
            Address::repeat_byte(2),
            dec0,
            dec1,
            [true, true],
        );
        p.stale = false;
        p
    }

    #[test]
    fn par_rates_across_decimals() {
        // USDS(18) → USDC(6) at par: 1e18 in → 1e6 out; reverse 1e6 in → 1e18 out
        // per 1e18 in-base the rate10 is 1e30.
        let (r01, r10) = par_rates(18, 6);
        assert_eq!(r01, U256::from(1_000_000u64));
        assert_eq!(r10, U256::from(10u128).pow(U256::from(30u8)));
        let (r01, r10) = par_rates(18, 18);
        assert_eq!(r01, U256::from(ONE_E18));
        assert_eq!(r10, U256::from(ONE_E18));
    }

    #[test]
    fn quote_linear_and_cap_reverts() {
        let mut p = pool(18, 18);
        // 1 share = 1.12 asset; 1 asset = 0.893 share (sUSDS-like).
        p.rate01_e18 = U256::from(112u128) * U256::from(ONE_E18) / U256::from(100u128);
        p.rate10_e18 = U256::from(893u128) * U256::from(ONE_E18) / U256::from(1000u128);
        p.cap_in = [U256::from(10u128).pow(U256::from(21u8)), U256::MAX];
        let (t0, t1) = (p.tokens[0], p.tokens[1]);
        let one = U256::from(ONE_E18);
        assert_eq!(p.quote_swap(t0, t1, one).unwrap().amount_out, one * U256::from(112u128) / U256::from(100u128));
        assert_eq!(p.quote_swap(t1, t0, one).unwrap().amount_out, one * U256::from(893u128) / U256::from(1000u128));
        // Exactly at cap settles; above cap errors (venue-revert semantics).
        let cap = p.cap_in[0];
        assert!(p.quote_swap(t0, t1, cap).is_ok());
        assert!(matches!(
            p.quote_swap(t0, t1, cap + U256::from(1u8)),
            Err(ArlandaError::InsufficientLiquidity)
        ));
        // Zero cap kills only that direction.
        p.cap_in[0] = U256::ZERO;
        assert!(p.quote_swap(t0, t1, one).is_err());
        assert!(p.quote_swap(t1, t0, one).is_ok());
    }

    #[test]
    fn reserves_encode_spot_rate() {
        let mut p = pool(18, 6);
        // steakUSDC-like: 1 share(18) = 1.15142 USDC(6) → rate01_e18 = 1_151_420.
        p.rate01_e18 = U256::from(1_151_420u64);
        let (r0, r1) = p.reserves();
        // Topology spot: (r1/r0)·10^(dec0−dec1) = 1.15142 human USDC per share.
        let spot = crate::pool::u256_to_f64(r1) / crate::pool::u256_to_f64(r0) * 1e12;
        assert!((spot - 1.15142).abs() < 1e-9, "spot={spot}");
    }

    #[test]
    fn rocket_mint_rate_nets_deposit_fee_and_burn_cap() {
        // Measured 2026-12-15: rate01 = 1.177747248566530141, fee = 5bps.
        // 0.1 ETH deposit minted 0.084865407345805310 rETH in simulation.
        let rate01 = U256::from(1_177_747_248_566_530_141u128);
        let fee = U256::from(500_000_000_000_000u128);
        let rate10 = rocket_mint_rate_e18(rate01, fee);
        let minted = U256::from(ONE_E18) / U256::from(10u8) * rate10 / U256::from(ONE_E18);
        let expected = U256::from(84_865_407_345_805_310u128);
        assert!(minted.abs_diff(expected) <= U256::from(2u8), "minted={minted}");
        // Zero fee = plain reciprocal; full fee = zero mint rate.
        assert_eq!(
            rocket_mint_rate_e18(rate01, U256::ZERO),
            U256::from(ONE_E18) * U256::from(ONE_E18) / rate01
        );
        assert_eq!(rocket_mint_rate_e18(rate01, U256::from(ONE_E18)), U256::ZERO);
        // Collateral 19 wei ⇒ burn cap 16 wei rETH (direction suppressed).
        assert_eq!(rocket_burn_cap(U256::from(19u8), rate01), U256::from(16u8));
        assert_eq!(rocket_burn_cap(U256::ZERO, rate01), U256::ZERO);
    }

    #[test]
    fn cap_from_avail_bounds_output() {
        // sUSDS(18)→USDC(6) at 1.05: rate01_e18 = 1_050_000; 105 USDC held
        // ⇒ cap = 100 sUSDS exactly.
        let rate = U256::from(1_050_000u64);
        assert_eq!(
            cap_from_avail(U256::from(105_000_000u64), rate),
            U256::from(100u128) * U256::from(ONE_E18)
        );
        // USDC(6)→sUSDS(18) reciprocal rate10_e18 ≈ 0.95238e30; 100 sUSDS
        // held ⇒ cap ≈ 105 USDC (floor).
        let rate10 = U256::from(ONE_E18) * U256::from(ONE_E18) / rate;
        let cap = cap_from_avail(U256::from(100u128) * U256::from(ONE_E18), rate10);
        assert!(cap <= U256::from(105_000_000u64) && cap > U256::from(104_999_000u64), "cap={cap}");
        assert_eq!(cap_from_avail(U256::from(1u8), U256::ZERO), U256::ZERO);
        assert_eq!(cap_from_avail(U256::ZERO, rate), U256::ZERO);
    }

    #[test]
    fn wrapped_native_par_quote_and_unwrap_cap() {
        let wrapped = Address::repeat_byte(7);
        let mut p = LinearPool::new(
            Chain::Unichain, wrapped, LinearKind::WrappedNative,
            LinearRateSource::Fixed, wrapped, Address::ZERO, 18, 18, [true, true],
        );
        p.stale = false;
        // Refresh would set cap_in[0] = native held by the wrapper.
        p.cap_in = [U256::from(5u128) * U256::from(ONE_E18), U256::MAX];
        let one = U256::from(ONE_E18);
        assert_eq!(p.quote_swap(wrapped, Address::ZERO, one).unwrap().amount_out, one);
        assert_eq!(p.quote_swap(Address::ZERO, wrapped, one).unwrap().amount_out, one);
        // Unwrap above the wrapper's native balance errors; wrap uncapped.
        let over = U256::from(6u128) * one;
        assert!(p.quote_swap(wrapped, Address::ZERO, over).is_err());
        assert!(p.quote_swap(Address::ZERO, wrapped, over).is_ok());
    }

    #[test]
    fn lst_stake_non_par_mint_quote() {
        // mETH-like: ethToMETH(1e18) = 0.90404e18, mETHToETH = 1.10569e18.
        let lst = Address::repeat_byte(3);
        let weth = Address::repeat_byte(4);
        let mut p = LinearPool::new(
            Chain::Ethereum, lst,
            LinearKind::LstStake { staking: Address::repeat_byte(5), mode: StakeMode::Mantle },
            LinearRateSource::Fixed, lst, weth, 18, 18, [false, true],
        );
        p.stale = false;
        p.rate10_e18 = U256::from(904_049_160_029_409_960u128);
        p.rate01_e18 = U256::from(1_105_692_084_230_775_281u128);
        let one = U256::from(ONE_E18);
        assert_eq!(p.quote_swap(weth, lst, one).unwrap().amount_out, p.rate10_e18);
        assert_eq!(p.quote_swap(lst, weth, one).unwrap().amount_out, p.rate01_e18);
        assert_eq!(StakeMode::Mantle as u8, 0);
        assert_eq!(StakeMode::Kelp as u8, 1);
    }

    #[test]
    fn leg_f64_rate_and_cap() {
        let mut p = pool(18, 18);
        p.rate01_e18 = U256::from(125u128) * U256::from(ONE_E18) / U256::from(100u128);
        p.cap_in[0] = U256::from(5u128) * U256::from(ONE_E18);
        let (rate, cap) = p.leg_f64(p.tokens[0], p.tokens[1]).unwrap();
        assert!((rate - 1.25).abs() < 1e-12);
        assert_eq!(cap, Some(5e18));
        let (_, cap_rev) = p.leg_f64(p.tokens[1], p.tokens[0]).unwrap();
        assert_eq!(cap_rev, None, "MAX cap = uncapped");
    }
}
