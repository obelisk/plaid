use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use rand::Rng;
use tokio_util::sync::CancellationToken;

use crate::cache::Cache;
use crate::loader::{
    module_accessory_data, module_log_type, populate_storage_sizes, read_and_configure_secrets,
    Configuration, Errors, ModuleRegistry, PersistentResponse, PlaidModule, PlaidModules,
};
use crate::storage::Storage;

use super::config::HotReloadConfiguration;
use super::fetcher::Fetcher;
use super::manifest::{validate_module_name, validate_object_path, ManifestModule, RulesManifest};
use super::verify::ManifestVerifier;
use super::{sha256_hex, HotReloadError};

/// The long-lived reload worker.
pub(super) struct Reloader {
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
    pub(super) async fn new(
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

    pub(super) async fn run(self, cancellation_token: CancellationToken) {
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

        let signature = self
            .fetcher
            .fetch_signature(
                self.config.signature.signature_uri(),
                self.config.max_manifest_bytes,
            )
            .await?;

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
            crate::loader::signing::check_module_signature_material(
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
            .map(PersistentResponse::new);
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

        // Storage accounting belongs to the namespace and is shared by every
        // live version of the rule, including versions that are still running
        // from before a reload, so a replacement never gets a second counter.
        //
        // This deliberately runs before the cache namespace is provisioned: a
        // rule whose storage preparation fails is dropped here and never enters
        // the registry, so nothing would ever retire a namespace created for
        // it. Provisioning only after this point keeps failed additions from
        // leaving orphaned namespaces behind.
        let mut modules = populate_storage_sizes(vec![module], self.storage.clone(), false).await;
        let module = modules.pop().ok_or_else(|| {
            HotReloadError::Storage(format!(
                "could not determine storage usage for rule [{}]",
                entry.name
            ))
        })?;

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

        Ok(module)
    }
}

struct ApplyOutcome {
    fully_applied: bool,
    compiled: usize,
    reused: usize,
    removed: usize,
    failed: usize,
}
