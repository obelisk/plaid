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
impl super::NamespaceCache for AsyncRwLock<LruCache<String, String>> {
    async fn put(&self, key: &str, value: &str) -> Result<Option<String>, CacheError> {
        Ok(self
            .write()
            .await
            .put(key.to_string(), value.to_string()))
    }

    async fn get(&self, key: &str) -> Result<Option<String>, CacheError> {
        Ok(self.write().await.get(key).cloned())
    }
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

    fn namespace(&self, namespace: &str, log_type: &str) -> Option<super::CacheHandle> {
        let namespace: super::CacheHandle = self.get_or_create_cache(namespace, log_type);
        Some(namespace)
    }

    async fn retire_module(&self, namespace: &str) -> Result<(), CacheError> {
        // Only the name mapping is dropped. Invocations that are already running
        // hold their namespace handle, so they keep their state and any late
        // writes land in a namespace nothing resolves to again.
        let mut caches = self
            .caches
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        caches.remove(namespace);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::CacheProvider;
    use crate::loader::LimitedAmount;

    fn cache() -> InMemoryCache {
        InMemoryCache::new(
            HashMap::new(),
            crate::cache::Config {
                cache_entries: LimitedAmount {
                    default: 10,
                    log_type: HashMap::new(),
                    module_overrides: HashMap::new(),
                },
                backend: None,
            },
        )
    }

    #[tokio::test]
    async fn retiring_a_namespace_keeps_live_handles_usable() {
        let cache = cache();
        let handle = cache.namespace("rule.wasm", "test").unwrap();
        handle.put("k", "v").await.unwrap();

        // Retirement drops the name mapping only.
        cache.retire_module("rule.wasm").await.unwrap();

        // The invocation that already holds the handle keeps its state...
        assert_eq!(handle.get("k").await.unwrap().as_deref(), Some("v"));
        handle.put("late", "value").await.unwrap();

        // ...and its late writes cannot resurrect the namespace for a rule that
        // is added again later.
        let fresh = cache.namespace("rule.wasm", "test").unwrap();
        assert_eq!(fresh.get("k").await.unwrap(), None);
        assert_eq!(fresh.get("late").await.unwrap(), None);
    }
}
