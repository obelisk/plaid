use std::fmt::Display;

use serde::Serialize;

/// JSON-RPC methods we call on Stellar RPC nodes. Mirrors `solana::utils::RpcMethods`.
pub enum RpcMethods {
    SendTransaction,
    SimulateTransaction,
    GetTransaction,
    GetLedgerEntries,
    GetLatestLedger,
}

impl Display for RpcMethods {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SendTransaction => write!(f, "sendTransaction"),
            Self::SimulateTransaction => write!(f, "simulateTransaction"),
            Self::GetTransaction => write!(f, "getTransaction"),
            Self::GetLedgerEntries => write!(f, "getLedgerEntries"),
            Self::GetLatestLedger => write!(f, "getLatestLedger"),
        }
    }
}

// Could be derived, but this ensures it's in line with the Display impl.
impl Serialize for RpcMethods {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&self.to_string())
    }
}
