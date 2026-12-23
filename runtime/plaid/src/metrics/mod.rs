use std::any::{Any, TypeId};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::string::FromUtf8Error;
use std::sync::{Arc, Mutex};

use prometheus::core::Collector;
use prometheus::{Encoder, Registry, TextEncoder};
use serde::Deserialize;

#[derive(Debug)]
pub enum EncodeError {
    Prometheus(prometheus::Error),
    Utf8(FromUtf8Error),
}

impl std::fmt::Display for EncodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Prometheus(e) => write!(f, "{e}"),
            Self::Utf8(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for EncodeError {}

#[derive(Deserialize)]
pub struct MetricsConfiguration {
    /// The address and port to listen on for Prometheus metrics scraping.
    pub listen_address: SocketAddr,
}

pub(crate) trait LabelSet<const N: usize> {
    const NAMES: [&'static str; N];
    fn values(&self) -> [&str; N];
}

/// A generic handle to the Prometheus metrics registry.
///
/// Subsystems register their own collectors (pull) or counters/gauges (push)
/// with this handle. The metrics module itself has no domain knowledge.
///
/// Typed collectors are registered with the crate's
/// `register_*_with_registry!` macros against [`MetricsHandle::registry`].
/// `register` stays for custom `Collector` implementations such as
/// `QueueMetrics` and for the collectors in `ModuleExecutionMetrics`.
pub struct MetricsHandle {
    registry: Registry,
    encoder: TextEncoder,
    shared: Mutex<HashMap<TypeId, Arc<dyn Any + Send + Sync>>>,
}

impl MetricsHandle {
    pub fn new() -> Self {
        Self {
            registry: Registry::new(),
            encoder: TextEncoder::new(),
            shared: Mutex::new(HashMap::new()),
        }
    }

    pub fn register(&self, collector: Box<dyn Collector>) -> Result<(), prometheus::Error> {
        self.registry.register(collector)
    }

    /// Return the shared value for `T` on this handle, creating it once with
    /// `create`. Components that update the same metric families obtain the
    /// same collector handles instead of registering duplicate families.
    pub(crate) fn shared<T, F>(&self, create: F) -> Result<Arc<T>, prometheus::Error>
    where
        T: Any + Send + Sync,
        F: FnOnce(&Self) -> Result<T, prometheus::Error>,
    {
        let mut shared = self
            .shared
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(existing) = shared.get(&TypeId::of::<T>()) {
            if let Ok(existing) = existing.clone().downcast::<T>() {
                return Ok(existing);
            }
        }
        let value = Arc::new(create(self)?);
        shared.insert(TypeId::of::<T>(), value.clone());
        Ok(value)
    }

    pub fn encode(&self) -> Result<String, EncodeError> {
        let metric_families = self.registry.gather();
        let mut buffer = Vec::new();
        self.encoder
            .encode(&metric_families, &mut buffer)
            .map_err(EncodeError::Prometheus)?;
        String::from_utf8(buffer).map_err(EncodeError::Utf8)
    }

    /// The registry this handle wraps, for constructing collectors with the
    /// `register_*_with_registry!` macros.
    pub fn registry(&self) -> &Registry {
        &self.registry
    }
}
