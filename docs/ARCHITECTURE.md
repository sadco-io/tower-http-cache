# Architecture Overview

## Components
- `CacheLayer`: Tower layer wrapping inner services.
- `CacheService`: service implementation handling lookup, population, and response serialization.
- `CacheBackend` trait: abstract storage API with async `get`, `set`, `invalidate` methods.
- `CacheEntry`: encoded representation of cached responses (status, headers, body metadata, TTL).
- `KeyExtractor`: strategy object for deriving cache keys (path, query, custom closures).
- `KeyPolicy` (`key` module): decides per request, from `http::request::Parts` (method, URI, headers, extensions), whether the cache is used and how: `CacheDecision::Shared { key }`, `Scoped(ScopedKey)` or `Bypass(BypassReason)`. `KeyExtractor` is the method-and-URI special case and stays the default. `from_extension::<T: ScopedRequest>()` builds a policy from the extension authentication inserted.
- `VersionProvider` (`version` module): the authority for scoped keys' versions. Each group (for example a tenant) has a random epoch and per-scope `u64` revisions. `LocalVersionProvider` is the process-local implementation; shared deployments implement the trait over their own store (`docs/version-provider.md`).
- `InvalidationHandle` (`invalidation` module): validates and publishes `AdvanceBatch`es and epoch rotations.
- `ResponseAdmission` (`admission` module): the replaceable eligibility rule for storing scoped responses; the default requires the `CacheEligible` response extension.
- `CachePolicy`: ttl, negative ttl, stale-while-revalidate window, refresh-before threshold, body size limits, status/method/header filters, cache-control handling.
- Builder configuration (TTL, negative TTL, key extractor) exposed via `CacheLayer::builder`.
- `CacheCodec`: pluggable serialization strategy for the shared backends (default `PostcardCodec`).
- `codec::envelope`: the versioned header wrapped around every codec payload written to a shared backend. Normative reference for the wire format.

## Request Flow
`CacheService::call` splits the request into parts, decides synchronously, then
runs a `Pipeline` of stages:

1. **Decide.** The layer's own gates run first: cacheable method, request
   `Cache-Control`/`Pragma`, and the `BypassCache` extension. Then the
   `KeyPolicy` decides. A `Shared` decision keeps the cookie bypass.
2. **Version** (scoped only). Read the group's epoch and scope revisions from
   the `VersionProvider` under `version_timeout`, and derive the storage key:
   `thc:scoped:` + SHA-256 over namespace, application key, group, epoch and
   each sorted scope's revision. If the provider fails, times out or answers
   `Unverified`, the request bypasses and carries `CacheBypassed`.
3. **Chunk-cache hit.** Range requests are served from `ChunkCache` when it
   holds a usable entry.
4. **Lookup.** Backend `get`, freshness classification, optional single-flight
   (`StampedeGuard`), stale-while-revalidate, and the double-checked read after
   the lock is taken. A hit is usable only if the `Vary` digest, the shared
   credential rules and `Accept-Encoding` all match.
5. **Fetch.** Call the inner service. Range responses and streaming bodies the
   policy excludes pass through.
6. **Admit.**
   - Shared responses use `should_store_response` and `ttl_for`.
   - Scoped responses use the fixed scoped rules and `ResponseAdmission`, then
     `VersionProvider::is_current` on the snapshot from stage 2. A superseded
     fill skips storage. Its caller still receives the origin response.
7. **Store.** Populate the chunk cache, prepare the payload (compression, the
   header allowlist, the `Vary` digest), attach tags (shared only), call
   backend `set`, and record refresh metadata (shared only).

## Stampede Protection
By default, clones of one layer share a `DashMap` of per-key async mutexes.
The first caller fills the entry. Followers can serve a usable stale entry
or wait. The lookup in step 4 and lock acquisition are separate, so both
the owner and waiting followers recheck storage before fetching.
`coalesce_timeout` bounds the wait (shared defaults to unbounded, scoped to
5 s). A request's `CoalesceDeadline` can shorten it. On timeout the follower
fetches independently.

With `local_miss_coalescing(false)` the layer allocates no lock map, computes
no wait deadline and emits no coalescing timeout. After freshness classification,
only a usable fresh hit short-circuits. Other requests proceed directly to
fetch, including those in either refresh window. Admission and storage in
steps 6 and 7 are unchanged. The scoped check and backend write are separate
operations. A concurrent advance can leave a write under the old versioned
key. Readers using the new snapshot look up a different key.

## Backends
### In-Memory
- Powered by Moka TinyLFU cache.
- TTL enforced per entry; size bound via capacity.
- Stores serialized bytes; optional compression.

### Redis
- Uses `redis::aio::ConnectionManager`, which is `Clone` and internally multiplexed; the backend holds it directly rather than behind a mutex.
- `SETEX`/`GET` operations with TTL.
- Negative cache entries stored with special prefix.
- Values are envelope-framed codec payloads (see Serialization).
- Keeps no reverse tag index: `get_keys_by_tag` and `list_tags` return `CacheError::Unsupported`.

## Serialization

Two layers, deliberately separate. A `CacheCodec` turns a `CacheEntry` into bytes
and back and knows nothing about expiry; the envelope wraps that payload in a
versioned header carrying the timing metadata. Custom codecs implement only
`CacheCodec` — the envelope is applied by the backend.

### Wire format (normative)

Every value written to a shared backend by 0.6.0 and later is:

```
 offset  size  field             encoding                       notes
 ------  ----  ----------------  -----------------------------  --------------------------------
      0     3  MAGIC             0x54 0x48 0x43  ("THC")        constant
      3     1  FORMAT_VERSION    0x01                           bump only on envelope changes
      4     1  CODEC_ID          0x01 = postcard                0x02..=0x7F reserved for this crate
                                                                0x80..=0xFF free for user codecs
      5     8  expires_at_ms     u64 little-endian              ms since UNIX_EPOCH
     13     8  stale_until_ms    u64 little-endian              ms since UNIX_EPOCH
     21     N  payload           CacheCodec::encode(&entry)     N = buf.len() - 21
 ------  ----
     21        ENVELOPE_HEADER_LEN
```

There is no payload length field: the transport frames the value exactly, and
postcard detects truncation rather than parsing a partial buffer. `CODEC_ID` is
checked on read, so an entry written by one codec is reported as a miss rather
than handed to another. Putting the timestamps in the header rather than the
payload keeps `CacheCodec`'s signature free of expiry, lets timing be read
without invoking the codec, and removes the double encode 0.5.x performed on the
Redis path.

- Payload: `postcard`, carrying status, version, headers, body and tags.
- 0.5.x wrote a bare `bincode 1` record with no header and no tags. The
  `legacy-bincode1-read` feature supplies a hand-written reader for those bytes;
  it pulls no dependency and is removed in 0.7.0. Unrecognised bytes are a miss,
  logged and counted, never an error and never a delete.
- The header is also what makes rollback safe: a 0.5.x reader fails cleanly on
  0.6.0 bytes instead of silently accepting them and ignoring the remainder.

### Body handling
- Body capture uses `http_body_util::BodyExt` to collect bytes without blocking streaming use cases.
- Serialization safeguards: optional min/max body sizes, streaming allowance, and gzip compression via feature flag. Compression runs before encoding, so the codec sees already-compressed bytes.

## Policies
- TTL per route or default.
- Status code filters (e.g., cache 200/203/404 only).
- Header passthrough: optional allowlist for headers to cache/restore.
- Negative cache TTL for errors.
- Stale-while-revalidate: configurable window allowing stale responses while a single refresher repopulates the cache, with optional refresh-before threshold to trigger proactive refresh.
- Cache policy knobs: respect Cache-Control headers, limit cacheable body sizes, allow custom method predicates and header allowlists.

## Scoped Caching
- **Coherence by key, not deletion.** An advance changes the revisions read by
  every replica, so every replica derives new keys. Superseded entries stay in
  L1 and L2 until TTL or eviction removes them, but nothing can reach them.
- **Provider invariants** (`version` module docs, checked by the
  `conformance` feature): revisions never decrease within an epoch; batches
  apply atomically; retired epochs apply nothing; epochs are never reused;
  readers never create epochs; `advance` is durable before it returns;
  unverifiable state reads as `Unverified`.
- **The `Vary` digest.** Entries whose `Vary` names request headers other
  than `Accept-Encoding`, `Cookie` and `Authorization` carry a SHA-256 digest
  of those request values. It is stored in the crate-internal
  `:thc-vary-digest` pseudo-header, which is never emitted. Hits compare it.
- **Redaction.** Scoped requests never log their URI. Scoped keys are logged
  as an 8-character digest prefix. Scoped requests skip ML events, tag
  indexing and auto-refresh.

## Observability
- `tower_http_cache.decision{outcome, reason}` per request;
  `version_provider.read_seconds` and `check_seconds` histograms;
  `version_provider.error{op, kind}` and `unverified{reason}`;
  `scoped.admission_rejected{reason}` and `scoped.fill_discarded{reason}`;
  `invalidation.outcome{result}` and `invalidation.delay_seconds`;
  `coalesce_timeout`.
- Emit metrics: hits, misses, stale served, write errors.
- Optional tracing spans with key hash (not raw key) for privacy.
- Event hooks (Rust callbacks) for custom logging or invalidation triggers.
- Observability hooks: optional metrics (hits/misses/stale/store) and tracing spans around cache operations.

## Failure Handling
- Backend failure falls back to pass-through (no cache); optionally mark degraded mode.
- Provide circuit-breaker style fallback for persistent backend failures.

## Extensibility
- Public traits enable external backends.
- Feature flags control optional deps (serde, Redis, metrics) and the 0.5.x legacy reader.
- Potential integration with future load-shed layer via shared signals.
