mod actions;
mod code;
mod copilot;
mod deploy_keys;
mod enterprise;
mod environments;
mod graphql;
mod members;
pub(crate) mod metrics;
mod pats;
mod pull_requests;
mod refs;
mod repos;
pub(crate) mod response;
mod secrets;
mod security_alerts;
mod teams;
mod validators;

use http::{header::USER_AGENT, HeaderMap, Method, StatusCode};
use jsonwebtoken::EncodingKey;
use octocrab::{auth::create_jwt, NoAuth, Octocrab};

use serde::{Deserialize, Serialize};

use std::{collections::HashMap, fmt::Display, sync::Arc};

use crate::{loader::PlaidModule, metrics::MetricsHandle};

pub use metrics::GithubMetrics;
pub(crate) use response::{classify, ApiKind, RateLimitKind, RateLimitSnapshot};

use super::ApiError;

/// The `client` label for requests made with a caller-supplied token, which no
/// configured GitHub client owns.
const UNATTRIBUTED_CLIENT: &str = "unattributed";

/// Maximum number of characters of a GitHub response body to include in an error.
///
/// GitHub error bodies are usually small JSON documents, but we cap them anyway so an
/// unexpectedly large response cannot bloat the error that is logged at the API boundary.
const MAX_ERROR_BODY_CHARS: usize = 1024;

#[derive(Deserialize, Clone)]
#[serde(untagged)]
pub enum Authentication {
    /// If you provide a token then we will initialize the client using that
    /// method of authentication. This is generally simpler to set up but less
    /// secure and doesn't have access to all the same APIs (for example approving
    /// finegrained or classic access tokens)
    Token { token: String },
    /// If you provide an app then we will initalize the system as a GitHub app
    /// This is more secure but requires more setup and is more prone to specific API
    /// failures if the app has not been granted permissions correctly.
    App {
        app_id: u64,
        installation_id: u64,
        private_key: String,
    },
    /// Do not use any authentication when making requests to the GitHub API. This will
    /// limit you to only public APIs that do not require authentication.
    /// NOTE - THIS MUST BE LAST IN THE ENUM BECAUSE IT ACTS AS A CATCH-ALL.
    NoAuth {},
}

#[derive(Deserialize)]
/// The configuration structure that forms the API module to service
/// requests from running Plaid modules.
pub struct GithubConfig {
    /// The authentication method used when configuring the GitHub API module. More
    /// methods may be added here in the future but one variant of the enum must be defined.
    /// See the Authentication enum structure above for more details.
    /// This is a map from a string identifier to the authentication method, since Plaid supports
    /// multiple GitHub connections in the same runtime.
    authentication: HashMap<String, Authentication>,
    /// This is a map of GraphQL queries you are allowing rules to execute. These are
    /// manually specified to reduce the risk of abuse by rules as they are very powerful
    /// and hard to reason about in a generic way, especially at runtime.
    graphql_queries: HashMap<String, String>,
}

/// Represents the configured GitHub API
pub struct Github {
    /// Configuration for Plaid's GitHub API
    config: GithubConfig,
    /// Clients to make requests with, keyed by their identifier
    clients: HashMap<String, Octocrab>,
    /// Raw GitHub App authentication material (app_id, private key) used to generate
    /// short-lived JWTs for endpoints that require app-level authentication.
    app_auth: HashMap<String, AppAuth>,
    /// Validators used to check parameters passed by modules
    validators: HashMap<&'static str, regex::Regex>,
    /// Rate-limit collectors, present only when the metrics endpoint is configured.
    metrics: Option<Arc<GithubMetrics>>,
}

/// Minimal information needed to authenticate as a GitHub App via JWT.
#[derive(Clone)]
pub struct AppAuth {
    pub app_id: u64,
    pub key: EncodingKey,
}

/// All the errors that can be encountered while initializing or executing GitHub calls
#[derive(Debug)]
pub enum GitHubError {
    MetricsRegistration(prometheus::Error),
    GraphQLUnserializable,
    GraphQLQueryUnknown(String),
    GraphQLInvalidCharacters(String),
    UnexpectedStatusCode {
        /// The status code returned by GitHub.
        status: u16,
        /// The URL of the request that failed.
        url: String,
        /// The response body, capped to a maximum number of characters.
        body: String,
    },
    GraphQLRequestError(String),
    ClientError(octocrab::Error),
    InvalidInput(String),
    BadResponse,
}

impl Github {
    pub fn new(config: GithubConfig) -> Result<Self, ApiError> {
        Self::with_metrics(config, None)
    }

    pub(crate) fn with_metrics(
        config: GithubConfig,
        metrics: Option<&MetricsHandle>,
    ) -> Result<Self, ApiError> {
        let clients = build_github_clients(&config.authentication)?;
        let app_auth = build_app_auth(&config.authentication)?;

        // Create all the validators and compile all the regexes. If the module contains
        // any invalid regexes it will panic.
        let validators = validators::create_validators();

        let metrics = metrics
            .map(GithubMetrics::register)
            .transpose()
            .map_err(|e| ApiError::GitHubError(GitHubError::MetricsRegistration(e)))?;

        Ok(Self {
            config,
            clients,
            app_auth,
            validators,
            metrics,
        })
    }

    /// Observe one request end to end when metrics are enabled: parse the
    /// rate-limit headers before the body is consumed, read the body, then
    /// classify and record the response. Send failures still record a transport
    /// error.
    async fn observe_request<R, E, F, Fut>(
        &self,
        client: &str,
        method: &Method,
        api: ApiKind,
        response: Result<R, E>,
        read_body: F,
    ) -> Result<(StatusCode, Result<String, ApiError>), E>
    where
        R: ObservedResponse,
        F: FnOnce(R) -> Fut,
        Fut: std::future::Future<Output = Result<String, ApiError>>,
    {
        let response = match response {
            Ok(response) => response,
            Err(error) => {
                if let Some(metrics) = self.metrics.as_deref() {
                    metrics.record_transport_error(client, method);
                }
                return Err(error);
            }
        };
        let status = response.observed_status();
        let snapshot = self
            .metrics
            .as_deref()
            .map(|_| RateLimitSnapshot::from_headers(response.observed_headers()));
        let body = read_body(response).await;
        if let (Some(metrics), Some(snapshot)) = (self.metrics.as_deref(), snapshot) {
            let outcome = classify(api, status, &snapshot, body.as_deref().ok());
            metrics.record(client, method, &snapshot, outcome);
        }
        Ok((status, body))
    }

    async fn observe_octocrab_request<R, F, Fut>(
        &self,
        client_id: &str,
        method: &Method,
        api: ApiKind,
        response: octocrab::Result<R>,
        read_body: F,
    ) -> Result<(StatusCode, Result<String, ApiError>), ApiError>
    where
        R: ObservedResponse,
        F: FnOnce(R) -> Fut,
        Fut: std::future::Future<Output = octocrab::Result<String>>,
    {
        self.observe_request(client_id, method, api, response, |response| async move {
            read_body(response).await.map_err(body_read_error)
        })
        .await
        .map_err(|error| ApiError::GitHubError(GitHubError::ClientError(error)))
    }

    /// Build an `UnexpectedStatusCode` error that carries the failed request's URL and
    /// (at most [`MAX_ERROR_BODY_CHARS`] characters of) its response body.
    ///
    /// The error is logged at the API boundary, which already includes the module name and
    /// the host function, so the URL and body make the log line self-contained.
    fn unexpected_status(status: u16, url: &str, body: &str) -> ApiError {
        ApiError::GitHubError(GitHubError::UnexpectedStatusCode {
            status,
            url: url.to_string(),
            body: body.chars().take(MAX_ERROR_BODY_CHARS).collect(),
        })
    }

    /// Variant of [`Self::unexpected_status`] for callers that have not unwrapped the
    /// response body yet. If the body could not be read, that failure is recorded instead.
    fn unexpected_status_from_result(
        status: u16,
        url: &str,
        body: &Result<String, ApiError>,
    ) -> ApiError {
        match body {
            Ok(body) => Self::unexpected_status(status, url, body),
            Err(e) => Self::unexpected_status(
                status,
                url,
                &format!("<could not read response body: {e:?}>"),
            ),
        }
    }

    /// Make a generic get request to the GitHub API using the GitHub app library. This exists
    /// to help facilitate the conversion from a token usage to GitHub app. It also means that
    /// extra parsing can be avoided since we need to re-serialize anyway to pass back to the rules
    /// (at least currently).
    async fn make_generic_get_request(
        &self,
        client_id: impl Display,
        uri: String,
        module: Arc<PlaidModule>,
    ) -> Result<(u16, Result<String, ApiError>), ApiError> {
        let (status, body, _) = self.make_get_request(client_id, uri, None, module).await?;
        Ok((status, body))
    }

    /// Make a GET request to the GitHub API using the GitHub app library. The next page URL from
    /// the `Link` header, if any, is returned too for endpoints that paginate on it.
    /// Note - This function does not do any validation on the provided headers. That's because
    /// it's not exposed to the rules but only callable from within the runtime itself. Therefore
    /// we assume that all necessary validation has already been performed by the calling function.
    async fn make_get_request(
        &self,
        client_id: impl Display,
        uri: String,
        headers: Option<HeaderMap>,
        module: Arc<PlaidModule>,
    ) -> Result<(u16, Result<String, ApiError>, Option<String>), ApiError> {
        // We log the header names we are passing but not the values, in case they are sensitive.
        info!(
            "Making a get request to {uri} on behalf of {module}. Provided headers: {:?}",
            match headers {
                Some(ref headers) => headers
                    .keys()
                    .map(|v| v.as_str())
                    .collect::<Vec<&str>>()
                    .join(", "),
                None => "None".to_string(),
            }
        );

        let client_id = client_id.to_string();
        let client = self.clients.get(&client_id).ok_or_else(|| {
            ApiError::GitHubError(GitHubError::InvalidInput(format!(
                "Client ID not found: {}",
                client_id
            )))
        })?;

        let response = client._get_with_headers(uri, headers).await;
        let next = response
            .as_ref()
            .ok()
            .and_then(|response| super::next_link(response.headers()));
        let (status, body) = self
            .observe_octocrab_request(
                &client_id,
                &Method::GET,
                ApiKind::Rest,
                response,
                |response| client.body_to_string(response),
            )
            .await?;
        Ok((status.as_u16(), body, next))
    }

    /// Make a generic post request to the GitHub API using the GitHub app library. This exists
    /// to help facilitate the conversion from a token usage to GitHub app. It also means that
    /// extra parsing can be avoided since we need to re-serialize anyway to pass back to the rules
    /// (at least currently).
    async fn make_generic_post_request<T: Serialize>(
        &self,
        client_id: impl Display + Clone,
        uri: String,
        body: T,
        module: Arc<PlaidModule>,
    ) -> Result<(u16, Result<String, ApiError>), ApiError> {
        self.make_generic_post_request_with_headers(client_id, uri, body, None, module)
            .await
    }

    /// Make a generic post request to the GitHub API authenticated as the GitHub App (using a JWT).
    /// This is useful for endpoints that require app-level authentication, such as creating an
    /// installation access token.
    async fn make_app_authenticated_post_request<T: Serialize>(
        &self,
        client_id: impl Display + Clone,
        uri: String,
        body: T,
        module: Arc<PlaidModule>,
    ) -> Result<(u16, Result<String, ApiError>), ApiError> {
        let headers = self.app_jwt_header(client_id.to_string())?;
        self.make_generic_post_request_with_headers(client_id, uri, body, Some(headers), module)
            .await
    }

    /// Make a generic post request with custom headers to the GitHub API using the GitHub app library.
    /// Note - This function does not do any validation on the provided headers. That's because
    /// it's not exposed to the rules but only callable from within the runtime itself. Therefore
    /// we assume that all necessary validation has already been performed by the calling function.
    async fn make_generic_post_request_with_headers<T: Serialize>(
        &self,
        client_id: impl Display + Clone,
        uri: String,
        body: T,
        headers: Option<HeaderMap>,
        module: Arc<PlaidModule>,
    ) -> Result<(u16, Result<String, ApiError>), ApiError> {
        // We log the header names we are passing but not the values, in case they are sensitive.
        info!(
            "Making a post request to {uri} on behalf of {module}. Provided headers: {:?}",
            match headers {
                Some(ref headers) => headers
                    .keys()
                    .map(|v| v.as_str())
                    .collect::<Vec<&str>>()
                    .join(", "),
                None => "None".to_string(),
            }
        );

        let client_id = client_id.to_string();
        let client = self.clients.get(&client_id).ok_or_else(|| {
            ApiError::GitHubError(GitHubError::InvalidInput(format!(
                "Client ID not found: {}",
                client_id
            )))
        })?;

        let response = match headers {
            // No custom headers: use the client's built-in POST helper so we don't change the
            // transport path for the existing POST-based GitHub API wrappers.
            None => client._post(uri, Some(&body)).await,
            // Custom headers provided (e.g. app-level JWT auth): build the request manually so we
            // can override headers such as Authorization before sending.
            Some(headers) => {
                let mut request = client
                    .build_request(
                        http::Request::builder().method(Method::POST).uri(&uri),
                        Some(&body),
                    )
                    .map_err(|e| ApiError::GitHubError(GitHubError::ClientError(e)))?;

                for (name, value) in headers {
                    if let Some(name) = name {
                        request.headers_mut().insert(name, value);
                    }
                }

                client.send(request).await
            }
        };

        let (status, body) = self
            .observe_octocrab_request(
                &client_id,
                &Method::POST,
                ApiKind::Rest,
                response,
                |response| client.body_to_string(response),
            )
            .await?;
        Ok((status.as_u16(), body))
    }

    /// Build an `Authorization: Bearer <JWT>` header for a GitHub App client identified by
    /// `client_id`. The JWT is generated from the configured app_id and private key using
    /// octocrab's `create_jwt`. Returns an error if the client is not configured as an app.
    fn app_jwt_header(&self, client_id: String) -> Result<HeaderMap, ApiError> {
        let app_auth = self.app_auth.get(&client_id).ok_or_else(|| {
            ApiError::GitHubError(GitHubError::InvalidInput(format!(
                "Client ID not configured as a GitHub App: {client_id}"
            )))
        })?;

        let app_id = app_auth.app_id.into();
        let jwt = create_jwt(app_id, &app_auth.key).map_err(|_| {
            ApiError::GitHubError(GitHubError::InvalidInput(format!(
                "Failed to generate JWT for GitHub App client: {client_id}"
            )))
        })?;

        let mut headers = HeaderMap::new();
        headers.insert(
            http::header::AUTHORIZATION,
            format!("Bearer {jwt}").parse().map_err(|_| {
                ApiError::GitHubError(GitHubError::InvalidInput(
                    "Failed to build authorization header".to_string(),
                ))
            })?,
        );
        Ok(headers)
    }

    /// Make a generic put request to the GitHub API using the GitHub app library. This exists
    /// to help facilitate the conversion from a token usage to GitHub app. It also means that
    /// extra parsing can be avoided since we need to re-serialize anyway to pass back to the rules
    /// (at least currently).
    async fn make_generic_put_request<T: Serialize>(
        &self,
        client_id: impl Display,
        uri: String,
        body: Option<&T>,
        module: Arc<PlaidModule>,
    ) -> Result<(u16, Result<String, ApiError>), ApiError> {
        info!("Making a put request to {uri} on behalf of {module}");

        let client_id = client_id.to_string();
        let client = self.clients.get(&client_id).ok_or_else(|| {
            ApiError::GitHubError(GitHubError::InvalidInput(format!(
                "Client ID not found: {}",
                client_id
            )))
        })?;

        let response = client._put(uri, body).await;
        let (status, body) = self
            .observe_octocrab_request(
                &client_id,
                &Method::PUT,
                ApiKind::Rest,
                response,
                |response| client.body_to_string(response),
            )
            .await?;
        Ok((status.as_u16(), body))
    }

    /// Make a generic patch request to the GitHub API using the GitHub app library. This exists
    /// to help facilitate the conversion from a token usage to GitHub app. It also means that
    /// extra parsing can be avoided since we need to re-serialize anyway to pass back to the rules
    /// (at least currently).
    async fn make_generic_patch_request<T: Serialize>(
        &self,
        client_id: impl Display,
        uri: String,
        body: Option<&T>,
        module: Arc<PlaidModule>,
    ) -> Result<(u16, Result<String, ApiError>), ApiError> {
        info!("Making a patch request to {uri} on behalf of {module}");

        let client_id = client_id.to_string();
        let client = self.clients.get(&client_id).ok_or_else(|| {
            ApiError::GitHubError(GitHubError::InvalidInput(format!(
                "Client ID not found: {}",
                client_id
            )))
        })?;

        let response = client._patch(uri, body).await;
        let (status, body) = self
            .observe_octocrab_request(
                &client_id,
                &Method::PATCH,
                ApiKind::Rest,
                response,
                |response| client.body_to_string(response),
            )
            .await?;
        Ok((status.as_u16(), body))
    }

    /// Make a generic delete request to the GitHub API using the GitHub app library. This exists
    /// to help facilitate the conversion from a token usage to GitHub app. It also means that
    /// extra parsing can be avoided since we need to re-serialize anyway to pass back to the rules
    /// (at least currently).
    async fn make_generic_delete_request<T: Serialize>(
        &self,
        client_id: impl Display,
        uri: String,
        body: Option<&T>,
        module: Arc<PlaidModule>,
    ) -> Result<(u16, Result<String, ApiError>), ApiError> {
        info!("Making a delete request to {uri} on behalf of {module}");

        let client_id = client_id.to_string();
        let client = self.clients.get(&client_id).ok_or_else(|| {
            ApiError::GitHubError(GitHubError::InvalidInput(format!(
                "Client ID not found: {}",
                client_id
            )))
        })?;

        let response = client._delete(uri, body).await;
        let (status, body) = self
            .observe_octocrab_request(
                &client_id,
                &Method::DELETE,
                ApiKind::Rest,
                response,
                |response| client.body_to_string(response),
            )
            .await?;
        Ok((status.as_u16(), body))
    }

    /// Make a DELETE request to the GitHub API with a custom `Authorization: Bearer <token>`
    /// header using a standalone reqwest client. This is needed for endpoints that require
    /// authenticating with a token that is different from the configured client, such as
    /// revoking an installation access token.
    async fn make_delete_request_with_token<T: Serialize>(
        &self,
        uri: String,
        body: Option<&T>,
        token: String,
        module: Arc<PlaidModule>,
    ) -> Result<(u16, Result<String, ApiError>), ApiError> {
        info!("Making a delete request to {uri} on behalf of {module} with provided token");

        let client = reqwest::Client::new();
        let mut request = client
            .delete(&uri)
            .header(http::header::AUTHORIZATION, format!("Bearer {token}"))
            .header(
                USER_AGENT,
                format!("Rust/Plaid{}", env!("CARGO_PKG_VERSION")),
            );

        if let Some(body) = body {
            request = request.json(body);
        }

        let response = request.send().await;
        let (status, body) = self
            .observe_request(
                UNATTRIBUTED_CLIENT,
                &Method::DELETE,
                ApiKind::Rest,
                response,
                |response| async move {
                    response.text().await.map_err(|e| {
                        ApiError::GitHubError(GitHubError::GraphQLRequestError(e.to_string()))
                    })
                },
            )
            .await
            .map_err(ApiError::NetworkError)?;
        Ok((status.as_u16(), body))
    }
}

trait ObservedResponse {
    fn observed_status(&self) -> StatusCode;
    fn observed_headers(&self) -> &HeaderMap;
}

impl<B> ObservedResponse for http::Response<B> {
    fn observed_status(&self) -> StatusCode {
        http::Response::status(self)
    }

    fn observed_headers(&self) -> &HeaderMap {
        http::Response::headers(self)
    }
}

impl ObservedResponse for reqwest::Response {
    fn observed_status(&self) -> StatusCode {
        reqwest::Response::status(self)
    }

    fn observed_headers(&self) -> &HeaderMap {
        reqwest::Response::headers(self)
    }
}

fn body_read_error(e: octocrab::Error) -> ApiError {
    ApiError::GitHubError(GitHubError::GraphQLRequestError(e.to_string()))
}

/// Builds an instance of a Github API client
pub fn build_github_clients(
    authentication: &HashMap<String, Authentication>,
) -> Result<HashMap<String, Octocrab>, ApiError> {
    if authentication.is_empty() {
        return Err(ApiError::GitHubError(GitHubError::InvalidInput(
            "At least one GitHub client must be configured".to_string(),
        )));
    }

    authentication
        .iter()
        .map(|(key, auth)| {
            let mut client = match auth {
                Authentication::NoAuth {} => {
                    info!("Configuring GitHub client without authentication for [{key}]");
                    Octocrab::builder().with_auth(NoAuth {})
                }
                Authentication::Token { token } => {
                    info!("Configuring GitHub client with GitHub PAT for [{key}]");
                    Octocrab::builder().personal_token(token.clone())
                }
                Authentication::App {
                    app_id,
                    private_key,
                    ..
                } => {
                    info!("Configuring GitHub client with GitHub App for [{key}]");
                    let encoding_key =
                        EncodingKey::from_rsa_pem(private_key.as_bytes()).map_err(|_| {
                            ApiError::GitHubError(GitHubError::InvalidInput(format!(
                        "Failed to create encoding key from private key for GitHub API for [{key}]"
                    )))
                        })?;
                    Octocrab::builder().app((*app_id).into(), encoding_key)
                }
            }
            .add_header(
                USER_AGENT,
                format!("Rust/Plaid{}", env!("CARGO_PKG_VERSION")),
            )
            .build()
            .map_err(|e| ApiError::GitHubError(GitHubError::ClientError(e)))?;

            if let Authentication::App {
                installation_id, ..
            } = auth
            {
                match client.installation((*installation_id).into()) {
                    Ok(installation_client) => client = installation_client,
                    Err(e) => return Err(ApiError::GitHubError(GitHubError::ClientError(e))),
                }
            }

            Ok((key.clone(), client))
        })
        .collect()
}

/// Extracts the raw GitHub App authentication material (app_id + private key) for each
/// configured app client. This is used to generate short-lived JWTs for app-level endpoints.
fn build_app_auth(
    authentication: &HashMap<String, Authentication>,
) -> Result<HashMap<String, AppAuth>, ApiError> {
    if authentication.is_empty() {
        return Err(ApiError::GitHubError(GitHubError::InvalidInput(
            "At least one GitHub client must be configured".to_string(),
        )));
    }

    authentication
        .iter()
        .filter_map(|(key, auth)| match auth {
            Authentication::App {
                app_id,
                private_key,
                ..
            } => {
                info!("Configuring GitHub App authentication material for [{key}]");
                let encoding_key =
                    EncodingKey::from_rsa_pem(private_key.as_bytes()).map_err(|_| {
                        ApiError::GitHubError(GitHubError::InvalidInput(format!(
                        "Failed to create encoding key from private key for GitHub API for [{key}]"
                    )))
                    });
                let encoding_key = match encoding_key {
                    Ok(key) => key,
                    Err(e) => return Some(Err(e)),
                };
                Some(Ok((
                    key.clone(),
                    AppAuth {
                        app_id: *app_id,
                        key: encoding_key,
                    },
                )))
            }
            _ => None,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Unwrap an `UnexpectedStatusCode` into `(status, url, body)`.
    fn extract(error: ApiError) -> (u16, String, String) {
        match error {
            ApiError::GitHubError(GitHubError::UnexpectedStatusCode { status, url, body }) => {
                (status, url, body)
            }
            other => panic!("expected UnexpectedStatusCode, got {other:?}"),
        }
    }

    #[test]
    fn unexpected_status_carries_status_url_and_body() {
        let (status, url, body) = extract(Github::unexpected_status(
            404,
            "/repos/o/r",
            "{\"message\":\"Not Found\"}",
        ));
        assert_eq!(status, 404);
        assert_eq!(url, "/repos/o/r");
        assert_eq!(body, "{\"message\":\"Not Found\"}");
    }

    #[test]
    fn unexpected_status_caps_the_body_in_characters() {
        // Multi-byte characters ensure the cap is counted in characters, not bytes.
        let body = "é".repeat(MAX_ERROR_BODY_CHARS + 100);
        let (_, _, captured) = extract(Github::unexpected_status(500, "/x", &body));
        assert_eq!(captured.chars().count(), MAX_ERROR_BODY_CHARS);
    }

    #[test]
    fn unexpected_status_from_result_records_an_unreadable_body() {
        let body: Result<String, ApiError> = Err(ApiError::BadRequest);
        let (status, url, captured) =
            extract(Github::unexpected_status_from_result(502, "/x", &body));
        assert_eq!(status, 502);
        assert_eq!(url, "/x");
        assert!(captured.starts_with("<could not read response body:"));
    }
}
