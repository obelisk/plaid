mod utils;

use std::sync::Arc;

use plaid_stl::blockchain::stellar::types::{
    GetLedgerEntriesRequest, GetTransactionRequest, Network, NetworkRequest, TransactionRequest,
};
use serde_json::{json, Value};

use crate::{
    apis::{
        blockchain::{
            common::{
                rpc::JsonRpcRequest, BlockchainClient, BlockchainError, ChainFamily, NoOptions,
            },
            stellar::utils::RpcMethods,
        },
        ApiError,
    },
    loader::PlaidModule,
};

pub struct Stellar;

impl ChainFamily for Stellar {
    type Identifier = Network;
    type Options = NoOptions;
}

impl BlockchainClient<Stellar> {
    /// Submits a signed base64 `TransactionEnvelope` (`sendTransaction`).
    pub async fn send_transaction(
        &self,
        params: &str,
        module: Arc<PlaidModule>,
    ) -> Result<String, ApiError> {
        let request = serde_json::from_str::<TransactionRequest>(params)
            .map_err(BlockchainError::SerdeError)?;
        let params = json!({ "transaction": request.transaction });
        let rpc = JsonRpcRequest::new(RpcMethods::SendTransaction, Some(params));

        self.execute_rpc_call(request.network, rpc, module).await
    }

    /// Simulates a base64 `TransactionEnvelope` and returns its footprint, resource
    /// fee and auth entries without changing state (`simulateTransaction`).
    pub async fn simulate_transaction(
        &self,
        params: &str,
        module: Arc<PlaidModule>,
    ) -> Result<String, ApiError> {
        let request = serde_json::from_str::<TransactionRequest>(params)
            .map_err(BlockchainError::SerdeError)?;
        let params = json!({ "transaction": request.transaction });
        let rpc = JsonRpcRequest::new(RpcMethods::SimulateTransaction, Some(params));

        self.execute_rpc_call(request.network, rpc, module).await
    }

    /// Looks up a transaction's status by its hex hash (`getTransaction`).
    pub async fn get_transaction(
        &self,
        params: &str,
        module: Arc<PlaidModule>,
    ) -> Result<String, ApiError> {
        let request = serde_json::from_str::<GetTransactionRequest>(params)
            .map_err(BlockchainError::SerdeError)?;
        let params = json!({ "hash": request.hash });
        let rpc = JsonRpcRequest::new(RpcMethods::GetTransaction, Some(params));

        self.execute_rpc_call(request.network, rpc, module).await
    }

    /// Reads ledger entries by base64 `LedgerKey` (`getLedgerEntries`).
    pub async fn get_ledger_entries(
        &self,
        params: &str,
        module: Arc<PlaidModule>,
    ) -> Result<String, ApiError> {
        let request = serde_json::from_str::<GetLedgerEntriesRequest>(params)
            .map_err(BlockchainError::SerdeError)?;
        let params = json!({ "keys": request.keys });
        let rpc = JsonRpcRequest::new(RpcMethods::GetLedgerEntries, Some(params));

        self.execute_rpc_call(request.network, rpc, module).await
    }

    /// Returns the latest ledger sequence and protocol version (`getLatestLedger`).
    pub async fn get_latest_ledger(
        &self,
        params: &str,
        module: Arc<PlaidModule>,
    ) -> Result<String, ApiError> {
        let request =
            serde_json::from_str::<NetworkRequest>(params).map_err(BlockchainError::SerdeError)?;
        let rpc = JsonRpcRequest::<_, Value>::new(RpcMethods::GetLatestLedger, None);

        self.execute_rpc_call(request.network, rpc, module).await
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use plaid_stl::blockchain::stellar::types::Network;
    use serde_json::{json, Value};
    use warp::Filter;
    use wasmer::{
        sys::{Cranelift, EngineBuilder},
        Module, Store,
    };

    use super::Stellar;
    use crate::apis::blockchain::common::{
        node_selection::SelectionStrategy, BlockchainClient, ChainConfig, ChainFamilyConfig,
        NoOptions, NodeConfig, RoutingMode,
    };
    use crate::loader::{LimitValue, PlaidModule};

    /// Minimal blank module, just enough to satisfy the logging argument.
    fn test_module() -> Arc<PlaidModule> {
        let store = Store::default();
        let wasm = &[0, 97, 115, 109, 1, 0, 0, 0];
        let engine = EngineBuilder::new(Cranelift::default());
        let module = Module::new(&store, wasm).unwrap();

        Arc::new(PlaidModule {
            name: "stellar_test".to_string(),
            logtype: "test".to_string(),
            module,
            engine: engine.into(),
            computation_limit: 0,
            page_limit: 0,
            storage_current: Default::default(),
            storage_limit: LimitValue::Unlimited,
            accessory_data: Default::default(),
            secrets: Default::default(),
            persistent_response: Default::default(),
            test_mode: false,
        })
    }

    fn client_for(rpc_url: String) -> BlockchainClient<Stellar> {
        let chains = HashMap::from([(
            Network::Testnet,
            ChainConfig {
                nodes: vec![NodeConfig {
                    uri: rpc_url,
                    name: "stellar".to_string(),
                    _tags: None,
                }],
                selection_strategy: SelectionStrategy::Random,
            },
        )]);

        BlockchainClient::new(ChainFamilyConfig {
            routing: RoutingMode::Nodes {
                chains,
                max_retries: 1,
            },
            timeout_millis: Duration::from_secs(10),
            options: NoOptions {},
        })
    }

    /// A local JSON-RPC server that records each request body and answers `result`.
    fn mock_rpc(result: Value) -> (String, Arc<Mutex<Vec<Value>>>) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let recorder = seen.clone();
        let route = warp::post()
            .and(warp::body::json())
            .map(move |body: Value| {
                recorder.lock().unwrap().push(body);
                warp::reply::json(&json!({ "jsonrpc": "2.0", "id": 1, "result": result }))
            });
        let (addr, server) = warp::serve(route).bind_ephemeral(([127, 0, 0, 1], 0));
        tokio::spawn(server);
        (format!("http://{addr}"), seen)
    }

    #[tokio::test]
    async fn send_transaction_posts_envelope() {
        // #given
        let (url, seen) = mock_rpc(json!({ "status": "PENDING", "hash": "ab" }));
        let params = json!({ "network": "Testnet", "transaction": "AAAA" }).to_string();

        // #when
        let response = client_for(url)
            .send_transaction(&params, test_module())
            .await
            .unwrap();

        // #then
        assert_eq!(
            seen.lock().unwrap()[0],
            json!({ "jsonrpc": "2.0", "method": "sendTransaction", "params": { "transaction": "AAAA" }, "id": 1 })
        );
        assert!(response.contains("PENDING"));
    }

    #[tokio::test]
    async fn simulate_transaction_posts_envelope() {
        let (url, seen) = mock_rpc(json!({ "minResourceFee": "100" }));
        let params = json!({ "network": "Testnet", "transaction": "AAAA" }).to_string();

        client_for(url)
            .simulate_transaction(&params, test_module())
            .await
            .unwrap();

        assert_eq!(
            seen.lock().unwrap()[0]["params"],
            json!({ "transaction": "AAAA" })
        );
        assert_eq!(seen.lock().unwrap()[0]["method"], "simulateTransaction");
    }

    #[tokio::test]
    async fn get_transaction_posts_hash() {
        let (url, seen) = mock_rpc(json!({ "status": "SUCCESS" }));
        let params = json!({ "network": "Testnet", "hash": "ab12" }).to_string();

        client_for(url)
            .get_transaction(&params, test_module())
            .await
            .unwrap();

        assert_eq!(seen.lock().unwrap()[0]["method"], "getTransaction");
        assert_eq!(seen.lock().unwrap()[0]["params"], json!({ "hash": "ab12" }));
    }

    #[tokio::test]
    async fn get_ledger_entries_posts_keys() {
        let (url, seen) = mock_rpc(json!({ "entries": [] }));
        let params = json!({ "network": "Testnet", "keys": ["k1", "k2"] }).to_string();

        client_for(url)
            .get_ledger_entries(&params, test_module())
            .await
            .unwrap();

        assert_eq!(seen.lock().unwrap()[0]["method"], "getLedgerEntries");
        assert_eq!(
            seen.lock().unwrap()[0]["params"],
            json!({ "keys": ["k1", "k2"] })
        );
    }

    #[tokio::test]
    async fn get_latest_ledger_sends_no_params() {
        let (url, seen) = mock_rpc(json!({ "sequence": 1 }));
        let params = json!({ "network": "Testnet" }).to_string();

        client_for(url)
            .get_latest_ledger(&params, test_module())
            .await
            .unwrap();

        assert_eq!(
            seen.lock().unwrap()[0],
            json!({ "jsonrpc": "2.0", "method": "getLatestLedger", "id": 1 })
        );
    }

    #[tokio::test]
    async fn unconfigured_network_is_rejected() {
        let (url, _) = mock_rpc(json!({}));
        let params = json!({ "network": "Mainnet" }).to_string();

        let result = client_for(url)
            .get_latest_ledger(&params, test_module())
            .await;

        assert!(result.is_err());
    }

    /// Reads the live testnet ledger. Run with `cargo test -- --ignored`.
    #[tokio::test]
    #[ignore]
    async fn live_testnet_latest_ledger() {
        let params = json!({ "network": "Testnet" }).to_string();

        let response = client_for("https://soroban-testnet.stellar.org".to_string())
            .get_latest_ledger(&params, test_module())
            .await
            .unwrap();

        let body: Value = serde_json::from_str(&response).unwrap();
        assert!(body["result"]["sequence"].as_u64().unwrap() > 0);
    }
}
