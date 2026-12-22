use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::fmt::{self, Display};
use std::str::FromStr;

/// A Stellar network, used as the config key for its RPC nodes.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
pub enum Network {
    Mainnet,
    Testnet,
}

impl Display for Network {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Network::Mainnet => "mainnet",
            Network::Testnet => "testnet",
        })
    }
}

impl FromStr for Network {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "mainnet" => Ok(Network::Mainnet),
            "testnet" => Ok(Network::Testnet),
            other => Err(format!("unknown Stellar network: {other}")),
        }
    }
}

/// A request that only names the network (`getLatestLedger`).
#[derive(Serialize, Deserialize)]
pub struct NetworkRequest {
    pub network: Network,
}

/// A base64 `TransactionEnvelope`, for `sendTransaction` and `simulateTransaction`.
#[derive(Serialize, Deserialize)]
pub struct TransactionRequest<'a> {
    pub network: Network,
    pub transaction: Cow<'a, str>,
}

/// Looks up a transaction by its hex hash (`getTransaction`).
#[derive(Serialize, Deserialize)]
pub struct GetTransactionRequest<'a> {
    pub network: Network,
    pub hash: Cow<'a, str>,
}

/// Reads ledger entries by base64 `LedgerKey` (`getLedgerEntries`).
#[derive(Serialize, Deserialize)]
pub struct GetLedgerEntriesRequest<'a> {
    pub network: Network,
    pub keys: Cow<'a, [String]>,
}
