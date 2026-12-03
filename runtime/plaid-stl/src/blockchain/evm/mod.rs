pub mod types;
mod utils;

use std::fmt::Display;

pub use utils::{parse_basic_rpc_response, parse_detailed_rpc_response, EvmError};

use crate::{
    blockchain::{
        evm::types::{
            BasicRpcResponse, BlockTag, ChainId, ConfirmTransactionRequest, DetailedRpcResponse,
            EstimateGasRequest, EthCallRequest, GetAddressMetadataRequest, GetBlockRequest,
            GetFeeHistoryRequest, GetGasPriceRequest, GetLogsRequest, GetTransactionRequest,
            TransactionReceipt,
        },
        ConfirmTransactionOptions,
    },
    PlaidFunctionError,
};

const DETAILED_RETURN_BUFFER_SIZE: usize = 1024 * 1024; // 1 MiB
const BASIC_RETURN_BUFFER_SIZE: usize = 1024 * 10; // 10 KiB

/// Returns information about a transaction requested by transaction hash.
/// See https://ethereum.org/developers/docs/apis/json-rpc/#eth_gettransactionbyhash for more details.
pub fn get_transaction_by_hash(
    hash: impl Display,
    chain_id: impl Into<ChainId>,
) -> Result<DetailedRpcResponse, PlaidFunctionError> {
    extern "C" {
        new_host_function_with_error_buffer!(blockchain_evm, get_transaction_by_hash);
    }

    let request = GetTransactionRequest {
        chain_id: chain_id.into(),
        hash: hash.to_string(),
    };

    let request =
        serde_json::to_string(&request).map_err(|_| PlaidFunctionError::ErrorCouldNotSerialize)?;

    let mut return_buffer = vec![0; DETAILED_RETURN_BUFFER_SIZE];

    let res = unsafe {
        blockchain_evm_get_transaction_by_hash(
            request.as_ptr(),
            request.len(),
            return_buffer.as_mut_ptr(),
            DETAILED_RETURN_BUFFER_SIZE,
        )
    };

    if res < 0 {
        return Err(res.into());
    }

    return_buffer.truncate(res as usize);

    match std::str::from_utf8(&return_buffer) {
        Ok(x) => Ok(serde_json::from_str(x).map_err(|_| PlaidFunctionError::InternalApiError)?),
        Err(_) => Err(PlaidFunctionError::InternalApiError),
    }
}

/// Returns the receipt of a transaction by transaction hash.
/// See https://ethereum.org/developers/docs/apis/json-rpc/#eth_gettransactionreceipt for more details.
pub fn get_transaction_receipt(
    hash: impl Display,
    chain_id: impl Into<ChainId>,
) -> Result<DetailedRpcResponse, PlaidFunctionError> {
    extern "C" {
        new_host_function_with_error_buffer!(blockchain_evm, get_transaction_receipt);
    }

    let request = GetTransactionRequest {
        chain_id: chain_id.into(),
        hash: hash.to_string(),
    };

    let request =
        serde_json::to_string(&request).map_err(|_| PlaidFunctionError::ErrorCouldNotSerialize)?;

    let mut return_buffer = vec![0; DETAILED_RETURN_BUFFER_SIZE];

    let res = unsafe {
        blockchain_evm_get_transaction_receipt(
            request.as_ptr(),
            request.len(),
            return_buffer.as_mut_ptr(),
            DETAILED_RETURN_BUFFER_SIZE,
        )
    };

    if res < 0 {
        return Err(res.into());
    }

    return_buffer.truncate(res as usize);

    match std::str::from_utf8(&return_buffer) {
        Ok(x) => Ok(serde_json::from_str(x).map_err(|_| PlaidFunctionError::InternalApiError)?),
        Err(_) => Err(PlaidFunctionError::InternalApiError),
    }
}

/// Creates new message call transaction or a contract creation for signed transactions.
/// See https://ethereum.org/developers/docs/apis/json-rpc/#eth_sendrawtransaction for more details.
pub fn send_raw_transaction(
    signed_tx: impl Display,
    chain_id: impl Into<ChainId>,
) -> Result<BasicRpcResponse, PlaidFunctionError> {
    extern "C" {
        new_host_function_with_error_buffer!(blockchain_evm, send_raw_transaction);
    }

    let request = types::SendRawTransactionRequest {
        chain_id: chain_id.into(),
        signed_tx: signed_tx.to_string(),
    };

    let request =
        serde_json::to_string(&request).map_err(|_| PlaidFunctionError::ErrorCouldNotSerialize)?;

    let mut return_buffer = vec![0; BASIC_RETURN_BUFFER_SIZE];

    let res = unsafe {
        blockchain_evm_send_raw_transaction(
            request.as_ptr(),
            request.len(),
            return_buffer.as_mut_ptr(),
            BASIC_RETURN_BUFFER_SIZE,
        )
    };

    if res < 0 {
        return Err(res.into());
    }

    return_buffer.truncate(res as usize);

    match std::str::from_utf8(&return_buffer) {
        Ok(x) => Ok(serde_json::from_str(x).map_err(|_| PlaidFunctionError::InternalApiError)?),
        Err(_) => Err(PlaidFunctionError::InternalApiError),
    }
}

/// Returns the number of transactions sent from an address.
/// See https://ethereum.org/developers/docs/apis/json-rpc/#eth_gettransactioncount for more details.
pub fn get_transaction_count(
    address: impl Display,
    chain_id: impl Into<ChainId>,
    block_tag: BlockTag,
) -> Result<BasicRpcResponse, PlaidFunctionError> {
    extern "C" {
        new_host_function_with_error_buffer!(blockchain_evm, get_transaction_count);
    }

    let request = GetAddressMetadataRequest {
        chain_id: chain_id.into(),
        address: address.to_string(),
        block_tag,
    };

    let request =
        serde_json::to_string(&request).map_err(|_| PlaidFunctionError::ErrorCouldNotSerialize)?;

    let mut return_buffer = vec![0; BASIC_RETURN_BUFFER_SIZE];

    let res = unsafe {
        blockchain_evm_get_transaction_count(
            request.as_ptr(),
            request.len(),
            return_buffer.as_mut_ptr(),
            BASIC_RETURN_BUFFER_SIZE,
        )
    };

    if res < 0 {
        return Err(res.into());
    }

    return_buffer.truncate(res as usize);

    match std::str::from_utf8(&return_buffer) {
        Ok(x) => Ok(serde_json::from_str(x).map_err(|_| PlaidFunctionError::InternalApiError)?),
        Err(_) => Err(PlaidFunctionError::InternalApiError),
    }
}

/// Returns the balance of an address.
/// See https://ethereum.org/developers/docs/apis/json-rpc/#eth_getbalance for more details.
pub fn get_balance(
    address: impl Display,
    chain_id: impl Into<ChainId>,
    block_tag: BlockTag,
) -> Result<BasicRpcResponse, PlaidFunctionError> {
    extern "C" {
        new_host_function_with_error_buffer!(blockchain_evm, get_balance);
    }

    let request = GetAddressMetadataRequest {
        chain_id: chain_id.into(),
        address: address.to_string(),
        block_tag,
    };

    let request =
        serde_json::to_string(&request).map_err(|_| PlaidFunctionError::ErrorCouldNotSerialize)?;

    let mut return_buffer = vec![0; BASIC_RETURN_BUFFER_SIZE];

    let res = unsafe {
        blockchain_evm_get_balance(
            request.as_ptr(),
            request.len(),
            return_buffer.as_mut_ptr(),
            BASIC_RETURN_BUFFER_SIZE,
        )
    };

    if res < 0 {
        return Err(res.into());
    }

    return_buffer.truncate(res as usize);

    match std::str::from_utf8(&return_buffer) {
        Ok(x) => Ok(serde_json::from_str(x).map_err(|_| PlaidFunctionError::InternalApiError)?),
        Err(_) => Err(PlaidFunctionError::InternalApiError),
    }
}

/// Generates and returns an estimate of how much gas is necessary to allow the transaction to complete.
/// The transaction will not be added to the blockchain. Note that the estimate may be significantly more
/// than the amount of gas actually used by the transaction, for a variety of reasons including EVM mechanics and node performance.
///
/// See https://ethereum.org/developers/docs/apis/json-rpc/#eth_estimategas for more details.
pub fn estimate_gas(request: EstimateGasRequest) -> Result<BasicRpcResponse, PlaidFunctionError> {
    extern "C" {
        new_host_function_with_error_buffer!(blockchain_evm, estimate_gas);
    }

    let request =
        serde_json::to_string(&request).map_err(|_| PlaidFunctionError::ErrorCouldNotSerialize)?;

    let mut return_buffer = vec![0; BASIC_RETURN_BUFFER_SIZE];

    let res = unsafe {
        blockchain_evm_estimate_gas(
            request.as_ptr(),
            request.len(),
            return_buffer.as_mut_ptr(),
            BASIC_RETURN_BUFFER_SIZE,
        )
    };

    if res < 0 {
        return Err(res.into());
    }

    return_buffer.truncate(res as usize);

    match std::str::from_utf8(&return_buffer) {
        Ok(x) => Ok(serde_json::from_str(x).map_err(|_| PlaidFunctionError::InternalApiError)?),
        Err(_) => Err(PlaidFunctionError::InternalApiError),
    }
}

/// Executes a new message call immediately without creating a transaction on the blockchain.
/// Often used for executing read-only smart contract functions, for example the balanceOf for an ERC-20 contract.
///
/// See https://ethereum.org/developers/docs/apis/json-rpc/#eth_call for more details.
pub fn eth_call(
    to: impl Display,
    data: impl Display,
    chain_id: impl Into<ChainId>,
    block_tag: BlockTag,
) -> Result<BasicRpcResponse, PlaidFunctionError> {
    extern "C" {
        new_host_function_with_error_buffer!(blockchain_evm, eth_call);
    }

    let request = EthCallRequest {
        chain_id: chain_id.into(),
        block_tag,
        to: to.to_string(),
        data: data.to_string(),
    };

    let request =
        serde_json::to_string(&request).map_err(|_| PlaidFunctionError::ErrorCouldNotSerialize)?;

    let mut return_buffer = vec![0; BASIC_RETURN_BUFFER_SIZE];

    let res = unsafe {
        blockchain_evm_eth_call(
            request.as_ptr(),
            request.len(),
            return_buffer.as_mut_ptr(),
            BASIC_RETURN_BUFFER_SIZE,
        )
    };

    if res < 0 {
        return Err(res.into());
    }

    return_buffer.truncate(res as usize);

    match std::str::from_utf8(&return_buffer) {
        Ok(x) => Ok(serde_json::from_str(x).map_err(|_| PlaidFunctionError::InternalApiError)?),
        Err(_) => Err(PlaidFunctionError::InternalApiError),
    }
}

/// Returns an estimate of the current price per gas in wei.
/// See https://ethereum.org/developers/docs/apis/json-rpc/#eth_gasprice for more details.
pub fn gas_price(chain_id: impl Into<ChainId>) -> Result<BasicRpcResponse, PlaidFunctionError> {
    extern "C" {
        new_host_function_with_error_buffer!(blockchain_evm, gas_price);
    }

    let request = GetGasPriceRequest {
        chain_id: chain_id.into(),
    };

    let request =
        serde_json::to_string(&request).map_err(|_| PlaidFunctionError::ErrorCouldNotSerialize)?;

    let mut return_buffer = vec![0; BASIC_RETURN_BUFFER_SIZE];

    let res = unsafe {
        blockchain_evm_gas_price(
            request.as_ptr(),
            request.len(),
            return_buffer.as_mut_ptr(),
            BASIC_RETURN_BUFFER_SIZE,
        )
    };

    if res < 0 {
        return Err(res.into());
    }

    return_buffer.truncate(res as usize);

    match std::str::from_utf8(&return_buffer) {
        Ok(x) => Ok(serde_json::from_str(x).map_err(|_| PlaidFunctionError::InternalApiError)?),
        Err(_) => Err(PlaidFunctionError::InternalApiError),
    }
}

/// Returns an array of all logs matching a given filter object.
/// See https://ethereum.org/developers/docs/apis/json-rpc/#eth_getlogs for more details.
pub fn get_logs(
    chain_id: impl Into<ChainId>,
    from_block: BlockTag,
    to_block: BlockTag,
    address: Option<Vec<String>>,
    topics: Option<Vec<String>>,
) -> Result<DetailedRpcResponse, PlaidFunctionError> {
    extern "C" {
        new_host_function_with_error_buffer!(blockchain_evm, get_logs);
    }

    let request = GetLogsRequest {
        chain_id: chain_id.into(),
        from_block,
        to_block,
        address,
        topics,
    };

    let request =
        serde_json::to_string(&request).map_err(|_| PlaidFunctionError::ErrorCouldNotSerialize)?;

    let mut return_buffer = vec![0; DETAILED_RETURN_BUFFER_SIZE];

    let res = unsafe {
        blockchain_evm_get_logs(
            request.as_ptr(),
            request.len(),
            return_buffer.as_mut_ptr(),
            DETAILED_RETURN_BUFFER_SIZE,
        )
    };

    if res < 0 {
        return Err(res.into());
    }

    return_buffer.truncate(res as usize);

    match std::str::from_utf8(&return_buffer) {
        Ok(x) => Ok(serde_json::from_str(x).map_err(|_| PlaidFunctionError::InternalApiError)?),
        Err(_) => Err(PlaidFunctionError::InternalApiError),
    }
}

/// Returns information about a block by block number or tag
/// See https://ethereum.org/developers/docs/apis/json-rpc/#eth_getblockbynumber for more details.
pub fn get_block(
    chain_id: impl Into<ChainId>,
    block_tag: BlockTag,
    hydrated_transactions: bool,
) -> Result<DetailedRpcResponse, PlaidFunctionError> {
    extern "C" {
        new_host_function_with_error_buffer!(blockchain_evm, get_block);
    }

    let request = GetBlockRequest {
        chain_id: chain_id.into(),
        block_tag,
        hydrated_transactions,
    };

    let request =
        serde_json::to_string(&request).map_err(|_| PlaidFunctionError::ErrorCouldNotSerialize)?;

    let mut return_buffer = vec![0; DETAILED_RETURN_BUFFER_SIZE];

    let res = unsafe {
        blockchain_evm_get_block(
            request.as_ptr(),
            request.len(),
            return_buffer.as_mut_ptr(),
            DETAILED_RETURN_BUFFER_SIZE,
        )
    };

    if res < 0 {
        return Err(res.into());
    }

    return_buffer.truncate(res as usize);

    match std::str::from_utf8(&return_buffer) {
        Ok(x) => Ok(serde_json::from_str(x).map_err(|_| PlaidFunctionError::InternalApiError)?),
        Err(_) => Err(PlaidFunctionError::InternalApiError),
    }
}

/// Returns historical fee market data for up to `block_count` blocks ending at `block_tag`.
/// The response includes base fee per gas and gas-used ratio for each block, and effective
/// priority fee percentiles when `reward_percentiles` is provided.
///
/// See https://www.alchemy.com/docs/chains/abstract/abstract-api-endpoints/eth-fee-history for more details.
pub fn get_fee_history(
    chain_id: impl Into<ChainId>,
    block_count: u16,
    block_tag: BlockTag,
    reward_percentiles: Option<Vec<u8>>,
) -> Result<DetailedRpcResponse, PlaidFunctionError> {
    extern "C" {
        new_host_function_with_error_buffer!(blockchain_evm, get_fee_history);
    }

    let request = GetFeeHistoryRequest {
        chain_id: chain_id.into(),
        block_count,
        block_tag,
        reward_percentiles,
    };

    let request =
        serde_json::to_string(&request).map_err(|_| PlaidFunctionError::ErrorCouldNotSerialize)?;

    let mut return_buffer = vec![0; DETAILED_RETURN_BUFFER_SIZE];

    let res = unsafe {
        blockchain_evm_get_fee_history(
            request.as_ptr(),
            request.len(),
            return_buffer.as_mut_ptr(),
            DETAILED_RETURN_BUFFER_SIZE,
        )
    };

    if res < 0 {
        return Err(res.into());
    }

    return_buffer.truncate(res as usize);

    match std::str::from_utf8(&return_buffer) {
        Ok(x) => Ok(serde_json::from_str(x).map_err(|_| PlaidFunctionError::InternalApiError)?),
        Err(_) => Err(PlaidFunctionError::InternalApiError),
    }
}

/// Broadcasts a signed transaction and polls for its receipt until it is mined
/// or the poll budget in `options` is exhausted.
///
/// Unlike [`send_raw_transaction`], which returns as soon as the node accepts
/// the broadcast, this call blocks until the transaction is included in a block
/// and returns the resulting [`TransactionReceipt`]. If no receipt appears
/// within `options.max_poll_attempts` polls (spaced `options.poll_interval_ms`
/// apart), an error is returned — the transaction may still be mined later, so
/// callers should not blindly re-broadcast.
///
/// NOTE: EIP-4844 blob transactions are not supported. The transaction hash is
/// derived locally from the submitted bytes, which for blob transactions
/// includes the blob sidecar and therefore does not match the on-chain
/// transaction hash; confirmation would poll the wrong hash and time out.
pub fn confirm_transaction(
    chain_id: impl Into<ChainId>,
    signed_tx: &str,
    options: ConfirmTransactionOptions,
) -> Result<TransactionReceipt, PlaidFunctionError> {
    extern "C" {
        new_host_function_with_error_buffer!(blockchain_evm, confirm_transaction);
    }

    let request = ConfirmTransactionRequest {
        chain_id: chain_id.into(),
        signed_transaction: signed_tx.to_string(),
        options,
    };
    let request =
        serde_json::to_string(&request).map_err(|_| PlaidFunctionError::ErrorCouldNotSerialize)?;

    let mut return_buffer = vec![0; DETAILED_RETURN_BUFFER_SIZE];
    let res = unsafe {
        blockchain_evm_confirm_transaction(
            request.as_ptr(),
            request.len(),
            return_buffer.as_mut_ptr(),
            DETAILED_RETURN_BUFFER_SIZE,
        )
    };

    if res < 0 {
        return Err(res.into());
    }

    return_buffer.truncate(res as usize);

    match std::str::from_utf8(&return_buffer) {
        Ok(x) => Ok(serde_json::from_str(x).map_err(|_| PlaidFunctionError::InternalApiError)?),
        Err(_) => Err(PlaidFunctionError::InternalApiError),
    }
}
