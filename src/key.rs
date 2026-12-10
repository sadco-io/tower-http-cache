//! Request-level cache decisions.
//!
//! A [`KeyPolicy`] looks at a request's [`Parts`] -- method, URI, headers and
//! the **extensions** set by middleware that ran before the cache layer -- and
//! returns a [`CacheDecision`]: use the cache under a key, or bypass it.
//!
//! [`KeyExtractor`](crate::layer::KeyExtractor) is a `KeyPolicy` that only
//! reads the method and URI, and stays the default. Closures of the form
//! `Fn(&Parts) -> CacheDecision` are policies too.
//!
//! # Trust
//!
//! Request extensions can only be set by code running in the same process,
//! never by a client, which makes them the right carrier for decisions made
//! by authentication or authorization middleware. Headers, by contrast, are
//! whatever the client sent: a policy must never derive who may share a
//! cached response from a raw cookie, bearer token or identity header.

use http::request::Parts;

/// Decides, per request, whether and how the cache layer may be used.
///
/// The layer calls [`decide`](Self::decide) once per request, synchronously,
/// before any lookup. Work that needs I/O belongs in a middleware that runs
/// before the cache layer and records its result in a request extension.
///
/// The layer applies its own gates before consulting the policy: methods the
/// [`CachePolicy`](crate::policy::CachePolicy) does not cache, request
/// `Cache-Control: no-store`/`no-cache` (when respected) and the
/// [`BypassCache`] extension all bypass the cache without calling it.
pub trait KeyPolicy: Send + Sync + 'static {
    /// Returns the cache decision for a request.
    fn decide(&self, request: &Parts) -> CacheDecision;
}

impl<F> KeyPolicy for F
where
    F: Fn(&Parts) -> CacheDecision + Send + Sync + 'static,
{
    fn decide(&self, request: &Parts) -> CacheDecision {
        self(request)
    }
}

/// Outcome of a [`KeyPolicy`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum CacheDecision {
    /// Use the cache under `key` with the shared-cache rules: requests
    /// carrying `Authorization` (or a cookie, per
    /// [`CookiePolicy`](crate::policy::CookiePolicy)) only share responses
    /// that explicitly allow it.
    Shared {
        /// Cache key for the request.
        key: String,
    },
    /// Skip both lookup and storage for this request.
    Bypass(BypassReason),
}

impl CacheDecision {
    /// Use the cache under `key` with the shared-cache rules.
    pub fn shared(key: impl Into<String>) -> Self {
        Self::Shared { key: key.into() }
    }

    /// Skip the cache for this request.
    pub fn bypass(reason: BypassReason) -> Self {
        Self::Bypass(reason)
    }
}

/// Why a request bypassed the cache.
///
/// Backed by a `&'static str` so it can label metrics without ever carrying
/// request data, which keeps label cardinality bounded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct BypassReason(&'static str);

impl BypassReason {
    /// The request is not cacheable (method, missing key, and so on).
    pub const NOT_CACHEABLE: Self = Self("not_cacheable");
    /// The context a policy needs (typically a request extension set by
    /// authentication middleware) is missing.
    pub const MISSING_CONTEXT: Self = Self("missing_context");
    /// The application asked for a bypass, e.g. while a write is pending.
    pub const APPLICATION: Self = Self("application");

    /// Creates a reason with an application-defined, low-cardinality label.
    pub const fn new(label: &'static str) -> Self {
        Self(label)
    }

    /// Returns the label.
    pub const fn as_str(&self) -> &'static str {
        self.0
    }
}

impl std::fmt::Display for BypassReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

/// Request extension that makes the cache layer skip both lookup and storage.
///
/// Insert it from trusted middleware that runs before the cache layer -- for
/// example while a write that affects the response is pending and must not be
/// answered from, or stored into, the cache.
///
/// ```
/// use tower_http_cache::key::{BypassCache, BypassReason};
///
/// let mut request = http::Request::get("/orders/7").body(()).unwrap();
/// request
///     .extensions_mut()
///     .insert(BypassCache::new(BypassReason::new("pending_write")));
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BypassCache {
    reason: BypassReason,
}

impl BypassCache {
    /// Creates a bypass marker with the given reason.
    pub const fn new(reason: BypassReason) -> Self {
        Self { reason }
    }

    /// Returns the reason.
    pub const fn reason(&self) -> BypassReason {
        self.reason
    }
}

impl Default for BypassCache {
    fn default() -> Self {
        Self::new(BypassReason::APPLICATION)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closures_are_policies() {
        let policy = |parts: &Parts| CacheDecision::shared(parts.uri.path());
        let (parts, ()) = http::Request::get("/a?b=1").body(()).unwrap().into_parts();
        assert_eq!(policy.decide(&parts), CacheDecision::shared("/a"));
    }

    #[test]
    fn reasons_are_static_labels() {
        assert_eq!(BypassReason::new("pending_write").as_str(), "pending_write");
        assert_eq!(BypassCache::default().reason(), BypassReason::APPLICATION);
        assert_eq!(BypassReason::MISSING_CONTEXT.to_string(), "missing_context");
    }
}
