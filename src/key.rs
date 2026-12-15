//! Request-level cache decisions.
//!
//! A [`KeyPolicy`] looks at a request's [`Parts`] -- method, URI, headers and
//! the **extensions** set by middleware that ran before the cache layer -- and
//! returns a [`CacheDecision`]: use the shared cache under a key, use it under
//! a version-checked [`ScopedKey`], or bypass it.
//!
//! [`KeyExtractor`](crate::layer::KeyExtractor) is a `KeyPolicy` that only
//! reads the method and URI, and stays the default. Closures of the form
//! `Fn(&Parts) -> CacheDecision` are policies too.
//!
//! # Layer order for scoped caching
//!
//! A scoped key policy reads what authentication put on the request, and a
//! hit never reaches the handler. From the outside in, the stack must be:
//!
//! 1. authentication, which verifies the caller and inserts the extension the
//!    key policy reads;
//! 2. per-route authorization, **as a layer**: an extractor or a check inside
//!    the handler is skipped on every hit;
//! 3. any layer that adapts responses for clients (outward headers, masking
//!    for one caller), so hits and misses get the same treatment;
//! 4. the [`CacheLayer`](crate::CacheLayer);
//! 5. the handler, which marks responses that may be shared with
//!    [`CacheEligible`](crate::admission::CacheEligible).
//!
//! With [`from_extension`], a cache layer placed before authentication finds
//! no extension and bypasses, so a misordered stack stops caching instead of
//! sharing responses. `examples/axum_scoped.rs` shows the full stack.
//!
//! # Trust
//!
//! Request extensions can only be set by code running in the same process,
//! never by a client, which makes them the right carrier for decisions made
//! by authentication or authorization middleware. Headers, by contrast, are
//! whatever the client sent: a policy must never derive who may share a
//! cached response from a raw cookie, bearer token or identity header.

use std::marker::PhantomData;

use http::request::Parts;

use crate::version::{GroupId, ScopeId};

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

/// A request extension, set by authentication middleware, that knows the
/// cache decision for the requests it is attached to.
///
/// Use it with [`from_extension`], the recommended way to build a scoped key
/// policy: the identity it keys by is whatever the authentication layer
/// verified, never a raw header.
pub trait ScopedRequest: Send + Sync + 'static {
    /// The cache decision for `request`, which carries this extension.
    fn cache_decision(&self, request: &Parts) -> CacheDecision;
}

/// A [`KeyPolicy`] that delegates to the [`ScopedRequest`] extension `T`.
///
/// Requests without the extension bypass the cache with
/// [`BypassReason::MISSING_CONTEXT`], so a stack where the cache layer runs
/// before authentication degrades to no caching instead of sharing
/// responses.
///
/// ```
/// use http::request::Parts;
/// use tower_http_cache::key::{CacheDecision, ScopedKey, ScopedRequest, from_extension};
///
/// #[derive(Clone)]
/// struct Caller {
///     tenant: String,
///     permission_set: String,
/// }
///
/// impl ScopedRequest for Caller {
///     fn cache_decision(&self, request: &Parts) -> CacheDecision {
///         let path = request.uri.path();
///         CacheDecision::scoped(
///             ScopedKey::new(self.tenant.as_str(), format!("{path}|{}", self.permission_set))
///                 .scope(format!("record:{path}"))
///                 .scope(format!("permissions:{}", self.permission_set)),
///         )
///     }
/// }
///
/// let policy = from_extension::<Caller>();
/// # let _ = policy;
/// ```
pub fn from_extension<T: ScopedRequest>() -> FromExtension<T> {
    FromExtension(PhantomData)
}

/// The [`KeyPolicy`] returned by [`from_extension`].
pub struct FromExtension<T>(PhantomData<fn() -> T>);

impl<T> Clone for FromExtension<T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T> Copy for FromExtension<T> {}

impl<T> std::fmt::Debug for FromExtension<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("FromExtension")
    }
}

impl<T: ScopedRequest> KeyPolicy for FromExtension<T> {
    fn decide(&self, request: &Parts) -> CacheDecision {
        match request.extensions.get::<T>() {
            Some(context) => context.cache_decision(request),
            None => CacheDecision::bypass(BypassReason::MISSING_CONTEXT),
        }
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
    /// Use the cache under a key derived from `ScopedKey` and the current
    /// versions of its scopes, read from the layer's
    /// [`VersionProvider`](crate::version::VersionProvider) on every request.
    ///
    /// Scoped requests skip the shared-cache `Cookie`/`Authorization` rules --
    /// the key itself partitions who may share a response -- and are stored
    /// only under the scoped admission rules. Without a version provider, or
    /// when it cannot vouch for the versions, the request bypasses the cache
    /// and carries [`CacheBypassed`] to the inner service.
    Scoped(ScopedKey),
    /// Skip both lookup and storage for this request.
    Bypass(BypassReason),
}

impl CacheDecision {
    /// Use the cache under `key` with the shared-cache rules.
    pub fn shared(key: impl Into<String>) -> Self {
        Self::Shared { key: key.into() }
    }

    /// Use the cache under a version-checked scoped key.
    pub fn scoped(key: ScopedKey) -> Self {
        Self::Scoped(key)
    }

    /// Skip the cache for this request.
    pub fn bypass(reason: BypassReason) -> Self {
        Self::Bypass(reason)
    }
}

/// The identity of a scoped cache entry: one consistency group, an opaque
/// application key, and the scopes the response depends on.
///
/// - The **group** (for example a tenant) is the unit the version provider
///   reads and advances atomically.
/// - The **application key** distinguishes responses within the group. It
///   must capture everything the response varies on that is not a scope:
///   route, normalized query, representation, and who may see it (for
///   example a permission-set identifier taken from a request extension).
/// - Each **scope** is something the response depends on, such as a record
///   or a list. Advancing any of them changes the storage key.
///
/// None of these values appear in storage keys, logs or metrics: the layer
/// stores entries under a SHA-256 digest of them and their versions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopedKey {
    group: GroupId,
    app_key: String,
    scopes: Vec<ScopeId>,
}

impl ScopedKey {
    /// Creates a key in `group` with no scopes.
    pub fn new(group: impl Into<GroupId>, app_key: impl Into<String>) -> Self {
        Self {
            group: group.into(),
            app_key: app_key.into(),
            scopes: Vec::new(),
        }
    }

    /// Adds a scope the response depends on.
    pub fn scope(mut self, scope: impl Into<ScopeId>) -> Self {
        let scope = scope.into();
        if let Err(at) = self.scopes.binary_search(&scope) {
            self.scopes.insert(at, scope);
        }
        self
    }

    /// Adds several scopes.
    pub fn scopes<I>(self, scopes: I) -> Self
    where
        I: IntoIterator,
        I::Item: Into<ScopeId>,
    {
        scopes.into_iter().fold(self, Self::scope)
    }

    /// The consistency group.
    pub fn group(&self) -> &GroupId {
        &self.group
    }

    /// The application key.
    pub fn app_key(&self) -> &str {
        &self.app_key
    }

    /// The scopes, sorted and without duplicates.
    pub fn scope_ids(&self) -> &[ScopeId] {
        &self.scopes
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
    /// A scoped request reached a layer with no version provider.
    pub const NO_VERSION_PROVIDER: Self = Self("no_version_provider");
    /// The version provider returned an error, or a snapshot that does not
    /// cover the request's group and scopes.
    pub const VERSION_ERROR: Self = Self("version_error");
    /// The version provider did not answer within the layer's timeout.
    pub const VERSION_TIMEOUT: Self = Self("version_timeout");
    /// The version provider could not vouch for the group's versions.
    pub const VERSION_UNVERIFIED: Self = Self("version_unverified");
    /// The cache policy does not cache the request's method.
    pub const METHOD: Self = Self("method");
    /// The request's `Cache-Control`/`Pragma` asked not to use stored
    /// responses.
    pub const REQUEST_CACHE_CONTROL: Self = Self("request_cache_control");
    /// A shared request carried a cookie under `CookiePolicy::Bypass`.
    pub const COOKIE: Self = Self("cookie");
    /// A shared key used the prefix reserved for scoped entries.
    pub const RESERVED_KEY: Self = Self("reserved_key");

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

/// Request extension the cache layer inserts before calling the inner
/// service when a scoped request had to bypass the cache because its versions
/// could not be verified (no provider, an error, a timeout, or an
/// `Unverified` answer).
///
/// The response is neither looked up nor stored. Handlers that must not serve
/// possibly-stale data (for example from a read replica) can check for it and
/// apply their own read policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CacheBypassed {
    reason: BypassReason,
}

impl CacheBypassed {
    /// Creates the marker.
    pub const fn new(reason: BypassReason) -> Self {
        Self { reason }
    }

    /// Why the cache was bypassed.
    pub const fn reason(&self) -> BypassReason {
        self.reason
    }
}

/// Request extension bounding how long the request waits for another
/// request's in-flight fill of the same key. Past it, the request calls the
/// inner service itself.
///
/// It tightens, never loosens, the layer's
/// [`coalesce_timeout`](crate::layer::CacheLayerBuilder::coalesce_timeout).
/// Set it from middleware that knows the request's deadline. Ignored when
/// [`local_miss_coalescing`](crate::layer::CacheLayerBuilder::local_miss_coalescing) is off.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CoalesceDeadline(pub std::time::Instant);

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
    fn scoped_keys_sort_and_dedup_scopes() {
        let key = ScopedKey::new("g", "app").scopes(["b", "a", "b"]);
        assert_eq!(key.scope_ids(), &[ScopeId::new("a"), ScopeId::new("b")]);
        assert_eq!(key, ScopedKey::new("g", "app").scope("a").scope("b"));
    }

    #[test]
    fn reasons_are_static_labels() {
        assert_eq!(BypassReason::new("pending_write").as_str(), "pending_write");
        assert_eq!(BypassCache::default().reason(), BypassReason::APPLICATION);
        assert_eq!(BypassReason::MISSING_CONTEXT.to_string(), "missing_context");
    }
}
