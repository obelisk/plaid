use std::io::Read;
use std::path::{Path, PathBuf};

use super::config::ReloadSourceConfiguration;
use super::manifest::validate_object_path;
use super::HotReloadError;

#[cfg(feature = "aws")]
use crate::get_aws_sdk_config;

/// Fetches manifest and blob bytes from either S3 or a local directory.
pub(super) enum Fetcher {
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
    pub(super) async fn new(config: &ReloadSourceConfiguration) -> Result<Self, HotReloadError> {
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

    pub(super) async fn fetch_manifest(&self, max_bytes: usize) -> Result<Vec<u8>, HotReloadError> {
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

    pub(super) async fn fetch_blob(
        &self,
        blob: &str,
        max_bytes: usize,
    ) -> Result<Vec<u8>, HotReloadError> {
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
                let path = resolve_confined_local_path(base, blob)?;
                read_limited_file_async(path, max_bytes).await
            }
        }
    }

    /// Fetch the detached manifest signature.
    ///
    /// Explicit signature locations come from configuration and are validated
    /// like any other object path; the default is `<manifest>.sig` next to the
    /// manifest (local) or `<manifest_key>.sig` in the same bucket (S3).
    pub(super) async fn fetch_signature(
        &self,
        signature_uri: Option<&str>,
        max_bytes: usize,
    ) -> Result<Vec<u8>, HotReloadError> {
        match self {
            #[cfg(feature = "aws")]
            Self::S3 {
                client,
                bucket,
                manifest_key,
                ..
            } => {
                let signature_key = signature_uri
                    .map(ToOwned::to_owned)
                    .unwrap_or_else(|| format!("{manifest_key}.sig"));
                validate_object_path(&signature_key)?;
                fetch_s3_object(client, bucket, &signature_key, max_bytes).await
            }
            Self::Local { manifest_path } => {
                let signature_path = match signature_uri {
                    Some(uri) => {
                        validate_object_path(uri)?;
                        let base = manifest_path.parent().ok_or_else(|| {
                            HotReloadError::Configuration(
                                "manifest has no parent directory".to_string(),
                            )
                        })?;
                        resolve_confined_local_path(base, uri)?
                    }
                    None => PathBuf::from(format!("{}.sig", manifest_path.display())),
                };
                read_limited_file_async(signature_path, max_bytes).await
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

/// Resolve a manifest-relative object path inside the manifest's directory,
/// refusing paths that leave the directory through symlinks.
///
/// [`validate_object_path`] already rejects absolute paths and parent
/// traversal, but a symlinked directory or file can still point outside the
/// manifest directory and `File::open` would follow it, defeating the promised
/// confinement of blob reads. Canonicalising both the manifest directory and
/// the joined path, and requiring the latter to stay under the former, closes
/// that escape. Symlinks that resolve inside the manifest directory keep
/// working.
///
/// Only path resolution happens here; the bytes themselves are read by
/// [`read_limited_file_async`] on a blocking thread.
fn resolve_confined_local_path(base: &Path, value: &str) -> Result<PathBuf, HotReloadError> {
    let path = resolve_local_path(base, value);

    let canonical_base = std::fs::canonicalize(base).map_err(|e| {
        HotReloadError::Download(format!(
            "could not resolve the manifest directory [{}]: {e}",
            base.display()
        ))
    })?;
    let canonical_path = std::fs::canonicalize(&path).map_err(|e| {
        HotReloadError::Download(format!(
            "could not resolve object path [{}]: {e}",
            path.display()
        ))
    })?;

    if !canonical_path.starts_with(&canonical_base) {
        return Err(HotReloadError::InvalidManifest(format!(
            "object path [{value}] escapes the manifest directory"
        )));
    }

    Ok(canonical_path)
}

/// Read a file, refusing to allocate beyond `max_bytes`.
///
/// Blocking: only call this from a blocking thread, either through
/// [`read_limited_file_async`] or from inside `spawn_blocking`.
pub(super) fn read_limited_file(path: &Path, max_bytes: usize) -> Result<Vec<u8>, HotReloadError> {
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

#[cfg(test)]
mod tests {
    use super::*;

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

    #[cfg(unix)]
    #[tokio::test]
    async fn local_blob_reads_cannot_escape_the_manifest_directory_through_symlinks() {
        use std::io::Write;

        let dir =
            std::env::temp_dir().join(format!("plaid-hot-reload-symlink-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let outside = std::env::temp_dir().join(format!(
            "plaid-hot-reload-outside-{}.bin",
            std::process::id()
        ));
        let mut file = std::fs::File::create(&outside).unwrap();
        file.write_all(&[0u8; 8]).unwrap();
        drop(file);

        let manifest_path = dir.join("manifest.json");
        std::fs::write(&manifest_path, b"{}").unwrap();

        // A regular blob inside the manifest directory reads fine.
        std::fs::write(dir.join("inside.wasm"), [0u8; 8]).unwrap();

        // A symlink to a file outside the manifest directory must be refused,
        // even though the path itself is a plain relative path.
        std::os::unix::fs::symlink(&outside, dir.join("escape.wasm")).unwrap();

        // A symlink that stays inside the manifest directory keeps working.
        std::os::unix::fs::symlink("inside.wasm", dir.join("alias.wasm")).unwrap();

        let fetcher = Fetcher::Local {
            manifest_path: manifest_path.clone(),
        };

        assert_eq!(
            fetcher.fetch_blob("inside.wasm", 64).await.unwrap().len(),
            8
        );
        assert_eq!(fetcher.fetch_blob("alias.wasm", 64).await.unwrap().len(), 8);
        assert!(matches!(
            fetcher.fetch_blob("escape.wasm", 64).await,
            Err(HotReloadError::InvalidManifest(_))
        ));

        std::fs::remove_file(&outside).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
