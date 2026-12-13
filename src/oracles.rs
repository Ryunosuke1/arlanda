use alloy::primitives::{address, Address};

use crate::engine::Chain;

/// Chainlink USD quote denomination used by the feed registry.
pub const CHAINLINK_USD_QUOTE: Address = address!("0000000000000000000000000000000000000348");

/// Chainlink Feed Registry contract address by chain.
///
/// Optimism is intentionally left as `None` for now because this codebase
/// does not use a registry path there.
pub fn chainlink_feed_registry(chain: Chain) -> Option<Address> {
    match chain {
        Chain::Ethereum => Some(address!("47Fb2585D2C56Fe188D0E6ec628a38b74fCeeeDf")),
        Chain::Arbitrum => Some(address!("47Fb2585D2C56Fe188D0E6ec628a38b74fCeeeDf")),
        Chain::Optimism | Chain::Base | Chain::Polygon | Chain::Avalanche | Chain::Mantle => None,
    }
}

/// Optimism-specific Chainlink feed addresses, keyed by token address.
///
/// Keep these separate from the rest of the chain constants so that we can
/// manage per-token oracle addresses without cluttering `constants.rs`.
pub const OPTIMISM_CHAINLINK_FEEDS: &[(Address, Address)] = &[
    (
        address!("4200000000000000000000000000000000000006"),
        address!("13e3ee699d1909e989722e753853ae30b17e08c5"),
    ),
];

pub fn optimism_chainlink_feed(token: Address) -> Option<Address> {
    OPTIMISM_CHAINLINK_FEEDS
        .iter()
        .find(|(feed_token, _)| *feed_token == token)
        .map(|(_, feed_address)| *feed_address)
}

/// Coingecko platform IDs for chains supported by the simple token price API.
pub fn coingecko_platform_id(chain: Chain) -> Option<&'static str> {
    match chain {
        Chain::Ethereum => Some("ethereum"),
        Chain::Arbitrum => Some("arbitrum-one"),
        Chain::Optimism => Some("optimistic-ethereum"),
        Chain::Base => Some("base"),
        Chain::Polygon => Some("polygon-pos"),
        Chain::Avalanche => Some("avalanche"),
        Chain::Mantle => Some("mantle"),
    }
}