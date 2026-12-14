pub mod node_selection;
pub mod rpc;

use crate::{
    apis::{
        blockchain::{
            common::{
                node_selection::{
                    selection_strategy_deserializer, NodeSelector, SelectionStrategy,
                },
                rpc::JsonRpcRequest,
            },
            evm::EvmError,
            solana::SolanaError,
        },
        ApiError,
    },
    loader::PlaidModule,
    parse_duration,
};
use http::{header::CONTENT_TYPE, HeaderMap, HeaderValue, StatusCode};
use plaid_stl::blockchain::ConfirmTransactionOptions;
use reqwest::Client;
use serde::{de, Deserialize, Serialize};
use std::{
    collections::HashMap, fmt::Display, hash::Hash, str::FromStr, sync::Arc, time::Duration,
};
use url::Url;

/// Minimum interval between receipt polls, so a misconfigured module cannot
/// hammer the node pool in a tight loop.
const MIN_POLL_INTERVAL_MS: u16 = 100;

/// Upper bound on the total time a `confirm_transaction` call may spend sleeping
/// (`max_poll_attempts * poll_interval_ms`). This host call blocks a runtime
/// thread while the module waits, so the window must stay bounded.
const MAX_CONFIRMATION_WINDOW_MS: u64 = 60_000;

/// Identifies a chain family which can be interacted with through Json-RPC 2.0. This trait is
/// mainly used as a type parameter to BlockchainClient.
///
/// Rpc methods available for each chain family are defined independently of this trait, since
/// `BlockchainClient::execute_rpc_call` takes generic `JsonRpcRequest`. However, this trait
/// defines the type for the identifier (chain IDs, network/cluster names, etc) and the config
/// format.
pub trait ChainFamily {
    /// The per-chain identifier used as the TOML map key (e.g. EVM `ChainId`, Solana `Cluster`).
    type Identifier: FromStr<Err: Display> + Eq + Hash + Display + Copy;
    /// Family-specific configuration that lives alongside `chains`/`timeout_millis`/etc.
    /// (e.g. Solana's commitment level). Families with no extra options use [`NoOptions`].
    type Options: serde::de::DeserializeOwned + Default + Copy;
}

/// Placeholder [`ChainFamily::Options`] for families that have no family-specific config.
#[derive(Default, Clone, Copy, Deserialize)]
pub struct NoOptions {}

/// Errors common to all blockchain families, plus a chain-specific variant per family.
#[derive(Debug)]
pub enum BlockchainError {
    SerdeError(serde_json::Error),
    NetworkError(reqwest::Error),
    CallFailed {
        status: StatusCode,
        message: String,
    },
    /// No configured nodes for the requested chain identifier.
    NoNodes {
        // ChainId for EVM, cluster identifier for Solana
        identifier: String,
    },
    AllNodesFailed,
    Evm(EvmError),
    Solana(SolanaError),
}

impl BlockchainError {
    pub fn is_retryable(&self) -> bool {
        match self {
            Self::CallFailed { status, .. } => {
                status.is_server_error() || *status == StatusCode::TOO_MANY_REQUESTS
            }
            Self::NetworkError(_) => true,
            _ => false,
        }
    }
}

/// How a [`BlockchainClient`] routes RPC calls to a chain.
///
/// Two mutually exclusive modes, selected per chain family via config:
/// - [`RoutingMode::Nodes`]: each chain is explicitly configured with its own
///   node pool and selection strategy. Only configured chains are reachable.
/// - [`RoutingMode::Proxy`]: all chains route through a single proxy endpoint,
///   with the chain identifier appended as a path segment. Works out of the box
///   for arbitrary chain identifiers — no per-chain config required. Individual
///   chains can optionally be overridden to route through their own node pool
///   instead of the proxy.
#[derive(Deserialize)]
#[serde(
    rename_all = "lowercase",
    tag = "type",
    bound(deserialize = "V: Deserialize<'de>")
)]
pub enum RoutingMode<C: ChainFamily, V> {
    /// Per-chain node pools (the original behavior).
    Nodes {
        /// Per-chain configuration, keyed by the family's identifier.
        /// TOML keys arrive as strings and are parsed via `Identifier: FromStr`.
        #[serde(deserialize_with = "deserialize_chains")]
        chains: HashMap<C::Identifier, V>,
        /// The maximum number of retries across nodes for each RPC call.
        #[serde(default = "default_max_retries")]
        #[serde(deserialize_with = "deserialize_non_zero_u8")]
        max_retries: u8,
    },
    /// A single proxy endpoint; the chain identifier is appended as a path segment.
    Proxy {
        /// The proxy base URL
        #[serde(deserialize_with = "deserialize_url")]
        url: Url,
        /// Per-chain overrides: chains listed here route through their own node
        /// pool instead of the proxy.
        #[serde(default, deserialize_with = "deserialize_chains")]
        overrides: HashMap<C::Identifier, V>,
        /// The maximum number of retries across nodes for each RPC call to an
        /// overridden chain. Proxy calls themselves are single-attempt.
        #[serde(default = "default_max_retries")]
        #[serde(deserialize_with = "deserialize_non_zero_u8")]
        max_retries: u8,
    },
}

fn deserialize_non_zero_u8<'de, D>(deserializer: D) -> Result<u8, D::Error>
where
    D: de::Deserializer<'de>,
{
    let retries = u8::deserialize(deserializer)?;
    if retries == 0 {
        return Err(de::Error::custom("max_retries must be greater than 0"));
    }

    Ok(retries)
}

pub struct BlockchainClient<C: ChainFamily> {
    pub routing: RoutingMode<C, NodeSelector>,
    pub client: Client,
    pub options: C::Options,
}

/// Default timeout duration for client requests
pub fn default_timeout() -> Duration {
    Duration::from_millis(3000)
}

/// Default maximum number of retries for client requests
pub fn default_max_retries() -> u8 {
    3
}

#[derive(Deserialize, Clone)]
pub struct NodeConfig {
    /// The URIs of the RPC nodes to connect to
    pub uri: String,
    /// A human-readable name for the node
    pub name: String,
    /// Optional tags for the node
    #[serde(rename = "tags")]
    pub _tags: Option<Vec<String>>,
}

#[derive(Deserialize)]
// `C` is a marker type and is never itself deserialized (only `C::Identifier` and
// `C::Options` are), so constrain the derive's synthesized bound to just `C::Options`.
#[serde(bound(deserialize = "C::Options: serde::Deserialize<'de>"))]
pub struct ChainFamilyConfig<C: ChainFamily> {
    /// How RPC calls are routed: either explicit per-chain node pools, or a
    /// single proxy endpoint
    pub routing: RoutingMode<C, ChainConfig>,
    /// Timeout duration for client requests in milliseconds
    #[serde(default = "default_timeout")]
    #[serde(deserialize_with = "parse_duration")]
    pub timeout_millis: Duration,
    /// Family-specific options (e.g. Solana commitment), read from the same table.
    #[serde(flatten, default)]
    pub options: C::Options,
}

/// Deserializes the `chains` map by reading string TOML keys and parsing each
/// into the family's identifier via `FromStr`. `K` is inferred as `C::Identifier`
/// from the field type at the call site.
fn deserialize_chains<'de, D, K, V>(deserializer: D) -> Result<HashMap<K, V>, D::Error>
where
    D: de::Deserializer<'de>,
    K: FromStr<Err: Display> + Eq + Hash,
    V: de::Deserialize<'de>,
{
    HashMap::<String, V>::deserialize(deserializer)?
        .into_iter()
        .map(|(key, config)| Ok((key.parse().map_err(de::Error::custom)?, config)))
        .collect()
}

/// Deserializes a string into a hierarchical [`Url`].
fn deserialize_url<'de, D>(deserializer: D) -> Result<Url, D::Error>
where
    D: de::Deserializer<'de>,
{
    let s = String::deserialize(deserializer)?;
    let url = Url::parse(&s).map_err(de::Error::custom)?;
    if url.cannot_be_a_base() {
        return Err(de::Error::custom(format!(
            "proxy URL must be hierarchical (support path segments), got: {s}"
        )));
    }
    Ok(url)
}

#[derive(Deserialize)]
pub struct ChainConfig {
    /// The list of nodes for this chain
    pub nodes: Vec<NodeConfig>,
    /// The selection strategy for this chain
    #[serde(deserialize_with = "selection_strategy_deserializer")]
    pub selection_strategy: SelectionStrategy,
}

impl<C: ChainFamily> BlockchainClient<C> {
    pub fn new(config: ChainFamilyConfig<C>) -> Self {
        let mut default_headers = HeaderMap::new();

        let content_type_value = HeaderValue::from_static("application/json");
        default_headers.insert(CONTENT_TYPE, content_type_value);

        let client = reqwest::Client::builder()
            .default_headers(default_headers)
            .timeout(config.timeout_millis)
            .build()
            .expect("Failed to build blockchain reqwest client");

        let routing = match config.routing {
            RoutingMode::Nodes {
                chains,
                max_retries,
            } => RoutingMode::Nodes {
                chains: chains
                    .into_iter()
                    .map(|(chain_id, config)| {
                        let selector = NodeSelector::new(config.nodes, config.selection_strategy);
                        (chain_id, selector)
                    })
                    .collect::<HashMap<_, _>>(),
                max_retries,
            },
            RoutingMode::Proxy {
                url,
                overrides,
                max_retries,
            } => RoutingMode::Proxy {
                url,
                overrides: overrides
                    .into_iter()
                    .map(|(chain_id, config)| {
                        let selector = NodeSelector::new(config.nodes, config.selection_strategy);
                        (chain_id, selector)
                    })
                    .collect::<HashMap<_, _>>(),
                max_retries,
            },
        };

        Self {
            client,
            routing,
            options: config.options,
        }
    }

    /// Execute a JSON-RPC call with automatic retry and failure handling.
    ///
    /// Behavior depends on the routing mode:
    /// - **Proxy mode**: a single attempt against the proxy URL (proxies are
    ///   expected to handle retry internally), unless the chain has an override,
    ///   in which case the call routes through the override's node pool with
    ///   `max_retries` retry semantics.
    /// - **Node mode**: retries up to `max_retries` attempts across the chain's
    ///   node pool, advancing past failing nodes.
    ///
    /// It is generic over the method type `M`, so each chain family reuses this
    /// with its own set of RPC method names.
    pub async fn execute_rpc_call<M: Serialize + Display, P: Serialize>(
        &self,
        identifier: C::Identifier,
        json_rpc_request: JsonRpcRequest<'_, M, P>,
        module: Arc<PlaidModule>,
    ) -> Result<String, ApiError> {
        debug!(
            "Module [{module}] is attempting to call [{}] on chain [{}]",
            json_rpc_request.method, identifier,
        );

        match &self.routing {
            // Proxy mode: route every chain through the single proxy URL, with the
            // chain identifier appended as a path segment — unless the chain has
            // an override, which routes through its own node pool instead.
            RoutingMode::Proxy {
                url,
                overrides,
                max_retries,
            } => {
                if let Some(selector) = overrides.get(&identifier) {
                    info!(
                        "RPC call [{}] via override node pool on behalf of module [{module}]",
                        json_rpc_request.method,
                    );
                    return self
                        .execute_via_node_pool(
                            selector,
                            identifier,
                            *max_retries,
                            &json_rpc_request,
                            module,
                        )
                        .await;
                }

                // Append the chain identifier as a path segment
                let rpc = format!("{}/{identifier}", url.as_str().trim_end_matches('/'));
                trace!(
                    "RPC call [{}] via proxy on behalf of module [{module}]",
                    json_rpc_request.method,
                );
                json_rpc_request
                    .execute(&self.client, &rpc)
                    .await
                    .map_err(Into::into)
            }
            // Node mode: look up the chain's node pool and rotate through it,
            // retrying across nodes and deprioritizing failing ones.
            RoutingMode::Nodes {
                chains: node_selector,
                max_retries,
            } => {
                let Some(selector) = node_selector.get(&identifier) else {
                    return Err(BlockchainError::NoNodes {
                        identifier: identifier.to_string(),
                    }
                    .into());
                };

                self.execute_via_node_pool(
                    selector,
                    identifier,
                    *max_retries,
                    &json_rpc_request,
                    module,
                )
                .await
            }
        }
    }

    /// Retry an RPC call across a chain's node pool, advancing past failing
    /// nodes. Shared by `nodes` routing mode and proxy-mode chain overrides.
    async fn execute_via_node_pool<M: Serialize + Display, P: Serialize>(
        &self,
        selector: &NodeSelector,
        identifier: C::Identifier,
        max_retries: u8,
        json_rpc_request: &JsonRpcRequest<'_, M, P>,
        module: Arc<PlaidModule>,
    ) -> Result<String, ApiError> {
        let mut last_error = BlockchainError::AllNodesFailed;
        for attempt in 1..=max_retries {
            let Some(node) = selector.select_node() else {
                return Err(BlockchainError::NoNodes {
                    identifier: identifier.to_string(),
                }
                .into());
            };

            trace!(
                "Attempt {attempt}/{max_retries} for RPC call [{}] using node [{}] on behalf of module [{module}]",
                json_rpc_request.method,
                node.name
            );

            match json_rpc_request.execute(&self.client, &node.uri).await {
                Ok(response) => return Ok(response),
                Err(e) => {
                    // If the error is not retryable, return immediately.
                    if !e.is_retryable() {
                        return Err(e.into());
                    }
                    // Call failed, mark node as failed and try next.
                    selector.mark_current_node_failed();
                    last_error = e;
                }
            }
        }

        Err(last_error.into())
    }
}

/// Validates the polling options for [`BlockchainClient::confirm_transaction`].
///
/// Returns an error if the options would either hammer the node pool or block a runtime thread
/// for an unbounded amount of time.
pub fn validate_poll_options(
    module: &PlaidModule,
    options: &ConfirmTransactionOptions,
) -> Result<(), ApiError> {
    if options.max_poll_attempts == 0 {
        warn!("Module [{module}] requested confirm_transaction with max_poll_attempts = 0");
        return Err(ApiError::BadRequest);
    }

    if options.poll_interval_ms < MIN_POLL_INTERVAL_MS {
        warn!(
            "Module [{module}] requested confirm_transaction with poll_interval_ms = {} (minimum {MIN_POLL_INTERVAL_MS})",
            options.poll_interval_ms
        );
        return Err(ApiError::BadRequest);
    }

    let confirmation_window_ms =
        u64::from(options.max_poll_attempts) * u64::from(options.poll_interval_ms);
    if confirmation_window_ms > MAX_CONFIRMATION_WINDOW_MS {
        warn!(
            "Module [{module}] requested confirm_transaction window of {confirmation_window_ms}ms (maximum {MAX_CONFIRMATION_WINDOW_MS}ms)"
        );
        return Err(ApiError::BadRequest);
    }

    Ok(())
}
