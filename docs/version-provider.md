# Implementing a version provider

Scoped caching (`CacheDecision::Scoped`) stores each response under a key
derived from the current **versions** of what it depends on. A
`VersionProvider` is the authority for those versions. The cache layer reads
it on every scoped request, and folds the group's epoch and each scope's
revision into the storage key. When a write advances a scope, every replica
that reads the same authority starts deriving new keys at once. Older entries,
whether in a replica's memory or in a shared cache server, become unreachable
and expire through TTL and eviction. There is no fan-out, notification or
scan.

The crate ships `LocalVersionProvider`, which is process-local. It suits
tests, single replicas and examples. Replicas that share cache entries need a
provider that they all read, backed by a durable store. This guide describes
one: a relational schema, and the statements each method runs.

## The contract

The [`version` module documentation](https://docs.rs/tower-http-cache/latest/tower_http_cache/version/)
lists nine invariants. In short:

1. Within an epoch, a scope's revision never decreases.
2. A batch applies atomically.
3. A batch for a retired epoch applies nothing.
4. A read is a consistent cut.
5. Epochs are never reused, and rotation is a compare-and-set.
6. A group without an epoch reads as `Unverified`.
7. Revisions are only discarded by rotation, and a missing scope reads as 0.
8. `advance` returns only after the batch is durable.
9. Anything the provider can't vouch for reads as `Unverified`.

Coherence follows from these. A reader whose `read` observes an advance can
only compute post-advance keys, so it can never reach an entry stored under
older versions.

Run the conformance checks against a test instance of your store. They are
behind the `conformance` feature:

```rust
#[tokio::test]
async fn provider_conforms() {
    let provider = MyProvider::connect(&test_database_url()).await;
    tower_http_cache::conformance::check_provider(&provider, &unique_prefix())
        .await
        .unwrap();
}
```

## Where revisions come from

The application assigns a revision in **the same transaction as the write**
that changes the data. The revision comes from a counter that only grows
within the group's epoch. That can be a per-group sequence, or a global
commit sequence (gaps are fine). After the transaction commits, the
application publishes the revision with `InvalidationHandle::advance`. It does
this either directly or through an outbox that retries. Retries are safe:
repeating a batch reports `AlreadyCurrent`.

Related scopes changed by one write usually share one revision. A record's
detail and the lists it appears in are an example.

`Revision` is a `u64`. A signed 64-bit column (`BIGINT`) holds values up to
`i64::MAX`. Convert with `i64::try_from` and treat overflow as an error.

## Reference schema

```sql
-- One row per provisioned group. The epoch is the 16 bytes of Epoch::as_u128
-- (big-endian), stored as BINARY(16) or a UUID column.
CREATE TABLE cache_version_groups (
    group_id VARCHAR(255) NOT NULL PRIMARY KEY,
    epoch    BINARY(16)   NOT NULL
);

-- One row per scope that has advanced in an epoch.
CREATE TABLE cache_version_scopes (
    group_id VARCHAR(255) NOT NULL,
    epoch    BINARY(16)   NOT NULL,
    scope_id VARCHAR(255) NOT NULL,
    revision BIGINT       NOT NULL CHECK (revision >= 0),
    PRIMARY KEY (group_id, epoch, scope_id)
);
```

The epoch is part of the scope key. A rotation therefore never has to touch
scope rows: rows of a retired epoch are unreachable, and you can delete them
whenever convenient:

```sql
DELETE FROM cache_version_scopes s
WHERE NOT EXISTS (
    SELECT 1 FROM cache_version_groups g
    WHERE g.group_id = s.group_id AND g.epoch = s.epoch
);
```

Scope rows accumulate within an epoch. Rotating a group's epoch resets them.
Plan the growth against how many distinct scopes the application advances.

The statements below use `ON CONFLICT` for upserts and `FOR SHARE`/`FOR
UPDATE` for row locks. Use your database's equivalents (`MERGE`,
`ON DUPLICATE KEY UPDATE`, locking hints).

## `read`

Run one statement, so the result is a consistent cut (invariant 4). If the
database doesn't give a single statement one snapshot, run it in a
transaction at `REPEATABLE READ` or stronger.

```sql
SELECT g.epoch, s.scope_id, s.revision
FROM cache_version_groups g
LEFT JOIN cache_version_scopes s
       ON s.group_id = g.group_id
      AND s.epoch    = g.epoch
      AND s.scope_id IN (:scopes)
WHERE g.group_id = :group;
```

- No row: the group has no epoch. Return `VersionRead::Unverified("no_epoch")`.
  Never create an epoch on a read (invariant 6).
- Otherwise build `VersionSnapshot::new(group, epoch, revisions)`. Include
  **every requested scope**, and give scopes without a row `Revision(0)`. The
  layer treats a snapshot that is missing a requested scope as an error, and
  bypasses the cache.

Read from the primary, or from a replica that you know has applied the latest
advance. A lagging replica returns old revisions, and old revisions make
superseded entries reachable again. If you can't tell whether the store is
current (during failover, recovery or a rebuild), return `Unverified`.

## `is_current`

The layer calls `is_current` before it publishes a fill. A response fetched
under versions that have since moved is returned to its caller but not
stored. The default implementation repeats `read` and compares. A cheaper
override can answer with one statement that checks the epoch and looks for
any scope whose revision differs from the snapshot's. Join against a `VALUES`
list of the snapshot's `(scope_id, revision)` pairs, and treat missing rows as
0.

## `advance`

Run one transaction (invariants 1–3 and 8):

```sql
BEGIN;

-- Hold the group's epoch steady for the batch: a concurrent rotation waits.
SELECT epoch FROM cache_version_groups WHERE group_id = :group FOR SHARE;
-- No row, or epoch <> :batch_epoch:
--   ROLLBACK, and report RetiredEpoch { current } for every scope.

-- Current revisions of the batch's scopes, locked in a fixed order so that
-- concurrent batches cannot deadlock.
SELECT scope_id, revision
FROM cache_version_scopes
WHERE group_id = :group AND epoch = :batch_epoch AND scope_id IN (:scopes)
ORDER BY scope_id
FOR UPDATE;

-- Keep the greater revision of each scope.
INSERT INTO cache_version_scopes (group_id, epoch, scope_id, revision)
VALUES (:group, :batch_epoch, :scope, :revision), ...
ON CONFLICT (group_id, epoch, scope_id)
DO UPDATE SET revision = GREATEST(cache_version_scopes.revision, EXCLUDED.revision);

COMMIT;
```

Report one outcome per scope, in batch order. Use `Applied { previous }` when
the new revision is greater than the previous one, where a missing row counts
as 0. Otherwise use `AlreadyCurrent { current }`. Return only after `COMMIT`
succeeds. If the commit's outcome is unknown, return an error: the caller
retries, and the retry is safe.

## `rotate_epoch`

`rotate_epoch` is a compare-and-set on the group row (invariant 5). Use
`InvalidationHandle::rotate_epoch`, which generates a fresh random epoch.

```sql
BEGIN;
SELECT epoch FROM cache_version_groups WHERE group_id = :group FOR UPDATE;
-- expected_prior = None: the row must be absent. INSERT it with :next.
--   (A unique violation means another caller provisioned the group first:
--   report Conflict with its epoch.)
-- expected_prior = Some(e): the row must hold e, and :next must differ
--   from e. UPDATE cache_version_groups SET epoch = :next WHERE group_id = :group.
-- Anything else: Conflict { current }.
COMMIT;
```

Rotate a group's epoch when you provision the group, and whenever its
revisions can no longer be trusted to be complete. That includes restoring
the store from a backup, rebuilding it, or losing change events.

## Providers backed by a cache server

A provider can keep revisions in a cache server instead of the durable store,
but it must meet the same invariants. A cache server can lose acknowledged
writes when it restarts or fails over, and a lost advance makes superseded
entries reachable again. Such a provider needs a failover gate: after any
restart or failover, it answers `Unverified` until it has rebuilt or verified
its revisions against the durable source.

## Latency and load

Each scoped request makes one `read`, and each scoped miss also makes one
`is_current`. Both are primary-key lookups. The layer bounds each call with
`CacheLayerBuilder::version_timeout` (default 500 ms). A read that fails or
times out bypasses the cache and inserts `CacheBypassed` into the request; a
check that fails discards the fill. Size the connection pool for the scoped
request rate.

With the `metrics` feature, the layer records:
- `tower_http_cache.version_provider.read_seconds` and `check_seconds`
  histograms, for p95/p99;
- `tower_http_cache.version_provider.error{op, kind}` and `unverified{reason}`
  counters;
- `tower_http_cache.decision{outcome, reason}`, which shows how many
  requests used scoped keys and why the rest bypassed.

Measure these before you enable scoped caching broadly. `benches/scoped_latency.rs`
shows how provider latency adds to every scoped hit.
