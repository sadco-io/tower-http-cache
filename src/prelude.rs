//! Re-exports for consumers who prefer a single import.
//!
//! ```no_run
//! use tower_http_cache::prelude::*;
//! # use std::time::Duration;
//! # let backend = InMemoryBackend::new(128);
//! let layer = CacheLayer::builder(backend)
//!     .ttl(Duration::from_secs(30))
//!     .build();
//! ```

pub use crate::admission::{Admission, CacheEligible, CacheIneligible, ResponseAdmission};
#[cfg(feature = "in-memory")]
pub use crate::backend::memory::InMemoryBackend;
pub use crate::backend::multi_tier::MultiTierBackend;
#[cfg(feature = "redis-backend")]
pub use crate::backend::redis::RedisBackend;
pub use crate::backend::{CacheBackend, CacheEntry};
pub use crate::chunks::{ChunkCache, ChunkCacheStats, ChunkMetadata, ChunkedEntry};
#[cfg(feature = "serde")]
pub use crate::codec::{CacheCodec, PostcardCodec};
pub use crate::invalidation::InvalidationHandle;
pub use crate::key::{
    BypassCache, BypassReason, CacheBypassed, CacheDecision, CoalesceDeadline, KeyPolicy,
    ScopedKey, ScopedRequest, from_extension,
};
pub use crate::layer::{CacheLayer, CacheLayerBuilder, KeyExtractor};
#[cfg(feature = "serde")]
pub use crate::logging::CacheEvent;
pub use crate::logging::{CacheEventType, MLLoggingConfig};
pub use crate::policy::{CachePolicy, CompressionConfig, CompressionStrategy, CookiePolicy};
pub use crate::range::{RangeHandling, RangeRequest};
pub use crate::streaming::{StreamingDecision, StreamingPolicy};
pub use crate::tags::{TagIndex, TagPolicy};
pub use crate::version::{
    AdvanceBatch, Epoch, GroupId, LocalVersionProvider, Revision, ScopeId, VersionProvider,
};
