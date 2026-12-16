use std::{
    collections::HashMap,
    sync::{Arc, Mutex, RwLock, Weak},
};

use async_trait::async_trait;

#[cfg(feature = "aws")]
pub mod dynamodb;

#[cfg(feature = "sled")]
pub mod sled;

pub mod in_memory;

use futures_util::future::join_all;
use in_memory::InMemoryDb;
use plaid_stl::plaid::storage::Item;
use serde::Deserialize;

use crate::loader::LimitValue;

/// Config of a shared DB
#[derive(Deserialize)]
pub struct SharedDbConfig {
    /// The max size of this shared DB
    pub size_limit: LimitValue,
    /// List of rules that can read from the DB
    #[serde(default)]
    pub r: Vec<String>,
    /// List of rules that can read from and write to the DB
    #[serde(default)]
    pub rw: Vec<String>,
}

/// Represents a shared DB in the system
pub struct SharedDb {
    /// Configuration for the shared DB
    pub config: SharedDbConfig,
    /// Counter for the storage used by the shared DB
    pub used_storage: Arc<RwLock<u64>>,
}

/// Plaid's DB layer
#[derive(Deserialize)]
#[serde(tag = "type")]
pub enum DatabaseConfig {
    #[cfg(feature = "sled")]
    Sled(sled::Config),
    #[cfg(feature = "aws")]
    DynamoDb(dynamodb::Config),
    InMemory,
}

/// Plaid's storage configuration
#[derive(Deserialize)]
pub struct Config {
    pub db: Option<DatabaseConfig>,
    /// Map `{ db_name --> db_config }`  
    /// Note - `db_name` must not terminate with ".wasm" to avoid confusing it with a rule-specific namespace
    pub shared_dbs: Option<HashMap<String, SharedDbConfig>>,
}

/// The storage that underpins Plaid
pub struct Storage {
    database: Box<dyn StorageProvider + Send + Sync>,
    pub shared_dbs: Option<HashMap<String, SharedDb>>,
    /// Byte counters shared by every live rule version that writes to a
    /// namespace.
    ///
    /// A rule's filename is its storage namespace, but a rule can have more than
    /// one version alive at a time: in-flight invocations keep their module
    /// loaded across a hot reload, and a rule can be removed and re-added while
    /// an older version is still running. Accounting therefore belongs to the
    /// namespace, not to a compiled module. The values are weak so a counter
    /// disappears once no loaded version references it, which lets a re-added
    /// rule start from a counter initialised from the backing store instead of
    /// inheriting an orphaned one.
    storage_counters: Mutex<HashMap<String, Weak<RwLock<u64>>>>,
}

/// Errors encountered while trying to use Plaid's persistent storage.
#[derive(Debug)]
pub enum StorageError {
    StorageInitError(String),
    NoStorageConfigured,
    CouldNotAccessStorage(String),
    Access(String),
    SharedDbError(String),
    Unimplemented { operation: String, provider: String },
    BuildError(String),
    BatchWriteError(String),
}

impl std::fmt::Display for StorageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::StorageInitError(ref e) => write!(f, "Error while initializing storage: {e}"),
            Self::NoStorageConfigured => {
                write!(f, "No storage system configuration could be found")
            }
            Self::CouldNotAccessStorage(ref e) => {
                write!(f, "Access to the storage datastore was not possible: {e}")
            }
            Self::Access(ref e) => write!(f, "There was a failure accessing a key: {e}"),
            Self::SharedDbError(ref e) => {
                write!(f, "Error while attempting an operation on a shared DB: {e}")
            }
            Self::Unimplemented {
                operation,
                provider,
            } => {
                write!(
                    f,
                    "The {operation} operation is not available for {provider}"
                )
            }
            Self::BuildError(e) => write!(f, "Failed to build: {e}"),
            Self::BatchWriteError(e) => {
                write!(f, "Error while attempting to batch write items: {e}")
            }
        }
    }
}

impl std::error::Error for StorageError {}

/// Defines the basic methods that all storage providers must offer.
#[async_trait]
pub trait StorageProvider {
    /// Return whether this storage provider is backed by persistent storage.
    /// If not, it means the data only lives in memory and is lost in case of a reboot.
    fn is_persistent(&self) -> bool;
    /// Insert a new key pair into the storage provider
    async fn insert(
        &self,
        namespace: String,
        key: String,
        value: Vec<u8>,
    ) -> Result<Option<Vec<u8>>, StorageError>;
    async fn insert_batch(&self, namespace: String, items: Vec<Item>) -> Result<(), StorageError>;
    /// Get a value by key from the storage provider. If the key doesn't exist, then it will
    /// return Ok(None) signifying the storage provider was successfully able to identify
    /// the key was not set.
    async fn get(&self, namespace: &str, key: &str) -> Result<Option<Vec<u8>>, StorageError>;
    /// Delete a value by key from the storage provider. If the key exists this will return
    /// Ok(Some(previous_value)), if not, Ok(None)
    async fn delete(&self, namespace: &str, key: &str) -> Result<Option<Vec<u8>>, StorageError>;
    /// List all keys in the given namespace. An optional prefix can be provided such that only
    /// specific keys can be returned. This is helpful as it reduces the amount of compute that
    /// needs to be taken by modules to do basic filtering. More complex filtering (i.e regex)
    /// is not supported as computation for that has unbounded complexity.
    async fn list_keys(
        &self,
        namespace: &str,
        prefix: Option<&str>,
    ) -> Result<Vec<String>, StorageError>;
    /// Same as list_keys but will return the keys and values. An optional prefix can be provided
    /// but this only applies to the key, values have no host provided filtering.
    async fn fetch_all(
        &self,
        namespace: &str,
        prefix: Option<&str>,
    ) -> Result<Vec<(String, Option<Vec<u8>>)>, StorageError>;
    /// Get the number of bytes stored in a namespace. This will include keys and values.
    async fn get_namespace_byte_size(&self, namespace: &str) -> Result<u64, StorageError> {
        let all = self.fetch_all(namespace, None).await?;

        let total_size = all
            .into_iter()
            .map(|(key, value)| {
                let key_size = key.as_bytes().len() as u64;
                let value_size = value.map_or(0, |v| v.len() as u64);
                key_size + value_size
            })
            .sum();

        Ok(total_size)
    }
    /// Apply a migration to all the entries of a namespace by computing a function on each `(key,value)`
    /// pair. The old pair is deleted from the DB and the new one is inserted.  
    /// Note - The function is applied in a random order over the entries. If the function is not injective over the space
    /// of DB keys (i.e., it produces two equal keys for different inputs), then one of the entries will be overwritten.
    async fn apply_migration(
        &self,
        namespace: &str,
        f: Box<dyn Fn(String, Vec<u8>) -> (String, Vec<u8>) + Send + Sync>,
    ) -> Result<(), StorageError> {
        // Get all the data for this namespace
        let data = self.fetch_all(namespace, None).await?;
        // For each key/value pair, perform the migration...
        for (key, value) in data {
            if let Some(value) = value {
                // Apply the transformation and obtain a new key and new value
                let (new_key, new_value) = f(key.clone(), value);
                // Delete the old entry because we are about to insert the new one
                self.delete(namespace, &key).await?;
                // And insert the new pair
                self.insert(namespace.to_string(), new_key, new_value)
                    .await?;
            }
        }
        Ok(())
    }
}

impl Storage {
    pub fn new_in_memory() -> Self {
        Self {
            database: Box::new(InMemoryDb::new().unwrap()),
            shared_dbs: None,
            storage_counters: Mutex::new(HashMap::new()),
        }
    }

    pub async fn new(config: Config) -> Result<Self, StorageError> {
        // Try building a database from the values in the config
        let database: Box<dyn StorageProvider + Send + Sync> = match config.db {
            #[cfg(feature = "sled")]
            Some(DatabaseConfig::Sled(sled)) => Box::new(sled::Sled::new(sled)?),
            #[cfg(feature = "aws")]
            Some(DatabaseConfig::DynamoDb(dynamodb)) => Box::new(
                dynamodb::DynamoDb::new(dynamodb)
                    .await
                    .map_err(|e| StorageError::StorageInitError(e))?,
            ),
            Some(DatabaseConfig::InMemory) => Box::new(InMemoryDb::new().unwrap()), // unwrap OK: cannot fail
            _ => {
                return Err(StorageError::NoStorageConfigured);
            }
        };

        let shared_dbs = match config.shared_dbs {
            None => None,
            Some(shared_dbs) => {
                let results = join_all(shared_dbs.into_iter().map(|(db_name, db_config)| {
                    init_shared_db(db_name, db_config, database.as_ref())
                }))
                .await;
                Some(results.into_iter().collect::<Result<HashMap<_, _>, _>>()?)
            }
        };

        Ok(Storage {
            database,
            shared_dbs,
            storage_counters: Mutex::new(HashMap::new()),
        })
    }

    /// Return the byte counter for a storage namespace.
    ///
    /// Every live version of a rule writing to the same namespace receives the
    /// same counter, so a version that is still running after a reload cannot
    /// spend the limit twice or drive a delete below zero.
    ///
    /// The second element is `true` when no live version holds a counter for
    /// this namespace yet, which tells the caller it is safe (and necessary) to
    /// initialise the counter from the backing store: there is nothing in flight
    /// whose increments a recount could race with.
    pub(crate) fn storage_counter(&self, namespace: &str) -> (Arc<RwLock<u64>>, bool) {
        let mut counters = self
            .storage_counters
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        // Forget counters that no loaded module references any more so the map
        // does not grow with every removed rule.
        counters.retain(|_, counter| counter.strong_count() > 0);

        if let Some(counter) = counters.get(namespace).and_then(Weak::upgrade) {
            return (counter, false);
        }

        let counter = Arc::new(RwLock::new(0));
        counters.insert(namespace.to_string(), Arc::downgrade(&counter));
        (counter, true)
    }

    pub async fn insert(
        &self,
        namespace: String,
        key: String,
        value: Vec<u8>,
    ) -> Result<Option<Vec<u8>>, StorageError> {
        self.database.insert(namespace, key, value).await
    }

    pub async fn insert_batch(
        &self,
        namespace: String,
        items: Vec<Item>,
    ) -> Result<(), StorageError> {
        self.database.insert_batch(namespace, items).await
    }

    pub async fn get(&self, namespace: &str, key: &str) -> Result<Option<Vec<u8>>, StorageError> {
        self.database.get(namespace, key).await
    }

    pub async fn delete(
        &self,
        namespace: &str,
        key: &str,
    ) -> Result<Option<Vec<u8>>, StorageError> {
        self.database.delete(namespace, key).await
    }

    pub async fn list_keys(
        &self,
        namespace: &str,
        prefix: Option<&str>,
    ) -> Result<Vec<String>, StorageError> {
        self.database.list_keys(namespace, prefix).await
    }

    pub async fn fetch_all(
        &self,
        namespace: &str,
        prefix: Option<&str>,
    ) -> Result<Vec<(String, Option<Vec<u8>>)>, StorageError> {
        self.database.fetch_all(namespace, prefix).await
    }

    pub async fn get_namespace_byte_size(&self, namespace: &str) -> Result<u64, StorageError> {
        self.database.get_namespace_byte_size(namespace).await
    }
}

/// Validates a shared DB name, reads its current byte size from storage, and builds a [`SharedDb`].
async fn init_shared_db(
    db_name: String,
    db_config: SharedDbConfig,
    database: &(dyn StorageProvider + Send + Sync),
) -> Result<(String, SharedDb), StorageError> {
    if db_name.ends_with(".wasm") {
        return Err(StorageError::SharedDbError(
            "The name of a shared DB must not end with .wasm".to_string(),
        ));
    }
    let used_storage = database
        .get_namespace_byte_size(&db_name)
        .await
        .map_err(|e| {
            StorageError::SharedDbError(format!("Could not count used storage in shared DB: {e}"))
        })?;
    let db = SharedDb {
        config: db_config,
        used_storage: Arc::new(RwLock::new(used_storage)),
    };
    Ok((db_name, db))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_versions_share_one_storage_counter() {
        let storage = Storage::new_in_memory();

        let (first, fresh) = storage.storage_counter("rule.wasm");
        assert!(fresh);

        // A version that is still running after a reload shares the counter.
        let (second, fresh) = storage.storage_counter("rule.wasm");
        assert!(!fresh);
        assert!(Arc::ptr_eq(&first, &second));

        // Once every version is gone, a re-added rule must start from a counter
        // that is initialised from the backing store again.
        drop(first);
        drop(second);
        let (_third, fresh) = storage.storage_counter("rule.wasm");
        assert!(fresh);
    }

    #[test]
    fn storage_counters_are_scoped_per_namespace() {
        let storage = Storage::new_in_memory();

        let (a, _) = storage.storage_counter("a.wasm");
        let (b, _) = storage.storage_counter("b.wasm");

        assert!(!Arc::ptr_eq(&a, &b));
    }
}
