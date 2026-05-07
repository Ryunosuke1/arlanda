use alloy::primitives::{address, Address};
use crate::engine::Chain;

/// Configuration for a specific blockchain network.
#[derive(Debug, Clone, Copy)]
pub struct ChainConfig {
    pub chain: Chain,
    pub weth: Address,
    pub usdc: Address,
    /// Optional USDS address for Sky Protocol
    pub usds: Option<Address>,
    /// Optional sUSDS address for Sky Protocol
    pub susds: Option<Address>,
    /// Subgraph ID for Uniswap V2 (Decentralized Gateway)
    pub uniswap_v2_subgraph_id: Option<&'static str>,
    /// Subgraph ID for Uniswap V3 (Decentralized Gateway)
    pub uniswap_v3_subgraph_id: Option<&'static str>,
    /// Chainlink Feed Registry address (primarily Ethereum)
    pub chainlink_feed_registry: Option<Address>,
    /// Default RPC endpoints for this chain
    pub default_rpc_endpoints: &'static [&'static str],
}

// --- Ethereum Mainnet ---
pub const ETHEREUM_CONFIG: ChainConfig = ChainConfig {
    chain: Chain::Ethereum,
    weth: address!("c02aaa39b223fe8d0a0e5c4f27ead9083c756cc2"),
    usdc: address!("a0b86991c6218b36c1d19d4a2e9eb0ce3606eb48"),
    usds: Some(address!("dc035d45d973E3EC169d22766439399F43e44331")),
    susds: Some(address!("a3931d71877C0E7a3148CB7Eb4463524FEc27fbD")),
    uniswap_v2_subgraph_id: Some("A3Np3RQbaBA6oKJgiwDJeo5T3zrYfGHPWFYayMwtNDum"),
    uniswap_v3_subgraph_id: Some("5zvR82QoaXYFyDEKLZ9t6v9adgnptxYpKpSbxtgVENFV"),
    chainlink_feed_registry: Some(address!("47Fb2585D2C56Fe188D0E6ec628a38b74fCeeeDf")),
    default_rpc_endpoints: &[
        "https://eth-mainnet.g.alchemy.com/v2/scuUU20T7Pi3WXSfgvkrZp1DpdoY1dW5",
        "https://lb.drpc.live/ethereum/Ag6ugRad9kCbiihkxUOZOMd99pjKwlwR765ZIlZWwHzR",
        "https://mainnet.gateway.tenderly.co/7hJKhmqTK0aZ4bz9IpBbJl",
    ],
};

// --- Arbitrum One ---
pub const ARBITRUM_CONFIG: ChainConfig = ChainConfig {
    chain: Chain::Arbitrum,
    weth: address!("82aF49447D8a07e3bd95BD0d56f35241523fBab1"),
    usdc: address!("af88d065e77c8cC2239327C5EDb3A432268e5831"),
    usds: None,
    susds: None,
    uniswap_v2_subgraph_id: None, // V2 is not prominent on Arbitrum
    uniswap_v3_subgraph_id: Some("FQ6JYszEKApsBpAmiHesRsd9Ygc6mzmpNRANeVQFYoVX"),
    chainlink_feed_registry: Some(address!("47Fb2585D2C56Fe188D0E6ec628a38b74fCeeeDf")), // Arbitrum has a registry
    default_rpc_endpoints: &[
        "https://arb-mainnet.g.alchemy.com/v2/your-key",
        "https://arbitrum.drpc.live",
    ],
};

// --- Optimism ---
pub const OPTIMISM_CONFIG: ChainConfig = ChainConfig {
    chain: Chain::Optimism,
    weth: address!("4200000000000000000000000000000000000006"),
    usdc: address!("0b2C639c533813f4Aa9D7837CAf62653d097Ff85"),
    usds: None,
    susds: None,
    uniswap_v2_subgraph_id: None,
    uniswap_v3_subgraph_id: Some("EgnS9YE1avupkvCNj9fHnJxppfEmNNywYJtghqiu2pd9"),
    chainlink_feed_registry: None,
    default_rpc_endpoints: &[
        "https://opt-mainnet.g.alchemy.com/v2/your-key",
        "https://optimism.drpc.live",
        "https://mainnet.optimism.io",
    ],
};

// --- Base ---
pub const BASE_CONFIG: ChainConfig = ChainConfig {
    chain: Chain::Base,
    weth: address!("4200000000000000000000000000000000000006"),
    usdc: address!("833589fCD6eDb6E08f4c7C32D4f71b54bdA02913"),
    usds: None,
    susds: None,
    uniswap_v2_subgraph_id: None,
    uniswap_v3_subgraph_id: Some("FUbEPQw1oMghy39fwWBFY5fE6MXPXZQtjncQy2cXdrNS"),
    chainlink_feed_registry: None,
    default_rpc_endpoints: &[
        "https://base-mainnet.g.alchemy.com/v2/your-key",
        "https://base.drpc.live",
    ],
};

// --- Polygon ---
pub const POLYGON_CONFIG: ChainConfig = ChainConfig {
    chain: Chain::Polygon,
    weth: address!("7ceB23fD6bC0adD59E62ac25578270cFf1b9f619"),
    usdc: address!("3c499c542cEF5E3811e1192ce70d8cC03d5c3359"),
    usds: None,
    susds: None,
    uniswap_v2_subgraph_id: Some("763927..."), // Placeholder
    uniswap_v3_subgraph_id: Some("3hCPRGf4z88VC5rsBKU5AA9FBBq5nF3jbKJG7VZCbhjm"),
    chainlink_feed_registry: None,
    default_rpc_endpoints: &[
        "https://polygon-mainnet.g.alchemy.com/v2/your-key",
        "https://polygon.drpc.live",
    ],
};

/// Get the configuration for a specific chain.
pub fn get_config(chain: Chain) -> &'static ChainConfig {
    match chain {
        Chain::Ethereum => &ETHEREUM_CONFIG,
        Chain::Arbitrum => &ARBITRUM_CONFIG,
        Chain::Optimism => &OPTIMISM_CONFIG,
        Chain::Base => &BASE_CONFIG,
        Chain::Polygon => &POLYGON_CONFIG,
    }
}

// Global defaults for backward compatibility where chain is not easily accessible
pub const WETH_ADDRESS: Address = ETHEREUM_CONFIG.weth;
pub const USDC_ADDRESS: Address = ETHEREUM_CONFIG.usdc;
pub const USDS_ADDRESS: Address = ETHEREUM_CONFIG.usds.unwrap();
pub const SUSDS_ADDRESS: Address = ETHEREUM_CONFIG.susds.unwrap();
pub const CHAINLINK_FEED_REGISTRY: Address = ETHEREUM_CONFIG.chainlink_feed_registry.unwrap();
pub const CHAINLINK_USD_QUOTE: Address = address!("0000000000000000000000000000000000000348");
pub const DEFAULT_RPC_ENDPOINTS: &[&str] = ETHEREUM_CONFIG.default_rpc_endpoints;
pub const UNISWAP_V2_SUBGRAPH_URL: &str = "https://gateway.thegraph.com/api/1002e50af6d7c36e73dd4025908b89b7/subgraphs/id/A3Np3RQbaBA6oKJgiwDJeo5T3zrYfGHPWFYayMwtNDum";
pub const UNISWAP_V3_SUBGRAPH_URL: &str = "https://gateway.thegraph.com/api/1002e50af6d7c36e73dd4025908b89b7/subgraphs/id/5zvR82QoaXYFyDEKLZ9t6v9adgnptxYpKpSbxtgVENFV";

/// Helper to build a Subgraph URL from an ID and an API key.
pub fn build_subgraph_url(id: &str, api_key: &str) -> String {
    format!("https://gateway.thegraph.com/api/{}/subgraphs/id/{}", api_key, id)
}
