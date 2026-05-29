//! Mainnet fork integration test.
//!
//! Auto-spawns an `anvil --fork-url ...` instance pinned to a known block,
//! loads real WETH/USDC/DAI UniswapV2 pools via on-chain `getReserves()`,
//! and verifies that the solver converges on real-world state.
//!
//! Set `FORK_RPC_URL` to override the fork source (defaults to the public
//! Alchemy endpoint referenced in `scripts/start-anvil.sh`). The test is
//! gated on `anvil` being installed; it is skipped (passes with a warning)
//! otherwise so CI without foundry won't fail.

use alloy::primitives::{address, Address};
use alloy::providers::ProviderBuilder;
use arlanda::pool::AnyPool;
use arlanda::pools::UniswapV2Pool;
use arlanda::solver::{Solver, SolverConfig};
use arlanda::Chain;
use nalgebra::DVector;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

// Stable mainnet block (early Jan 2026). Pinning ensures reproducible reserves.
const FORK_BLOCK: u64 = 21500000;
const DEFAULT_FORK_URL: &str =
    "https://eth-mainnet.g.alchemy.com/v2/scuUU20T7Pi3WXSfgvkrZp1DpdoY1dW5";

// Well-known UniswapV2 pools (token sort: DAI < USDC < WETH).
const POOL_USDC_WETH: Address = address!("B4e16d0168e52d35CaCD2c6185b44281Ec28C9Dc");
const POOL_DAI_WETH: Address = address!("A478c2975Ab1Ea89e8196811F51A7B7Ade33eB11");
const POOL_DAI_USDC: Address = address!("AE461cA67B15dc8dc81CE7615e0320dA1A9aB8D5");

const WETH: Address = address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");
const USDC: Address = address!("A0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48");
const DAI: Address = address!("6B175474E89094C44Da98b954EedeAC495271d0F");

/// RAII guard that kills the spawned anvil process on drop.
struct AnvilGuard {
    child: Child,
    rpc_url: String,
}

impl Drop for AnvilGuard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Spawn `anvil --fork-url ... --fork-block-number ... --port <ephemeral>`.
/// Returns None if anvil is not installed.
fn spawn_anvil(fork_url: &str, port: u16) -> Option<AnvilGuard> {
    // Probe binary availability
    if Command::new("anvil").arg("--version").output().is_err() {
        return None;
    }

    let child = Command::new("anvil")
        .args([
            "--fork-url",
            fork_url,
            "--fork-block-number",
            &FORK_BLOCK.to_string(),
            "--port",
            &port.to_string(),
            "--silent",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;

    Some(AnvilGuard {
        child,
        rpc_url: format!("http://127.0.0.1:{}", port),
    })
}

/// Poll `eth_blockNumber` until anvil responds or the deadline elapses.
async fn wait_for_anvil(rpc_url: &str, timeout: Duration) -> bool {
    let client = reqwest::Client::new();
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        let resp = client
            .post(rpc_url)
            .header("Content-Type", "application/json")
            .body(r#"{"jsonrpc":"2.0","method":"eth_blockNumber","params":[],"id":1}"#)
            .timeout(Duration::from_secs(2))
            .send()
            .await;
        if let Ok(r) = resp {
            if r.status().is_success() {
                return true;
            }
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    false
}

#[tokio::test]
async fn test_mainnet_fork_weth_usdc_dai_triangle() {
    let fork_url =
        std::env::var("FORK_RPC_URL").unwrap_or_else(|_| DEFAULT_FORK_URL.to_string());

    // Use a non-standard port so this test doesn't collide with a manually
    // running anvil on :8545.
    let port: u16 = 18545;

    let Some(anvil) = spawn_anvil(&fork_url, port) else {
        eprintln!("SKIP: anvil binary not found in PATH");
        return;
    };

    if !wait_for_anvil(&anvil.rpc_url, Duration::from_secs(30)).await {
        panic!("anvil did not become ready within 30s on {}", anvil.rpc_url);
    }
    eprintln!("anvil ready at {} (fork block {})", anvil.rpc_url, FORK_BLOCK);

    let provider = ProviderBuilder::new().connect_http(anvil.rpc_url.parse().unwrap());

    // Construct pools with zero reserves; refresh from chain populates them.
    let mut p_usdc_weth =
        UniswapV2Pool::new(Chain::Ethereum, POOL_USDC_WETH, USDC, WETH, 6, 18, alloy::primitives::U256::ZERO, alloy::primitives::U256::ZERO);
    let mut p_dai_weth =
        UniswapV2Pool::new(Chain::Ethereum, POOL_DAI_WETH, DAI, WETH, 18, 18, alloy::primitives::U256::ZERO, alloy::primitives::U256::ZERO);
    let mut p_dai_usdc =
        UniswapV2Pool::new(Chain::Ethereum, POOL_DAI_USDC, DAI, USDC, 18, 6, alloy::primitives::U256::ZERO, alloy::primitives::U256::ZERO);

    UniswapV2Pool::refresh_many(
        &provider,
        &mut [&mut p_usdc_weth, &mut p_dai_weth, &mut p_dai_usdc],
    )
    .await
    .expect("refresh_many failed");

    let (r0_uw, r1_uw) = (p_usdc_weth.reserve0, p_usdc_weth.reserve1);
    let (r0_dw, r1_dw) = (p_dai_weth.reserve0, p_dai_weth.reserve1);
    let (r0_du, r1_du) = (p_dai_usdc.reserve0, p_dai_usdc.reserve1);
    eprintln!("USDC/WETH reserves: USDC={}, WETH={}", r0_uw, r1_uw);
    eprintln!("DAI/WETH reserves: DAI={}, WETH={}", r0_dw, r1_dw);
    eprintln!("DAI/USDC reserves: DAI={}, USDC={}", r0_du, r1_du);

    // Sanity: all reserves nonzero
    assert!(!r0_uw.is_zero() && !r1_uw.is_zero(), "USDC/WETH empty");
    assert!(!r0_dw.is_zero() && !r1_dw.is_zero(), "DAI/WETH empty");
    assert!(!r0_du.is_zero() && !r1_du.is_zero(), "DAI/USDC empty");

    // Build solver. Target token is WETH.
    let pools = vec![
        AnyPool::UniswapV2(p_usdc_weth),
        AnyPool::UniswapV2(p_dai_weth),
        AnyPool::UniswapV2(p_dai_usdc),
    ];
    let mut solver = Solver::new(pools, Chain::Ethereum).unwrap();

    // Token order in solver is sorted: [DAI, USDC, WETH]. Target = WETH (idx 2).
    // Free indices: 0 (DAI), 1 (USDC).
    //
    // Prices are "numeraire value per token" (decimals normalised inside compute_delta).
    // At ~$3300 ETH (fork block 21.5M is ~Dec 2024), 1 DAI/USDC ≈ 1/3300 WETH/token ≈ 3.03e-4.
    // Use that as the starting point for both stables.
    let init_guess = (1.0f64 / 3300.0).ln(); // ≈ -8.10
    let init_log_prices = DVector::from_vec(vec![init_guess, init_guess]);

    let mut config = SolverConfig::default();
    config.tolerance = 1e-8;
    config.max_iterations = 500;

    let log_prices = solver
        .solve_marginal_prices(WETH, config, Some(&init_log_prices))
        .await
        .expect("solver must converge on real mainnet pools");

    let target_idx = solver.token_to_idx[&WETH];
    let full_prices = solver.get_full_prices(&log_prices, target_idx);
    let residuals = solver
        .compute_residuals(&full_prices, target_idx)
        .await
        .unwrap();
    let rms = (residuals.norm() * residuals.norm() / (solver.tokens.len() - 1) as f64).sqrt();

    eprintln!("converged log_prices = {:?}", log_prices.as_slice());
    eprintln!("converged full_prices = {:?}", full_prices.as_slice());
    eprintln!("RMS residual = {:.4e}", rms);

    assert!(rms < 1e-6, "RMS residual {:.4e} exceeds 1e-6", rms);

    // Sanity check: DAI and USDC should both be priced near 1/eth_price WETH/token.
    // Allow a wide range (1e-5 to 1e-3) to tolerate ETH price movement at the fork block.
    let dai_idx = solver.token_to_idx[&DAI];
    let usdc_idx = solver.token_to_idx[&USDC];
    let p_dai = full_prices[dai_idx];
    let p_usdc = full_prices[usdc_idx];
    assert!(
        (1e-5..1e-3).contains(&p_dai),
        "DAI price {} outside plausible WETH range",
        p_dai
    );
    assert!(
        (1e-5..1e-3).contains(&p_usdc),
        "USDC price {} outside plausible WETH range",
        p_usdc
    );

    // DAI and USDC should be within 5% of each other (both ~$1).
    let ratio = p_dai / p_usdc;
    assert!(
        (0.95..1.05).contains(&ratio),
        "DAI/USDC ratio {} not near parity",
        ratio
    );

    eprintln!("PASS: real mainnet pools converged, DAI/USDC near parity, prices plausible");
}
