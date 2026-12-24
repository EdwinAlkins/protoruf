//! Shared descriptor pool + per-type [`JsonCodec`] memoization for all bindings.

use crate::core;
use crate::json_codec::JsonCodec;
use crate::pool_cache;
use parking_lot::RwLock;
use prost_reflect::{DescriptorPool, MessageDescriptor};
use std::collections::HashMap;
use std::sync::Arc;

/// A decoded descriptor pool and the codecs of the message types used so far. Shared
/// between the resolvers and the free functions given the same descriptor bytes.
pub(crate) struct SharedPool {
    pool: DescriptorPool,
    codecs: RwLock<HashMap<String, Arc<JsonCodec>>>,
}

impl SharedPool {
    pub(crate) fn new(pool: DescriptorPool) -> Self {
        Self {
            pool,
            codecs: RwLock::new(HashMap::new()),
        }
    }

    pub(crate) fn codec(&self, message_type: &str) -> Result<Arc<JsonCodec>, String> {
        if let Some(codec) = self.codecs.read().get(message_type) {
            return Ok(codec.clone());
        }

        let mut codecs = self.codecs.write();
        if let Some(codec) = codecs.get(message_type) {
            return Ok(codec.clone());
        }

        let descriptor = core::get_message_descriptor(&self.pool, message_type)?;
        let codec = Arc::new(JsonCodec::new(descriptor));
        codecs.insert(message_type.to_string(), codec.clone());
        Ok(codec)
    }
}

/// A decoded descriptor pool with memoized message-type lookups.
pub struct DescriptorResolver {
    shared: Arc<SharedPool>,
}

impl DescriptorResolver {
    /// Decode (or reuse from the global pool cache) and wrap for repeated conversions.
    pub fn from_descriptor_bytes(bytes: &[u8]) -> Result<Self, String> {
        let shared = pool_cache::load_descriptor_pool_cached(bytes)?;
        Ok(Self { shared })
    }

    /// Resolve a message descriptor by fully-qualified name, caching the lookup.
    pub fn resolve(&self, message_type: &str) -> Result<MessageDescriptor, String> {
        Ok(self.codec(message_type)?.descriptor().clone())
    }

    /// The JSON codec of a message type, by fully-qualified name: the fastest way to
    /// convert many messages.
    pub fn codec(&self, message_type: &str) -> Result<Arc<JsonCodec>, String> {
        self.shared.codec(message_type)
    }
}
