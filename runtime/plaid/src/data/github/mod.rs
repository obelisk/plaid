use crate::apis::github::{
    build_github_clients, classify, ApiKind, Authentication, GithubMetrics, RateLimitKind,
    RateLimitSnapshot,
};
use crate::apis::next_link;
use crate::executor::{Message, MessageSender};
use crate::metrics::{LabelSet, MetricsHandle};
use crate::parse_duration;
use http::Method;
use lru::LruCache;
use octocrab::{self, Octocrab};
use plaid_stl::messages::{Generator, LogSource, LogbacksAllowed};
use prometheus::register_int_counter_vec_with_registry;
use prometheus::register_int_counter_with_registry;
use prometheus::{IntCounter, IntCounterVec};
use serde::Deserialize;
use serde_json::Value;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::Duration;
use time::OffsetDateTime;

use super::{DataError, DataGenerator, DataGeneratorLog, FetchErrorStage};

const GITHUB_DATA_GENERATOR_CLIENT: &str = "gh_data_generator";

/// Why a fetch attempt failed. Only a status failure can also report which
/// rate limit GitHub classified the response as, so the enum pairs the two
/// labels instead of letting every stage carry a meaningless kind.
enum FetchError {
    Status(Option<RateLimitKind>),
    Stage(FetchErrorStage),
}

impl LabelSet<3> for FetchError {
    const NAMES: [&'static str; 3] = ["client", "reason", "kind"];

    fn values(&self) -> [&str; 3] {
        match self {
            Self::Status(kind) => [
                GITHUB_DATA_GENERATOR_CLIENT,
                "status",
                kind.map_or("none", |kind| kind.as_str()),
            ],
            Self::Stage(stage) => [GITHUB_DATA_GENERATOR_CLIENT, stage.as_label(), "none"],
        }
    }
}

/// Represents the event types GitHub will include in the response
/// to the audit log request
pub enum LogType {
    /// Returns web (non-Git) events.
    Web,
    /// Returns Git events.
    Git,
    /// Returns both web and Git events.
    All,
}

impl std::fmt::Display for LogType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LogType::Web => write!(f, "web"),
            LogType::Git => write!(f, "git"),
            LogType::All => write!(f, "all"),
        }
    }
}

/// Represents a Github audit log returned from the API. For more information on audit logs,
/// see [here](https://docs.github.com/en/enterprise-cloud@latest/rest/orgs/orgs?apiVersion=2022-11-28#get-the-audit-log-for-an-organization)
#[derive(Eq, PartialEq)]
pub struct GithubAuditLog {
    /// The time the audit log event occurred, given as a Unix timestamp
    timestamp: u64,
    /// The serialized log
    serialized_log: String,
}

impl PartialOrd for GithubAuditLog {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for GithubAuditLog {
    fn cmp(&self, other: &Self) -> Ordering {
        self.timestamp.cmp(&other.timestamp)
    }
}

#[derive(Deserialize)]
pub struct GithubConfig {
    /// The authentication method used when configuring the GitHub API module. More
    /// methods may be added here in the future but one variant of the enum must be defined.
    /// See the Authentication enum structure above for more details.
    authentication: Authentication,
    /// The GitHub organization that logs are fetched from
    org: String,
    /// The type of logs this data generator produces
    #[serde(deserialize_with = "parse_log_type")]
    log_type: LogType,
    /// Denotes if logs produced by this generator are allowed to initiate log backs
    #[serde(default)]
    logbacks_allowed: LogbacksAllowed,
    /// Canonicalization time, i.e., after how many seconds we can consider logs as "stable"
    #[serde(default = "default_canon_time")]
    canon_time: u64,
    /// Time to wait in between calls to the GH API.
    /// If no value is provided here, we will use a default value (1 second).
    #[serde(default = "default_sleep")]
    #[serde(deserialize_with = "parse_duration")]
    sleep_duration: Duration,
    /// Size of the LRU cache that we use to deduplicate logs
    #[serde(default = "default_lru_cache_size")]
    lru_cache_size: usize,
    /// Max number of seconds in the since..until span for pulling logs from the source
    #[serde(default = "default_since_until")]
    max_since_until: u64,
    /// Max number of seconds for the look-back window
    #[serde(default = "default_max_catchup")]
    max_catchup: u64,
    /// Time granularity for the GitHub API, in nanoseconds.
    #[serde(default = "default_time_granularity")]
    time_granularity: u64,
}

impl GithubConfig {
    /// Create a new instance of a `GithubConfig`
    pub fn new(authentication: Authentication, org: String, log_type: LogType) -> Self {
        Self {
            authentication,
            org,
            log_type,
            logbacks_allowed: LogbacksAllowed::default(),
            canon_time: 20,
            sleep_duration: Duration::from_millis(1000),
            lru_cache_size: default_lru_cache_size(),
            max_since_until: default_since_until(),
            max_catchup: default_max_catchup(),
            time_granularity: default_time_granularity(),
        }
    }
}

/// This function provides the default sleep duration.
/// It is used as the default value for deserialization of the `sleep_duration` field,
/// of `GithubConfig` in the event that no value is provided.
fn default_sleep() -> Duration {
    Duration::from_millis(1000)
}

/// This function provides the default max value for the since..until time span, in seconds.
/// It is used as the default value for deserialization of the `max_since_until` field,
/// of `GithubConfig` in the event that no value is provided.
fn default_since_until() -> u64 {
    60
}

/// This function provides the default max value for the max catch-up look-back window.
fn default_max_catchup() -> u64 {
    3 * 3600 // 3 hours
}

/// This function provides the default size of the LRU cache.
fn default_lru_cache_size() -> usize {
    4096
}

fn default_canon_time() -> u64 {
    20
}

fn default_time_granularity() -> u64 {
    1_000_000 // 1 millisecond in nanoseconds
}

/// Custom parser for log type
fn parse_log_type<'de, D>(deserializer: D) -> Result<LogType, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let log_type = String::deserialize(deserializer)?.to_lowercase();

    match log_type.as_str() {
        "web" => Ok(LogType::Web),
        "git" => Ok(LogType::Git),
        "all" => Ok(LogType::All),
        _ => Err(serde::de::Error::custom(
            "Invalid log type provided. Expected one of All, Git, Web",
        )),
    }
}

/// Represents the entire GitHub data generator set up
pub struct Github {
    /// API client
    client: Octocrab,
    /// The configuration of the generator
    config: GithubConfig,
    /// Timestamp of the last seen log we have processed
    last_seen: OffsetDateTime,
    /// The logger used to send logs to the execution system for processing.
    /// Routes each log to the pool dedicated to its log type, when one exists.
    logger: MessageSender,
    /// An LRU where we store the UUIDs of logs that we have already seen and sent into the logging system.
    /// This, together with some overlapping queries to the GH API, helps us ensure that all logs are processed
    /// exactly once.
    /// This LRU has a limited capacity: when this is reached, the least-recently-used item is removed to make space for a new insertion.
    /// Note: we only use the "key" part to keep track of the UUIDs we have seen. The "value" part is not used and always set to 0u32.
    seen_logs_uuid: LruCache<String, u32>,
    /// Cumulative count of logs sent for processing, when metrics are enabled.
    logs_fetched: Option<IntCounter>,
    /// Cumulative count of failed fetch attempts by stage, when metrics are enabled.
    logs_fetch_errors: Option<IntCounterVec>,
    /// Shared GitHub API rate-limit collectors, when metrics are enabled.
    rate_limit_metrics: Option<Arc<GithubMetrics>>,
}

impl Github {
    fn record_fetch_error(&self, error: FetchError) {
        if let Some(errors) = &self.logs_fetch_errors {
            errors.with_label_values(&error.values()).inc();
        }
    }

    pub fn new(
        config: GithubConfig,
        logger: MessageSender,
        metrics: Option<Arc<MetricsHandle>>,
    ) -> Result<Self, DataError> {
        let default_client_auth: HashMap<String, Authentication> = [(
            GITHUB_DATA_GENERATOR_CLIENT.to_string(),
            config.authentication.clone(),
        )]
        .into();
        let clients = build_github_clients(&default_client_auth).map_err(DataError::ApiError)?;
        let client = clients.into_iter().next().unwrap().1; // we know there is at least one client because we just built it with one entry
        let lru_cache_size = match config.lru_cache_size {
            0 => {
                warn!("GitHub API: The LRU cache size must be greater than 0. Using default value of {}.", default_lru_cache_size());
                NonZeroUsize::new(default_lru_cache_size()).unwrap()
            }
            size => NonZeroUsize::new(size).unwrap(),
        };

        let rate_limit_metrics = metrics
            .as_deref()
            .map(GithubMetrics::register)
            .transpose()
            .map_err(DataError::MetricsRegistrationError)?;
        let logs_fetched = metrics
            .as_deref()
            .map(|handle| {
                register_int_counter_with_registry!(
                    "plaid_github_logs_fetched_total",
                    "Total number of GitHub logs sent for processing by the data generator",
                    handle.registry(),
                )
                .map_err(DataError::MetricsRegistrationError)
            })
            .transpose()?;
        let logs_fetch_errors = metrics
            .as_deref()
            .map(|handle| {
                register_int_counter_vec_with_registry!(
                    "plaid_github_logs_fetch_errors_total",
                    "Total number of failed GitHub log fetch attempts; client identifies the GitHub client, reason is datetime_encoding, transport, status, body_read, or response_parse; kind is none, primary, or secondary when the status classified as a rate limit",
                    &FetchError::NAMES,
                    handle.registry(),
                )
                .map_err(DataError::MetricsRegistrationError)
            })
            .transpose()?;

        Ok(Self {
            config,
            client,
            last_seen: OffsetDateTime::now_utc(),
            seen_logs_uuid: LruCache::new(lru_cache_size),
            logger,
            logs_fetched,
            logs_fetch_errors,
            rate_limit_metrics,
        })
    }
}

impl DataGenerator for Github {
    // For the documentation on these methods, see the trait.

    async fn fetch_logs(
        &self,
        since: time::OffsetDateTime,
        until: time::OffsetDateTime,
    ) -> Result<Vec<super::DataGeneratorLog>, ()> {
        let since = match since.format(&time::format_description::well_known::Rfc3339) {
            Ok(since) => since,
            Err(e) => {
                self.record_fetch_error(FetchError::Stage(FetchErrorStage::DateTimeEncoding));
                error!("Failed to parse 'since' datetime. Error: {e}");
                return Err(());
            }
        };
        let until = match until.format(&time::format_description::well_known::Rfc3339) {
            Ok(until) => until,
            Err(e) => {
                self.record_fetch_error(FetchError::Stage(FetchErrorStage::DateTimeEncoding));
                error!("Failed to parse 'until' datetime. Error: {e}");
                return Err(());
            }
        };

        let address = format!(
            "/orgs/{}/audit-log?include={}&per_page=100&order=asc&phrase=created:{since}..{until}",
            self.config.org, self.config.log_type
        );

        let mut output_logs = vec![];
        let mut next = Some(address);

        loop {
            if let Some(address) = next {
                let response = match self.client._get(&address).await {
                    Ok(response) => response,
                    Err(e) => {
                        if let Some(metrics) = self.rate_limit_metrics.as_deref() {
                            metrics
                                .record_transport_error(GITHUB_DATA_GENERATOR_CLIENT, &Method::GET);
                        }
                        self.record_fetch_error(FetchError::Stage(FetchErrorStage::Transport));
                        error!("{}", format!("Could not get logs from GitHub: {}", e));
                        return Err(());
                    }
                };

                let status = response.status();
                if !status.is_success() {
                    let snapshot = RateLimitSnapshot::from_headers(response.headers());
                    let body = self.client.body_to_string(response).await;
                    let body_text = body.as_deref().unwrap_or("N/A");
                    error!(
                        "{}",
                        format!(
                            "Call to get GitHub logs failed with code: {status}. The body was [{body_text}]"
                        )
                    );
                    let outcome = classify(ApiKind::Rest, status, &snapshot, body.as_deref().ok());
                    if let Some(metrics) = self.rate_limit_metrics.as_deref() {
                        metrics.record(
                            GITHUB_DATA_GENERATOR_CLIENT,
                            &Method::GET,
                            &snapshot,
                            outcome,
                        );
                    }
                    self.record_fetch_error(FetchError::Status(outcome.rate_limit_kind()));
                    return Err(());
                }

                let snapshot = self
                    .rate_limit_metrics
                    .as_ref()
                    .map(|_| RateLimitSnapshot::from_headers(response.headers()));

                // See if there is another page of logs after this by looking at the `link` header
                // https://docs.github.com/en/enterprise-cloud@latest/rest/using-the-rest-api/using-pagination-in-the-rest-api?apiVersion=2022-11-28#using-link-headers
                next = next_link(response.headers());

                // Parse the response's body
                let body_result = self.client.body_to_string(response).await;
                if let (Some(metrics), Some(snapshot)) =
                    (self.rate_limit_metrics.as_deref(), snapshot.as_ref())
                {
                    let outcome =
                        classify(ApiKind::Rest, status, snapshot, body_result.as_deref().ok());
                    metrics.record(
                        GITHUB_DATA_GENERATOR_CLIENT,
                        &Method::GET,
                        snapshot,
                        outcome,
                    );
                }
                let body = body_result.map_err(|e| {
                    self.record_fetch_error(FetchError::Stage(FetchErrorStage::ResponseBody));
                    error!(
                        "{}",
                        format!("Failed to read body of GitHub response. Error: {e}")
                    );
                })?;

                let logs: Vec<Value> = serde_json::from_str(body.as_str()).map_err(|e| {
                    self.record_fetch_error(FetchError::Stage(FetchErrorStage::ResponseParse));
                    error!("{}", format!("Could not parse data from Github: {}", e));
                })?;

                if logs.is_empty() {
                    return Ok(output_logs);
                }

                // Loop over the logs we got from GitHub, parse them and add them to the growing vector
                for log in &logs {
                    let timestamp = match log.get("@timestamp") {
                        Some(v) => {
                            let Some(v) = v.as_u64() else {
                                error!("Got a log from Github without numerical @timestamp field");
                                continue;
                            };

                            v
                        }
                        None => {
                            error!("Got a log from Github without @timestamp field");
                            continue;
                        }
                    };

                    // The timestamp from GitHub is in milliseconds
                    let log_timestamp = match OffsetDateTime::from_unix_timestamp_nanos(
                        timestamp as i128 * 1_000_000,
                    ) {
                        Ok(t) => t,
                        Err(_) => {
                            error!("Couldn't parse timestamp into datetime");
                            continue;
                        }
                    };

                    let uuid = match log.get("_document_id").and_then(|v| v.as_str()) {
                        Some(id) => id,
                        None => {
                            error!("Got a GH log without ID");
                            continue;
                        }
                    };

                    // We parsed from JSON so serialization back should be safe
                    let log_bytes = serde_json::to_vec(&log).unwrap();

                    output_logs.push(DataGeneratorLog {
                        id: uuid.to_string(),
                        timestamp: log_timestamp,
                        payload: log_bytes,
                    });
                }
            } else {
                // next is None: exit the loop if there is no next page
                break;
            }
        }

        Ok(output_logs)
    }

    fn get_name(&self) -> String {
        "GitHub".to_string()
    }

    fn get_sleep_duration(&self) -> Duration {
        self.config.sleep_duration
    }

    fn get_canon_time(&self) -> u64 {
        self.config.canon_time
    }

    fn get_last_seen(&self) -> time::OffsetDateTime {
        self.last_seen
    }

    fn set_last_seen(&mut self, v: time::OffsetDateTime) {
        self.last_seen = v;
    }

    fn was_already_seen(&self, id: impl std::fmt::Display) -> bool {
        self.seen_logs_uuid.contains(&id.to_string())
    }

    fn mark_already_seen(&mut self, id: impl std::fmt::Display) {
        self.seen_logs_uuid.put(id.to_string(), 0u32);
    }

    fn send_for_processing(&self, payload: Vec<u8>) -> Result<(), ()> {
        self.logger
            .send(Message::new(
                format!("github"),
                payload,
                LogSource::Generator(Generator::Github),
                self.config.logbacks_allowed.clone(),
            ))
            .map_err(|_| ())?;

        if let Some(counter) = &self.logs_fetched {
            counter.inc();
        }

        Ok(())
    }

    fn list_already_seen(&self) -> Vec<String> {
        self.seen_logs_uuid
            .iter()
            .map(|(key, _val)| key.to_string())
            .collect()
    }

    fn get_max_since_until_interval(&self) -> u64 {
        self.config.max_since_until
    }

    fn get_max_catchup_time(&self) -> u64 {
        self.config.max_catchup
    }

    fn get_time_granularity(&self) -> time::Duration {
        time::Duration::nanoseconds(self.config.time_granularity as i64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::MessageSender;
    use crate::metrics::MetricsHandle;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    async fn serve_once(response: String) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) =
                tokio::time::timeout(std::time::Duration::from_secs(5), listener.accept())
                    .await
                    .expect("the data generator did not reach the local server")
                    .unwrap();
            let mut request = [0u8; 2048];
            let read = socket.read(&mut request).await.unwrap();
            let request = String::from_utf8_lossy(&request[..read]);
            assert!(
                request.contains("/orgs/test-org/audit-log"),
                "request path: {request}"
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        });
        format!("http://{addr}")
    }

    async fn github_with_metrics(handle: Arc<MetricsHandle>, base_uri: String) -> Github {
        let config: GithubConfig =
            toml::from_str("authentication = {}\norg = \"test-org\"\nlog_type = \"all\"\n")
                .unwrap();
        let (sender, _receiver) = crossbeam_channel::unbounded();
        let mut github = Github::new(
            config,
            MessageSender::new(sender, HashMap::new()),
            Some(handle),
        )
        .unwrap();
        github.client = Octocrab::builder()
            .base_uri(base_uri)
            .unwrap()
            .build()
            .unwrap();
        github
    }

    #[tokio::test]
    async fn duplicate_metric_registration_returns_an_error() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let handle = Arc::new(MetricsHandle::new());
        let (sender, _receiver) = crossbeam_channel::unbounded();
        let sender = MessageSender::new(sender, HashMap::new());
        let config: GithubConfig =
            toml::from_str("authentication = {}\norg = \"test-org\"\nlog_type = \"all\"\n")
                .unwrap();
        assert!(Github::new(config, sender.clone(), Some(handle.clone())).is_ok());

        let config: GithubConfig =
            toml::from_str("authentication = {}\norg = \"test-org\"\nlog_type = \"all\"\n")
                .unwrap();
        assert!(matches!(
            Github::new(config, sender, Some(handle)),
            Err(DataError::MetricsRegistrationError(_))
        ));
    }

    #[tokio::test]
    async fn status_failure_records_its_rate_limit_kind() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let handle = Arc::new(MetricsHandle::new());
        let body = r#"{"message":"API rate limit exceeded"}"#;
        let response = format!(
            "HTTP/1.1 403 Forbidden\r\ncontent-type: application/json\r\ncontent-length: {}\r\nx-ratelimit-limit: 5000\r\nx-ratelimit-remaining: 0\r\nx-ratelimit-used: 5000\r\nx-ratelimit-reset: 1760000000\r\nx-ratelimit-resource: core\r\nconnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        let base_uri = serve_once(response).await;
        let github = github_with_metrics(handle.clone(), base_uri).await;

        let now = OffsetDateTime::now_utc();
        let since = now - time::Duration::hours(1);
        assert!(DataGenerator::fetch_logs(&github, since, now)
            .await
            .is_err());

        let encoded = handle.encode().unwrap();
        assert!(
            encoded.contains(
                "plaid_github_logs_fetch_errors_total{client=\"gh_data_generator\",kind=\"primary\",reason=\"status\"} 1"
            ),
            "a 403 with exhausted quota must record a primary rate limit"
        );
        assert!(encoded.contains(
            "plaid_github_api_rate_limit_remaining{client=\"gh_data_generator\",resource=\"core\"} 0"
        ));
    }

    #[tokio::test]
    async fn successful_poll_updates_shared_rate_limit_gauges() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let handle = Arc::new(MetricsHandle::new());
        let response = "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 2\r\nx-ratelimit-limit: 5000\r\nx-ratelimit-remaining: 4999\r\nx-ratelimit-used: 1\r\nx-ratelimit-reset: 1760000000\r\nx-ratelimit-resource: core\r\nconnection: close\r\n\r\n[]".to_string();
        let base_uri = serve_once(response).await;
        let github = github_with_metrics(handle.clone(), base_uri).await;

        let now = OffsetDateTime::now_utc();
        let since = now - time::Duration::hours(1);
        assert!(DataGenerator::fetch_logs(&github, since, now).await.is_ok());

        let encoded = handle.encode().unwrap();
        for expected in [
            "plaid_github_api_rate_limit_limit{client=\"gh_data_generator\",resource=\"core\"} 5000",
            "plaid_github_api_rate_limit_remaining{client=\"gh_data_generator\",resource=\"core\"} 4999",
            "plaid_github_api_rate_limit_used{client=\"gh_data_generator\",resource=\"core\"} 1",
            "plaid_github_api_rate_limit_reset_timestamp_seconds{client=\"gh_data_generator\",resource=\"core\"} 1760000000",
            "plaid_github_api_requests_total{client=\"gh_data_generator\",method=\"GET\",outcome=\"success\",resource=\"core\"} 1",
        ] {
            assert!(encoded.contains(expected), "missing {expected}");
        }
    }
}
