//! Optional hot reloading of compiled Plaid rules.
//!
//! The historical Plaid loader reads a directory at boot and never changes the
//! loaded rule set. This module adds an opt-in path that periodically fetches a
//! signed manifest, downloads only changed WASM blobs, compiles them in a
//! blocking thread, and atomically swaps a [`crate::loader::PlaidModules`]
//! snapshot into the live registry.
//!
//! Design constraints:
//!
//! * Hot reload is disabled unless `[loading.hot_reload]` is present and
//!   `enabled = true`. Existing deployments therefore keep the boot-time
//!   directory-loading behaviour unchanged.
//! * A rule's filename is its identity. The manifest may change the bytes for a
//!   filename, but renaming a rule is treated as a removal plus an addition.
//!   This preserves config references, log-type inference, storage namespaces,
//!   and cache namespaces.
//! * A failed download, signature check, or compilation never removes a rule.
//!   The last known good rule remains active and the reload is retried on the
//!   next poll.
//! * Manifest verification is opt-in but strongly recommended. When enabled,
//!   the manifest is signed and verified with AWS KMS or a pinned P-384/RSA
//!   public key, and every blob is checked against its SHA-256 from the signed
//!   manifest.
//!
//! The runtime deliberately does not hot-reload configuration. Secrets, limits,
//! log-type overrides, persistent-response sizes, webhooks, and thread-pool

mod config;
mod fetcher;
mod manifest;
mod reloader;
mod verify;

#[cfg(feature = "aws")]
pub use config::S3SourceConfiguration;
pub use config::{
    HotReloadConfiguration, LocalSourceConfiguration, ManifestSignatureConfiguration,
    PublicKeyAlgorithm, ReloadSourceConfiguration,
};

use super::{Configuration, ModuleRegistry};
use crate::cache::Cache;
use crate::storage::Storage;

use std::sync::Arc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use reloader::Reloader;

/// Errors encountered while starting or running the reload task.
#[derive(Debug)]
pub enum HotReloadError {
    Io(std::io::Error),
    Json(serde_json::Error),
    Configuration(String),
    InvalidManifest(String),
    Download(String),
    Verification(String),
    Compile(String),
    Storage(String),
    Internal(String),
}

impl std::fmt::Display for HotReloadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(e) => write!(f, "hot reload IO error: {e}"),
            Self::Json(e) => write!(f, "hot reload manifest JSON error: {e}"),
            Self::Configuration(e) => write!(f, "invalid hot reload configuration: {e}"),
            Self::InvalidManifest(e) => write!(f, "invalid hot reload manifest: {e}"),
            Self::Download(e) => write!(f, "hot reload download error: {e}"),
            Self::Verification(e) => write!(f, "hot reload verification error: {e}"),
            Self::Compile(e) => write!(f, "hot reload compilation error: {e}"),
            Self::Storage(e) => write!(f, "hot reload storage error: {e}"),
            Self::Internal(e) => write!(f, "hot reload internal error: {e}"),
        }
    }
}

impl std::error::Error for HotReloadError {}

impl From<std::io::Error> for HotReloadError {
    fn from(value: std::io::Error) -> Self {
        Self::Io(value)
    }
}

impl From<serde_json::Error> for HotReloadError {
    fn from(value: serde_json::Error) -> Self {
        Self::Json(value)
    }
}

/// Lowercase hexadecimal SHA-256 digest of `bytes`.
pub(super) fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(ring::digest::digest(&ring::digest::SHA256, bytes))
}

/// Start the optional hot-reload background task.
///
/// Returns `Ok(None)` when hot reload is configured but disabled. The caller can
/// keep the returned handle and await it during shutdown.
pub async fn start_hot_reload(
    config: HotReloadConfiguration,
    loader_config: Configuration,
    registry: Arc<ModuleRegistry>,
    storage: Arc<Storage>,
    cache: Option<Arc<Cache>>,
    cancellation_token: CancellationToken,
) -> Result<Option<JoinHandle<()>>, HotReloadError> {
    if !config.enabled {
        info!("Hot reload is configured but disabled");
        return Ok(None);
    }

    config::validate_config(&config)?;

    let reloader = Reloader::new(config, loader_config, registry, storage, cache).await?;
    let handle = tokio::spawn(async move {
        reloader.run(cancellation_token).await;
    });

    Ok(Some(handle))
}
