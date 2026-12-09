use std::{collections::HashMap, io, sync::Arc};

use gcloud_bigquery::{
    client::{google_cloud_auth, Client, ClientConfig},
    http::{
        job::query::QueryRequest,
        types::{QueryParameter, QueryParameterType, QueryParameterValue},
    },
    query::row::Row,
};
use google_cloud_auth::credentials::CredentialsFile;
use plaid_stl::gcp::bigquery::{
    Column, ColumnFunction, Filter, FilterValue, Operator, QueryTableRequest, QueryTableResponse,
};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::{apis::ApiError, loader::PlaidModule};
use log::error;

const TOKEN_URI: &str = "https://oauth2.googleapis.com/token";

/// Maximum `And`/`Or` nesting depth for a [`Filter`] tree.
const MAX_FILTER_DEPTH: usize = 2;

/// Maximum number of sibling conditions allowed inside a single `And`/`Or`
/// node. Prevents unbounded SQL string growth from a flat list of conditions.
const MAX_FILTER_CHILDREN: usize = 8;

#[derive(Error, Debug)]
pub enum BigQueryError {
    #[error("Authentication error: {0}")]
    Auth(#[from] google_cloud_auth::error::Error),
    #[error("Client initialization error: {0}")]
    Client(String),
    #[error("Query error: {0}")]
    QueryError(#[from] gcloud_bigquery::client::QueryError),
    #[error("Row iteration error: {0}")]
    IterError(#[from] gcloud_bigquery::query::Error),
    #[error("Row decode error: {0}")]
    RowError(#[from] gcloud_bigquery::query::row::Error),
    #[error("Response too large: accumulated row data exceeded the configured max_response_size")]
    ResponseTooLarge,
    #[error("Invalid identifer value: {0}")]
    InvalidIdentifier(String),
    #[error("No columns provided")]
    NoColumnsProvided,
    #[error("Invalid column combination: {0}")]
    InvalidColumnCombination(String),
    #[error("Invalid filter provided: {0}")]
    InvalidFilter(String),
    #[error("Module not permitted")]
    ModuleNotPermitted,
    #[error("Unknown BigQuery client: {0}")]
    UnknownClient(String),
    #[error("No BigQuery clients configured")]
    NoClientsConfigured,
}

/// The BigQuery type a column should be decoded into.
///
/// The BigQuery HTTP API returns all values as strings on the wire, so without
/// explicit type information the runtime would always produce
/// `serde_json::Value::String`. Providing a `ColumnType` in the schema causes
/// the runtime to parse the raw string into the correct JSON primitive before
/// returning it to the module.
#[derive(Deserialize, Serialize, Clone, Copy)]
#[serde(rename_all = "snake_case")]
pub enum ColumnType {
    /// UTF-8 text. Produces `Value::String`. This is the default when no
    /// schema entry is present for a column.
    String,
    /// 64-bit signed integer. Produces `Value::Number`.
    Integer,
    /// 64-bit IEEE 754 float. Produces `Value::Number`.
    Float,
    /// Boolean. Produces `Value::Bool`.
    Boolean,
}

/// Top-level BigQuery configuration.
///
/// Plaid supports multiple BigQuery connections in the same runtime, so each
/// connection is configured under a name and selected by modules at call time.
#[derive(Deserialize)]
pub struct BigQueryConfig {
    /// Named BigQuery clients, keyed by the identifier modules use to select them.
    clients: HashMap<String, BigQueryClientConfig>,
}

/// Configuration for a single named BigQuery client.
///
/// Mirrors the fields of a GCP service account JSON key file that are required
/// to authenticate as a service account. Credentials are supplied inline in the
/// Plaid config rather than via a key file on disk.
#[derive(Deserialize)]
pub struct BigQueryClientConfig {
    /// GCP project ID (e.g. "my-gcp-project")
    project_id: String,
    /// Service account email (e.g. "my-sa@my-project.iam.gserviceaccount.com")
    client_email: String,
    /// RSA private key in PEM format (the `private_key` field from the JSON key file)
    private_key: String,
    /// Private key ID (the `private_key_id` field from the JSON key file)
    private_key_id: String,
    /// Read access map: module name → dataset → list of tables the module may query
    r: HashMap<String, HashMap<String, Vec<String>>>,
    /// Column type schema: dataset → table → column name → [`ColumnType`].
    ///
    /// Columns not present in the schema are decoded as `String`. Providing a
    /// schema entry ensures numeric and boolean values arrive with the correct
    /// JSON type rather than being silently coerced to strings.
    #[serde(default)]
    schemas: HashMap<String, HashMap<String, HashMap<String, ColumnType>>>,
    /// Timeout (in milliseconds) applied to all queries
    #[serde(default = "default_timeout_ms")]
    timeout_ms: i64,
    /// Maximum total response size in bytes across all rows returned by a
    /// single query. Defaults to 1 MiB. Queries whose accumulated decoded row
    /// data exceeds this limit are aborted with a `ResponseTooLarge` error.
    #[serde(default = "default_max_response_size")]
    max_response_size: usize,
}

/// The default timeout if none is provided.
fn default_timeout_ms() -> i64 {
    5000
}

fn default_max_response_size() -> usize {
    1024 * 1024 // 1 MiB
}

/// A zero-allocation `Write` sink that counts the bytes written to it.
///
/// Used with `serde_json::to_writer` to measure the serialized size of a value
/// without allocating a temporary buffer — unlike `serde_json::to_vec`, which
/// builds an owned `Vec<u8>` purely so we can call `.len()` on it.
struct CountWriter(usize);

impl io::Write for CountWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0 += buf.len();
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// BigQuery API wrapper for Plaid modules.
///
/// Owns the named BigQuery clients plus the runtime configuration needed to
/// validate module access, build parameterized queries, and decode query
/// results.
pub struct BigQuery {
    /// Named BigQuery clients, keyed by the identifier modules use to select them.
    clients: HashMap<String, BigQueryClient>,
}

/// A single initialized BigQuery client together with the configuration that
/// governs how it may be used.
struct BigQueryClient {
    /// BigQuery client used to submit queries.
    client: Client,
    /// GCP project ID used for BigQuery jobs.
    project_id: String,
    /// Per-client configuration, including access rules, schema hints,
    /// timeout, and response size limits.
    config: BigQueryClientConfig,
}

impl BigQuery {
    pub async fn new(config: BigQueryConfig) -> Result<Self, BigQueryError> {
        if config.clients.is_empty() {
            return Err(BigQueryError::NoClientsConfigured);
        }

        let mut clients = HashMap::with_capacity(config.clients.len());
        for (name, client_config) in config.clients {
            let client = BigQueryClient::new(client_config).await?;
            clients.insert(name, client);
        }

        Ok(BigQuery { clients })
    }

    /// Returns the named client, or an [`BigQueryError::UnknownClient`] error if
    /// no client with that name is configured.
    fn client(&self, client_id: &str) -> Result<&BigQueryClient, BigQueryError> {
        self.clients
            .get(client_id)
            .ok_or_else(|| BigQueryError::UnknownClient(client_id.to_string()))
    }

    /// Deserializes a [`QueryTableRequest`] and dispatches it to the named
    /// BigQuery client.
    ///
    /// Returns `BadRequest` if the payload is malformed and `UnknownClient` if
    /// no client with the requested `client_id` is configured.
    pub async fn query_table(
        &self,
        params: &str,
        module: Arc<PlaidModule>,
    ) -> Result<String, ApiError> {
        let params =
            serde_json::from_str::<QueryTableRequest>(params).map_err(|_| ApiError::BadRequest)?;

        self.client(&params.client_id)?
            .query_table(&params, module)
            .await
    }
}

impl BigQueryClient {
    async fn new(config: BigQueryClientConfig) -> Result<Self, BigQueryError> {
        // Build a CredentialsFile JSON from our config fields
        let credentials_json = serde_json::json!({
            "type": "service_account",
            "project_id": config.project_id,
            "client_email": config.client_email,
            "private_key_id": config.private_key_id,
            "private_key": config.private_key,
            "token_uri": TOKEN_URI,
        });

        let credentials = CredentialsFile::new_from_str(&credentials_json.to_string()).await?;

        let (client_config, resolved_project_id) =
            ClientConfig::new_with_credentials(credentials).await?;

        // The project ID resolved from the credentials should match config.project_id,
        // but we fall back to config.project_id if the token source didn't return one.
        let project_id = resolved_project_id.unwrap_or_else(|| config.project_id.clone());

        let client = Client::new(client_config)
            .await
            .map_err(|e| BigQueryError::Client(e.to_string()))?;

        Ok(BigQueryClient {
            client,
            project_id,
            config,
        })
    }

    /// Executes a `SELECT` query against a BigQuery table and returns the
    /// results serialised as a [`QueryTableResponse`] JSON string.
    ///
    /// # Flow
    ///
    /// 1. Calls [`build_query_request`][Self::build_query_request], which
    ///    enforces module permissions and validates all identifiers.
    /// 2. Issues the query via the BigQuery client and drains the async
    ///    iterator into a `Vec` of rows.
    /// 3. For each cell, looks up the column's [`ColumnType`] from the
    ///    configured schema (defaulting to `String` when absent) and calls
    ///    [`decode_column`] to produce the correct `serde_json::Value` variant.
    /// 4. Wraps the rows in a [`QueryTableResponse`] and serializes to JSON.
    async fn query_table(
        &self,
        params: &QueryTableRequest,
        module: Arc<PlaidModule>,
    ) -> Result<String, ApiError> {
        let query_request = self.build_query_request(&module, params)?;

        let mut iter = self
            .client
            .query::<Row>(&self.project_id, query_request)
            .await
            .map_err(BigQueryError::from)?;

        // Resolve the column type schema once for the requested table so we
        // don't repeat the map lookups inside the hot row-iteration loop.
        let table_schema = self
            .config
            .schemas
            .get(&params.dataset)
            .and_then(|d| d.get(&params.table));

        // Stream rows from BigQuery one at a time. For each row, walk the
        // requested columns in order — BigQuery returns them positionally, so
        // the column index `i` is the correct handle into the row. The schema
        // lookup drives decode_column so that integers, floats, and booleans
        // are preserved as their native JSON types rather than being coerced to
        // strings. Columns absent from the schema fall back to String, which is
        // always safe to attempt.
        //
        // Memory safety: each decoded row is serialized to JSON to measure its
        // wire size, and the running total is checked against max_response_size
        // before the row is buffered. This gives us a hard cap below BigQuery's
        // own 10 MB server-side limit and prevents a large result set from
        // exhausting process memory.
        let mut rows: Vec<HashMap<String, serde_json::Value>> = Vec::new();
        let mut bytes_accumulated: usize = 0;
        while let Some(row) = iter.next().await.map_err(BigQueryError::from)? {
            let mut map = HashMap::new();
            for (i, column) in params.columns.iter().enumerate() {
                // COUNT always returns INTEGER regardless of the underlying
                // column type. MAX/MIN and plain columns look up the schema by
                // raw identifier, falling back to String when absent.
                let col_type = match &column.function {
                    Some(ColumnFunction::Count) => ColumnType::Integer,
                    _ => table_schema
                        .and_then(|s| s.get(&column.identifier))
                        .copied()
                        .unwrap_or(ColumnType::String),
                };
                let value = decode_column(&row, i, col_type).map_err(BigQueryError::from)?;
                map.insert(column.identifier.clone(), value);
            }
            let mut counter = CountWriter(0);
            serde_json::to_writer(&mut counter, &map).map_err(|_| ApiError::ImpossibleError)?;
            bytes_accumulated += counter.0;
            if bytes_accumulated > self.config.max_response_size {
                return Err(ApiError::BigQueryError(BigQueryError::ResponseTooLarge));
            }
            rows.push(map);
        }

        let response = QueryTableResponse { rows };
        serde_json::to_string(&response).map_err(|_| ApiError::ImpossibleError)
    }

    /// Returns `Ok(())` if the module has an entry in `r` for the given dataset
    /// that includes the requested table.
    fn check_module_permission(
        &self,
        module: &Arc<PlaidModule>,
        dataset: &str,
        table: &str,
    ) -> Result<(), BigQueryError> {
        let Some(datasets) = self.config.r.get(&module.to_string()) else {
            error!("[{module}] attempted to read BigQuery table [{dataset}.{table}] but has no BigQuery permissions configured");
            return Err(BigQueryError::ModuleNotPermitted);
        };

        let Some(tables) = datasets.get(dataset) else {
            error!("[{module}] attempted to read BigQuery table [{dataset}.{table}] but is not permitted to access dataset [{dataset}]");
            return Err(BigQueryError::ModuleNotPermitted);
        };

        if !tables.iter().any(|t| t == table) {
            error!("[{module}] attempted to read BigQuery table [{dataset}.{table}] but [{table}] is not in the permitted tables for dataset [{dataset}]");
            return Err(BigQueryError::ModuleNotPermitted);
        }

        Ok(())
    }

    /// Validates permissions and constructs a [`QueryRequest`] ready to send to
    /// BigQuery.
    ///
    /// Combines the two validation steps that must both pass before a query is
    /// issued:
    ///
    /// 1. **Permission check** — asserts that `module` is allowed to read from
    ///    `params.dataset` and `params.table` according to the `r` config map.
    /// 2. **Query construction** — delegates to [`build_query_string`], which
    ///    validates all identifiers against a strict allowlist and assembles the
    ///    `SELECT` statement.
    fn build_query_request(
        &self,
        module: &Arc<PlaidModule>,
        params: &QueryTableRequest,
    ) -> Result<QueryRequest, BigQueryError> {
        // Validate dataset and table identifiers before the permission check so
        // that the names logged inside check_module_permission are guaranteed to
        // be safe ASCII identifiers
        if !is_valid_identifier(&params.dataset) {
            return Err(BigQueryError::InvalidIdentifier(params.dataset.to_string()));
        }

        if !is_valid_identifier(&params.table) {
            return Err(BigQueryError::InvalidIdentifier(params.table.to_string()));
        }

        self.check_module_permission(module, &params.dataset, &params.table)?;
        let (query, query_parameters) = build_query_string(
            &params.dataset,
            &params.table,
            &params.columns,
            params.filter.as_ref(),
        )?;

        let parameter_mode = if query_parameters.is_empty() {
            None
        } else {
            Some("NAMED".to_string())
        };
        Ok(QueryRequest {
            timeout_ms: Some(self.config.timeout_ms),
            query,
            parameter_mode,
            query_parameters,
            ..Default::default()
        })
    }
}

/// Validates every identifier and builds the full `SELECT … FROM … [WHERE …]`
/// query string together with its associated named query parameters.
///
/// Column names, dataset, and table are validated against a strict identifier
/// allowlist. The optional `filter` is rendered via [`build_filter_sql`], which
/// recursively validates all column names inside the condition tree. Filter
/// values are not inlined — they are returned as [`QueryParameter`] entries to
/// be bound by the BigQuery API.
fn build_query_string(
    dataset: &str,
    table: &str,
    columns: &[Column],
    filter: Option<&Filter>,
) -> Result<(String, Vec<QueryParameter>), BigQueryError> {
    if columns.is_empty() {
        return Err(BigQueryError::NoColumnsProvided);
    }

    if let Some(column) = columns
        .iter()
        .find(|col| !is_valid_identifier(&col.identifier))
    {
        return Err(BigQueryError::InvalidIdentifier(column.identifier.clone()));
    }

    // Without GROUP BY, mixing aggregate and raw columns produces invalid SQL.
    // Enforce that aggregate queries select exactly one column.
    let has_aggregate = columns.iter().any(|c| c.function.is_some());
    if has_aggregate && columns.len() > 1 {
        return Err(BigQueryError::InvalidColumnCombination(
            "aggregate functions require exactly one column (GROUP BY is not supported)"
                .to_string(),
        ));
    }

    let mut column_list = String::new();
    for (i, c) in columns.iter().enumerate() {
        if i > 0 {
            column_list.push_str(", ");
        }

        let function = c.function.as_ref().map(|c| c.to_string());
        if let Some(ref f) = function {
            column_list.push_str(f);
            column_list.push('(');
        }

        column_list.push('`');
        column_list.push_str(&c.identifier);
        column_list.push('`');

        if function.is_some() {
            column_list.push(')');
        }
    }

    let mut sql = format!("SELECT {column_list} FROM `{dataset}`.`{table}`");
    let mut params: Vec<QueryParameter> = Vec::new();

    if let Some(f) = filter {
        sql.push_str(" WHERE ");
        sql.push_str(&build_filter_sql(f, 0, &mut params)?);
    }

    Ok((sql, params))
}

/// Recursively renders a [`Filter`] tree into a WHERE clause fragment.
///
/// Column names inside `Condition` nodes are validated with
/// [`is_valid_identifier`] before use. `And` and `Or` nodes must contain at
/// least one child and no more than [`MAX_FILTER_CHILDREN`]. Nesting depth is
/// limited to [`MAX_FILTER_DEPTH`]; exceeding either limit returns `InvalidFilter`.
///
/// Leaf values are not inlined as SQL literals — they are appended to `params`
/// as typed [`QueryParameter`] entries and referenced via `@pN` placeholders.
fn build_filter_sql(
    filter: &Filter,
    depth: usize,
    params: &mut Vec<QueryParameter>,
) -> Result<String, BigQueryError> {
    if depth > MAX_FILTER_DEPTH {
        return Err(BigQueryError::InvalidFilter(
            "provided filter exceeds max depth".to_string(),
        ));
    }
    match filter {
        Filter::And(children) | Filter::Or(children) if children.is_empty() => Err(
            BigQueryError::InvalidFilter("no children present".to_string()),
        ),
        Filter::And(children) => {
            if children.len() > MAX_FILTER_CHILDREN {
                return Err(BigQueryError::InvalidFilter(format!("provided AND filter has {} children, but only {MAX_FILTER_CHILDREN} are allowed", children.len())));
            }
            let parts = children
                .iter()
                .map(|c| build_filter_sql(c, depth + 1, params))
                .collect::<Result<Vec<_>, _>>()?;
            Ok(format!("({})", parts.join(" AND ")))
        }
        Filter::Or(children) => {
            if children.len() > MAX_FILTER_CHILDREN {
                return Err(BigQueryError::InvalidFilter(format!("provided OR filter has {} children, but only {MAX_FILTER_CHILDREN} are allowed", children.len())));
            }
            let parts = children
                .iter()
                .map(|c| build_filter_sql(c, depth + 1, params))
                .collect::<Result<Vec<_>, _>>()?;
            Ok(format!("({})", parts.join(" OR ")))
        }
        Filter::Condition {
            column,
            operator,
            value,
        } => {
            if !is_valid_identifier(column) {
                return Err(BigQueryError::InvalidIdentifier(column.to_string()));
            }
            build_condition_sql(column, operator, value, params)
        }
    }
}

/// Renders a single `column OP value` condition.
///
/// `IsNull` and `IsNotNull` emit `IS NULL` / `IS NOT NULL` directly and leave
/// `params` unchanged. All other operators append a typed named parameter to
/// `params` and emit `column OP @pN`.
fn build_condition_sql(
    column: &str,
    op: &Operator,
    value: &FilterValue,
    params: &mut Vec<QueryParameter>,
) -> Result<String, BigQueryError> {
    let col = format!("`{column}`");

    let op_str = match op {
        Operator::Eq => "=",
        Operator::Ne => "!=",
        Operator::Lt => "<",
        Operator::Le => "<=",
        Operator::Gt => ">",
        Operator::Ge => ">=",
        Operator::Like => "LIKE",
        Operator::IsNull => return Ok(format!("{col} IS NULL")),
        Operator::IsNotNull => return Ok(format!("{col} IS NOT NULL")),
    };

    let placeholder = push_value_param(value, params)?;
    Ok(format!("{col} {op_str} {placeholder}"))
}

/// Appends a typed [`QueryParameter`] to `params` and returns the corresponding
/// `@pN` placeholder string.
///
/// NaN and infinite floats are rejected because BigQuery has no wire representation for them.
fn push_value_param(
    value: &FilterValue,
    params: &mut Vec<QueryParameter>,
) -> Result<String, BigQueryError> {
    let name = format!("p{}", params.len());

    let (type_str, scalar_value) = match value {
        FilterValue::String(s) => ("STRING", Some(s.clone())),
        FilterValue::Integer(n) => ("INT64", Some(n.to_string())),
        FilterValue::Float(f) => {
            if f.is_nan() || f.is_infinite() {
                return Err(BigQueryError::InvalidIdentifier(
                    "invalid float value provided in filter".to_string(),
                ));
            }
            ("FLOAT64", Some(f.to_string()))
        }
        FilterValue::Boolean(b) => ("BOOL", Some(b.to_string())),
        FilterValue::Timestamp(t) => ("TIMESTAMP", Some(t.to_string())),
        FilterValue::Null => ("STRING", None),
    };

    params.push(QueryParameter {
        name: Some(name.clone()),
        parameter_type: QueryParameterType {
            parameter_type: type_str.to_string(),
            ..Default::default()
        },
        parameter_value: QueryParameterValue {
            value: scalar_value,
            ..Default::default()
        },
    });

    Ok(format!("@{name}"))
}

/// Extracts the value at `index` from `row`, parsing it into the
/// `serde_json::Value` variant that corresponds to `col_type`.
///
/// The BigQuery HTTP API returns every value as a raw string on the wire.
/// Without schema information, `String` is the only safe choice. When a
/// `ColumnType` is provided the raw string is re-parsed into the correct
/// primitive so that modules receive `Value::Number` or `Value::Bool` instead
/// of a stringly-typed number that they would have to parse themselves.
fn decode_column(
    row: &Row,
    index: usize,
    col_type: ColumnType,
) -> Result<serde_json::Value, gcloud_bigquery::query::row::Error> {
    Ok(match col_type {
        ColumnType::String => {
            let v: Option<String> = row.column(index)?;
            v.map(serde_json::Value::String)
                .unwrap_or(serde_json::Value::Null)
        }
        ColumnType::Integer => {
            let v: Option<i64> = row.column(index)?;
            v.map(|n| serde_json::Value::Number(n.into()))
                .unwrap_or(serde_json::Value::Null)
        }
        ColumnType::Float => {
            let v: Option<f64> = row.column(index)?;
            v.and_then(serde_json::Number::from_f64)
                .map(serde_json::Value::Number)
                .unwrap_or(serde_json::Value::Null)
        }
        ColumnType::Boolean => {
            let v: Option<bool> = row.column(index)?;
            v.map(serde_json::Value::Bool)
                .unwrap_or(serde_json::Value::Null)
        }
    })
}

/// Returns `true` if `s` is a valid BigQuery identifier: non-empty, starts
/// with an ASCII letter or underscore, and contains only ASCII letters, digits,
/// and underscores (`[A-Za-z_][A-Za-z0-9_]*`).
///
/// This is a strict allowlist. Any character outside that set — including
/// spaces, quotes, backticks, semicolons, parentheses, and comment markers
/// (`--`, `/*`) — causes the function to return `false`
fn is_valid_identifier(s: &str) -> bool {
    !s.is_empty()
        && s.chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}
