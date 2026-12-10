//! Version authority for scoped caching.
//!
//! A [`ScopedKey`] names one consistency **group** and
//! the **scopes** a response depends on. For every scoped request, the cache
//! layer asks a [`VersionProvider`] for the group's current [`Epoch`] and the
//! current [`Revision`] of each scope, and folds them into the storage key.
//! Advancing a scope's revision therefore makes every older entry unreachable,
//! on every replica that reads the same authority, with no notification and
//! no scan. A fill is published only if the versions it was fetched under are
//! still current.
//!
//! The provider is the authority: it must be shared by every replica that
//! shares cache entries, and it must keep the invariants below. The crate
//! ships [`LocalVersionProvider`], which is process-local, for tests, single
//! replicas and examples. Multi-replica deployments implement the trait over
//! their own durable store: see
//! [`docs/version-provider.md`](https://github.com/sadco-io/tower-http-cache/blob/master/docs/version-provider.md)
//! for a reference relational implementation, and the `conformance` feature
//! for checks of the invariants below.
//!
//! # Provider invariants
//!
//! 1. Within an epoch, a scope's revision never decreases. Advancing to a
//!    revision at or below the current one returns
//!    [`AdvanceOutcome::AlreadyCurrent`] and changes nothing.
//! 2. A batch applies atomically: a concurrent `read` sees all of it or none.
//! 3. A batch for an epoch that is not the group's current epoch returns
//!    [`AdvanceOutcome::RetiredEpoch`] for every scope and applies nothing.
//! 4. A `read` of one group is a consistent cut.
//! 5. Epochs are never reused. [`rotate_epoch`](VersionProvider::rotate_epoch)
//!    is a compare-and-set on the expected prior epoch; `None` initializes a
//!    group that has no epoch.
//! 6. A group without an epoch reads as [`VersionRead::Unverified`]. Readers
//!    never create epochs.
//! 7. Revisions are only discarded by an epoch rotation. A scope with no
//!    recorded revision reads as `Revision(0)` within the epoch.
//! 8. `advance` returns only after the authority has durably committed the
//!    batch.
//! 9. State the provider cannot verify (a gap in its source, a failover, a
//!    rebuild in progress) reads as [`VersionRead::Unverified`].

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, RwLock};
use std::time::SystemTime;

use sha2::{Digest, Sha256};

use crate::key::ScopedKey;

/// A consistency group, such as a tenant. Each [`ScopedKey`] belongs to
/// exactly one group; a batch of advances applies to one group atomically.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct GroupId(Arc<str>);

/// A dependency scope within a group, such as one record, one list or one
/// permission set. A response depends on every scope its key names.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ScopeId(Arc<str>);

macro_rules! id_type {
    ($ty:ident) => {
        impl $ty {
            /// Creates an identifier.
            pub fn new(id: impl Into<Arc<str>>) -> Self {
                Self(id.into())
            }

            /// Returns the identifier.
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl From<&str> for $ty {
            fn from(id: &str) -> Self {
                Self::new(id)
            }
        }

        impl From<String> for $ty {
            fn from(id: String) -> Self {
                Self::new(id)
            }
        }
    };
}

id_type!(GroupId);
id_type!(ScopeId);

/// Identifies one revision space of a group. A group's revisions are only
/// comparable within an epoch; rotating the epoch discards them all and makes
/// every entry stored under the old epoch unreachable.
///
/// Epochs are never reused (invariant 5). [`Epoch::generate`] draws a random
/// UUIDv4 value.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Epoch(u128);

impl Epoch {
    /// Generates a new random epoch.
    pub fn generate() -> Self {
        Self(uuid::Uuid::new_v4().as_u128())
    }

    /// Creates an epoch from a stored value.
    pub const fn from_u128(value: u128) -> Self {
        Self(value)
    }

    /// Returns the value to store.
    pub const fn as_u128(&self) -> u128 {
        self.0
    }
}

impl fmt::Debug for Epoch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Epoch({:032x})", self.0)
    }
}

impl fmt::Display for Epoch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:032x}", self.0)
    }
}

/// A scope's revision within an epoch. Revisions only move forward
/// (invariant 1); related scopes changed by one write usually share one.
///
/// Stores that use signed 64-bit integers (such as SQL `BIGINT`) can hold
/// revisions up to `i64::MAX`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Revision(pub u64);

/// One consistent read of a group: its epoch and the revisions of the
/// requested scopes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VersionSnapshot {
    group: GroupId,
    epoch: Epoch,
    revisions: Vec<(ScopeId, Revision)>,
}

impl VersionSnapshot {
    /// Creates a snapshot. Scopes are sorted; if a scope appears more than
    /// once, the greatest revision is kept.
    pub fn new(
        group: GroupId,
        epoch: Epoch,
        revisions: impl IntoIterator<Item = (ScopeId, Revision)>,
    ) -> Self {
        let mut revisions: Vec<_> = revisions.into_iter().collect();
        revisions.sort_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)));
        revisions.dedup_by(|later, earlier| later.0 == earlier.0);
        Self {
            group,
            epoch,
            revisions,
        }
    }

    /// The group this snapshot was read from.
    pub fn group(&self) -> &GroupId {
        &self.group
    }

    /// The group's epoch at the time of the read.
    pub fn epoch(&self) -> Epoch {
        self.epoch
    }

    /// The scopes read and their revisions, sorted by scope.
    pub fn revisions(&self) -> &[(ScopeId, Revision)] {
        &self.revisions
    }

    /// The revision read for `scope`, if it was part of the read.
    pub fn revision(&self, scope: &ScopeId) -> Option<Revision> {
        self.revisions
            .binary_search_by(|(s, _)| s.cmp(scope))
            .ok()
            .map(|i| self.revisions[i].1)
    }

    /// Whether this snapshot is a read of `key`'s group covering every scope
    /// the key depends on.
    pub(crate) fn covers(&self, key: &ScopedKey) -> bool {
        self.group == *key.group()
            && key
                .scope_ids()
                .iter()
                .all(|scope| self.revision(scope).is_some())
    }
}

/// Result of [`VersionProvider::read`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum VersionRead {
    /// The authority vouches for these versions.
    Current(VersionSnapshot),
    /// The authority cannot vouch for the group's versions right now (no
    /// epoch, a failover, a rebuild). The request bypasses the cache. The
    /// label must be a low-cardinality constant.
    Unverified(&'static str),
}

/// Error returned by a [`VersionProvider`].
///
/// The cache layer never turns it into an error response: a failed read
/// bypasses the cache, and a failed check discards the fill.
pub struct VersionError {
    source: Box<dyn std::error::Error + Send + Sync>,
}

impl VersionError {
    /// Wraps an error from the provider's store.
    pub fn new(source: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> Self {
        Self {
            source: source.into(),
        }
    }
}

impl fmt::Debug for VersionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VersionError")
            .field("source", &self.source)
            .finish()
    }
}

impl fmt::Display for VersionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "version provider error: {}", self.source)
    }
}

impl std::error::Error for VersionError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&*self.source)
    }
}

/// Revisions to publish for one group, tagged with the epoch they were
/// assigned in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdvanceBatch {
    group: GroupId,
    epoch: Epoch,
    scopes: Vec<(ScopeId, Revision)>,
    committed_at: Option<SystemTime>,
}

impl AdvanceBatch {
    /// Starts a batch for `group` in `epoch`.
    pub fn new(group: impl Into<GroupId>, epoch: Epoch) -> Self {
        Self {
            group: group.into(),
            epoch,
            scopes: Vec::new(),
            committed_at: None,
        }
    }

    /// Advances `scope` to `revision`.
    pub fn scope(mut self, scope: impl Into<ScopeId>, revision: Revision) -> Self {
        self.scopes.push((scope.into(), revision));
        self
    }

    /// When the change was committed at its source, so the delay until it is
    /// published can be measured.
    pub fn committed_at(mut self, at: SystemTime) -> Self {
        self.committed_at = Some(at);
        self
    }

    /// The group.
    pub fn group(&self) -> &GroupId {
        &self.group
    }

    /// The epoch the revisions were assigned in.
    pub fn epoch(&self) -> Epoch {
        self.epoch
    }

    /// The scopes and their new revisions, in insertion order.
    pub fn scopes(&self) -> &[(ScopeId, Revision)] {
        &self.scopes
    }

    /// When the change was committed at its source, if known.
    pub fn commit_time(&self) -> Option<SystemTime> {
        self.committed_at
    }
}

/// What an advance did to one scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum AdvanceOutcome {
    /// The revision moved forward from `previous`.
    Applied {
        /// The revision before the advance.
        previous: Revision,
    },
    /// The scope was already at or beyond the requested revision, which is
    /// what a retried or reordered event sees. Nothing changed.
    AlreadyCurrent {
        /// The scope's revision.
        current: Revision,
    },
    /// The batch's epoch is not the group's current epoch. Nothing in the
    /// batch was applied.
    RetiredEpoch {
        /// The group's current epoch, if it has one.
        current: Option<Epoch>,
    },
}

/// Per-scope outcomes of one [`AdvanceBatch`], in batch order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdvanceReport {
    outcomes: Vec<(ScopeId, AdvanceOutcome)>,
}

impl AdvanceReport {
    /// Creates a report.
    pub fn new(outcomes: Vec<(ScopeId, AdvanceOutcome)>) -> Self {
        Self { outcomes }
    }

    /// A report for a batch whose epoch is retired: every scope gets
    /// [`AdvanceOutcome::RetiredEpoch`].
    pub fn retired_epoch(batch: &AdvanceBatch, current: Option<Epoch>) -> Self {
        Self::new(
            batch
                .scopes()
                .iter()
                .map(|(scope, _)| (scope.clone(), AdvanceOutcome::RetiredEpoch { current }))
                .collect(),
        )
    }

    /// The outcomes, in batch order.
    pub fn outcomes(&self) -> &[(ScopeId, AdvanceOutcome)] {
        &self.outcomes
    }
}

/// Result of [`VersionProvider::rotate_epoch`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum RotateOutcome {
    /// The group now uses the new epoch.
    Rotated {
        /// The epoch it replaced, if the group had one.
        previous: Option<Epoch>,
    },
    /// The group's epoch was not the expected prior epoch. Nothing changed.
    Conflict {
        /// The group's current epoch, if it has one.
        current: Option<Epoch>,
    },
}

/// The authority for scope revisions. See the [module docs](self) for the
/// invariants every implementation must keep.
pub trait VersionProvider: Send + Sync + 'static {
    /// One batched, authoritative read of `group`'s epoch and the current
    /// revision of each of `scopes` (`Revision(0)` for a scope never
    /// advanced in the epoch). The snapshot must cover every requested scope.
    fn read(
        &self,
        group: &GroupId,
        scopes: &[ScopeId],
    ) -> impl Future<Output = Result<VersionRead, VersionError>> + Send;

    /// Whether `snapshot` is still current: same epoch, same revisions. The
    /// layer calls this before publishing a fill. The default re-reads and
    /// compares; stores with a cheaper conditional check should override it.
    fn is_current(
        &self,
        snapshot: &VersionSnapshot,
    ) -> impl Future<Output = Result<bool, VersionError>> + Send {
        async move {
            let scopes: Vec<ScopeId> = snapshot
                .revisions()
                .iter()
                .map(|(scope, _)| scope.clone())
                .collect();
            match self.read(snapshot.group(), &scopes).await? {
                VersionRead::Current(now) => Ok(now == *snapshot),
                VersionRead::Unverified(_) => Ok(false),
            }
        }
    }

    /// Applies a batch atomically and returns once it is durable
    /// (invariants 1--3 and 8).
    fn advance(
        &self,
        batch: &AdvanceBatch,
    ) -> impl Future<Output = Result<AdvanceReport, VersionError>> + Send;

    /// Replaces `group`'s epoch with `next` if its current epoch is
    /// `expected_prior` (`None`: the group has no epoch yet). All revisions of
    /// the old epoch are discarded (invariants 5 and 7).
    fn rotate_epoch(
        &self,
        group: &GroupId,
        expected_prior: Option<Epoch>,
        next: Epoch,
    ) -> impl Future<Output = Result<RotateOutcome, VersionError>> + Send;
}

impl<P: VersionProvider> VersionProvider for Arc<P> {
    fn read(
        &self,
        group: &GroupId,
        scopes: &[ScopeId],
    ) -> impl Future<Output = Result<VersionRead, VersionError>> + Send {
        (**self).read(group, scopes)
    }

    fn is_current(
        &self,
        snapshot: &VersionSnapshot,
    ) -> impl Future<Output = Result<bool, VersionError>> + Send {
        (**self).is_current(snapshot)
    }

    fn advance(
        &self,
        batch: &AdvanceBatch,
    ) -> impl Future<Output = Result<AdvanceReport, VersionError>> + Send {
        (**self).advance(batch)
    }

    fn rotate_epoch(
        &self,
        group: &GroupId,
        expected_prior: Option<Epoch>,
        next: Epoch,
    ) -> impl Future<Output = Result<RotateOutcome, VersionError>> + Send {
        (**self).rotate_epoch(group, expected_prior, next)
    }
}

pub(crate) type DynFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Object-safe view of the read side of a [`VersionProvider`], so the layer
/// can hold any provider without a type parameter.
pub(crate) trait DynVersionProvider: Send + Sync {
    fn read_dyn<'a>(
        &'a self,
        group: &'a GroupId,
        scopes: &'a [ScopeId],
    ) -> DynFuture<'a, Result<VersionRead, VersionError>>;

    fn is_current_dyn<'a>(
        &'a self,
        snapshot: &'a VersionSnapshot,
    ) -> DynFuture<'a, Result<bool, VersionError>>;
}

impl<P: VersionProvider> DynVersionProvider for P {
    fn read_dyn<'a>(
        &'a self,
        group: &'a GroupId,
        scopes: &'a [ScopeId],
    ) -> DynFuture<'a, Result<VersionRead, VersionError>> {
        Box::pin(self.read(group, scopes))
    }

    fn is_current_dyn<'a>(
        &'a self,
        snapshot: &'a VersionSnapshot,
    ) -> DynFuture<'a, Result<bool, VersionError>> {
        Box::pin(self.is_current(snapshot))
    }
}

/// Prefix of every scoped storage key. Shared keys may not use it.
pub(crate) const SCOPED_KEY_PREFIX: &str = "thc:scoped:";

/// Domain separator of the scoped storage-key derivation.
const SCOPED_KEY_DOMAIN: &[u8] = b"thc/scoped/v1";

/// Derives the storage key of a scoped request:
///
/// `SHA-256("thc/scoped/v1" ‖ lp(namespace) ‖ lp(app_key) ‖ lp(group) ‖
/// epoch ‖ for each scope, sorted: lp(scope) ‖ be_u64(revision))`
///
/// where `lp` is a big-endian `u64` length prefix. Identifiers never appear
/// in the key; any change of epoch or revision yields a different key.
pub(crate) fn scoped_storage_key(
    namespace: &str,
    key: &ScopedKey,
    snapshot: &VersionSnapshot,
) -> String {
    fn lp(hasher: &mut Sha256, bytes: &[u8]) {
        hasher.update((bytes.len() as u64).to_be_bytes());
        hasher.update(bytes);
    }

    let mut hasher = Sha256::new();
    hasher.update(SCOPED_KEY_DOMAIN);
    lp(&mut hasher, namespace.as_bytes());
    lp(&mut hasher, key.app_key().as_bytes());
    lp(&mut hasher, key.group().as_str().as_bytes());
    hasher.update(snapshot.epoch().as_u128().to_be_bytes());
    for scope in key.scope_ids() {
        lp(&mut hasher, scope.as_str().as_bytes());
        let revision = snapshot.revision(scope).unwrap_or_default();
        hasher.update(revision.0.to_be_bytes());
    }
    format!("{SCOPED_KEY_PREFIX}{}", hex::encode(hasher.finalize()))
}

/// A process-local [`VersionProvider`] for tests, single replicas and
/// examples.
///
/// Clones share state, so several cache layers in one process can share it.
/// It is **not** shared across processes and keeps nothing across restarts:
/// replicas that share cache entries (for example through Redis) need a
/// provider backed by a shared, durable store.
#[derive(Debug, Clone, Default)]
pub struct LocalVersionProvider {
    groups: Arc<RwLock<HashMap<GroupId, GroupState>>>,
}

#[derive(Debug, Default)]
struct GroupState {
    epoch: Option<Epoch>,
    revisions: HashMap<ScopeId, Revision>,
    used_epochs: HashSet<Epoch>,
}

impl LocalVersionProvider {
    /// Creates an empty provider. Groups have no epoch until
    /// [`rotate_epoch`](VersionProvider::rotate_epoch) or
    /// [`ensure_group`](Self::ensure_group) gives them one.
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns `group`'s epoch, giving it a new one first if it has none.
    pub fn ensure_group(&self, group: &GroupId) -> Epoch {
        let mut groups = self.groups.write().unwrap_or_else(|e| e.into_inner());
        let state = groups.entry(group.clone()).or_default();
        *state.epoch.get_or_insert_with(|| {
            let epoch = Epoch::generate();
            state.used_epochs.insert(epoch);
            epoch
        })
    }

    /// Returns `group`'s current epoch, if it has one.
    pub fn epoch(&self, group: &GroupId) -> Option<Epoch> {
        let groups = self.groups.read().unwrap_or_else(|e| e.into_inner());
        groups.get(group).and_then(|state| state.epoch)
    }
}

impl VersionProvider for LocalVersionProvider {
    async fn read(&self, group: &GroupId, scopes: &[ScopeId]) -> Result<VersionRead, VersionError> {
        let groups = self.groups.read().unwrap_or_else(|e| e.into_inner());
        let Some((state, epoch)) = groups
            .get(group)
            .and_then(|state| state.epoch.map(|epoch| (state, epoch)))
        else {
            return Ok(VersionRead::Unverified("no_epoch"));
        };
        let revisions = scopes.iter().map(|scope| {
            let revision = state.revisions.get(scope).copied().unwrap_or_default();
            (scope.clone(), revision)
        });
        Ok(VersionRead::Current(VersionSnapshot::new(
            group.clone(),
            epoch,
            revisions,
        )))
    }

    async fn is_current(&self, snapshot: &VersionSnapshot) -> Result<bool, VersionError> {
        let groups = self.groups.read().unwrap_or_else(|e| e.into_inner());
        let Some(state) = groups.get(snapshot.group()) else {
            return Ok(false);
        };
        Ok(state.epoch == Some(snapshot.epoch())
            && snapshot.revisions().iter().all(|(scope, revision)| {
                state.revisions.get(scope).copied().unwrap_or_default() == *revision
            }))
    }

    async fn advance(&self, batch: &AdvanceBatch) -> Result<AdvanceReport, VersionError> {
        let mut groups = self.groups.write().unwrap_or_else(|e| e.into_inner());
        let state = match groups.get_mut(batch.group()) {
            Some(state) if state.epoch == Some(batch.epoch()) => state,
            other => {
                let current = other.and_then(|state| state.epoch);
                return Ok(AdvanceReport::retired_epoch(batch, current));
            }
        };
        let outcomes = batch
            .scopes()
            .iter()
            .map(|(scope, revision)| {
                let current = state.revisions.entry(scope.clone()).or_default();
                let outcome = if *revision > *current {
                    let previous = *current;
                    *current = *revision;
                    AdvanceOutcome::Applied { previous }
                } else {
                    AdvanceOutcome::AlreadyCurrent { current: *current }
                };
                (scope.clone(), outcome)
            })
            .collect();
        Ok(AdvanceReport::new(outcomes))
    }

    async fn rotate_epoch(
        &self,
        group: &GroupId,
        expected_prior: Option<Epoch>,
        next: Epoch,
    ) -> Result<RotateOutcome, VersionError> {
        let mut groups = self.groups.write().unwrap_or_else(|e| e.into_inner());
        let state = groups.entry(group.clone()).or_default();
        if state.epoch != expected_prior {
            return Ok(RotateOutcome::Conflict {
                current: state.epoch,
            });
        }
        if !state.used_epochs.insert(next) {
            return Err(VersionError::new("epoch was already used for this group"));
        }
        let previous = state.epoch.replace(next);
        state.revisions.clear();
        Ok(RotateOutcome::Rotated { previous })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn group() -> GroupId {
        GroupId::new("g1")
    }

    #[tokio::test]
    async fn group_without_epoch_is_unverified() {
        let provider = LocalVersionProvider::new();
        let read = provider.read(&group(), &["a".into()]).await.unwrap();
        assert_eq!(read, VersionRead::Unverified("no_epoch"));
        assert_eq!(
            provider.epoch(&group()),
            None,
            "readers never create epochs"
        );
    }

    #[tokio::test]
    async fn revisions_only_move_forward_within_an_epoch() {
        let provider = LocalVersionProvider::new();
        let epoch = provider.ensure_group(&group());
        let report = provider
            .advance(
                &AdvanceBatch::new(group(), epoch)
                    .scope("a", Revision(5))
                    .scope("b", Revision(5)),
            )
            .await
            .unwrap();
        assert_eq!(
            report.outcomes(),
            &[
                (
                    "a".into(),
                    AdvanceOutcome::Applied {
                        previous: Revision(0)
                    }
                ),
                (
                    "b".into(),
                    AdvanceOutcome::Applied {
                        previous: Revision(0)
                    }
                ),
            ]
        );
        let late = provider
            .advance(&AdvanceBatch::new(group(), epoch).scope("a", Revision(3)))
            .await
            .unwrap();
        assert_eq!(
            late.outcomes()[0].1,
            AdvanceOutcome::AlreadyCurrent {
                current: Revision(5)
            }
        );
        let VersionRead::Current(snapshot) = provider
            .read(&group(), &["a".into(), "c".into()])
            .await
            .unwrap()
        else {
            panic!("group has an epoch");
        };
        assert_eq!(snapshot.revision(&"a".into()), Some(Revision(5)));
        assert_eq!(snapshot.revision(&"c".into()), Some(Revision(0)));
    }

    #[tokio::test]
    async fn retired_epoch_applies_nothing() {
        let provider = LocalVersionProvider::new();
        let old = provider.ensure_group(&group());
        let new = Epoch::generate();
        assert_eq!(
            provider
                .rotate_epoch(&group(), Some(old), new)
                .await
                .unwrap(),
            RotateOutcome::Rotated {
                previous: Some(old)
            }
        );
        let report = provider
            .advance(&AdvanceBatch::new(group(), old).scope("a", Revision(9)))
            .await
            .unwrap();
        assert_eq!(
            report.outcomes()[0].1,
            AdvanceOutcome::RetiredEpoch { current: Some(new) }
        );
        let VersionRead::Current(snapshot) = provider.read(&group(), &["a".into()]).await.unwrap()
        else {
            panic!("group has an epoch");
        };
        assert_eq!(snapshot.revision(&"a".into()), Some(Revision(0)));
    }

    #[tokio::test]
    async fn rotation_is_compare_and_set_and_never_reuses_epochs() {
        let provider = LocalVersionProvider::new();
        let first = Epoch::generate();
        assert!(matches!(
            provider.rotate_epoch(&group(), None, first).await.unwrap(),
            RotateOutcome::Rotated { previous: None }
        ));
        assert_eq!(
            provider
                .rotate_epoch(&group(), None, Epoch::generate())
                .await
                .unwrap(),
            RotateOutcome::Conflict {
                current: Some(first)
            }
        );
        let second = Epoch::generate();
        provider
            .rotate_epoch(&group(), Some(first), second)
            .await
            .unwrap();
        assert!(
            provider
                .rotate_epoch(&group(), Some(second), first)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn is_current_tracks_epoch_and_revisions() {
        let provider = LocalVersionProvider::new();
        let epoch = provider.ensure_group(&group());
        let VersionRead::Current(snapshot) = provider.read(&group(), &["a".into()]).await.unwrap()
        else {
            panic!("group has an epoch");
        };
        assert!(provider.is_current(&snapshot).await.unwrap());
        provider
            .advance(&AdvanceBatch::new(group(), epoch).scope("a", Revision(1)))
            .await
            .unwrap();
        assert!(!provider.is_current(&snapshot).await.unwrap());
    }

    #[test]
    fn storage_key_changes_with_every_version_input() {
        let key = ScopedKey::new("g1", "GET /orders/7").scope("order:7");
        let epoch = Epoch::from_u128(1);
        let snapshot = |epoch, revision| {
            VersionSnapshot::new(
                GroupId::new("g1"),
                epoch,
                [(ScopeId::new("order:7"), Revision(revision))],
            )
        };
        let base = scoped_storage_key("ns", &key, &snapshot(epoch, 1));
        assert!(base.starts_with("thc:scoped:"));
        assert!(!base.contains("orders") && !base.contains("g1"));
        assert_eq!(base, scoped_storage_key("ns", &key, &snapshot(epoch, 1)));
        for other in [
            scoped_storage_key("ns", &key, &snapshot(epoch, 2)),
            scoped_storage_key("ns", &key, &snapshot(Epoch::from_u128(2), 1)),
            scoped_storage_key("other", &key, &snapshot(epoch, 1)),
            scoped_storage_key(
                "ns",
                &ScopedKey::new("g1", "GET /orders/8").scope("order:7"),
                &snapshot(epoch, 1),
            ),
        ] {
            assert_ne!(base, other);
        }
    }

    #[test]
    fn snapshot_sorts_scopes_and_keeps_the_greatest_duplicate() {
        let snapshot = VersionSnapshot::new(
            GroupId::new("g"),
            Epoch::from_u128(1),
            [
                (ScopeId::new("b"), Revision(1)),
                (ScopeId::new("a"), Revision(2)),
                (ScopeId::new("b"), Revision(3)),
            ],
        );
        assert_eq!(
            snapshot.revisions(),
            &[
                (ScopeId::new("a"), Revision(2)),
                (ScopeId::new("b"), Revision(3))
            ]
        );
    }
}
