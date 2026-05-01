use async_trait::async_trait;
use ethers::prelude::*;
use std::sync::Arc;
use crate::errors::ArlandaError;
use crate::pool::Pool;

pub mod uniswap_v2;
pub mod identity;

#[async_trait]
pub trait PoolDiscovery: Send + Sync {
    /// Discovers pools for a specific protocol.
    async fn discover(&self, provider: Arc<Provider<Http>>) -> Result<Vec<Box<dyn Pool>>, ArlandaError>;
}
