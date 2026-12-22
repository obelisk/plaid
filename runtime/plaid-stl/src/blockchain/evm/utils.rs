use crate::blockchain::{evm::types::BasicRpcResponse, RpcError};

/// Parses a basic RPC response and returns the result as a string.
///
/// Returns an `RpcError` if the response contains an error or has an unexpected format.
pub fn parse_basic_rpc_response(response: BasicRpcResponse) -> Result<String, RpcError> {
    match (response.error, response.result) {
        (Some(error), _) => Err(error.into()),
        (_, Some(data)) => Ok(data),
        _ => Err(RpcError::UnexpectedResponseFormat),
    }
}
