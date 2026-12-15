# Security Policy

## Supported Versions

| Version | Supported | Notes |
|---------|-----------|-------|
| `0.10.x` | Yes | Current release line. Before 1.0, only the latest minor release line receives security fixes. |
| `< 0.10` | No | Upgrade to `0.10.x`. |

## Scope

`tower-http-cache` caches HTTP responses. Its components are `CacheLayer`,
`InMemoryBackend`, `RedisBackend` (`redis-backend`), `MultiTierBackend`,
`ChunkCache`, scoped caching (`key`, `version`, `admission`, `invalidation`)
and the optional `admin-api` handlers. It handles untrusted HTTP requests,
origin responses, and stored backend payloads (`codec::envelope` and
`PostcardCodec`).

### In scope

- **Cache-key confusion or poisoning.** This includes `Accept-Encoding`
  negotiation, reusing a stored response for a request whose values for the
  `Vary` request headers differ, and storing or serving `Vary: *` responses.
- **Violations of `Cache-Control` rules:** `no-store`, `no-cache` or `private`
  when `respect_cache_control` is enabled, and always for scoped responses.
- **Header stripping:** failure to strip `Set-Cookie` or hop-by-hop headers
  from stored entries.
- **Shared-cache credential rules:**
  - cache use for cookie-bearing requests under `CookiePolicy::Bypass`;
  - sharing responses to `Authorization`-bearing requests (or to cookie-bearing
    requests under `CookiePolicy::RequirePublic`) that lack `public`,
    `must-revalidate` or `s-maxage`.
- **Scoped caching:** any break of the guarantees in the threat model below.
- **Wire-envelope decoding:** panics, memory exhaustion or incorrect decoding
  of framed entries (`FORMAT_V1` / `FORMAT_V2` in `codec::envelope` and
  `PostcardCodec`) read from Redis or other backends.
- **`admin-api` authentication:** bypasses, missing handler-level enforcement,
  or timing leaks (`AdminConfig::validate_token`, `AdminState::authorize`,
  `admin::routes::validate_auth`, and `admin::routes::handle_*`).

### Out of scope

- **Deliberately weakened caller policies,** such as disabling
  `respect_cache_control`, setting `CookiePolicy::Ignore`, or disabling
  `AdminConfig::require_auth`.
- **Defects confined to caller-supplied implementations:** key extractors
  (`KeyExtractor::custom`), `KeyPolicy`, `ScopedRequest`, `ResponseAdmission`,
  `VersionProvider` or `CacheCodec`. That includes a provider that fails the
  `conformance` checks, and a key policy that derives identity from raw
  headers.
- **Application mistakes in scoped deployments:**
  - layers ordered against the documented order, such as authorization checked
    inside the handler;
  - marking data `CacheEligible` that must not be shared under its key;
  - sharing a `LocalVersionProvider`'s entries across processes.
- **Dependency vulnerabilities,** in crates such as `moka`, `redis`, `postcard`
  or `flate2`. These belong to the upstream dependency, though we will release
  an update when needed.

## Scoped caching threat model

Scoped caching shares responses to authenticated requests among callers that
derive the same `ScopedKey`. It is built for applications that hold
per-tenant and per-permission data.

**Trust boundaries.**
- *Request extensions* are trusted. Only code in the same process can set
  them, so they carry what authentication and authorization middleware
  verified.
- *Request headers* are untrusted. The crate never derives a scoped key from
  them: `from_extension` reads only the extension that authentication
  inserted.
- *The version provider* is trusted to keep the invariants in the `version`
  module docs.
- *The handler* is trusted to mark responses `CacheEligible` only when they
  may be shared under their key.

**What the crate guarantees.**
1. **Partitioning.** A scoped entry is only reachable by requests that derive
   the same namespace, application key, group and scopes, and that read the
   same epoch and revisions.
2. **Coherence.**
   - Once `InvalidationHandle::advance` (or `VersionProvider::advance`)
     returns, no request whose version read observes the advance can reach an
     entry stored under the older revisions. That holds on every replica that
     reads the same provider, in memory or in a shared backend, with no
     notification.
   - Rotating a group's epoch does the same for all of the group's entries.
3. **Guarded fills.** A response is stored only if the provider confirms,
   after the response was produced, that the versions it was fetched under are
   still current. The chunk cache is populated after the same check.
4. **Fail closed.** If the provider is missing, errors, times out or answers
   `Unverified`, the request neither reads nor writes the cache, and the inner
   service receives `CacheBypassed`. A missing key-policy context
   (`from_extension` without its extension) bypasses with `MISSING_CONTEXT`.
5. **Admission.** A scoped response is stored only if all of these hold:
   - It carries `CacheEligible` (or passes a custom `ResponseAdmission`) and
     no `CacheIneligible`.
   - Its status is 200, 203 or 204.
   - It has no `no-store`, `no-cache`, `private` or `Pragma: no-cache`, and
     no `Set-Cookie`.
   - Its `Vary` names neither `*`, `Cookie` nor `Authorization`.

   Denials (401, 403, 407) and errors are never stored.
6. **No identifiers at rest or in logs.**
   - Storage keys are SHA-256 digests of the namespace, application key,
     group, epoch and scope revisions.
   - Tracing never logs a scoped request's URI. Scoped keys appear only as an
     8-character digest prefix.
   - Metric labels are static strings.
   - Scoped requests emit no ML log events, are not tag-indexed and are never
     auto-refreshed.
7. **Namespace separation.** Shared keys can't address scoped entries: the
   `thc:scoped:` prefix is reserved.

**What the application must provide.**
- Authentication and route authorization, as layers outside `CacheLayer`.
  Hits never reach the handler.
- Masking that does not depend on the individual caller beyond what the
  application key captures.
- Revisions assigned in the same transaction as each write, and an advance
  published after commit.
- A provider whose reads are current. That means not a lagging replica, and
  `Unverified` during failover or rebuild.

## Advisories

For each security fix we publish a GitHub Security Advisory for
`tower-http-cache` and request a RustSec advisory. Fixed versions are listed
in the advisory and in [CHANGELOG.md](CHANGELOG.md).

## Reporting a Vulnerability

If you have discovered a security vulnerability in this project, please report
it privately. **Do not disclose it as a public issue.** This gives us time to
work with you to fix the issue before public exposure, reducing the chance that
the exploit will be used before a patch is released.

Please disclose it at [security advisory](https://github.com/sadco-io/tower-http-cache/security/advisories/new).

This project is maintained by a team of volunteers on a reasonable-effort basis.
As such, please give us at least 90 days to work on a fix before public exposure.
