#[cfg(feature = "redis")]
pub mod redis;

pub mod in_memory;

use std::{collections::HashMap, fmt::Display, sync::Arc};

use async_trait::async_trait;
use serde::Deserialize;

use crate::loader::LimitedAmount;

use in_memory::InMemoryCache;

#[cfg(feature = "redis")]
use redis::RedisCache;

#[derive(Deserialize, Clone)]
#[serde(tag = "type")]
pub enum CacheBackend {
    InMemory,
    #[cfg(feature = "redis")]
    Redis(redis::Config),
}

#[derive(Deserialize, Clone)]
pub struct Config {
    /// How many key-value entries a module is allowed to store in the cache.
    pub cache_entries: LimitedAmount,
    /// Which backend is used for the cache layer, if any.
    pub backend: Option<CacheBackend>,
}

/// The cache for Plaid
pub struct Cache {
    cache: Box<dyn CacheProvider + Send + Sync>,
}

/// Errors encountered while trying to use Plaid's cache.
#[derive(Debug)]
pub enum CacheError {
    CacheInitError(String),
    NoCacheConfigured,
    CacheAccessError(String),
    PutError(String),
    GetError(String),
}

impl std::fmt::Display for CacheError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::CacheInitError(ref e) => write!(f, "Error while initializing cache: {e}"),
            Self::NoCacheConfigured => {
                write!(f, "No cache system configuration could be found")
            }
            Self::CacheAccessError(ref e) => {
                write!(f, "Could not access cache: {e}")
            }
            Self::PutError(ref e) => {
                write!(f, "Error while inserting into the cache: {e}")
            }
            Self::GetError(ref e) => {
                write!(f, "Error while getting from the cache: {e}")
            }
        }
    }
}

impl std::error::Error for CacheError {}

/// A handle to one cache namespace, pinned for the lifetime of an invocation.
///
/// Host calls used to resolve the namespace by rule name on every `get`/`put`,
/// which made a namespace impossible to retire safely: dropping it while an
/// invocation was still running would empty the cache underneath that
/// invocation, and a late write would bring the namespace back. Resolving a
/// handle once per invocation fixes that, because the invocation keeps using the
/// namespace it started with no matter what happens to the name mapping.
#[async_trait]
pub trait NamespaceCache {
    /// Insert a value, returning the previous value if there was one.
    async fn put(&self, key: &str, value: &str) -> Result<Option<String>, CacheError>;
    /// Get a value, if present.
    async fn get(&self, key: &str) -> Result<Option<String>, CacheError>;
}

/// A pinned cache namespace, as returned by [`CacheProvider::namespace`].
pub type CacheHandle = Arc<dyn NamespaceCache + Send + Sync>;

/// Defines the basic methods that all cache providers must offer.
#[async_trait]
pub trait CacheProvider {
    /// Insert a value in the cache. If this is overwriting a previous value, return the previous value.
    async fn put(
        &self,
        namespace: &str,
        key: &str,
        value: &str,
    ) -> Result<Option<String>, CacheError>;
    /// Get a value from the cache, if present.
    async fn get(&self, namespace: &str, key: &str) -> Result<Option<String>, CacheError>;

    /// Ensure a namespace exists for a module.
    ///
    /// Boot-time loading creates all namespaces eagerly. Hot reloading can add
    /// rules after startup, so the reload path calls this method before swapping
    /// in a new snapshot. Backends that do not need eager namespace creation can
    /// keep the default no-op implementation.
    async fn ensure_module(&self, _namespace: &str, _log_type: &str) -> Result<(), CacheError> {
        Ok(())
    }

    /// Resolve a pinned handle for a namespace, creating it if needed.
    ///
    /// Callers hold on to the returned handle for as long as they need the
    /// namespace, which is what makes retiring a namespace safe. Backends that
    /// cannot pin a namespace return `None` and keep being reached through
    /// [`CacheProvider::get`] and [`CacheProvider::put`].
    fn namespace(&self, _namespace: &str, _log_type: &str) -> Option<CacheHandle> {
        None
    }

    /// Retire the namespace of a module that a hot reload removed.
    ///
    /// This drops the provider's mapping from the name to the namespace.
    /// Invocations already running are unaffected: they hold a handle obtained
    /// from [`CacheProvider::namespace`] and keep using it. A rule that is
    /// re-added later starts from an empty namespace instead of inheriting the
    /// removed rule's values. Backends that do not need lifecycle management can
    /// keep the default no-op implementation.
    async fn retire_module(&self, _namespace: &str) -> Result<(), CacheError> {
        Ok(())
    }
}

impl Cache {
    pub async fn new(
        modules_and_logtypes: HashMap<String, String>,
        config: Config,
    ) -> Result<Self, CacheError> {
        let cache: Box<dyn CacheProvider + Send + Sync> = match config.backend {
            Some(CacheBackend::InMemory) => {
                info!("Using in-memory cache");
                Box::new(InMemoryCache::new(modules_and_logtypes, config))
            }
            #[cfg(feature = "redis")]
            Some(CacheBackend::Redis(redis_cfg)) => {
                info!("Using redis cache with config [{}]", redis_cfg);
                Box::new(
                    RedisCache::new(redis_cfg, config.cache_entries)
                        .await
                        .unwrap(),
                )
            }
            _ => return Err(CacheError::NoCacheConfigured),
        };

        Ok(Cache { cache })
    }

    pub async fn put(
        &self,
        namespace: impl Display,
        key: impl Display,
        value: impl Display,
    ) -> Result<Option<String>, CacheError> {
        self.cache
            .put(&namespace.to_string(), &key.to_string(), &value.to_string())
            .await
    }

    pub async fn get(
        &self,
        namespace: impl Display,
        key: impl Display,
    ) -> Result<Option<String>, CacheError> {
        self.cache
            .get(&namespace.to_string(), &key.to_string())
            .await
    }

    /// Ensure a cache namespace exists for a module that was hot-added after
    /// boot. Existing namespaces are left untouched so their contents survive a
    /// rule replacement.
    pub async fn ensure_module(
        &self,
        namespace: impl Display,
        log_type: impl Display,
    ) -> Result<(), CacheError> {
        self.cache
            .ensure_module(&namespace.to_string(), &log_type.to_string())
            .await
    }

    /// Retire the cache namespace of a rule that a hot reload removed.
    pub async fn retire_module(&self, namespace: impl Display) -> Result<(), CacheError> {
        self.cache.retire_module(&namespace.to_string()).await
    }

    /// Resolve a pinned handle for a module's cache namespace.
    ///
    /// Invocations should take their handle once, when they start, and use it
    /// for every cache operation. That keeps their cache state stable even if
    /// the rule is removed or replaced while they are still running.
    pub fn namespace(&self, namespace: impl Display, log_type: impl Display) -> Option<CacheHandle> {
        self.cache
            .namespace(&namespace.to_string(), &log_type.to_string())
    }
}
