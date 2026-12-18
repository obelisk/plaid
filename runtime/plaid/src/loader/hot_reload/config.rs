use serde::Deserialize;
use std::path::PathBuf;

use super::HotReloadError;

#[cfg(feature = "aws")]
use super::manifest::validate_object_path;
#[cfg(feature = "aws")]
use crate::AwsAuthentication;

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
    pub(super) fn digest(self) -> HashAlgorithm {
        match self {
            Self::EcdsaP384Sha384 | Self::RsaPkcs1Sha384 | Self::RsaPssSha384 => {
                HashAlgorithm::Sha384
            }
            Self::RsaPkcs1Sha512 | Self::RsaPssSha512 => HashAlgorithm::Sha512,
            Self::RsaPkcs1Sha256 | Self::RsaPssSha256 => HashAlgorithm::Sha256,
        }
    }

    pub(super) fn is_ecdsa(self) -> bool {
        matches!(self, Self::EcdsaP384Sha384)
    }

    pub(super) fn is_pss(self) -> bool {
        matches!(
            self,
            Self::RsaPssSha256 | Self::RsaPssSha384 | Self::RsaPssSha512
        )
    }
}

/// Hash functions available to pinned-key verification.
#[derive(Clone, Copy)]
pub(super) enum HashAlgorithm {
    Sha256,
    Sha384,
    Sha512,
}

impl HashAlgorithm {
    pub(super) fn digest(self, bytes: &[u8]) -> Vec<u8> {
        let algorithm = match self {
            Self::Sha256 => &ring::digest::SHA256,
            Self::Sha384 => &ring::digest::SHA384,
            Self::Sha512 => &ring::digest::SHA512,
        };
        ring::digest::digest(algorithm, bytes).as_ref().to_vec()
    }
}

impl ManifestSignatureConfiguration {
    /// Whether this configuration performs any verification at all.
    pub(super) fn is_enabled(&self) -> bool {
        !matches!(self, Self::None)
    }

    /// Optional explicit detached-signature location.
    pub(super) fn signature_uri(&self) -> Option<&str> {
        match self {
            Self::None => None,
            #[cfg(feature = "aws")]
            Self::Kms { signature_uri, .. } => signature_uri.as_deref(),
            Self::PublicKey { signature_uri, .. } => signature_uri.as_deref(),
        }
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

#[cfg(feature = "aws")]
fn default_aws_authentication() -> AwsAuthentication {
    AwsAuthentication::Iam {}
}

pub(super) fn validate_config(config: &HotReloadConfiguration) -> Result<(), HotReloadError> {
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

#[cfg(test)]
mod tests {
    use super::*;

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
