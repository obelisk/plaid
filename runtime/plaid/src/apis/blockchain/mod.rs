use serde::Deserialize;

use crate::apis::blockchain::{
    common::{BlockchainClient, ChainFamilyConfig},
    evm::Evm,
    solana::Solana,
    stellar::Stellar,
};

pub mod common;
pub mod evm;
pub mod solana;
pub mod stellar;

pub use common::BlockchainError;

/// Configuration for blockchain APIs
///
/// Currently only includes EVM configuration, but can be extended to non-EVM in the future
#[derive(Deserialize)]
pub struct BlockchainConfig {
    pub evm: Option<ChainFamilyConfig<Evm>>,
    pub solana: Option<ChainFamilyConfig<Solana>>,
    pub stellar: Option<ChainFamilyConfig<Stellar>>,
}

/// Blockchain API clients
pub struct Blockchain {
    pub evm: Option<BlockchainClient<Evm>>,
    pub solana: Option<BlockchainClient<Solana>>,
    pub stellar: Option<BlockchainClient<Stellar>>,
}

impl Blockchain {
    /// Create a new Blockchain API client from the given configuration
    pub fn new(config: BlockchainConfig) -> Self {
        let evm = config.evm.map(BlockchainClient::new);
        let solana = config.solana.map(BlockchainClient::new);
        let stellar = config.stellar.map(BlockchainClient::new);

        Self {
            evm,
            solana,
            stellar,
        }
    }
}
