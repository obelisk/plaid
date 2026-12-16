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
//! configuration still come from the boot-time configuration. This keeps the
//! trust surface small and makes a reload a pure rule-content change.

use super::{
    module_accessory_data, module_log_type, populate_storage_sizes, read_and_configure_secrets,
    Configuration, Errors, ModuleRegistry, PlaidModule, PlaidModules,
};
use crate::cache::Cache;
use crate::storage::Storage;

use rand::Rng;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

#[cfg(feature = "aws")]
use crate::{get_aws_sdk_config, AwsAuthentication};

const DEFAULT_INTERVAL_SECONDS: u64 = 300;
const DEFAULT_STARTUP_JITTER_SECONDS: u64 = 30;
const DEFAULT_MAX_MANIFEST_BYTES: usize = 2 * 1024 * 1024;
const DEFAULT_MAX_MODULE_BYTES: usize = 64 * 1024 * 1024;
const DEFAULT_MAX_MODULES: usize = 2048;

/// Configuration for rule hot reloading.
///
/// This is nested under `[loading.hot_reload]`. The whole section is optional,
/// so existing configurations do not need to change.
#[derive(Clone, Deserialize)]
pub struct HotReloadConfiguration {
    /// Whether the reload task should run. Defaults to `true` so that simply
    /// adding the section enables reloading.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// How often to poll the manifest, in seconds.
    #[serde(default = "default_interval_seconds")]
    pub interval_seconds: u64,
    /// Random delay before the first poll, in seconds, to avoid all replicas
    /// hitting S3 at the same instant.
    #[serde(default = "default_startup_jitter_seconds")]
    pub startup_jitter_seconds: u64,
    /// Maximum size of the manifest object read into memory.
    #[serde(default = "default_max_manifest_bytes")]
    pub max_manifest_bytes: usize,
    /// Maximum size of a single WASM blob read into memory.
    #[serde(default = "default_max_module_bytes")]
    pub max_module_bytes: usize,
    /// Maximum number of rules accepted from a manifest.
    #[serde(default = "default_max_modules")]
    pub max_modules: usize,
    /// Where the manifest lives and how to authenticate to it.
    pub source: ReloadSourceConfiguration,
    /// How to verify the manifest. Use `type = "none"` only in local
    /// development or when an external system already guarantees integrity.
    pub signature: ManifestSignatureConfiguration,
}

/// Where the reload task gets its manifest from.
#[derive(Clone, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ReloadSourceConfiguration {
    /// Read the manifest and blobs from an S3 bucket.
    #[cfg(feature = "aws")]
    S3(S3SourceConfiguration),
    /// Read the manifest and blobs from the local filesystem.
    ///
    /// This is useful for local development, integration tests, and for keeping
    /// the existing sidecar model: the sidecar can verify and stage a manifest,
    /// while the runtime performs the in-memory reload.
    Local(LocalSourceConfiguration),
}

#[cfg(feature = "aws")]
#[derive(Clone, Deserialize)]
pub struct S3SourceConfiguration {
    /// Bucket containing the manifest and blobs.
    pub bucket: String,
    /// Key of the manifest, for example `plaid-rules/main/manifest.json`.
    pub manifest_key: String,
    /// Optional prefix prepended to each manifest `blob` value.
    ///
    /// This lets manifests use compact keys such as `blobs/<sha256>.wasm`
    /// while the actual objects live under a shared prefix. If omitted, the
    /// manifest `blob` value is used as the full S3 object key.
    #[serde(default)]
    pub blob_prefix: Option<String>,
    /// AWS authentication. Defaults to the IAM role assigned to the runtime.
    #[serde(default = "default_aws_authentication")]
    pub authentication: AwsAuthentication,
}

#[derive(Clone, Deserialize)]
pub struct LocalSourceConfiguration {
    /// Path to the manifest JSON file.
    pub manifest_path: PathBuf,
}

/// Manifest signature verification configuration.
#[derive(Clone, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ManifestSignatureConfiguration {
    /// Do not verify a manifest signature. Intended for local development.
    None,
    /// Verify the manifest's SHA-256 digest with AWS KMS.
    ///
    /// The KMS backend currently verifies `ECDSA_SHA_256` signatures. Use the
    /// pinned-key backend for P-384 or RSA KMS keys, or retrieve the KMS public
    /// key and configure it as a `public_key`.
    #[cfg(feature = "aws")]
    Kms {
        /// KMS key ID, ARN, or alias used to verify the manifest signature.
        key_id: String,
        /// Optional object key / path of the detached signature. Defaults to
        /// `<manifest location>.sig`.
        #[serde(default)]
        signature_uri: Option<String>,
        /// Optional distinct AWS authentication for KMS. If omitted, the S3
        /// source's authentication is used.
        #[serde(default)]
        authentication: Option<AwsAuthentication>,
    },
    /// Verify the manifest signature with a pinned public key.
    ///
    /// This is useful when the runtime should not call KMS at all, or when the
    /// key is provisioned out-of-band. The supported algorithms are ECDSA
    /// P-384 / SHA-384 and RSA PKCS#1 v1.5 or RSA-PSS with SHA-256/384/512.
    /// RSA keys must be 2048-4096 bits.
    PublicKey {
        /// Signature algorithm and hash used by the signer.
        algorithm: PublicKeyAlgorithm,
        /// PEM or base64/hex DER public key. ECDSA keys may also be supplied as
        /// a SEC1 point. KMS `get-public-key` output is accepted directly.
        public_key: String,
        /// Optional object key / path of the detached signature. Defaults to
        /// `<manifest location>.sig`.
        #[serde(default)]
        signature_uri: Option<String>,
    },
}

/// Signature algorithms supported by the pinned-public-key verifier.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PublicKeyAlgorithm {
    /// ECDSA over NIST P-384 with a SHA-384 digest.
    EcdsaP384Sha384,
    /// RSA PKCS#1 v1.5 with a SHA-256 digest.
    RsaPkcs1Sha256,
    /// RSA PKCS#1 v1.5 with a SHA-384 digest.
    RsaPkcs1Sha384,
    /// RSA PKCS#1 v1.5 with a SHA-512 digest.
    RsaPkcs1Sha512,
    /// RSA-PSS with a SHA-256 digest.
    RsaPssSha256,
    /// RSA-PSS with a SHA-384 digest.
    RsaPssSha384,
    /// RSA-PSS with a SHA-512 digest.
    RsaPssSha512,
}

impl PublicKeyAlgorithm {
    fn digest(self) -> HashAlgorithm {
        match self {
            Self::EcdsaP384Sha384 | Self::RsaPkcs1Sha384 | Self::RsaPssSha384 => {
                HashAlgorithm::Sha384
            }
            Self::RsaPkcs1Sha512 | Self::RsaPssSha512 => HashAlgorithm::Sha512,
            Self::RsaPkcs1Sha256 | Self::RsaPssSha256 => HashAlgorithm::Sha256,
        }
    }

    fn is_ecdsa(self) -> bool {
        matches!(self, Self::EcdsaP384Sha384)
    }

    fn is_pss(self) -> bool {
        matches!(
            self,
            Self::RsaPssSha256 | Self::RsaPssSha384 | Self::RsaPssSha512
        )
    }
}

impl ManifestSignatureConfiguration {
    /// Whether this configuration performs any verification at all.
    fn is_enabled(&self) -> bool {
        !matches!(self, Self::None)
    }

    /// Optional explicit detached-signature location.
    fn signature_uri(&self) -> Option<&str> {
        match self {
            Self::None => None,
            #[cfg(feature = "aws")]
            Self::Kms { signature_uri, .. } => signature_uri.as_deref(),
            Self::PublicKey { signature_uri, .. } => signature_uri.as_deref(),
        }
    }
}

/// Internal verifier abstraction.
///
/// The manifest format only needs to know "verify these bytes with this
/// detached signature". Keeping the actual backend behind this enum means new
/// algorithms or external verifiers can be added without changing the reload
/// loop or manifest fetching logic.
enum ManifestVerifier {
    None,
    #[cfg(feature = "aws")]
    Kms {
        client: aws_sdk_kms::Client,
        key_id: String,
    },
    PublicKey {
        verifier: PinnedPublicKeyVerifier,
    },
}

impl ManifestVerifier {
    async fn new(
        config: &ManifestSignatureConfiguration,
        source: &ReloadSourceConfiguration,
    ) -> Result<Self, HotReloadError> {
        #[cfg(not(feature = "aws"))]
        let _ = source;

        match config {
            ManifestSignatureConfiguration::None => Ok(Self::None),
            #[cfg(feature = "aws")]
            ManifestSignatureConfiguration::Kms {
                key_id,
                authentication,
                ..
            } => {
                let authentication = authentication
                    .as_ref()
                    .or(match source {
                        ReloadSourceConfiguration::S3(s3) => Some(&s3.authentication),
                        ReloadSourceConfiguration::Local(_) => None,
                    })
                    .ok_or_else(|| {
                        HotReloadError::Configuration(
                            "KMS signature verification requires an authentication configuration"
                                .to_string(),
                        )
                    })?;
                let sdk_config = get_aws_sdk_config(authentication).await;
                Ok(Self::Kms {
                    client: aws_sdk_kms::Client::new(&sdk_config),
                    key_id: key_id.clone(),
                })
            }
            ManifestSignatureConfiguration::PublicKey {
                algorithm,
                public_key,
                ..
            } => Ok(Self::PublicKey {
                verifier: PinnedPublicKeyVerifier::new(*algorithm, public_key)?,
            }),
        }
    }

    async fn verify(&self, manifest_bytes: &[u8], signature: &[u8]) -> Result<(), HotReloadError> {
        match self {
            Self::None => Ok(()),
            #[cfg(feature = "aws")]
            Self::Kms { client, key_id } => {
                verify_kms_signature(client, key_id, manifest_bytes, signature).await
            }
            Self::PublicKey { verifier } => verifier.verify(manifest_bytes, signature),
        }
    }
}

/// Hash functions available to pinned-key verification.
#[derive(Clone, Copy)]
enum HashAlgorithm {
    Sha256,
    Sha384,
    Sha512,
}

impl HashAlgorithm {
    fn digest(self, bytes: &[u8]) -> Vec<u8> {
        let algorithm = match self {
            Self::Sha256 => &ring::digest::SHA256,
            Self::Sha384 => &ring::digest::SHA384,
            Self::Sha512 => &ring::digest::SHA512,
        };
        ring::digest::digest(algorithm, bytes).as_ref().to_vec()
    }
}

/// A parsed pinned key and the scheme used to verify with it.
struct PinnedPublicKeyVerifier {
    algorithm: PublicKeyAlgorithm,
    key: PinnedPublicKey,
}

enum PinnedPublicKey {
    EcdsaP384(p384::ecdsa::VerifyingKey),
    Rsa(rsa::RsaPublicKey),
}

impl PinnedPublicKeyVerifier {
    fn new(algorithm: PublicKeyAlgorithm, public_key: &str) -> Result<Self, HotReloadError> {
        let key = if algorithm.is_ecdsa() {
            PinnedPublicKey::EcdsaP384(parse_p384_public_key(public_key)?)
        } else {
            PinnedPublicKey::Rsa(parse_rsa_public_key(public_key)?)
        };

        Ok(Self { algorithm, key })
    }

    fn verify(&self, manifest_bytes: &[u8], signature: &[u8]) -> Result<(), HotReloadError> {
        let hash = self.algorithm.digest();
        let candidates = digest_candidates(hash, manifest_bytes);

        match (&self.key, self.algorithm) {
            (PinnedPublicKey::EcdsaP384(key), _) => {
                verify_ecdsa_p384_signature(key, &candidates, signature)
            }
            (PinnedPublicKey::Rsa(key), algorithm) if algorithm.is_pss() => {
                verify_rsa_pss_signature(key, hash, &candidates, signature)
            }
            (PinnedPublicKey::Rsa(key), _) => {
                verify_rsa_pkcs1_signature(key, hash, &candidates, signature)
            }
        }
    }
}

/// Parsed rules manifest.
#[derive(Debug, Deserialize, Serialize)]
struct RulesManifest {
    /// Schema version. Only version 1 is currently understood.
    #[serde(default = "default_schema")]
    schema: u32,
    /// Identifier for this published rule set.
    generation: String,
    /// Rules included in this generation. Absence from this list means removal.
    modules: Vec<ManifestModule>,
}

/// A single rule entry in a manifest.
#[derive(Debug, Deserialize, Serialize)]
struct ManifestModule {
    /// Stable rule filename.
    name: String,
    /// Lowercase hexadecimal SHA-256 of the WASM bytes.
    sha256: String,
    /// Optional expected size in bytes.
    #[serde(default)]
    size: Option<u64>,
    /// Object key (S3) or relative path (local) of the WASM blob.
    blob: String,
    /// Optional detached SSH signatures for `[loading.module_signing]`.
    #[serde(default)]
    signatures: Vec<String>,
}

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

fn default_true() -> bool {
    true
}

fn default_interval_seconds() -> u64 {
    DEFAULT_INTERVAL_SECONDS
}

fn default_startup_jitter_seconds() -> u64 {
    DEFAULT_STARTUP_JITTER_SECONDS
}

fn default_max_manifest_bytes() -> usize {
    DEFAULT_MAX_MANIFEST_BYTES
}

fn default_max_module_bytes() -> usize {
    DEFAULT_MAX_MODULE_BYTES
}

fn default_max_modules() -> usize {
    DEFAULT_MAX_MODULES
}

fn default_schema() -> u32 {
    1
}

#[cfg(feature = "aws")]
fn default_aws_authentication() -> AwsAuthentication {
    AwsAuthentication::Iam {}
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

    validate_config(&config)?;

    let reloader = Reloader::new(config, loader_config, registry, storage, cache).await?;
    let handle = tokio::spawn(async move {
        reloader.run(cancellation_token).await;
    });

    Ok(Some(handle))
}

fn validate_config(config: &HotReloadConfiguration) -> Result<(), HotReloadError> {
    if config.interval_seconds == 0 {
        return Err(HotReloadError::Configuration(
            "`loading.hot_reload.interval_seconds` must be greater than zero".to_string(),
        ));
    }
    if config.max_manifest_bytes == 0 {
        return Err(HotReloadError::Configuration(
            "`loading.hot_reload.max_manifest_bytes` must be greater than zero".to_string(),
        ));
    }
    if config.max_module_bytes == 0 {
        return Err(HotReloadError::Configuration(
            "`loading.hot_reload.max_module_bytes` must be greater than zero".to_string(),
        ));
    }
    if config.max_modules == 0 {
        return Err(HotReloadError::Configuration(
            "`loading.hot_reload.max_modules` must be greater than zero".to_string(),
        ));
    }

    #[cfg(feature = "aws")]
    if let ManifestSignatureConfiguration::Kms { key_id, .. } = &config.signature {
        if key_id.trim().is_empty() {
            return Err(HotReloadError::Configuration(
                "`loading.hot_reload.signature.key_id` must not be empty".to_string(),
            ));
        }
    }

    match &config.source {
        #[cfg(feature = "aws")]
        ReloadSourceConfiguration::S3(source) => {
            if source.bucket.trim().is_empty() {
                return Err(HotReloadError::Configuration(
                    "`loading.hot_reload.source.bucket` must not be empty".to_string(),
                ));
            }
            if source.manifest_key.trim().is_empty() {
                return Err(HotReloadError::Configuration(
                    "`loading.hot_reload.source.manifest_key` must not be empty".to_string(),
                ));
            }
            validate_object_path(&source.manifest_key)?;
        }
        ReloadSourceConfiguration::Local(source) => {
            if source.manifest_path.as_os_str().is_empty() {
                return Err(HotReloadError::Configuration(
                    "`loading.hot_reload.source.manifest_path` must not be empty".to_string(),
                ));
            }
        }
    }

    Ok(())
}

/// Fetches manifest and blob bytes from either S3 or a local directory.
enum Fetcher {
    #[cfg(feature = "aws")]
    S3 {
        client: aws_sdk_s3::Client,
        bucket: String,
        manifest_key: String,
        blob_prefix: Option<String>,
    },
    Local {
        manifest_path: PathBuf,
    },
}

impl Fetcher {
    async fn new(config: &ReloadSourceConfiguration) -> Result<Self, HotReloadError> {
        match config {
            #[cfg(feature = "aws")]
            ReloadSourceConfiguration::S3(config) => {
                let sdk_config = get_aws_sdk_config(&config.authentication).await;
                Ok(Self::S3 {
                    client: aws_sdk_s3::Client::new(&sdk_config),
                    bucket: config.bucket.clone(),
                    manifest_key: config.manifest_key.clone(),
                    blob_prefix: config.blob_prefix.clone(),
                })
            }
            ReloadSourceConfiguration::Local(config) => Ok(Self::Local {
                manifest_path: config.manifest_path.clone(),
            }),
        }
    }

    async fn fetch_manifest(&self, max_bytes: usize) -> Result<Vec<u8>, HotReloadError> {
        match self {
            #[cfg(feature = "aws")]
            Self::S3 {
                client,
                bucket,
                manifest_key,
                ..
            } => fetch_s3_object(client, bucket, manifest_key, max_bytes).await,
            Self::Local { manifest_path } => {
                read_limited_file_async(manifest_path.clone(), max_bytes).await
            }
        }
    }

    async fn fetch_blob(&self, blob: &str, max_bytes: usize) -> Result<Vec<u8>, HotReloadError> {
        validate_object_path(blob)?;

        match self {
            #[cfg(feature = "aws")]
            Self::S3 {
                client,
                bucket,
                blob_prefix,
                ..
            } => {
                let key = match blob_prefix {
                    Some(prefix) if !prefix.is_empty() => {
                        format!(
                            "{}/{}",
                            prefix.trim_end_matches('/'),
                            blob.trim_start_matches('/')
                        )
                    }
                    _ => blob.to_string(),
                };
                validate_object_path(&key)?;
                fetch_s3_object(client, bucket, &key, max_bytes).await
            }
            Self::Local { manifest_path } => {
                let base = manifest_path.parent().ok_or_else(|| {
                    HotReloadError::Configuration("manifest has no parent directory".to_string())
                })?;
                let path = resolve_local_path(base, blob);
                read_limited_file_async(path, max_bytes).await
            }
        }
    }
}

fn resolve_local_path(base: &Path, value: impl AsRef<Path>) -> PathBuf {
    let value = value.as_ref();
    if value.is_absolute() {
        value.to_path_buf()
    } else {
        base.join(value)
    }
}

/// Read a file, refusing to allocate beyond `max_bytes`.
///
/// Blocking: only call this from a blocking thread, either through
/// [`read_limited_file_async`] or from inside `spawn_blocking`.
fn read_limited_file(path: &Path, max_bytes: usize) -> Result<Vec<u8>, HotReloadError> {
    let file = std::fs::File::open(path).map_err(|e| {
        HotReloadError::Download(format!("could not open [{}]: {e}", path.display()))
    })?;

    // Bound the read itself instead of pre-checking `metadata()`: a writer can
    // grow or replace the file between the stat and the read, and `fs::read`
    // would allocate the whole oversized object before any later check could
    // reject it.
    let mut bytes = Vec::new();
    file.take(max_bytes as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| {
            HotReloadError::Download(format!("could not read [{}]: {e}", path.display()))
        })?;

    if bytes.len() > max_bytes {
        return Err(HotReloadError::Download(format!(
            "object [{}] exceeds the limit of {max_bytes} bytes",
            path.display()
        )));
    }
    Ok(bytes)
}

/// Read a limited local file without blocking the async runtime.
///
/// A local blob can be up to `max_module_bytes`, and reading it synchronously
/// would occupy a runtime worker for the whole read, stalling webhook handling,
/// data generators, and the reload task's own cancellation branch. The size
/// limit is enforced inside the blocking closure.
async fn read_limited_file_async(
    path: PathBuf,
    max_bytes: usize,
) -> Result<Vec<u8>, HotReloadError> {
    tokio::task::spawn_blocking(move || read_limited_file(&path, max_bytes))
        .await
        .map_err(|e| HotReloadError::Internal(format!("local file read task failed: {e}")))?
}

#[cfg(feature = "aws")]
async fn fetch_s3_object(
    client: &aws_sdk_s3::Client,
    bucket: &str,
    key: &str,
    max_bytes: usize,
) -> Result<Vec<u8>, HotReloadError> {
    let response = client
        .get_object()
        .bucket(bucket)
        .key(key)
        .send()
        .await
        .map_err(|e| HotReloadError::Download(format!("s3://{bucket}/{key}: {e}")))?;

    if let Some(length) = response.content_length {
        if length as usize > max_bytes {
            return Err(HotReloadError::Download(format!(
                "s3://{bucket}/{key} is {length} bytes, exceeding limit {max_bytes}"
            )));
        }
    }

    // Stream the body with a running budget rather than `collect()`ing it.
    // `Content-Length` is only advisory, so `collect()` would allocate the
    // entire object before any post-hoc size check could reject it. This also
    // avoids the extra full copy that `collect()` followed by `to_vec()` costs.
    let mut body = response.body;
    let mut bytes = Vec::new();
    while let Some(chunk) = body
        .try_next()
        .await
        .map_err(|e| HotReloadError::Download(format!("s3://{bucket}/{key}: {e}")))?
    {
        if bytes.len() + chunk.len() > max_bytes {
            return Err(HotReloadError::Download(format!(
                "s3://{bucket}/{key} exceeds the limit of {max_bytes} bytes"
            )));
        }
        bytes.extend_from_slice(&chunk);
    }

    Ok(bytes)
}

/// The long-lived reload worker.
struct Reloader {
    config: HotReloadConfiguration,
    loader_config: Configuration,
    registry: Arc<ModuleRegistry>,
    storage: Arc<Storage>,
    cache: Option<Arc<Cache>>,
    fetcher: Fetcher,
    verifier: ManifestVerifier,
    byte_secrets: HashMap<String, HashMap<String, Vec<u8>>>,
}

impl Reloader {
    async fn new(
        config: HotReloadConfiguration,
        loader_config: Configuration,
        registry: Arc<ModuleRegistry>,
        storage: Arc<Storage>,
        cache: Option<Arc<Cache>>,
    ) -> Result<Self, HotReloadError> {
        let fetcher = Fetcher::new(&config.source).await?;
        let verifier = ManifestVerifier::new(&config.signature, &config.source).await?;
        let byte_secrets = read_and_configure_secrets(&loader_config.secrets);

        if !config.signature.is_enabled() {
            warn!(
                "Hot reload manifest signature verification is disabled. Only use this in local development."
            );
        }

        Ok(Self {
            config,
            loader_config,
            registry,
            storage,
            cache,
            fetcher,
            verifier,
            byte_secrets,
        })
    }

    async fn run(self, cancellation_token: CancellationToken) {
        if self.config.startup_jitter_seconds > 0 {
            // Sample a delay in `0..=startup_jitter_seconds` instead of sleeping
            // for the whole window. Replicas started by the same deployment would
            // otherwise sleep in lockstep and still hit S3 and the compiler at
            // the same instant, which is exactly what the jitter is meant to
            // avoid.
            let max_jitter = self.config.startup_jitter_seconds;
            let jitter = Duration::from_secs(rand::rng().random_range(0..=max_jitter));
            info!(
                "Hot reload task sleeping for {} seconds before its first poll",
                jitter.as_secs()
            );
            tokio::select! {
                _ = cancellation_token.cancelled() => return,
                _ = tokio::time::sleep(jitter) => {}
            }
        }

        let mut last_manifest_digest: Option<String> = None;
        let interval = Duration::from_secs(self.config.interval_seconds);

        loop {
            if cancellation_token.is_cancelled() {
                return;
            }

            // Race the poll against cancellation so SIGTERM does not have to wait
            // for every remaining download, storage lookup, and compilation in
            // this generation. `apply_manifest` installs a generation with one
            // synchronous swap at the end, so abandoning a poll part-way leaves
            // the previous snapshot intact.
            let poll = self.tick(&mut last_manifest_digest);
            tokio::select! {
                _ = cancellation_token.cancelled() => {
                    info!("Hot reload task cancelled during a poll; abandoning it");
                    return;
                }
                result = poll => match result {
                    Ok(true) => {}
                    Ok(false) => debug!("Hot reload poll completed with no new generation"),
                    Err(e) => error!("Hot reload poll failed: {e}"),
                },
            }

            tokio::select! {
                _ = cancellation_token.cancelled() => return,
                _ = tokio::time::sleep(interval) => {}
            }
        }
    }

    /// Perform one poll. Returns `true` when a new manifest was fully applied.
    async fn tick(
        &self,
        last_manifest_digest: &mut Option<String>,
    ) -> Result<bool, HotReloadError> {
        let manifest_bytes = self
            .fetcher
            .fetch_manifest(self.config.max_manifest_bytes)
            .await?;
        let manifest_digest = sha256_hex(&manifest_bytes);

        if last_manifest_digest.as_deref() == Some(manifest_digest.as_str()) {
            debug!("Hot reload manifest has not changed since the last successful poll");
            return Ok(false);
        }

        self.verify_manifest(&manifest_bytes).await?;

        let manifest: RulesManifest = serde_json::from_slice(&manifest_bytes)?;
        let desired = self.validate_manifest(&manifest)?;
        let outcome = self.apply_manifest(&manifest, desired).await?;

        if outcome.fully_applied {
            *last_manifest_digest = Some(manifest_digest);
            info!(
                "Applied hot reload generation [{}]: {} compiled, {} reused, {} removed, {} failed",
                manifest.generation,
                outcome.compiled,
                outcome.reused,
                outcome.removed,
                outcome.failed
            );
            Ok(true)
        } else {
            // A partial install still replaced the live snapshot, so the running
            // rule set no longer corresponds to `last_manifest_digest`. Clear it:
            // otherwise republishing the previously applied manifest would be
            // skipped as "unchanged" and that rollback would never be applied.
            *last_manifest_digest = None;
            warn!(
                "Hot reload generation [{}] was only partially applied: {} compiled, {} reused, {} removed, {} failed. Keeping last-known-good rules for failures",
                manifest.generation,
                outcome.compiled,
                outcome.reused,
                outcome.removed,
                outcome.failed
            );
            Ok(false)
        }
    }

    async fn verify_manifest(&self, manifest_bytes: &[u8]) -> Result<(), HotReloadError> {
        if !self.config.signature.is_enabled() {
            return Ok(());
        }

        let signature_uri = self.config.signature.signature_uri();

        let signature = match &self.fetcher {
            #[cfg(feature = "aws")]
            Fetcher::S3 {
                client,
                bucket,
                manifest_key,
                ..
            } => {
                let signature_key = signature_uri
                    .map(ToOwned::to_owned)
                    .unwrap_or_else(|| format!("{manifest_key}.sig"));
                validate_object_path(&signature_key)?;
                fetch_s3_object(
                    client,
                    bucket,
                    &signature_key,
                    self.config.max_manifest_bytes,
                )
                .await?
            }
            Fetcher::Local { manifest_path } => {
                let signature_path = match signature_uri {
                    Some(uri) => {
                        validate_object_path(uri)?;
                        let base = manifest_path.parent().ok_or_else(|| {
                            HotReloadError::Configuration(
                                "manifest has no parent directory".to_string(),
                            )
                        })?;
                        resolve_local_path(base, uri)
                    }
                    None => PathBuf::from(format!("{}.sig", manifest_path.display())),
                };
                read_limited_file_async(signature_path, self.config.max_manifest_bytes).await?
            }
        };

        self.verifier.verify(manifest_bytes, &signature).await
    }

    /// Validate the manifest and return the set of desired rule names.
    fn validate_manifest(
        &self,
        manifest: &RulesManifest,
    ) -> Result<HashSet<String>, HotReloadError> {
        if manifest.schema != 1 {
            return Err(HotReloadError::InvalidManifest(format!(
                "unsupported manifest schema {}; expected 1",
                manifest.schema
            )));
        }

        if manifest.generation.trim().is_empty() {
            return Err(HotReloadError::InvalidManifest(
                "manifest generation must not be empty".to_string(),
            ));
        }

        if manifest.modules.len() > self.config.max_modules {
            return Err(HotReloadError::InvalidManifest(format!(
                "manifest contains {} modules, exceeding limit {}",
                manifest.modules.len(),
                self.config.max_modules
            )));
        }

        if manifest.modules.is_empty() {
            warn!(
                "Hot reload manifest generation [{}] contains no modules; applying it will remove all rules",
                manifest.generation
            );
        }

        let mut names = HashSet::with_capacity(manifest.modules.len());
        for entry in &manifest.modules {
            validate_module_name(&entry.name)?;
            validate_object_path(&entry.blob)?;

            if !entry.sha256.len().eq(&64) || !entry.sha256.chars().all(|c| c.is_ascii_hexdigit()) {
                return Err(HotReloadError::InvalidManifest(format!(
                    "module [{}] has an invalid sha256",
                    entry.name
                )));
            }

            if let Some(size) = entry.size {
                if size as usize > self.config.max_module_bytes {
                    return Err(HotReloadError::InvalidManifest(format!(
                        "module [{}] declares size {}, exceeding limit {}",
                        entry.name, size, self.config.max_module_bytes
                    )));
                }
            }

            if !names.insert(entry.name.clone()) {
                return Err(HotReloadError::InvalidManifest(format!(
                    "duplicate module name [{}]",
                    entry.name
                )));
            }
        }

        Ok(names)
    }

    /// Build and install a new snapshot.
    async fn apply_manifest(
        &self,
        manifest: &RulesManifest,
        desired: HashSet<String>,
    ) -> Result<ApplyOutcome, HotReloadError> {
        let current = self.registry.snapshot();
        let mut next_modules: Vec<Arc<PlaidModule>> = Vec::with_capacity(manifest.modules.len());
        let mut compiled = 0usize;
        let mut reused = 0usize;
        let mut failed = 0usize;

        for entry in &manifest.modules {
            let old = current.get_module(&entry.name);

            if let Some(old) = &old {
                if old.digest.eq_ignore_ascii_case(&entry.sha256) {
                    debug!(
                        "Rule [{}] is unchanged (digest {})",
                        entry.name, entry.sha256
                    );
                    next_modules.push(old.clone());
                    reused += 1;
                    continue;
                }
            }

            match self.fetch_and_compile(entry, old.as_deref()).await {
                Ok(module) => {
                    info!(
                        "Hot reload compiled rule [{}] (digest {})",
                        module.name, module.digest
                    );
                    module.log_load_info();
                    next_modules.push(Arc::new(module));
                    compiled += 1;
                }
                Err(e) => {
                    failed += 1;
                    if let Some(old) = old {
                        error!(
                            "Failed to hot reload rule [{}]: {e}. Keeping the previously loaded version",
                            entry.name
                        );
                        next_modules.push(old);
                    } else {
                        error!(
                            "Failed to hot reload new rule [{}]: {e}. Rule will not be loaded",
                            entry.name
                        );
                    }
                }
            }
        }

        let current_modules = current.get_modules();
        let removed_names = current_modules
            .keys()
            .filter(|name| !desired.contains(*name))
            .cloned()
            .collect::<Vec<_>>();
        let removed = removed_names.len();
        if removed > 0 {
            info!("Hot reload removed rules: {removed_names:?}");
        }

        let snapshot = PlaidModules::from_arcs(next_modules);

        let module_count = snapshot.get_modules().len();
        self.registry.replace(snapshot);

        // Retire cache namespaces for removed rules. Without this the namespace
        // map grows for the lifetime of the process, and a rule that is removed
        // and later re-added would inherit the cached values of the generation
        // that was removed. In-flight invocations keep their own handle, so they
        // finish against the cache they started with.
        if let Some(cache) = &self.cache {
            for name in &removed_names {
                if let Err(e) = cache.retire_module(name).await {
                    warn!("Could not retire cache namespace for rule [{name}]: {e}");
                }
            }
        }

        info!(
            "Hot reload generation [{}] installed with {} rules",
            manifest.generation, module_count
        );

        Ok(ApplyOutcome {
            fully_applied: failed == 0,
            compiled,
            reused,
            removed,
            failed,
        })
    }

    /// Download, verify, compile, and prepare one rule for the new snapshot.
    async fn fetch_and_compile(
        &self,
        entry: &ManifestModule,
        old: Option<&PlaidModule>,
    ) -> Result<PlaidModule, HotReloadError> {
        let module_bytes = self
            .fetcher
            .fetch_blob(&entry.blob, self.config.max_module_bytes)
            .await?;

        if let Some(size) = entry.size {
            if size as usize != module_bytes.len() {
                return Err(HotReloadError::Verification(format!(
                    "module [{}] size mismatch: manifest says {size}, downloaded {}",
                    entry.name,
                    module_bytes.len()
                )));
            }
        }

        let actual_digest = sha256_hex(&module_bytes);
        if !actual_digest.eq_ignore_ascii_case(&entry.sha256) {
            return Err(HotReloadError::Verification(format!(
                "module [{}] digest mismatch: manifest says {}, downloaded {actual_digest}",
                entry.name, entry.sha256
            )));
        }

        if let Some(signing) = &self.loader_config.module_signing {
            super::signing::check_module_signature_material(
                signing,
                &entry.name,
                &module_bytes,
                &entry.signatures,
            )
            .map_err(|e| HotReloadError::Verification(e.to_string()))?;
        }

        let config = self.loader_config.clone();
        let filename = entry.name.clone();
        let logtype = module_log_type(&config, &filename);
        let test_mode = config.test_mode && !config.test_mode_exemptions.contains(&filename);

        // Wasmer compilation is CPU-bound. Keep it off the async runtime so the
        // reload task cannot stall webhook handling or data generators.
        let mut module = tokio::task::spawn_blocking(move || {
            PlaidModule::compile(
                &filename,
                &config.computation_amount,
                &config.memory_page_count,
                &config.storage_size,
                module_bytes,
                &logtype,
                test_mode,
                &config.compiler_backend,
            )
        })
        .await
        .map_err(|e| HotReloadError::Internal(format!("compilation task panicked: {e}")))?
        .map_err(|e: Errors| HotReloadError::Compile(e.to_string()))?;

        module.persistent_response = self
            .loader_config
            .persistent_response_size
            .get(&entry.name)
            .copied()
            .map(super::PersistentResponse::new);
        module.secrets = self.byte_secrets.get(&module.logtype).cloned();
        module.accessory_data =
            module_accessory_data(&self.loader_config, &module.name, &module.logtype);

        // Preserve the persistent response body across replacements. Losing it
        // would make GET endpoints that use `UsePersistentResponse` temporarily
        // return empty data during an otherwise transparent reload.
        if let (Some(new_pr), Some(old_pr)) = (
            module.persistent_response.as_mut(),
            old.and_then(|old| old.persistent_response.as_ref()),
        ) {
            new_pr.data = old_pr.data.clone();
        }

        // Pin the cache namespace to this generation. A replacement inherits the
        // namespace of the version it replaces so its cache survives the reload;
        // a rule that is added or re-added takes whatever the provider currently
        // maps to its name, which is a fresh namespace when the previous one was
        // retired.
        let inherited = old.and_then(|old| old.cache.get().cloned());
        let handle = inherited.or_else(|| {
            self.cache
                .as_ref()
                .and_then(|cache| cache.namespace(&entry.name, &module.logtype))
        });
        if let Some(handle) = handle {
            let _ = module.cache.set(handle);
        }

        // Storage accounting belongs to the namespace and is shared by every
        // live version of the rule, including versions that are still running
        // from before a reload, so a replacement never gets a second counter.
        let mut modules = populate_storage_sizes(vec![module], self.storage.clone(), false).await;
        modules.pop().ok_or_else(|| {
            HotReloadError::Storage(format!(
                "could not determine storage usage for rule [{}]",
                entry.name
            ))
        })
    }
}

struct ApplyOutcome {
    fully_applied: bool,
    compiled: usize,
    reused: usize,
    removed: usize,
    failed: usize,
}

/// Verify a manifest signature produced by `aws kms sign` over the SHA-256
/// digest of the manifest bytes.
#[cfg(feature = "aws")]
async fn verify_kms_signature(
    client: &aws_sdk_kms::Client,
    key_id: &str,
    manifest_bytes: &[u8],
    signature: &[u8],
) -> Result<(), HotReloadError> {
    // Different publishing scripts commonly pass the digest to `aws kms sign`
    // as raw bytes, base64, or hexadecimal. They are all representations of the
    // same SHA-256 digest, so accept whichever form was used rather than
    // requiring every rules repository to change its signing command.
    let candidates = digest_candidates(HashAlgorithm::Sha256, manifest_bytes);

    let mut last_error = String::from("KMS reported an invalid manifest signature");

    for candidate in candidates {
        match client
            .verify()
            .key_id(key_id)
            .message(aws_sdk_kms::primitives::Blob::new(candidate))
            .message_type(aws_sdk_kms::types::MessageType::Digest)
            .signing_algorithm(aws_sdk_kms::types::SigningAlgorithmSpec::EcdsaSha256)
            .signature(aws_sdk_kms::primitives::Blob::new(signature.to_vec()))
            .send()
            .await
        {
            Ok(result) if result.signature_valid => return Ok(()),
            Ok(_) => continue,
            Err(e) => last_error = format!("KMS verify call failed: {e}"),
        }
    }

    Err(HotReloadError::Verification(last_error))
}

/// Verify an ECDSA P-384 signature over one of the digest encodings.
fn verify_ecdsa_p384_signature(
    key: &p384::ecdsa::VerifyingKey,
    candidates: &[Vec<u8>],
    signature: &[u8],
) -> Result<(), HotReloadError> {
    use p384::ecdsa::{signature::hazmat::PrehashVerifier, Signature as EcdsaSignature};

    let signature = EcdsaSignature::from_der(signature)
        .or_else(|_| EcdsaSignature::from_slice(signature))
        .map_err(|e| {
            HotReloadError::Verification(format!(
                "pinned ECDSA P-384 signature is not valid DER or raw ECDSA: {e}"
            ))
        })?;

    for candidate in candidates {
        if key.verify_prehash(candidate, &signature).is_ok() {
            return Ok(());
        }
    }

    Err(HotReloadError::Verification(
        "pinned ECDSA P-384 key rejected the manifest signature".to_string(),
    ))
}

/// Verify an RSA PKCS#1 v1.5 signature over one of the digest encodings.
fn verify_rsa_pkcs1_signature(
    key: &rsa::RsaPublicKey,
    hash: HashAlgorithm,
    candidates: &[Vec<u8>],
    signature: &[u8],
) -> Result<(), HotReloadError> {
    use rsa::sha2::{Sha256, Sha384, Sha512};
    use rsa::Pkcs1v15Sign;

    for candidate in candidates {
        let result = match hash {
            HashAlgorithm::Sha256 => {
                key.verify(Pkcs1v15Sign::new::<Sha256>(), candidate, signature)
            }
            HashAlgorithm::Sha384 => {
                key.verify(Pkcs1v15Sign::new::<Sha384>(), candidate, signature)
            }
            HashAlgorithm::Sha512 => {
                key.verify(Pkcs1v15Sign::new::<Sha512>(), candidate, signature)
            }
        };

        if result.is_ok() {
            return Ok(());
        }
    }

    Err(HotReloadError::Verification(
        "pinned RSA key rejected the PKCS#1 manifest signature".to_string(),
    ))
}

/// Verify an RSA-PSS signature over one of the digest encodings.
fn verify_rsa_pss_signature(
    key: &rsa::RsaPublicKey,
    hash: HashAlgorithm,
    candidates: &[Vec<u8>],
    signature: &[u8],
) -> Result<(), HotReloadError> {
    use rsa::sha2::{Sha256, Sha384, Sha512};
    use rsa::Pss;

    for candidate in candidates {
        let result = match hash {
            HashAlgorithm::Sha256 => key.verify(Pss::new::<Sha256>(), candidate, signature),
            HashAlgorithm::Sha384 => key.verify(Pss::new::<Sha384>(), candidate, signature),
            HashAlgorithm::Sha512 => key.verify(Pss::new::<Sha512>(), candidate, signature),
        };

        if result.is_ok() {
            return Ok(());
        }
    }

    Err(HotReloadError::Verification(
        "pinned RSA key rejected the PSS manifest signature".to_string(),
    ))
}

/// Parse an ECDSA P-384 public key from PEM, base64 DER, or hex/base64 SEC1.
///
/// `aws kms get-public-key --query PublicKey --output text` returns the
/// base64-encoded DER SubjectPublicKeyInfo form, which is the easiest value to
/// paste into configuration. PEM is also accepted for parity with common key
/// tooling.
fn parse_p384_public_key(value: &str) -> Result<p384::ecdsa::VerifyingKey, HotReloadError> {
    use p384::ecdsa::VerifyingKey;
    use p384::pkcs8::DecodePublicKey;

    let trimmed = value.trim();
    if trimmed.contains("BEGIN PUBLIC KEY") {
        return VerifyingKey::from_public_key_pem(trimmed).map_err(|e| {
            HotReloadError::Configuration(format!("invalid ECDSA P-384 public key PEM: {e}"))
        });
    }

    for bytes in decode_key_candidates(trimmed)? {
        if let Ok(key) = VerifyingKey::from_public_key_der(&bytes) {
            return Ok(key);
        }
        if let Ok(key) = VerifyingKey::from_sec1_bytes(&bytes) {
            return Ok(key);
        }
    }

    Err(HotReloadError::Configuration(
        "pinned public key is not a valid ECDSA P-384 SubjectPublicKeyInfo or SEC1 point"
            .to_string(),
    ))
}

/// Parse an RSA public key from PEM, base64 DER, or hex DER.
///
/// Both SubjectPublicKeyInfo (the form returned by KMS) and PKCS#1
/// `RSAPublicKey` encodings are accepted. Keys smaller than 2048 bits are
/// rejected regardless of the configured algorithm.
fn parse_rsa_public_key(value: &str) -> Result<rsa::RsaPublicKey, HotReloadError> {
    use rsa::pkcs1::DecodeRsaPublicKey;
    use rsa::pkcs8::DecodePublicKey;
    use rsa::traits::PublicKeyParts;
    use rsa::RsaPublicKey;

    let trimmed = value.trim();
    let key = if trimmed.contains("BEGIN RSA PUBLIC KEY") {
        RsaPublicKey::from_pkcs1_pem(trimmed)
            .map_err(|e| HotReloadError::Configuration(format!("invalid RSA public key: {e}")))?
    } else if trimmed.contains("BEGIN PUBLIC KEY") {
        RsaPublicKey::from_public_key_pem(trimmed)
            .map_err(|e| HotReloadError::Configuration(format!("invalid RSA public key: {e}")))?
    } else {
        let mut parsed = None;
        for bytes in decode_key_candidates(trimmed)? {
            if let Ok(key) = RsaPublicKey::from_public_key_der(&bytes) {
                parsed = Some(key);
                break;
            }
            if let Ok(key) = RsaPublicKey::from_pkcs1_der(&bytes) {
                parsed = Some(key);
                break;
            }
        }
        parsed.ok_or_else(|| {
            HotReloadError::Configuration(
                "pinned public key is not a valid RSA SubjectPublicKeyInfo or PKCS#1 key"
                    .to_string(),
            )
        })?
    };

    if key.size() < 256 {
        return Err(HotReloadError::Configuration(format!(
            "RSA public key is {} bits; at least 2048 bits are required",
            key.size() * 8
        )));
    }

    Ok(key)
}

/// Decode a configured key from base64 or hex. Hex strings are also valid
/// base64, so both decoders are attempted and both results returned.
fn decode_key_candidates(value: &str) -> Result<Vec<Vec<u8>>, HotReloadError> {
    let compact: String = value.chars().filter(|c| !c.is_whitespace()).collect();
    let mut candidates = Vec::new();

    if let Ok(bytes) = base64::decode(&compact) {
        candidates.push(bytes);
    }
    if let Ok(bytes) = hex::decode(&compact) {
        candidates.push(bytes);
    }

    if candidates.is_empty() {
        Err(HotReloadError::Configuration(
            "pinned public key is neither PEM, base64 DER, nor hex DER/SEC1".to_string(),
        ))
    } else {
        Ok(candidates)
    }
}

/// The same digest in the encodings commonly used by signing scripts.
fn digest_candidates(hash: HashAlgorithm, manifest_bytes: &[u8]) -> [Vec<u8>; 3] {
    let digest = hash.digest(manifest_bytes);
    [
        digest.clone(),
        base64::encode(&digest).into_bytes(),
        hex::encode(&digest).into_bytes(),
    ]
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(ring::digest::digest(&ring::digest::SHA256, bytes))
}

/// Rule names become part of storage/cache namespaces and configuration
/// lookups, so they must remain simple basenames.
fn validate_module_name(name: &str) -> Result<(), HotReloadError> {
    if name.is_empty()
        || name.contains('/')
        || name.contains('\\')
        || name.contains('\0')
        || name == "."
        || name == ".."
        || !name.ends_with(".wasm")
    {
        return Err(HotReloadError::InvalidManifest(format!(
            "invalid module name [{name}]: expected a simple .wasm filename"
        )));
    }
    Ok(())
}

/// Reject absolute paths and parent traversal in manifest-controlled object
/// locations. Object keys may contain slashes, but they must stay below the
/// configured manifest/blob prefix.
fn validate_object_path(value: &str) -> Result<(), HotReloadError> {
    if value.is_empty() || value.contains('\0') || value.contains('\\') {
        return Err(HotReloadError::InvalidManifest(format!(
            "invalid object path [{value}]"
        )));
    }

    let path = Path::new(value);
    if path.is_absolute() {
        return Err(HotReloadError::InvalidManifest(format!(
            "absolute object paths are not allowed: [{value}]"
        )));
    }

    for component in path.components() {
        if matches!(component, Component::ParentDir | Component::RootDir) {
            return Err(HotReloadError::InvalidManifest(format!(
                "object path may not escape its base directory: [{value}]"
            )));
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid_manifest() -> RulesManifest {
        RulesManifest {
            schema: 1,
            generation: "test-generation".to_string(),
            modules: vec![ManifestModule {
                name: "test_rule.wasm".to_string(),
                sha256: "a".repeat(64),
                size: Some(123),
                blob: "blobs/aa.wasm".to_string(),
                signatures: Vec::new(),
            }],
        }
    }

    #[test]
    fn manifest_accepts_simple_names_and_relative_blobs() {
        validate_module_name("test_rule.wasm").unwrap();
        validate_object_path("blobs/aa.wasm").unwrap();
    }

    #[test]
    fn manifest_rejects_path_traversal() {
        assert!(validate_module_name("../test_rule.wasm").is_err());
        assert!(validate_object_path("../blobs/aa.wasm").is_err());
        assert!(validate_object_path("/blobs/aa.wasm").is_err());
    }

    #[test]
    fn manifest_requires_wasm_extension() {
        assert!(validate_module_name("test_rule").is_err());
    }

    #[test]
    fn limited_file_read_enforces_the_size_limit() {
        use std::io::Write;

        let path = std::env::temp_dir().join(format!(
            "plaid-hot-reload-limited-{}.bin",
            std::process::id()
        ));
        let mut file = std::fs::File::create(&path).unwrap();
        file.write_all(&[0u8; 32]).unwrap();
        drop(file);

        // The read itself is bounded, so an oversized file is rejected rather
        // than allocated in full first.
        assert!(read_limited_file(&path, 16).is_err());
        assert_eq!(read_limited_file(&path, 32).unwrap().len(), 32);
        assert_eq!(read_limited_file(&path, 64).unwrap().len(), 32);

        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn manifest_serializes_expected_shape() {
        let manifest = valid_manifest();
        let json = serde_json::to_string(&manifest).unwrap();
        assert!(json.contains("\"schema\":1"));
        assert!(json.contains("\"test_rule.wasm\""));
    }

    #[test]
    fn parses_local_reload_configuration() {
        let config: HotReloadConfiguration = toml::from_str(
            r#"
            interval_seconds = 60
            startup_jitter_seconds = 0

            [source]
            type = "local"
            manifest_path = "/tmp/plaid-rules/manifest.json"

            [signature]
            type = "none"
            "#,
        )
        .unwrap();

        assert_eq!(config.interval_seconds, 60);
        assert_eq!(config.startup_jitter_seconds, 0);
        assert!(matches!(config.source, ReloadSourceConfiguration::Local(_)));
        assert!(matches!(
            config.signature,
            ManifestSignatureConfiguration::None
        ));
    }

    #[test]
    fn parses_pinned_public_key_configuration() {
        let config: HotReloadConfiguration = toml::from_str(
            r#"
            [source]
            type = "local"
            manifest_path = "/tmp/plaid-rules/manifest.json"

            [signature]
            type = "public_key"
            algorithm = "ecdsa_p384_sha384"
            public_key = "not-validated-until-startup"
            signature_uri = "manifest.json.sig"
            "#,
        )
        .unwrap();

        assert!(matches!(
            config.signature,
            ManifestSignatureConfiguration::PublicKey {
                algorithm: PublicKeyAlgorithm::EcdsaP384Sha384,
                ..
            }
        ));
    }

    #[test]
    fn p384_verification_accepts_der_signature_over_digest() {
        use p384::ecdsa::signature::hazmat::PrehashSigner;
        use p384::ecdsa::SigningKey;
        use p384::pkcs8::EncodePublicKey;

        let secret = p384::SecretKey::from_slice(&[7u8; 48]).unwrap();
        let signing_key = SigningKey::from(secret);
        let public_key = signing_key.verifying_key().to_public_key_der().unwrap();
        let public_key_b64 = base64::encode(public_key.as_bytes());

        let verifier =
            PinnedPublicKeyVerifier::new(PublicKeyAlgorithm::EcdsaP384Sha384, &public_key_b64)
                .unwrap();
        let manifest = b"manifest bytes signed by a pinned key";
        let digest = ring::digest::digest(&ring::digest::SHA384, manifest);
        let signature: p384::ecdsa::Signature = signing_key.sign_prehash(digest.as_ref()).unwrap();
        let signature_der = signature.to_der();

        verifier.verify(manifest, signature_der.as_bytes()).unwrap();
        assert!(verifier
            .verify(b"different bytes", signature_der.as_bytes())
            .is_err());
    }

    #[test]
    fn rsa_pkcs1_and_pss_verification_accept_der_signatures() {
        use rsa::pkcs8::EncodePublicKey;
        use rsa::rand_core::OsRng;
        use rsa::sha2::{Digest, Sha256};
        use rsa::{Pkcs1v15Sign, Pss, RsaPrivateKey, RsaPublicKey};

        let mut rng = OsRng;
        let private_key = RsaPrivateKey::new(&mut rng, 2048).unwrap();
        let public_key = RsaPublicKey::from(&private_key);
        let public_key_der = public_key.to_public_key_der().unwrap();
        let public_key_b64 = base64::encode(public_key_der.as_bytes());
        let manifest = b"manifest bytes signed by an RSA key";
        let digest = Sha256::digest(manifest);

        let pkcs1_verifier =
            PinnedPublicKeyVerifier::new(PublicKeyAlgorithm::RsaPkcs1Sha256, &public_key_b64)
                .unwrap();
        let pkcs1_signature = private_key
            .sign(Pkcs1v15Sign::new::<Sha256>(), &digest)
            .unwrap();
        pkcs1_verifier.verify(manifest, &pkcs1_signature).unwrap();
        assert!(pkcs1_verifier
            .verify(b"different bytes", &pkcs1_signature)
            .is_err());

        let pss_verifier =
            PinnedPublicKeyVerifier::new(PublicKeyAlgorithm::RsaPssSha256, &public_key_b64)
                .unwrap();
        let pss_signature = private_key
            .sign_with_rng(&mut rng, Pss::new::<Sha256>(), &digest)
            .unwrap();
        pss_verifier.verify(manifest, &pss_signature).unwrap();
        assert!(pss_verifier
            .verify(b"different bytes", &pss_signature)
            .is_err());
    }

    #[cfg(feature = "aws")]
    #[test]
    fn parses_s3_reload_configuration_with_defaults() {
        let config: HotReloadConfiguration = toml::from_str(
            r#"
            [source]
            type = "s3"
            bucket = "example-bucket"
            manifest_key = "plaid-rules/main/manifest.json"
            blob_prefix = "plaid-rules"

            [source.authentication]

            [signature]
            type = "kms"
            key_id = "example-key"
            "#,
        )
        .unwrap();

        assert_eq!(config.interval_seconds, DEFAULT_INTERVAL_SECONDS);
        match &config.source {
            ReloadSourceConfiguration::S3(source) => {
                assert_eq!(source.blob_prefix.as_deref(), Some("plaid-rules"));
            }
            ReloadSourceConfiguration::Local(_) => panic!("expected S3 source"),
        }
        assert!(matches!(
            config.signature,
            ManifestSignatureConfiguration::Kms { .. }
        ));
    }
}
