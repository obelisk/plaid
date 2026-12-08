use serde::Deserialize;

use bigquery::{BigQuery, BigQueryConfig};
use google_docs::{GoogleDocs, GoogleDocsConfig};

use super::ApiError;

pub mod bigquery;
pub mod google_docs;

#[derive(Deserialize)]
pub struct GcpConfig {
    pub google_docs: Option<GoogleDocsConfig>,
    pub bigquery: Option<BigQueryConfig>,
}

/// Contains all GCP services that Plaid implements APIs for
pub struct Gcp {
    /// Google Docs
    pub google_docs: Option<GoogleDocs>,
    /// BigQuery
    pub bigquery: Option<BigQuery>,
}

impl Gcp {
    pub async fn new(config: GcpConfig) -> Result<Self, ApiError> {
        let google_docs = config.google_docs.map(GoogleDocs::new);

        let bigquery = match config.bigquery {
            Some(conf) => Some(BigQuery::new(conf).await.map_err(|e| {
                ApiError::ConfigurationError(format!("Failed to initialize BigQuery: {e}"))
            })?),
            None => None,
        };

        Ok(Gcp {
            google_docs,
            bigquery,
        })
    }
}
