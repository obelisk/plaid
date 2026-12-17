use serde::{Deserialize, Serialize};
use std::path::{Component, Path};

use super::HotReloadError;

fn default_schema() -> u32 {
    1
}

/// Parsed rules manifest.
#[derive(Debug, Deserialize, Serialize)]
pub(super) struct RulesManifest {
    /// Schema version. Only version 1 is currently understood.
    #[serde(default = "default_schema")]
    pub(super) schema: u32,
    /// Identifier for this published rule set.
    pub(super) generation: String,
    /// Rules included in this generation. Absence from this list means removal.
    pub(super) modules: Vec<ManifestModule>,
}

/// A single rule entry in a manifest.
#[derive(Debug, Deserialize, Serialize)]
pub(super) struct ManifestModule {
    /// Stable rule filename.
    pub(super) name: String,
    /// Lowercase hexadecimal SHA-256 of the WASM bytes.
    pub(super) sha256: String,
    /// Optional expected size in bytes.
    #[serde(default)]
    pub(super) size: Option<u64>,
    /// Object key (S3) or relative path (local) of the WASM blob.
    pub(super) blob: String,
    /// Optional detached SSH signatures for `[loading.module_signing]`.
    #[serde(default)]
    pub(super) signatures: Vec<String>,
}

/// Rule names become part of storage/cache namespaces and configuration
/// lookups, so they must remain simple basenames.
pub(super) fn validate_module_name(name: &str) -> Result<(), HotReloadError> {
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
pub(super) fn validate_object_path(value: &str) -> Result<(), HotReloadError> {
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
    fn manifest_serializes_expected_shape() {
        let manifest = valid_manifest();
        let json = serde_json::to_string(&manifest).unwrap();
        assert!(json.contains("\"schema\":1"));
        assert!(json.contains("\"test_rule.wasm\""));
    }
}
