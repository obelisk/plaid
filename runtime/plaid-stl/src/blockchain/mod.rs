pub mod evm;
pub mod solana;

use serde::{Deserialize, Serialize};

/// Polling parameters for [`ConfirmTransactionRequest`].
#[derive(Deserialize, Serialize)]
pub struct ConfirmTransactionOptions {
    /// How many times to poll for the receipt before giving up
    pub max_poll_attempts: u8,
    /// Milliseconds to wait between receipt polls
    pub poll_interval_ms: u16,
}

impl ConfirmTransactionOptions {
    pub fn new(max_poll_attempts: u8, poll_interval_ms: u16) -> Self {
        Self {
            max_poll_attempts,
            poll_interval_ms,
        }
    }
}

impl Default for ConfirmTransactionOptions {
    fn default() -> Self {
        Self {
            max_poll_attempts: 30,
            poll_interval_ms: 1000,
        }
    }
}
