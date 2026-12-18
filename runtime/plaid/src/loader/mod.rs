mod errors;
mod hot_reload;
mod limits;
mod signing;
mod utils;

use errors::Errors;
use limits::LimitingTunables;
use rayon::prelude::{IntoParallelRefIterator, ParallelIterator};
use serde::{de, Deserialize, Serialize};
use signing::check_module_signatures;
use sshcerts::PublicKey;
use std::collections::HashMap;
use std::fmt::{Display, Formatter};
use std::fs::{self};
use std::net::SocketAddr;
use std::sync::{Arc, OnceLock, RwLock};

use futures_util::stream::{self, StreamExt};

#[cfg(feature = "aws")]
pub use hot_reload::S3SourceConfiguration;
pub use hot_reload::{
    start_hot_reload, HotReloadConfiguration, HotReloadError, LocalSourceConfiguration,
    ManifestSignatureConfiguration, PublicKeyAlgorithm, ReloadSourceConfiguration,
};
pub use utils::cost_function;
use utils::{
    get_module_computation_limit, get_module_page_count, get_module_persistent_storage_limit,
    read_and_configure_secrets, read_and_parse_modules,
};
use wasmer::sys::{NativeEngineExt, Target};

use wasmer::sys::CompilerConfig;

#[cfg(feature = "llvm")]
use wasmer::sys::LLVM;

#[cfg(feature = "cranelift")]
use wasmer::sys::Cranelift;

use wasmer::{sys::BaseTunables, Engine, ExternType, Module, Pages, Type};
use wasmer_middlewares::Metering;

use crate::cache::{Cache, CacheHandle};
use crate::functions::is_known_api_function;
use crate::storage::Storage;

/// Limit imposed on some resource
#[derive(Deserialize, Clone)]
pub struct LimitedAmount {
    /// The limit's default value
    pub default: u64,
    /// Override values based on log type
    #[serde(default)]
    pub log_type: HashMap<String, u64>,
    /// Override values based on module names
    #[serde(default)]
    pub module_overrides: HashMap<String, u64>,
}

/// Represents the value of a limit imposed on some resource.
/// This can be a finite value (u64, with 0 a valid value) or
/// it can be unlimited. These are the TOML encodings for the
/// two cases:
/// * "Unlimited"
/// * { Limited = value }
///
/// E.g.,
/// ```toml
/// [loading.storage_size]
/// default = "Unlimited"
/// [loading.storage_size.log_type]
/// [loading.storage_size.module_overrides]
/// "test_db.wasm" = { Limited = 50 }
/// ```
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum LimitValue {
    Unlimited,
    Limited(u64),
}

impl Display for LimitValue {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            LimitValue::Unlimited => write!(f, "Unlimited"),
            LimitValue::Limited(v) => {
                let disp = format!("Limited({v})");
                f.write_str(&disp)
            }
        }
    }
}

/// Limit imposed on some resource which also supports Unlimited
#[derive(Clone, Deserialize)]
pub struct LimitableAmount {
    /// The limit's default value
    default: LimitValue,
    /// Override values based on log type
    #[serde(default)]
    log_type: HashMap<String, LimitValue>,
    /// Override values based on module names
    #[serde(default)]
    module_overrides: HashMap<String, LimitValue>,
}

/// The compiler backend to use for the modules
#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CompilerBackend {
    /// Use the Cranelift compiler backend
    #[cfg(feature = "cranelift")]
    Cranelift,
    /// Use the LLVM compiler backend
    #[cfg(feature = "llvm")]
    LLVM,
}

/// Configuration for loading Plaid modules
#[derive(Clone, Deserialize)]
pub struct Configuration {
    /// Where to load modules from
    pub module_dir: String,
    /// What the log type of a module should be if it's not the first part of the filename
    #[serde(default)]
    pub log_type_overrides: HashMap<String, String>,
    /// How much computation a module is allowed to do
    #[serde(deserialize_with = "deserialize_limited_amount")]
    pub computation_amount: LimitedAmount,
    /// How much memory a module is allowed to use
    #[serde(deserialize_with = "deserialize_limited_amount")]
    pub memory_page_count: LimitedAmount,
    /// How many bytes a module is allowed to store in persistent storage
    pub storage_size: LimitableAmount,
    /// The secrets that are available to modules. No actual secrets should be included in this map.
    /// Instead, the values here should be names of secrets whose values are present in
    /// the secrets file. This makes it possible for to check in your Plaid config without exposing secrets.
    /// The mapping is `{log_type -> {secret_name -> secret_value}}`.
    #[serde(default)]
    pub secrets: HashMap<String, HashMap<String, String>>,
    /// Accessory data which is available to all rules (unless overridden by the dedicated override config).
    /// The mapping is `{key -> value}``
    pub universal_accessory_data: Option<HashMap<String, String>>,
    /// Per-log-type accessory data that is added to universal accessory data for the given log type. In case
    /// of a name clash, this takes precedence.
    /// The mapping is `{log_type -> {key -> value}}`
    #[serde(default)]
    pub accessory_data_log_type_overrides: HashMap<String, HashMap<String, String>>,
    /// Per-rule accessory data that is added to universal accessory data and per-log-type accessory data. In
    /// case of a name clash, this takes precedence over everything else.
    /// The mapping is `{rule_file_name -> {key -> value}}`
    #[serde(default)]
    pub accessory_data_file_overrides: HashMap<String, HashMap<String, String>>,
    /// See persistent_response_size in PlaidModule for an explanation on how to use this
    #[serde(default)]
    pub persistent_response_size: HashMap<String, usize>,
    /// Modules will be loaded in test_mode meaning they will not be able to make any API calls that
    /// cause side effects. This does not include:
    /// * Storage
    /// * Cache
    /// * Persistent Response
    /// * Some MNRs: Each MNR must decorate themselves as being available in test mode for them to be available.
    /// What an API does in this mode is up to the API implementation and the relevant API module
    /// should be consulted.
    #[serde(default)]
    pub test_mode: bool,
    /// List of modules that should be exempt from being tested. This will allow all APIs to be called,
    /// even if they have side effects.
    #[serde(default)]
    pub test_mode_exemptions: Vec<String>,
    /// Configuration for module signing. If defined, we require that ALL
    /// module are signed by a set of authorized signers
    pub module_signing: Option<ModuleSigningConfiguration>,
    /// The compiler backend to use for the modules.
    pub compiler_backend: CompilerBackend,
    /// If this value is set, Plaid will serve readiness and liveness endpoints on this address.
    pub probe_listen_address: Option<SocketAddr>,
    /// If this value is set, Plaid will panic if a module fails to load
    ///
    /// Defaults to `true` if not provided.
    #[serde(default = "default_panic_on_load_failure")]
    pub panic_on_module_load_failure: bool,
    /// Optional hot-reload configuration. When omitted, Plaid only loads the
    /// modules present in `module_dir` at boot and never replaces them.
    ///
    /// This is intentionally optional so existing deployments keep their
    /// current behaviour without any configuration changes.
    #[serde(default)]
    pub hot_reload: Option<HotReloadConfiguration>,
}

fn default_panic_on_load_failure() -> bool {
    true
}

/// Deserializer for a LimitedAmount where none of the provided values can be 0.
fn deserialize_limited_amount<'de, D>(deserializer: D) -> Result<LimitedAmount, D::Error>
where
    D: de::Deserializer<'de>,
{
    let raw = LimitedAmount::deserialize(deserializer)?;

    // Validate: no zeros allowed anywhere
    if raw.default == 0 {
        return Err(de::Error::custom("`default` cannot be zero"));
    }

    if let Some((k, _)) = raw.log_type.iter().find(|(_, &v)| v == 0) {
        return Err(de::Error::custom(format!("`log_type.{k}` cannot be zero")));
    }

    if let Some((k, _)) = raw.module_overrides.iter().find(|(_, &v)| v == 0) {
        return Err(de::Error::custom(format!(
            "`module_overrides.{k}` cannot be zero"
        )));
    }

    Ok(LimitedAmount {
        default: raw.default,
        log_type: raw.log_type,
        module_overrides: raw.module_overrides,
    })
}

/// This structure defines the parameters required to validate signatures for modules.
#[derive(Clone, Deserialize)]
pub struct ModuleSigningConfiguration {
    /// A list of authorized signer key fingerprints.
    ///
    /// This list should contain the fingerprints of the keys belonging to the authorized signers,
    /// typically the administrators responsible for managing the Plaid instance.
    #[serde(deserialize_with = "pubkey_deserializer")]
    pub authorized_signers: Vec<PublicKey>,
    /// Where to load signatures from. Defaults to `../module_signatures` if no
    /// value is provided
    #[serde(default = "default_sig_dir")]
    pub signatures_dir: String,
    /// The namespace of the signature. Defaults to `PlaidRule` if no value is provided
    #[serde(default = "default_sig_namespace")]
    pub signature_namespace: String,
    /// The number of valid signatures required on each module
    pub signatures_required: usize,
    /// If this value is set, Plaid will panic if a module signature is invalid
    ///
    /// Defaults to `true` if not provided.
    #[serde(default = "default_panic_on_invalid_signature")]
    pub panic_on_invalid_signature: bool,
}

fn default_panic_on_invalid_signature() -> bool {
    true
}

/// Deserializer for a public key
fn pubkey_deserializer<'de, D>(deserializer: D) -> Result<Vec<PublicKey>, D::Error>
where
    D: de::Deserializer<'de>,
{
    let raw = Vec::<String>::deserialize(deserializer)?;
    let pubkeys = raw
        .iter()
        .filter_map(|key| {
            PublicKey::from_string(key)
                .inspect_err(|e| {
                    error!("Invalid public key provided: {key} - skipping. Error: {e}");
                })
                .ok()
        })
        .collect::<Vec<_>>();

    info!("Loaded {} authorized signers", pubkeys.len());
    for signer in &pubkeys {
        info!("\tFingerprint: {}", signer.fingerprint())
    }

    Ok(pubkeys)
}

/// The default directory to look for module signatures in if none is provided
fn default_sig_dir() -> String {
    "../module_signatures".to_string()
}

/// The default signature namespace if none is provided
fn default_sig_namespace() -> String {
    "PlaidRule".to_string()
}

/// The persistent response allowed for the module. This is used for
/// modules to store data that was generated from their last invocation which can be
/// accessed by the next invocation or by GET requests configured to use it as a
/// response. The max size here only determines how much data can be stored, it does
/// not affect how much data can be returned by GET requests configured to use a module
/// as a data generator for a response.
pub struct PersistentResponse {
    pub max_size: usize,
    pub data: Arc<RwLock<Option<String>>>,
}

impl PersistentResponse {
    pub fn new(max_size: usize) -> Self {
        Self {
            max_size,
            data: Arc::new(RwLock::new(None)),
        }
    }

    pub fn get_data(&self) -> Result<Option<String>, ()> {
        match self.data.read() {
            Ok(data) => Ok(data.clone()),
            Err(e) => {
                error!(
                    "Critical error getting a read lock on persistent response: {:?}",
                    e
                );
                Err(())
            }
        }
    }
}

/// Defines a loaded Plaid module that can be run on incoming messages or to handle
/// GET requests.
pub struct PlaidModule {
    /// The name of the module
    pub name: String,
    /// The logtype the module operates on
    pub logtype: String,
    /// SHA-256 digest of the module bytes, as lowercase hexadecimal.
    ///
    /// This is the content identity of the module and is used to decide
    /// whether a hot-reload candidate actually differs from the loaded one.
    pub digest: String,
    /// The compiled WASM module
    pub module: Module,
    /// The WASM engine used to run the module
    pub engine: Engine,
    /// The maximum computation allowed for the module
    pub computation_limit: u64,
    /// The maximum number of memory pages allowed to be mapped for the module
    pub page_limit: u32,
    /// The number of bytes the module is currently saving in persistent storage
    ///
    /// `None` when the module is not using any storage APIs
    pub storage_current: Option<Arc<RwLock<u64>>>,
    /// The cache namespace of this compiled generation of the rule.
    ///
    /// Pinned once when the module is loaded and inherited by every invocation of
    /// this generation, so retiring or replacing the rule cannot swap the
    /// namespace under a message that took an older snapshot. Empty when the
    /// configured cache backend cannot pin namespaces.
    pub cache: Arc<OnceLock<CacheHandle>>,
    /// The maximum number of bytes the module can save in persistent storage
    pub storage_limit: LimitValue,
    /// Any additional data the module is given at loading time
    pub accessory_data: Option<HashMap<String, Vec<u8>>>,
    /// Any defined secrets the module is allowed to access
    pub secrets: Option<HashMap<String, Vec<u8>>>,
    /// See the PersistentResponse type.
    pub persistent_response: Option<PersistentResponse>,
    /// If the module is in test mode, meaning it should not be allowed to cause side effects
    pub test_mode: bool,
}

impl std::fmt::Display for PlaidModule {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.name)
    }
}

impl PlaidModule {
    pub fn get_persistent_response_data(&self) -> Option<String> {
        self.persistent_response
            .as_ref()
            .map(|x| x.get_data().ok().flatten())
            .flatten()
    }

    /// Configure and compile a Plaid module with specified computation limits and memory page count.
    ///
    /// This function sets up the computation metering, configures the module tunables, and
    /// compiles the module using the provided bytecode and settings.
    ///
    /// This function returns a PlaidModule with `secrets` and `persistent_response` set to `None`.
    /// __Ensure that you set these values if needed after calling this function__.
    ///
    /// Storage byte counts are initialized to zero; call [`Self::log_load_info`] after applying
    /// storage size from the backing store.
    pub(crate) fn compile(
        filename: &str,
        computation_amount: &LimitedAmount,
        memory_page_count: &LimitedAmount,
        storage_amount: &LimitableAmount,
        module_bytes: Vec<u8>,
        log_type: &str,
        test_mode: bool,
        compiler_backend: &CompilerBackend,
    ) -> Result<Self, Errors> {
        // Compute the content identity before the bytes are consumed by Wasmer.
        // Keeping this on the module lets the hot-reload path cheaply detect
        // unchanged rules without recomputing hashes on every poll.
        let digest = hex::encode(ring::digest::digest(
            &ring::digest::SHA256,
            module_bytes.as_slice(),
        ));

        // Get the computation limit for the module
        let computation_limit =
            get_module_computation_limit(computation_amount, &filename, log_type);

        // Get the memory limit for the module
        let page_limit = get_module_page_count(memory_page_count, &filename, log_type);

        // Get the persistent storage limit
        let storage_limit =
            get_module_persistent_storage_limit(storage_amount, &filename, log_type);

        let metering = Arc::new(Metering::new(computation_limit, cost_function));

        // Configure module tunables - this includes our computation limit and page count
        let base = BaseTunables::for_target(&Target::default());
        let tunables = LimitingTunables::new(base, Pages(page_limit));

        // Configure the compiler backend
        let mut engine: Engine = match compiler_backend {
            #[cfg(feature = "cranelift")]
            CompilerBackend::Cranelift => {
                let mut compiler = Cranelift::default();
                compiler.push_middleware(metering);
                compiler.into()
            }
            #[cfg(feature = "llvm")]
            CompilerBackend::LLVM => {
                let mut compiler = LLVM::default();
                compiler.push_middleware(metering);
                compiler.into()
            }
        };

        engine.set_tunables(tunables);

        // Compile the module using the middleware and tunables we just set up
        let mut module = Module::new(&engine, module_bytes).map_err(Errors::CompileError)?;
        module.set_name(&filename);

        // The executor requires a `memory` export and an `entrypoint: () -> i32`
        // function before it can run a module. A module that compiles but does
        // not export them would load and then fail every single invocation, so
        // both the boot loader and hot reload reject it here. For hot reload
        // this is what keeps a broken replacement from discarding the working
        // rule: the candidate fails to compile, so the last known good version
        // stays live and the reload is retried on the next poll.
        let mut has_memory = false;
        let mut has_entrypoint = false;
        for export in module.exports() {
            match (export.name(), export.ty()) {
                ("memory", ExternType::Memory(_)) => has_memory = true,
                ("entrypoint", ExternType::Function(function_type)) => {
                    has_entrypoint = function_type.params().is_empty()
                        && function_type.results().len() == 1
                        && function_type.results()[0] == Type::I32;
                }
                _ => {}
            }
        }
        if !has_memory {
            return Err(Errors::MissingMemoryExport);
        }
        if !has_entrypoint {
            return Err(Errors::MissingEntrypointExport);
        }

        // Check if the module uses storage and validate that every import the module requires
        // can be satisfied
        let mut uses_storage = false;
        for import in module.imports() {
            let function_name = import.name();

            if function_name.starts_with("storage") {
                uses_storage = true;
            }

            // Before 0.2.102, it's __wbingen*
            // From wasm-bindgen 0.2.102 to 0.2.104, it's __wbg_wbindgen*
            // From wasm-bindgen 0.2.105 onwards, it's __wbg___wbindgen*
            if function_name.starts_with("__wbindgen")
                || function_name.starts_with("__wbg_wbindgen")
                || function_name.starts_with("__wbg___wbindgen")
            {
                continue;
            }

            if !is_known_api_function(function_name) {
                return Err(Errors::MissingFunction(function_name.to_string()));
            }
        }

        let storage_current = if uses_storage {
            Some(Arc::new(RwLock::new(0)))
        } else {
            None
        };

        Ok(Self {
            name: filename.to_string(),
            logtype: log_type.to_string(),
            digest,
            module,
            engine,
            computation_limit,
            storage_current,
            cache: Default::default(),
            storage_limit,
            page_limit,
            accessory_data: None,
            secrets: None,
            persistent_response: None,
            test_mode,
        })
    }

    pub(crate) fn log_load_info(&self) {
        let storage_info = match self.storage_limit {
            LimitValue::Unlimited => "Unlimited".to_string(),
            LimitValue::Limited(limit) => {
                let storage_current_bytes = self
                    .storage_current
                    .as_ref()
                    .map(|counter| *counter.read().unwrap())
                    .unwrap_or(0);
                format!("{storage_current_bytes}/{limit} bytes used")
            }
        };

        info!(
            "Name: [{}] Computation Limit: [{}] Memory Limit: [{} pages] Storage: [{storage_info}] Log Type: [{}]. Test Mode: [{}]",
            self.name,
            self.computation_limit,
            self.page_limit,
            self.logtype,
            self.test_mode,
        );
        for import in self.module.imports() {
            info!("\tImport: {}", import.name());
        }
    }
}

/// We need multiple ways of referencing the modules. To prevent duplication we use `Arc`s.
/// Since modules are static and are executed in ephemeral instances this should be fine.
#[derive(Default)]
pub struct PlaidModules {
    channels: HashMap<String, Vec<Arc<PlaidModule>>>,
    modules: HashMap<String, Arc<PlaidModule>>,
}

impl PlaidModules {
    /// Build an immutable module snapshot from already-compiled modules.
    ///
    /// Both boot loading and hot reload use this constructor so the two paths
    /// produce exactly the same channel/module indexing. Constructing a new
    /// snapshot and swapping it into a [`ModuleRegistry`] is what makes reloads
    /// atomic from the executor's point of view.
    pub fn from_arcs(modules: Vec<Arc<PlaidModule>>) -> Self {
        let mut snapshot = Self::default();

        for module in modules {
            let logtype = module.logtype.clone();
            let name = module.name.clone();

            snapshot
                .channels
                .entry(logtype)
                .or_default()
                .push(module.clone());
            snapshot.modules.insert(name, module);
        }

        snapshot
    }

    /// Build an immutable module snapshot from owned modules.
    pub fn from_modules(modules: Vec<PlaidModule>) -> Self {
        Self::from_arcs(modules.into_iter().map(Arc::new).collect())
    }

    /// All of the modules are `Arc`s so this should be relatively inexpensive. Generally
    /// this is used for the executor to handle logs coming in and processing them through
    /// the correct channel of modules.
    pub fn get_channels(&self) -> HashMap<String, Vec<Arc<PlaidModule>>> {
        self.channels.clone()
    }

    /// Return the modules registered for a log type, or `None` if no rule
    /// handles that log type. This borrows from the snapshot, avoiding a clone
    /// on the hot path.
    pub fn get_channel(&self, log_type: &str) -> Option<&[Arc<PlaidModule>]> {
        self.channels.get(log_type).map(Vec::as_slice)
    }

    /// All of the modules are `Arc`s so this should be relatively inexpensive. Generally this
    /// is used for the GET request system so that we can reference which module is to serve a
    /// particular webhook's GET handle.
    pub fn get_modules(&self) -> HashMap<String, Arc<PlaidModule>> {
        self.modules.clone()
    }

    /// Get a particular module by name. This makes the API ergonomic enough
    /// we don't need to expose the underlying data structures.
    pub fn get_module(&self, name: &str) -> Option<Arc<PlaidModule>> {
        self.modules.get(name).cloned()
    }

    /// Get a mapping between module names and log types.
    pub fn get_module_logtypes(&self) -> HashMap<String, String> {
        self.modules
            .iter()
            .map(|(name, module)| (name.to_string(), module.logtype.clone()))
            .collect()
    }

    /// Pin a cache namespace to every module that does not have one yet.
    ///
    /// Pinning happens once, when the rule generation is loaded, so an
    /// invocation keeps using the namespace that belongs to its generation even
    /// if the rule is retired or replaced before the invocation starts.
    pub fn pin_cache_handles(&self, cache: &Cache) {
        for module in self.modules.values() {
            pin_cache_handle(module, cache);
        }
    }
}

/// Pin a module's cache namespace, if the backend can supply one.
///
/// `OnceLock` makes this idempotent: a module keeps the namespace it was first
/// given, which is what lets a replacement deliberately share the namespace of
/// the generation it replaces.
fn pin_cache_handle(module: &PlaidModule, cache: &Cache) {
    if module.cache.get().is_some() {
        return;
    }

    if let Some(handle) = cache.namespace(&module.name, &module.logtype) {
        let _ = module.cache.set(handle);
    }
}

/// Live, swappable handle to the currently loaded rules.
///
/// Execution threads and webhook handlers hold an `Arc<ModuleRegistry>` for
/// their entire lifetime. Each message takes a cheap snapshot of the current
/// [`PlaidModules`] and then uses that snapshot consistently. A hot reload
/// builds a complete replacement snapshot and swaps it in with a short write
/// lock; in-flight messages keep the old snapshot alive until they finish.
pub struct ModuleRegistry {
    current: RwLock<Arc<PlaidModules>>,
}

impl ModuleRegistry {
    /// Create a registry from the modules loaded at boot.
    pub fn new(modules: PlaidModules) -> Self {
        Self {
            current: RwLock::new(Arc::new(modules)),
        }
    }

    /// Get the current immutable snapshot.
    ///
    /// The returned `Arc` pins this generation for as long as the caller holds
    /// it. This is intentional: an in-flight invocation must keep using the
    /// modules it started with even if a reload happens concurrently.
    pub fn snapshot(&self) -> Arc<PlaidModules> {
        self.current
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Replace the current snapshot atomically.
    pub fn replace(&self, modules: PlaidModules) {
        let mut current = self
            .current
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *current = Arc::new(modules);
    }

    /// Look up a single module by filename in the current snapshot.
    pub fn get_module(&self, name: &str) -> Option<Arc<PlaidModule>> {
        self.snapshot().get_module(name)
    }

    /// Get the module name to log type mapping from the current snapshot.
    pub fn get_module_logtypes(&self) -> HashMap<String, String> {
        self.snapshot().get_module_logtypes()
    }

    /// Pin a cache namespace to every module in the current snapshot.
    pub fn pin_cache_handles(&self, cache: &Cache) {
        self.snapshot().pin_cache_handles(cache);
    }
}

/// Maximum number of concurrent storage namespace byte-size lookups during module load.
const MAX_STORAGE_LOOKUP_CONCURRENCY: usize = 10;

/// Concurrently bind modules to their namespace's storage counter and, when no
/// other version of the rule is live, initialise that counter from the backing store.
///
/// Lookups run with bounded concurrency to avoid overwhelming the storage backend. The
/// counter belongs to the storage namespace, so every live version of a rule shares one
/// counter: a module that is replaced, or removed and re-added, while an older version is
/// still running cannot end up with a second counter for the same bytes. The backing-store
/// lookup only runs when the module is the only live holder of the counter, because a
/// recount would otherwise race with in-flight writes. Modules with unlimited storage skip
/// the lookup since they never consult their byte count. Modules whose lookup fails are
/// dropped, or cause a panic when `panic_on_failure` is true. Hot reload always passes
/// `false` so a storage hiccup keeps the previous rule version alive instead of terminating
/// the runtime.
pub(crate) async fn populate_storage_sizes(
    modules: Vec<PlaidModule>,
    storage: Arc<Storage>,
    panic_on_failure: bool,
) -> Vec<PlaidModule> {
    stream::iter(modules.into_iter().map(|mut module| {
        let storage = storage.clone();
        async move {
            if module.storage_current.is_none() {
                return Some(module)
            }

            // Bind the module to the counter owned by its namespace, so every
            // live version of the rule reports against the same accounting.
            let (counter, fresh) = storage.storage_counter(&module.name);
            module.storage_current = Some(counter.clone());

            // Counting the bytes already in storage is only meaningful when no
            // other version of the rule is running: otherwise the recount races
            // with in-flight writes and can lose their increments. A shared
            // counter already tracks those writes.
            if !fresh || module.storage_limit == LimitValue::Unlimited {
                return Some(module)
            }

            match storage
                .get_namespace_byte_size(&module.name)
                .await
                .map_err(Errors::StorageError)
            {
                Ok(bytes) => {
                    *counter.write().unwrap() = bytes;
                    Some(module)
                }
                Err(e) => {
                    if panic_on_failure {
                        panic!(
                            "Module [{}] failed to look up namespace byte size: {e}",
                            module.name
                        )
                    } else {
                        error!(
                            "Module [{}] failed to look up namespace byte size: {e}. Skipping module load",
                            module.name
                        );
                        None
                    }
                }
            }
        }
    }))
    .buffer_unordered(MAX_STORAGE_LOOKUP_CONCURRENCY)
    .filter_map(|res| async move { res })
    .collect::<Vec<PlaidModule>>()
    .await
}

/// Load all modules, according to Plaid's configuration
pub async fn load(config: &Configuration, storage: Arc<Storage>) -> Result<PlaidModules, ()> {
    let module_paths = fs::read_dir(config.module_dir.clone())
        .unwrap()
        .collect::<Vec<_>>();
    let byte_secrets = read_and_configure_secrets(&config.secrets);

    match config.compiler_backend {
        #[cfg(feature = "cranelift")]
        CompilerBackend::Cranelift => {
            info!("Using Cranelift compiler backend");
        }
        #[cfg(feature = "llvm")]
        CompilerBackend::LLVM => {
            info!("Using LLVM compiler backend");
        }
    };

    let loaded_modules: Vec<PlaidModule> = module_paths
        .par_iter()
        .filter_map(|path| {
            let path = path.as_ref().inspect_err(|e| {
                error!("Bad entry in modules directory - skipping. Error: {e}")
            }).ok()?;

            let (filename, module_bytes) = match read_and_parse_modules(&path) {
                Ok(filename_and_bytes) => filename_and_bytes,
                Err(e) => {
                    let file_path = path.path().to_string_lossy().into_owned();
                    if config.panic_on_module_load_failure {
                        panic!("Failed to parse module at [{file_path}]: {e}")
                    } else {
                        error!("Failed to parse module at [{file_path}]: {e}. Skipping load");
                        return None;
                    }
                }
            };

            info!("Loading module [{filename}]");
            if let Some(signing) = &config.module_signing {
                if let Err(e) = check_module_signatures(signing, &filename, &module_bytes) {
                    if signing.panic_on_invalid_signature {
                        panic!("Module [{filename}] failed signature verification: {e}")
                    } else {
                        error!(
                            "Module [{filename}] failed signature verification: {e}. Skipping module load"
                        );
                        return None;
                    }
                }
            }

            let type_ = module_log_type(config, &filename);
            let test_mode = config.test_mode && !config.test_mode_exemptions.contains(&filename);

            let mut plaid_module = match PlaidModule::compile(
                &filename,
                &config.computation_amount,
                &config.memory_page_count,
                &config.storage_size,
                module_bytes,
                &type_,
                test_mode,
                &config.compiler_backend,
            ) {
                Ok(pm) => pm,
                Err(e) => {
                    if config.panic_on_module_load_failure {
                        panic!("Module [{filename}] failed to load: {e}")
                    } else {
                        error!("Module [{filename}] failed to load: {e}. Skipping module load");
                        return None;
                    }
                }
            };

            let persistent_response = config
                .persistent_response_size
                .get(&filename)
                .copied()
                .map(PersistentResponse::new);

            plaid_module.persistent_response = persistent_response;
            plaid_module.secrets = byte_secrets.get(&type_).cloned();
            plaid_module.accessory_data = module_accessory_data(config, &plaid_module.name, &type_);

            info!("Finished loading module [{filename}]");
            Some(plaid_module)
        })
        .collect();

    // Counting the bytes already in storage requires a round trip to the backing store per
    // module, so these lookups are performed concurrently rather than one at a time. With the
    // default in-memory backend there is nothing to count, so every module keeps its default of
    // zero.
    let loaded_modules = populate_storage_sizes(
        loaded_modules,
        storage.clone(),
        config.panic_on_module_load_failure,
    )
    .await;

    for module in &loaded_modules {
        module.log_load_info();
    }

    Ok(PlaidModules::from_modules(loaded_modules))
}

/// Determine the log type for a module filename.
///
/// A configured `log_type_override` always wins. Otherwise we keep the
/// historical Plaid behaviour: the log type is the first underscore-separated
/// segment of the filename.
pub(crate) fn module_log_type(config: &Configuration, filename: &str) -> String {
    let type_ = if let Some(type_) = config.log_type_overrides.get(filename) {
        type_.to_string()
    } else {
        let type_: Vec<&str> = filename.split('_').collect();
        type_[0].to_string()
    };

    let filename_without_ext = filename.trim_end_matches(".wasm");
    if !config.log_type_overrides.contains_key(filename) && filename_without_ext != type_ {
        warn!(
            "Module [{filename}] assigned log type [{type_}] (inferred from first segment before '_'). \
             If you expected log type [{filename_without_ext}], add to [loading.log_type_overrides]: \
             \"{filename}\" = \"{filename_without_ext}\""
        );
    }

    type_
}

/// Read the loading configuration and some data about the module, and return the optional
/// accessory data that the module will have access to.
pub(crate) fn module_accessory_data(
    config: &Configuration,
    filename: &str,
    logtype: &str,
) -> Option<HashMap<String, Vec<u8>>> {
    // If we have some universal accessory data, then we set it...
    let mut accessory_data: Option<HashMap<String, Vec<u8>>> = match config.universal_accessory_data
    {
        Some(ref uad) => Some(
            uad.iter()
                .map(|v| (v.0.to_string(), v.1.as_bytes().to_vec()))
                .collect(),
        ),
        None => None,
    };

    // ... then we add entries which are specified in the per-log-type accessory data, overwriting those with the same name.
    if let Some(logtype_overrides) = config.accessory_data_log_type_overrides.get(logtype) {
        // If we already had accessory data, start from there. Otherwise, start from an empty map
        let mut tmp_accessory_data = accessory_data.unwrap_or(HashMap::new());
        for (key, value) in logtype_overrides {
            tmp_accessory_data.insert(key.to_string(), value.as_bytes().to_vec());
        }
        accessory_data = Some(tmp_accessory_data);
    }

    // ... then we add entries which are specified in the per-rule accessory data, overwriting those with the same name.
    if let Some(file_overrides) = config.accessory_data_file_overrides.get(filename) {
        // If we already had accessory data, start from there. Otherwise, start from an empty map
        let mut tmp_accessory_data = accessory_data.unwrap_or(HashMap::new());
        for (key, value) in file_overrides {
            tmp_accessory_data.insert(key.to_string(), value.as_bytes().to_vec());
        }
        accessory_data = Some(tmp_accessory_data);
    }

    accessory_data
}

// These tests build a `PlaidModule` through a real Wasmer engine, which needs a
// compiler backend. Gate them on `cranelift` so LLVM-only builds
// (`--no-default-features --features llvm,sled`) can still compile the test
// target: the production Cranelift import above is gated the same way.
#[cfg(all(test, feature = "cranelift"))]
mod cache_pin_tests {
    use super::*;
    use crate::cache::CacheBackend;
    use wasmer::{
        sys::{Cranelift, EngineBuilder},
        Module, Store,
    };

    // A stub module, just enough to be compiled and wrapped in a PlaidModule.
    fn test_module(name: &str) -> Arc<PlaidModule> {
        let store = Store::default();
        let wasm = &[
            0, 97, 115, 109, // \0ASM - magic
            1, 0, 0, 0, //  0x01 - version
        ];
        let engine = EngineBuilder::new(Cranelift::default());
        let module = Module::new(&store, wasm).unwrap();

        Arc::new(PlaidModule {
            name: name.to_string(),
            logtype: "test".to_string(),
            digest: String::new(),
            module,
            engine: engine.into(),
            computation_limit: 0,
            page_limit: 0,
            storage_current: Default::default(),
            cache: Default::default(),
            storage_limit: LimitValue::Unlimited,
            accessory_data: Default::default(),
            secrets: Default::default(),
            persistent_response: Default::default(),
            test_mode: true,
        })
    }

    async fn test_cache() -> Cache {
        Cache::new(
            HashMap::new(),
            crate::cache::Config {
                cache_entries: LimitedAmount {
                    default: 10,
                    log_type: HashMap::new(),
                    module_overrides: HashMap::new(),
                },
                backend: Some(CacheBackend::InMemory),
            },
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn pinning_a_cache_handle_is_idempotent() {
        let cache = test_cache().await;
        let module = test_module("rule.wasm");
        let modules = PlaidModules::from_arcs(vec![module.clone()]);

        modules.pin_cache_handles(&cache);
        let handle = module.cache.get().cloned().unwrap();
        handle.put("k", "v").await.unwrap();

        // Pinning again must not replace the namespace the generation owns.
        modules.pin_cache_handles(&cache);
        assert!(Arc::ptr_eq(&handle, module.cache.get().unwrap()));
        assert_eq!(handle.get("k").await.unwrap().as_deref(), Some("v"));
    }

    #[tokio::test]
    async fn a_retired_generation_keeps_its_handle_but_a_new_one_starts_empty() {
        let cache = test_cache().await;

        let old = test_module("rule.wasm");
        PlaidModules::from_arcs(vec![old.clone()]).pin_cache_handles(&cache);
        let old_handle = old.cache.get().cloned().unwrap();
        old_handle.put("k", "v").await.unwrap();

        cache.retire_module("rule.wasm").await.unwrap();

        // A message still holding the retired generation keeps its cache.
        assert_eq!(old_handle.get("k").await.unwrap().as_deref(), Some("v"));

        // The generation that replaces it starts from an empty namespace.
        let new = test_module("rule.wasm");
        PlaidModules::from_arcs(vec![new.clone()]).pin_cache_handles(&cache);
        let new_handle = new.cache.get().cloned().unwrap();
        assert!(!Arc::ptr_eq(&old_handle, &new_handle));
        assert_eq!(new_handle.get("k").await.unwrap(), None);
    }
}

#[cfg(all(test, feature = "cranelift"))]
mod compile_tests {
    use super::*;

    fn limited_amount(default: u64) -> LimitedAmount {
        LimitedAmount {
            default,
            log_type: HashMap::new(),
            module_overrides: HashMap::new(),
        }
    }

    fn compile_wasm(bytes: Vec<u8>) -> Result<PlaidModule, Errors> {
        PlaidModule::compile(
            "test_rule.wasm",
            &limited_amount(10),
            &limited_amount(10),
            &LimitableAmount {
                default: LimitValue::Unlimited,
                log_type: HashMap::new(),
                module_overrides: HashMap::new(),
            },
            bytes,
            "test",
            false,
            &CompilerBackend::Cranelift,
        )
    }

    #[test]
    fn compile_rejects_a_module_without_the_required_exports() {
        // A bare WASM header compiles to a valid, empty module: no memory and
        // no entrypoint. Such a module must not be loadable, because every
        // invocation would fail during preparation for execution.
        let empty_wasm = vec![0, 97, 115, 109, 1, 0, 0, 0];
        let error = compile_wasm(empty_wasm)
            .err()
            .expect("module must be rejected");
        assert!(matches!(
            error,
            Errors::MissingMemoryExport | Errors::MissingEntrypointExport
        ));
    }
}
