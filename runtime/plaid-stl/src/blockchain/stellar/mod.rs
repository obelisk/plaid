pub mod types;

use std::borrow::Cow;

use crate::blockchain::stellar::types::{
    GetLedgerEntriesRequest, GetTransactionRequest, Network, NetworkRequest, TransactionRequest,
};
use crate::blockchain::{finish, serialize_request, RpcResponse};
use crate::PlaidFunctionError;

/// Simulation results carry the full footprint and events, so leave room.
const RETURN_BUFFER_SIZE: usize = 1024 * 1024; // 1 MiB

/// Submits a signed base64 `TransactionEnvelope` (`sendTransaction`).
pub fn send_transaction(
    transaction: impl AsRef<str>,
    network: Network,
) -> Result<RpcResponse, PlaidFunctionError> {
    extern "C" {
        new_host_function_with_error_buffer!(blockchain_stellar, send_transaction);
    }
    let request = serialize_request(&TransactionRequest {
        network,
        transaction: Cow::Borrowed(transaction.as_ref()),
    })?;
    let mut buffer = vec![0; RETURN_BUFFER_SIZE];
    let res = unsafe {
        blockchain_stellar_send_transaction(
            request.as_ptr(),
            request.len(),
            buffer.as_mut_ptr(),
            RETURN_BUFFER_SIZE,
        )
    };
    finish(res, buffer)
}

/// Simulates a base64 `TransactionEnvelope` to get its footprint, resource fee and auth
/// entries (`simulateTransaction`). The envelope does not need signatures.
pub fn simulate_transaction(
    transaction: impl AsRef<str>,
    network: Network,
) -> Result<RpcResponse, PlaidFunctionError> {
    extern "C" {
        new_host_function_with_error_buffer!(blockchain_stellar, simulate_transaction);
    }
    let request = serialize_request(&TransactionRequest {
        network,
        transaction: Cow::Borrowed(transaction.as_ref()),
    })?;
    let mut buffer = vec![0; RETURN_BUFFER_SIZE];
    let res = unsafe {
        blockchain_stellar_simulate_transaction(
            request.as_ptr(),
            request.len(),
            buffer.as_mut_ptr(),
            RETURN_BUFFER_SIZE,
        )
    };
    finish(res, buffer)
}

/// Looks up a transaction's status by its hex hash (`getTransaction`).
pub fn get_transaction(
    hash: impl AsRef<str>,
    network: Network,
) -> Result<RpcResponse, PlaidFunctionError> {
    extern "C" {
        new_host_function_with_error_buffer!(blockchain_stellar, get_transaction);
    }
    let request = serialize_request(&GetTransactionRequest {
        network,
        hash: Cow::Borrowed(hash.as_ref()),
    })?;
    let mut buffer = vec![0; RETURN_BUFFER_SIZE];
    let res = unsafe {
        blockchain_stellar_get_transaction(
            request.as_ptr(),
            request.len(),
            buffer.as_mut_ptr(),
            RETURN_BUFFER_SIZE,
        )
    };
    finish(res, buffer)
}

/// Reads ledger entries by base64 `LedgerKey`, for example an account's sequence
/// number (`getLedgerEntries`).
pub fn get_ledger_entries(
    keys: &[String],
    network: Network,
) -> Result<RpcResponse, PlaidFunctionError> {
    extern "C" {
        new_host_function_with_error_buffer!(blockchain_stellar, get_ledger_entries);
    }
    let request = serialize_request(&GetLedgerEntriesRequest {
        network,
        keys: Cow::Borrowed(keys),
    })?;
    let mut buffer = vec![0; RETURN_BUFFER_SIZE];
    let res = unsafe {
        blockchain_stellar_get_ledger_entries(
            request.as_ptr(),
            request.len(),
            buffer.as_mut_ptr(),
            RETURN_BUFFER_SIZE,
        )
    };
    finish(res, buffer)
}

/// Returns the latest ledger sequence and protocol version (`getLatestLedger`).
pub fn get_latest_ledger(network: Network) -> Result<RpcResponse, PlaidFunctionError> {
    extern "C" {
        new_host_function_with_error_buffer!(blockchain_stellar, get_latest_ledger);
    }
    let request = serialize_request(&NetworkRequest { network })?;
    let mut buffer = vec![0; RETURN_BUFFER_SIZE];
    let res = unsafe {
        blockchain_stellar_get_latest_ledger(
            request.as_ptr(),
            request.len(),
            buffer.as_mut_ptr(),
            RETURN_BUFFER_SIZE,
        )
    };
    finish(res, buffer)
}
