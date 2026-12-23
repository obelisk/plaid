use std::sync::Arc;

use http::Method;
use prometheus::{
    register_int_counter_vec_with_registry, register_int_gauge_vec_with_registry, IntCounterVec,
    IntGaugeVec,
};

use crate::metrics::{LabelSet, MetricsHandle};

use super::response::{Outcome, RateLimitKind, RateLimitResource, RateLimitSnapshot};

struct GaugeLabels<'a> {
    client: &'a str,
    resource: RateLimitResource,
}

impl LabelSet<2> for GaugeLabels<'_> {
    const NAMES: [&'static str; 2] = ["client", "resource"];

    fn values(&self) -> [&str; 2] {
        [self.client, self.resource.as_str()]
    }
}

struct RequestLabels<'a> {
    client: &'a str,
    resource: RateLimitResource,
    method: &'a Method,
    outcome: Outcome,
}

impl LabelSet<4> for RequestLabels<'_> {
    const NAMES: [&'static str; 4] = ["client", "resource", "method", "outcome"];

    fn values(&self) -> [&str; 4] {
        [
            self.client,
            self.resource.as_str(),
            self.method.as_str(),
            self.outcome.as_str(),
        ]
    }
}

struct RateLimitedLabels<'a> {
    client: &'a str,
    resource: RateLimitResource,
    kind: RateLimitKind,
}

impl LabelSet<3> for RateLimitedLabels<'_> {
    const NAMES: [&'static str; 3] = ["client", "resource", "kind"];

    fn values(&self) -> [&str; 3] {
        [self.client, self.resource.as_str(), self.kind.as_str()]
    }
}

/// Prometheus collectors for GitHub API quota state. Registered once per
/// runtime; gauges are only written from observed responses so an absent
/// series means "no GitHub traffic observed yet". Gauge updates are
/// last-write-wins, so a slower concurrent response can overwrite a newer
/// snapshot.
pub struct GithubMetrics {
    rate_limit_limit: IntGaugeVec,
    rate_limit_remaining: IntGaugeVec,
    rate_limit_used: IntGaugeVec,
    rate_limit_reset_timestamp_seconds: IntGaugeVec,
    requests_total: IntCounterVec,
    rate_limited_total: IntCounterVec,
}

impl GithubMetrics {
    pub fn register(handle: &MetricsHandle) -> Result<Arc<Self>, prometheus::Error> {
        handle.shared(Self::new)
    }

    fn new(handle: &MetricsHandle) -> Result<Self, prometheus::Error> {
        let registry = handle.registry();

        let rate_limit_limit = register_int_gauge_vec_with_registry!(
            "plaid_github_api_rate_limit_limit",
            "Rate-limit window ceiling reported by GitHub, in requests for REST and points for GraphQL",
            &GaugeLabels::NAMES,
            registry,
        )?;

        let rate_limit_remaining = register_int_gauge_vec_with_registry!(
            "plaid_github_api_rate_limit_remaining",
            "Quota units remaining in the current rate-limit window",
            &GaugeLabels::NAMES,
            registry,
        )?;

        let rate_limit_used = register_int_gauge_vec_with_registry!(
            "plaid_github_api_rate_limit_used",
            "Quota units used in the current rate-limit window",
            &GaugeLabels::NAMES,
            registry,
        )?;

        let rate_limit_reset_timestamp_seconds = register_int_gauge_vec_with_registry!(
            "plaid_github_api_rate_limit_reset_timestamp_seconds",
            "Unix timestamp when the current rate-limit window resets",
            &GaugeLabels::NAMES,
            registry,
        )?;

        let requests_total = register_int_counter_vec_with_registry!(
            "plaid_github_api_requests_total",
            "Total logical GitHub API requests. octocrab retry attempts are not counted separately",
            &RequestLabels::NAMES,
            registry,
        )?;

        let rate_limited_total = register_int_counter_vec_with_registry!(
            "plaid_github_api_rate_limited_total",
            "Total GitHub API responses classified as primary or secondary rate limits",
            &RateLimitedLabels::NAMES,
            registry,
        )?;

        Ok(Self {
            rate_limit_limit,
            rate_limit_remaining,
            rate_limit_used,
            rate_limit_reset_timestamp_seconds,
            requests_total,
            rate_limited_total,
        })
    }

    /// Record one observed response: the request counter, whatever quota state
    /// GitHub reported, and the rate-limited counter when the response is one.
    pub(crate) fn record(
        &self,
        client: &str,
        method: &Method,
        snapshot: &RateLimitSnapshot,
        outcome: Outcome,
    ) {
        let labels = RequestLabels {
            client,
            resource: snapshot.resource,
            method,
            outcome,
        };
        self.requests_total
            .with_label_values(&labels.values())
            .inc();

        self.update_gauges(client, snapshot);

        if let Some(kind) = outcome.rate_limit_kind() {
            let labels = RateLimitedLabels {
                client,
                resource: snapshot.resource,
                kind,
            };
            self.rate_limited_total
                .with_label_values(&labels.values())
                .inc();
        }
    }

    /// Record a request that failed before a response arrived.
    pub(crate) fn record_transport_error(&self, client: &str, method: &Method) {
        let labels = RequestLabels {
            client,
            resource: RateLimitResource::Unknown,
            method,
            outcome: Outcome::TransportError,
        };
        self.requests_total
            .with_label_values(&labels.values())
            .inc();
    }

    fn update_gauges(&self, client: &str, snapshot: &RateLimitSnapshot) {
        let labels = GaugeLabels {
            client,
            resource: snapshot.resource,
        };
        let values = labels.values();

        if let Some(limit) = snapshot.limit {
            self.rate_limit_limit.with_label_values(&values).set(limit);
        }
        if let Some(remaining) = snapshot.remaining {
            self.rate_limit_remaining
                .with_label_values(&values)
                .set(remaining);
        }
        if let Some(used) = snapshot.used {
            self.rate_limit_used.with_label_values(&values).set(used);
        }
        if let Some(reset) = snapshot.reset_timestamp_seconds {
            self.rate_limit_reset_timestamp_seconds
                .with_label_values(&values)
                .set(reset);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::apis::github::response::{header_map, Outcome, RateLimitKind};
    use crate::metrics::MetricsHandle;

    const EXHAUSTED_HEADERS: &[(&str, &str)] = &[
        ("x-ratelimit-limit", "5000"),
        ("x-ratelimit-remaining", "0"),
        ("x-ratelimit-used", "5000"),
        ("x-ratelimit-reset", "1760000000"),
        ("x-ratelimit-resource", "core"),
    ];

    #[test]
    fn records_requests_gauges_and_rate_limits() -> Result<(), Box<dyn std::error::Error>> {
        let handle = MetricsHandle::new();
        let metrics = GithubMetrics::register(&handle)?;
        let snapshot = RateLimitSnapshot::from_headers(&header_map(EXHAUSTED_HEADERS));
        metrics.record(
            "test",
            &Method::GET,
            &snapshot,
            Outcome::RateLimited(RateLimitKind::Primary),
        );
        metrics.record_transport_error("test", &Method::POST);

        let encoded = handle.encode()?;
        for expected in [
            "plaid_github_api_rate_limit_limit{client=\"test\",resource=\"core\"} 5000",
            "plaid_github_api_rate_limit_remaining{client=\"test\",resource=\"core\"} 0",
            "plaid_github_api_rate_limit_used{client=\"test\",resource=\"core\"} 5000",
            "plaid_github_api_rate_limit_reset_timestamp_seconds{client=\"test\",resource=\"core\"} 1760000000",
            "plaid_github_api_requests_total{client=\"test\",method=\"GET\",outcome=\"rate_limited\",resource=\"core\"} 1",
            "plaid_github_api_requests_total{client=\"test\",method=\"POST\",outcome=\"transport_error\",resource=\"unknown\"} 1",
            "plaid_github_api_rate_limited_total{client=\"test\",kind=\"primary\",resource=\"core\"} 1",
        ] {
            assert!(encoded.contains(expected), "missing {expected}");
        }

        Ok(())
    }
}
