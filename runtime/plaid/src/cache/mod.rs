#[cfg(feature = "redis")]
pub mod redis;

pub mod in_memory;

use std::{collections::HashMap, fmt::Display};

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

    /// Retire the namespace of a module that a hot reload removed.
    ///
    /// Implementations must tolerate in-flight work: a handle already obtained
    /// for the namespace stays valid for the rest of the invocation, while later
    /// accesses start from an empty namespace. Backends that do not need
    /// lifecycle management can keep the default no-op implementation.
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
}
