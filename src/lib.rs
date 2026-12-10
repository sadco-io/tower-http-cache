//! Tower HTTP Cache
//! ==================
//!
//! `tower-http-cache` provides a composable caching layer for Tower-based services with
//! pluggable backends (in-memory, Redis, and more).
//!
//! The crate exposes a single [`CacheLayer`] that can be configured with
//! a variety of policies and storage backends. Most consumers will
//! start from [`CacheLayer::builder`] and choose an in-memory or Redis backend:
//!
//! ```no_run
//! use std::time::Duration;
//! use tower::{Service, ServiceBuilder, ServiceExt};
//! use tower_http_cache::prelude::*;
//!
//! # async fn run() -> Result<(), tower_http_cache::layer::BoxError> {
//! let layer = CacheLayer::builder(InMemoryBackend::new(1_000))
//!     .ttl(Duration::from_secs(30))
//!     .stale_while_revalidate(Duration::from_secs(10))
//!    .build();
//!
//! let mut svc = ServiceBuilder::new()
//!     .layer(layer)
//!     .service(tower::service_fn(|_req| async {
//!         Ok::<_, std::convert::Infallible>(http::Response::new(http_body_util::Full::from("ok")))
//!     }));
//!
//! let response = svc
//!     .ready()
//!     .await?
//!     .call(http::Request::new(()))
//!     .await?;
//! # drop(response);
//! # Ok(())
//! # }
//! ```
//!
//! ## Status
//! The project is under active development. The public API is not yet stabilized.

#[cfg(feature = "admin-api")]
pub mod admin;
pub mod admission;
pub mod backend;
pub mod chunks;
#[cfg(feature = "serde")]
pub mod codec;
#[cfg(feature = "conformance")]
pub mod conformance;
pub mod error;
pub mod invalidation;
pub mod key;
pub mod layer;
pub mod logging;
pub mod policy;
pub mod prelude;
pub mod range;
pub mod refresh;
pub mod request_id;
pub mod streaming;
pub mod tags;
/// UTC timestamp formatting. Private: replaces the former `chrono` dependency
/// and is not part of the public API.
mod time_fmt;
mod vary;
pub mod version;

pub use admission::{
    Admission, CacheEligible, CacheIneligible, RequireEligible, ResponseAdmission,
};
pub use chunks::{ChunkCache, ChunkCacheStats, ChunkMetadata, ChunkedEntry};
pub use error::BuildError;
pub use invalidation::{InvalidationError, InvalidationHandle};
pub use key::{
    BypassCache, BypassReason, CacheBypassed, CacheDecision, CoalesceDeadline, KeyPolicy,
    ScopedKey, ScopedRequest, from_extension,
};
pub use layer::{CacheLayer, CacheLayerBuilder, KeyExtractor};
#[cfg(feature = "serde")]
pub use logging::CacheEvent;
pub use logging::{CacheEventType, MLLoggingConfig};
pub use policy::CookiePolicy;
pub use range::{RangeHandling, RangeRequest};
pub use request_id::RequestId;
pub use streaming::{StreamingDecision, StreamingPolicy};
pub use tags::{TagIndex, TagPolicy};
pub use version::{
    AdvanceBatch, AdvanceOutcome, AdvanceReport, Epoch, GroupId, LocalVersionProvider, Revision,
    RotateOutcome, ScopeId, VersionError, VersionProvider, VersionRead, VersionSnapshot,
};

#[cfg(feature = "admin-api")]
pub use admin::{AdminConfig, AdminError, AdminState};
