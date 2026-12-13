use alloy::primitives::Address;
use arlanda::{Chain, constants};
use std::str::FromStr;

#[test]
fn scroll_chain_name_round_trips_through_cli_value() {
    let chain = Chain::from_str("scroll").expect("Scroll should parse");

    assert_eq!(chain, Chain::Scroll);
    assert_eq!(chain.chain_id(), 534352);
    assert_eq!(chain.to_string(), "scroll");
    assert_eq!(Chain::from_str(&chain.to_string()), Ok(chain));
}

#[test]
fn scroll_chain_config_has_distinct_token_slots_and_v3_wiring() {
    let config = constants::get_config(Chain::Scroll);

    assert_eq!(config.chain, Chain::Scroll);
    assert_ne!(config.weth, Address::ZERO);
    assert_ne!(config.usdc, Address::ZERO);
    assert_ne!(config.weth, config.usdc);
    assert_eq!(config.usdc, constants::SCROLL_USDC_E);
    assert!(config.uniswap_v2_subgraph_id.is_none());
    assert!(config.uniswap_v3_subgraph_id.is_none());
    assert!(config.uniswap_v3_factory.is_some());
    assert!(config.uniswap_v3_quoter.is_some());
    assert_eq!(config.chainlink_feed_registry, None);
}
