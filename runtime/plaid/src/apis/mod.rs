#[cfg(feature = "aws")]
pub mod aws;
pub mod blockchain;
pub mod bloom_filter;
pub mod cryptography;
#[cfg(feature = "gcp")]
pub mod gcp;
pub mod general;
pub mod github;
pub mod jira;
pub mod metrics;
pub mod npm;
pub mod okta;
pub mod pagerduty;
pub mod rustica;
pub mod slack;
pub mod splunk;
mod validators;
pub mod web;
pub mod yubikey;

use std::sync::Arc;

#[cfg(feature = "aws")]
use crate::apis::aws::kms::KmsErrors;
use crate::apis::blockchain::{Blockchain, BlockchainConfig, BlockchainError};
use crate::apis::bloom_filter::BloomFilter;
#[cfg(feature = "gcp")]
use crate::apis::gcp::{Gcp, GcpConfig};
use crate::apis::jira::{Jira, JiraConfig};
#[cfg(feature = "aws")]
use aws::s3::S3Errors;
#[cfg(feature = "aws")]
use aws::{Aws, AwsConfig};

#[cfg(feature = "aws")]
use aws_sdk_dynamodb::operation::delete_item::DeleteItemError;
#[cfg(feature = "aws")]
use aws_sdk_dynamodb::operation::put_item::PutItemError;
#[cfg(feature = "aws")]
use aws_sdk_dynamodb::operation::query::QueryError;
#[cfg(feature = "aws")]
use aws_sdk_kms::operation::get_public_key::GetPublicKeyError;
#[cfg(feature = "aws")]
use aws_sdk_kms::{error::SdkError, operation::sign::SignError};

use bloom_filter::BloomFilterConfig;
use general::{General, GeneralConfig};
use github::{Github, GithubConfig};
use npm::{Npm, NpmConfig};
use okta::{Okta, OktaConfig};
use pagerduty::{PagerDuty, PagerDutyConfig};
use plaid_stl::npm::shared_structs::NpmError;
use serde::Deserialize;
use slack::{Slack, SlackConfig};
use splunk::{Splunk, SplunkConfig};
use tokio::runtime::Runtime;
use web::{Web, WebConfig};
use yubikey::{Yubikey, YubikeyConfig};

use self::rustica::{Rustica, RusticaConfig};
use crate::apis::cryptography::{Cryptography, CryptographyConfig};
use crate::metrics::MetricsHandle;
use metrics::ApiMetrics;

/// All the APIs that Plaid can use
pub struct Api {
    pub runtime: Runtime,
    /// Metrics for module-facing external API calls, when metrics are enabled.
    pub metrics: Option<Arc<ApiMetrics>>,
    pub cryptography: Option<Cryptography>,
    #[cfg(feature = "aws")]
    pub aws: Option<Aws>,
    #[cfg(feature = "gcp")]
    pub gcp: Option<Gcp>,
    pub general: Option<General>,
    pub github: Option<Github>,
    pub jira: Option<Jira>,
    pub npm: Option<Npm>,
    pub okta: Option<Okta>,
    pub pagerduty: Option<PagerDuty>,
    pub rustica: Option<Rustica>,
    pub slack: Option<Slack>,
    pub splunk: Option<Splunk>,
    pub yubikey: Option<Yubikey>,
    pub web: Option<Web>,
    pub blockchain: Option<Blockchain>,
    pub bloom_filter: Option<BloomFilter>,
}

/// Configurations for all the APIs Plaid can use
#[derive(Deserialize)]
pub struct ApiConfigs {
    #[cfg(feature = "aws")]
    pub aws: Option<AwsConfig>,
    pub bloom_filter: Option<BloomFilterConfig>,
    #[cfg(feature = "gcp")]
    pub gcp: Option<GcpConfig>,
    pub cryptography: Option<CryptographyConfig>,
    pub general: Option<GeneralConfig>,
    pub github: Option<GithubConfig>,
    pub jira: Option<JiraConfig>,
    pub npm: Option<NpmConfig>,
    pub okta: Option<OktaConfig>,
    pub pagerduty: Option<PagerDutyConfig>,
    pub rustica: Option<RusticaConfig>,
    pub slack: Option<SlackConfig>,
    pub splunk: Option<SplunkConfig>,
    pub yubikey: Option<YubikeyConfig>,
    pub web: Option<WebConfig>,
    pub blockchain: Option<BlockchainConfig>,
}

#[derive(Debug)]
pub enum ApiError {
    CryptographyError(String),
    BadRequest,
    ImpossibleError,
    ConfigurationError(String),
    MissingParameter(String),
    GitHubError(github::GitHubError),
    #[cfg(feature = "aws")]
    SerdeError(String),
    #[cfg(feature = "aws")]
    DynamoDbPutItemError(SdkError<PutItemError>),
    #[cfg(feature = "aws")]
    DynamoDbDeleteItemError(SdkError<DeleteItemError>),
    #[cfg(feature = "aws")]
    DynamoDbQueryError(SdkError<QueryError>),
    #[cfg(feature = "aws")]
    KmsSignError(SdkError<SignError>),
    #[cfg(feature = "aws")]
    KmsGetPublicKeyError(SdkError<GetPublicKeyError>),
    #[cfg(feature = "aws")]
    S3Error(aws::s3::S3Errors),
    #[cfg(feature = "gcp")]
    GoogleDocsError(gcp::google_docs::GoogleDocsError),
    #[cfg(feature = "gcp")]
    BigQueryError(gcp::bigquery::BigQueryError),
    #[cfg(feature = "aws")]
    KmsError(aws::kms::KmsErrors),
    NetworkError(reqwest::Error),
    NpmError(NpmError),
    OktaError(okta::OktaError),
    PagerDutyError(pagerduty::PagerDutyError),
    RusticaError(rustica::RusticaError),
    SlackError(slack::SlackError),
    SplunkError(splunk::SplunkError),
    YubikeyError(yubikey::YubikeyError),
    WebError(web::WebError),
    BlockchainError(blockchain::BlockchainError),
    TestMode,
    JiraError(jira::JiraError),
    NetworkResponseTooLarge,
    TlsError(String),
    BloomFilterError(String),
    CouldNotInstatiateRuntime(String),
}

/// The `next` URL advertised by an HTTP `Link` response header, if any.
pub(crate) fn next_link(headers: &http::HeaderMap) -> Option<String> {
    headers
        .get_all(http::header::LINK)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .find_map(next_link_in_value)
}

fn next_link_in_value(header: &str) -> Option<String> {
    split_outside_quotes_and_angles(header, ',')
        .into_iter()
        .find_map(|entry| {
            let after_open = entry.trim().strip_prefix('<')?;
            let (url, params) = after_open.split_once('>')?;
            let is_next = split_outside_quotes_and_angles(params, ';')
                .into_iter()
                .any(|param| {
                    let Some((name, value)) = param.trim().split_once('=') else {
                        return false;
                    };
                    name.trim().eq_ignore_ascii_case("rel")
                        && value
                            .trim()
                            .trim_matches('"')
                            .split_whitespace()
                            .any(|relation| relation.eq_ignore_ascii_case("next"))
                });
            is_next.then(|| url.to_string())
        })
}

fn split_outside_quotes_and_angles(input: &str, delimiter: char) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0;
    let mut in_quotes = false;
    let mut in_angles = false;
    let mut escaped = false;
    for (index, character) in input.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if in_quotes && character == '\\' {
            escaped = true;
            continue;
        }
        match character {
            '"' if !in_angles => in_quotes = !in_quotes,
            '<' if !in_quotes => in_angles = true,
            '>' if !in_quotes => in_angles = false,
            _ if character == delimiter && !in_quotes && !in_angles => {
                parts.push(&input[start..index]);
                start = index + character.len_utf8();
            }
            _ => {}
        }
    }
    parts.push(&input[start..]);
    parts
}

/// Map an HTTP status code to a coarse error class used as a metric label.
fn classify_status_code(status: u16) -> &'static str {
    match status {
        401 | 403 => "auth",
        404 => "not_found",
        429 => "rate_limited",
        400 | 422 => "bad_request",
        500..=599 => "server",
        _ => "other",
    }
}

/// Map a transport-level `reqwest::Error` to a coarse error class used as a metric label.
fn classify_reqwest_error(e: &reqwest::Error) -> &'static str {
    if e.is_timeout() {
        "timeout"
    } else {
        "network"
    }
}

impl ApiError {
    /// A coarse, low-cardinality classification of this error, used as the `error` label
    /// on `plaid_api_failures_total`.
    ///
    /// Only categories that change what an operator would do are distinguished: permanent
    /// failures that need a config or code fix, and transient ones worth retrying. Errors
    /// that do not fit are reported as `other`; the full error is logged by the caller.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::NetworkError(e) => classify_reqwest_error(e),
            Self::TlsError(_) => "tls",
            Self::BadRequest | Self::MissingParameter(_) => "bad_request",
            Self::ConfigurationError(_) | Self::CouldNotInstatiateRuntime(_) => "configuration",
            Self::NetworkResponseTooLarge => "response_too_large",
            Self::TestMode => "test_mode",
            Self::OktaError(okta::OktaError::JwtSignatureFailure)
            | Self::YubikeyError(yubikey::YubikeyError::OperationNotAllowed) => "auth",
            Self::OktaError(okta::OktaError::NetworkError(e))
            | Self::JiraError(jira::JiraError::NetworkError(e))
            | Self::PagerDutyError(pagerduty::PagerDutyError::NetworkError(e))
            | Self::BlockchainError(BlockchainError::NetworkError(e)) => classify_reqwest_error(e),
            #[cfg(feature = "gcp")]
            Self::GoogleDocsError(gcp::google_docs::GoogleDocsError::Reqwest(e)) => {
                classify_reqwest_error(e)
            }
            Self::GitHubError(github::GitHubError::UnexpectedStatusCode { status, .. }) => {
                classify_status_code(*status)
            }
            Self::OktaError(okta::OktaError::UnexpectedStatusCode(s))
            | Self::SlackError(slack::SlackError::UnexpectedStatusCode(s))
            | Self::JiraError(jira::JiraError::UnexpectedStatusCode(s))
            | Self::SplunkError(splunk::SplunkError::UnexpectedStatusCode(s))
            | Self::PagerDutyError(pagerduty::PagerDutyError::UnexpectedStatusCode(s)) => {
                classify_status_code(*s)
            }
            Self::BlockchainError(BlockchainError::CallFailed { status, .. }) => {
                classify_status_code(status.as_u16())
            }
            _ => "other",
        }
    }
}

impl From<BlockchainError> for ApiError {
    fn from(e: BlockchainError) -> Self {
        ApiError::BlockchainError(e)
    }
}

#[cfg(feature = "aws")]
impl From<S3Errors> for ApiError {
    fn from(e: S3Errors) -> Self {
        Self::S3Error(e)
    }
}

#[cfg(feature = "aws")]
impl From<KmsErrors> for ApiError {
    fn from(e: KmsErrors) -> Self {
        Self::KmsError(e)
    }
}

#[cfg(feature = "gcp")]
impl From<gcp::bigquery::BigQueryError> for ApiError {
    fn from(e: gcp::bigquery::BigQueryError) -> Self {
        Self::BigQueryError(e)
    }
}

impl Api {
    pub async fn new(
        config: ApiConfigs,
        metrics: Option<Arc<MetricsHandle>>,
    ) -> Result<Self, ApiError> {
        let api_metrics = metrics
            .as_ref()
            .map(|handle| Arc::new(ApiMetrics::register(handle)));
        let cryptography = match config.cryptography {
            Some(cryptography) => Some(Cryptography::new(cryptography)),
            _ => None,
        };

        #[cfg(feature = "aws")]
        let aws = match config.aws {
            Some(aws) => Some(Aws::new(aws).await),
            _ => None,
        };

        #[cfg(feature = "gcp")]
        let gcp = match config.gcp {
            Some(gcp) => Some(Gcp::new(gcp).await?),
            _ => None,
        };

        let blockchain = match config.blockchain {
            Some(blockchain) => Some(Blockchain::new(blockchain)),
            _ => None,
        };

        let bloom_filter = match config.bloom_filter {
            Some(bloom_filter) => Some(BloomFilter::new(bloom_filter)),
            _ => None,
        };

        let general = match config.general {
            Some(gc) => Some(General::new(gc)),
            _ => None,
        };

        let github = match config.github {
            Some(gh) => Some(Github::with_metrics(gh, metrics.as_deref())?),
            _ => None,
        };

        let jira = match config.jira {
            Some(j) => match Jira::new(j) {
                Ok(jira) => Some(jira),
                Err(e) => {
                    error!("Something went wrong while initializing the Jira API: proceeding without. This should be investigated! The error was {e}");
                    None
                }
            },
            _ => None,
        };

        let npm = match config.npm {
            Some(npm) => match Npm::new(npm) {
                Ok(npm) => Some(npm),
                Err(_) => {
                    error!("Something went wrong while initializing the npm API: proceeding without. This should be investigated!");
                    None
                }
            },
            _ => None,
        };

        let okta = match config.okta {
            Some(oc) => Some(Okta::new(oc)),
            _ => None,
        };

        let pagerduty = match config.pagerduty {
            Some(pd) => Some(PagerDuty::new(pd)),
            _ => None,
        };

        let rustica = match config.rustica {
            Some(q) => Some(Rustica::new(q)),
            _ => None,
        };

        let slack = match config.slack {
            Some(sc) => Some(Slack::new(sc)),
            _ => None,
        };

        let splunk = match config.splunk {
            Some(sp) => Some(Splunk::new(sp)),
            _ => None,
        };

        let yubikey = match config.yubikey {
            Some(yk) => Some(Yubikey::new(yk)),
            _ => None,
        };

        let web = match config.web {
            Some(web) => Some(Web::new(web)),
            _ => None,
        };

        Ok(Self {
            runtime: Runtime::new().map_err(|e| {
                ApiError::CouldNotInstatiateRuntime(format!("Failed to create runtime: {e}"))
            })?,
            metrics: api_metrics,
            #[cfg(feature = "aws")]
            aws,
            #[cfg(feature = "gcp")]
            gcp,
            blockchain,
            cryptography,
            bloom_filter,
            general,
            github,
            jira,
            npm,
            okta,
            pagerduty,
            rustica,
            slack,
            splunk,
            yubikey,
            web,
        })
    }
}

/// This function provides the default timeout value in seconds.
/// It is used as the default value for deserialization of various API configs,
/// in the event that no value is provided.
fn default_timeout_seconds() -> u64 {
    5
}

#[derive(PartialEq, PartialOrd, Debug)]
/// Represents an access scope for a rule
enum AccessScope {
    Read,
    Write,
}

#[cfg(test)]
mod tests {
    use super::next_link;
    use http::{HeaderMap, HeaderValue};

    #[test]
    fn finds_the_next_link_across_headers_and_embedded_commas() {
        let mut headers = HeaderMap::new();
        headers.append(
            http::header::LINK,
            HeaderValue::from_static(
                "<https://api.github.com/repos/o/r/alerts?page=1>; rel=\"prev\", \
                 <https://api.github.com/repos/o/r/alerts?q=a,b&page=2>; title=\"one, two\"; rel=\"next\"",
            ),
        );
        assert_eq!(
            next_link(&headers).as_deref(),
            Some("https://api.github.com/repos/o/r/alerts?q=a,b&page=2")
        );

        let mut multiple = HeaderMap::new();
        multiple.append(
            http::header::LINK,
            HeaderValue::from_static("<https://example.test/logs?page=1>; rel=\"previous\""),
        );
        multiple.append(
            http::header::LINK,
            HeaderValue::from_static("<https://example.test/logs?page=3>; rel=\"next\""),
        );
        assert_eq!(
            next_link(&multiple).as_deref(),
            Some("https://example.test/logs?page=3")
        );

        assert_eq!(next_link(&HeaderMap::new()), None);
    }
}
