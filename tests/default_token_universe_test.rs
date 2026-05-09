use arlanda::{DiscoveryConfig, TopologyConfig};
use alloy::primitives::address;

#[test]
fn test_discovery_config_default_universe() {
    let config = DiscoveryConfig::default();
    assert!(config.allowed_tokens.is_some());
    let tokens = config.allowed_tokens.unwrap();

    // Check some major tokens
    let usdc = address!("A0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48");
    let weth = address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");

    assert!(tokens.contains(&usdc), "Should contain USDC");
    assert!(tokens.contains(&weth), "Should contain WETH");
    assert!(tokens.len() >= 80, "Universe should have at least 80 tokens, found {}", tokens.len());
}

#[test]
fn test_topology_config_default_universe() {
    let config = TopologyConfig::default();
    assert!(config.allowed_tokens.is_some());
    let tokens = config.allowed_tokens.unwrap();

    let usdc = address!("A0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48");
    assert!(tokens.contains(&usdc), "Should contain USDC");
}
