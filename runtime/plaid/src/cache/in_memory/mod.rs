//! This module provides a way for Plaid to use an in-memory cache.

use crate::cache::CacheError;
use crate::loader::LimitedAmount;
use async_trait::async_trait;
use lru::LruCache;
use std::{
    collections::HashMap,
    num::NonZeroUsize,
    sync::{Arc, RwLock},
};
use tokio::sync::RwLock as AsyncRwLock;

type ModuleCache = Arc<AsyncRwLock<LruCache<String, String>>>;

/// A wrapper for the cache
pub struct InMemoryCache {
    /// This is mapping module names to LruCache objects: one cache per module.
    ///
    /// The outer lock allows hot reloading to add a namespace for a newly added
    /// rule after boot. The per-module async locks remain the same as before so
    /// cache operations for different rules do not contend with each other.
    caches: RwLock<HashMap<String, ModuleCache>>,
    /// Cache sizing configuration, retained so newly added rules can be given a
    /// correctly sized namespace without requiring a restart.
    entries_config: LimitedAmount,
}

impl InMemoryCache {
    pub fn new(modules_and_logtypes: HashMap<String, String>, config: super::Config) -> Self {
        let entries_config = config.cache_entries;
        let mut caches = HashMap::with_capacity(modules_and_logtypes.len());

        for (module, logtype) in modules_and_logtypes {
            let module_cache = new_module_cache(&entries_config, &module, &logtype);
            caches.insert(module, module_cache);
        }

        InMemoryCache {
            caches: RwLock::new(caches),
            entries_config,
        }
    }

    fn get_or_create_cache(&self, namespace: &str, log_type: &str) -> ModuleCache {
        {
            let caches = self
                .caches
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(cache) = caches.get(namespace) {
                return cache.clone();
            }
        }

        // Use the write lock only for the slow path. Two concurrent first
        // accesses create at most one namespace because `entry` re-checks under
        // the write lock.
        let mut caches = self
            .caches
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        caches
            .entry(namespace.to_string())
            .or_insert_with(|| new_module_cache(&self.entries_config, namespace, log_type))
            .clone()
    }
}

fn new_module_cache(config: &LimitedAmount, module: &str, logtype: &str) -> ModuleCache {
    // Figure out the capacity of the cache for this module
    let mut capacity = config.default;
    if let Some(v) = config.log_type.get(logtype) {
        capacity = *v;
    }
    if let Some(v) = config.module_overrides.get(module) {
        capacity = *v;
    }

    Arc::new(AsyncRwLock::new(LruCache::new(
        NonZeroUsize::new(capacity as usize).expect("cache capacity must be non-zero"),
    )))
}

#[async_trait]
impl super::CacheProvider for InMemoryCache {
    async fn put(
        &self,
        namespace: &str,
        key: &str,
        value: &str,
    ) -> Result<Option<String>, CacheError> {
        // A known module already has its namespace from boot. For modules added
        // by hot reload, fall back to creating it lazily. The reload path
        // normally calls `ensure_module` first so the namespace gets the
        // correct log-type/module capacity override.
        let module_cache = self.get_or_create_cache(namespace, namespace);
        let result = module_cache
            .write()
            .await
            .put(key.to_string(), value.to_string());
        Ok(result)
    }

    async fn get(&self, namespace: &str, key: &str) -> Result<Option<String>, CacheError> {
        let module_cache = self.get_or_create_cache(namespace, namespace);
        let result = module_cache.write().await.get(&key.to_string()).cloned();
        Ok(result)
    }

    async fn ensure_module(&self, namespace: &str, log_type: &str) -> Result<(), CacheError> {
        self.get_or_create_cache(namespace, log_type);
        Ok(())
    }

    async fn retire_module(&self, namespace: &str) -> Result<(), CacheError> {
        // Dropping the map entry is enough. An invocation that already looked the
        // namespace up holds its own `Arc`, so it keeps the same LRU for the rest
        // of its execution, while anything starting after this point gets a fresh,
        // empty namespace instead of data written by the removed rule.
        let mut caches = self
            .caches
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        caches.remove(namespace);
        Ok(())
    }
}
