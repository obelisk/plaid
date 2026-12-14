use std::{borrow::Cow, fmt::Display};

use plaid_stl::blockchain::solana::types::UnvalidatedSignature;
use serde::Serialize;
use serde_json::json;

use plaid_stl::blockchain::solana::types::Commitment;

use crate::apis::blockchain::common::rpc::JsonRpcRequest;

/// Length of an ed25519 signature, in bytes.
const SIGNATURE_LEN: usize = 64;

/// Why a serialized transaction could not be parsed far enough to read its signature.
#[derive(Debug)]
pub enum TransactionParseError {
    /// The transaction is not valid base64.
    NotBase64(base64::DecodeError),
    /// The transaction ends before its signature count or first signature.
    Truncated,
    /// The transaction carries no signatures.
    NoSignatures,
}

impl Display for TransactionParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotBase64(e) => write!(f, "transaction is not valid base64: {e}"),
            Self::Truncated => write!(f, "transaction is truncated"),
            Self::NoSignatures => write!(f, "transaction is not signed"),
        }
    }
}

/// Derives a transaction's signature from its wire format.
///
/// A serialized transaction starts with a compact-u16 signature count (1-3
/// bytes, high bit set on all but the last) followed by the signatures. The
/// first signature is the transaction's own (the fee payer's).
pub fn signature_from_transaction(
    transaction: &str,
) -> Result<UnvalidatedSignature, TransactionParseError> {
    let bytes = base64::decode(transaction).map_err(TransactionParseError::NotBase64)?;

    // A zero count means the transaction is unsigned, so what follows is the
    // message rather than a signature.
    if bytes.first() == Some(&0) {
        return Err(TransactionParseError::NoSignatures);
    }

    // Skip the signature count: only its length matters, not its value. Each
    // byte's high bit flags "another byte follows", so the first byte without
    // it ends the prefix. Each byte carries 7 value bits, so a u16 needs at
    // most 3 (two bytes hold only 14 bits).
    let signatures_start = bytes
        .iter()
        .take(3)
        .position(|byte| byte & 0x80 == 0)
        .map(|i| i + 1)
        .ok_or(TransactionParseError::Truncated)?;

    let signature = bytes
        .get(signatures_start..signatures_start + SIGNATURE_LEN)
        .ok_or(TransactionParseError::Truncated)?;

    Ok(UnvalidatedSignature::new(
        bs58::encode(signature).into_string(),
    ))
}

/// JSON-RPC methods we can call on Solana nodes.
///
/// Mirrors `evm::utils::RpcMethods`. The generic `execute_rpc_call` requires the
/// method type to be `Serialize` (wire format) + `Display` (logging).
#[derive(Clone)]
pub enum RpcMethods {
    SendTransaction,
    GetBalance,
    GetAccountInfo,
    GetSlot,
    GetLatestBlockhash,
    GetTransactionCount,
    GetTransaction,
    GetSignatureStatuses,
    GetBlock,
    GetMultipleAccounts,
    GetProgramAccounts,
    GetTokenAccountsByOwner,
    GetTokenAccountBalance,
    GetTokenSupply,
    GetMinimumBalanceForRentExemption,
    GetFeeForMessage,
    GetRecentPrioritizationFees,
    SimulateTransaction,
    GetSignaturesForAddress,
}

impl Display for RpcMethods {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SendTransaction => write!(f, "sendTransaction"),
            Self::GetBalance => write!(f, "getBalance"),
            Self::GetAccountInfo => write!(f, "getAccountInfo"),
            Self::GetSlot => write!(f, "getSlot"),
            Self::GetLatestBlockhash => write!(f, "getLatestBlockhash"),
            Self::GetTransactionCount => write!(f, "getTransactionCount"),
            Self::GetTransaction => write!(f, "getTransaction"),
            Self::GetSignatureStatuses => write!(f, "getSignatureStatuses"),
            Self::GetBlock => write!(f, "getBlock"),
            Self::GetMultipleAccounts => write!(f, "getMultipleAccounts"),
            Self::GetProgramAccounts => write!(f, "getProgramAccounts"),
            Self::GetTokenAccountsByOwner => write!(f, "getTokenAccountsByOwner"),
            Self::GetTokenAccountBalance => write!(f, "getTokenAccountBalance"),
            Self::GetTokenSupply => write!(f, "getTokenSupply"),
            Self::GetMinimumBalanceForRentExemption => {
                write!(f, "getMinimumBalanceForRentExemption")
            }
            Self::GetFeeForMessage => write!(f, "getFeeForMessage"),
            Self::GetRecentPrioritizationFees => write!(f, "getRecentPrioritizationFees"),
            Self::SimulateTransaction => write!(f, "simulateTransaction"),
            Self::GetSignaturesForAddress => write!(f, "getSignaturesForAddress"),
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

pub fn build_send_transaction_request(
    transaction: Cow<'_, str>,
    commitment: Commitment,
) -> JsonRpcRequest<'_, RpcMethods, (Cow<'_, str>, serde_json::Value)> {
    // [base64Tx, { "encoding": "base64", "preflightCommitment": <configured> }]
    let params = (
        transaction,
        json!({ "encoding": "base64", "preflightCommitment": commitment }),
    );
    JsonRpcRequest::new(RpcMethods::SendTransaction, Some(params))
}

pub fn build_get_signature_status_request(
    signatures: Cow<'_, [UnvalidatedSignature]>,
    search_tx_history: bool,
) -> JsonRpcRequest<'_, RpcMethods, (Cow<'_, [UnvalidatedSignature]>, serde_json::Value)> {
    let params = (
        signatures,
        json!({ "searchTransactionHistory": search_tx_history }),
    );
    JsonRpcRequest::new(RpcMethods::GetSignatureStatuses, Some(params))
}
