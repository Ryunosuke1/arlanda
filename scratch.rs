use alloy::providers::ProviderBuilder;
use alloy::primitives::Address;

#[tokio::main]
async fn main() {
    let provider = ProviderBuilder::new().connect_http("http://localhost:8545".parse().unwrap());
    // provider.multicall() ?
}
