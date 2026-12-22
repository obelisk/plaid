use serde::{de::DeserializeOwned, Deserialize, Serialize};

use crate::PlaidFunctionError;

pub mod evm;
pub mod solana;
pub mod stellar;

/// A JSON-RPC error object, as returned by a node.
#[derive(Deserialize, Debug, Clone)]
pub struct JsonRpcError {
    /// Error code indicating the type of failure.
    pub code: i32,
    /// Human-readable error message.
    pub message: String,
    /// Additional error data. Its shape varies by chain and method.
    pub data: Option<serde_json::Value>,
}

/// A JSON-RPC response envelope. Use [`parse_rpc_response`] to extract a typed result.
#[derive(Deserialize, Debug, Clone)]
pub struct RpcResponse {
    /// Present if the call failed.
    pub error: Option<JsonRpcError>,
    /// Present if the call succeeded.
    pub result: Option<serde_json::Value>,
}

/// Errors surfaced when interpreting a JSON-RPC response on the guest side.
#[derive(Debug)]
pub enum RpcError {
    /// The `result` could not be deserialized into the requested type.
    FailedToDeserialize(serde_json::Error),
    /// The node returned a JSON-RPC error.
    RpcError {
        code: i32,
        message: String,
        data: Option<serde_json::Value>,
    },
    /// The response had neither a `result` nor an `error`.
    UnexpectedResponseFormat,
}

impl From<JsonRpcError> for RpcError {
    fn from(error: JsonRpcError) -> Self {
        RpcError::RpcError {
            code: error.code,
            message: error.message,
            data: error.data,
        }
    }
}

/// Extracts and deserializes the `result` of a JSON-RPC response into `T`.
pub fn parse_rpc_response<T: DeserializeOwned>(response: RpcResponse) -> Result<T, RpcError> {
    match (response.error, response.result) {
        (Some(error), _) => Err(error.into()),
        (_, Some(result)) => serde_json::from_value(result).map_err(RpcError::FailedToDeserialize),
        _ => Err(RpcError::UnexpectedResponseFormat),
    }
}

/// Serialize a request type to the JSON the host expects.
fn serialize_request<R: Serialize>(request: &R) -> Result<String, PlaidFunctionError> {
    serde_json::to_string(request).map_err(|_| PlaidFunctionError::ErrorCouldNotSerialize)
}

/// Interpret the host return code + buffer as a JSON value of type `T`.
fn finish<T: DeserializeOwned>(res: i32, mut buffer: Vec<u8>) -> Result<T, PlaidFunctionError> {
    if res < 0 {
        return Err(res.into());
    }
    buffer.truncate(res as usize);
    serde_json::from_slice(&buffer).map_err(|_| PlaidFunctionError::InternalApiError)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(json: &str) -> Result<u64, RpcError> {
        parse_rpc_response(serde_json::from_str(json).unwrap())
    }

    #[test]
    fn parses_result() {
        assert_eq!(parse(r#"{"result":7}"#).unwrap(), 7);
    }

    #[test]
    fn surfaces_node_error_with_any_data_shape() {
        for data in [r#""0x08c379a0""#, r#"{"logs":[]}"#] {
            let json = format!(r#"{{"error":{{"code":-32000,"message":"m","data":{data}}}}}"#);
            let expected: serde_json::Value = serde_json::from_str(data).unwrap();
            match parse(&json) {
                Err(RpcError::RpcError { code, data, .. }) => {
                    assert_eq!((code, data), (-32000, Some(expected)));
                }
                other => panic!("expected RpcError, got {other:?}"),
            }
        }
    }

    #[test]
    fn rejects_mismatched_and_empty_responses() {
        assert!(matches!(
            parse(r#"{"result":"x"}"#),
            Err(RpcError::FailedToDeserialize(_))
        ));
        assert!(matches!(
            parse("{}"),
            Err(RpcError::UnexpectedResponseFormat)
        ));
    }
}
