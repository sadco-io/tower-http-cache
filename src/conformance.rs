//! Checks that a [`VersionProvider`] keeps the invariants listed in
//! [`crate::version`], and a fault injector for testing applications.
//!
//! Enabled by the `conformance` feature. Call [`check_provider`] from the
//! test suite of your provider, against a test instance of its store:
//!
//! ```ignore
//! #[tokio::test]
//! async fn provider_conforms() {
//!     let provider = MyProvider::connect(&test_database_url()).await;
//!     tower_http_cache::conformance::check_provider(&provider, "conformance-1")
//!         .await
//!         .unwrap();
//! }
//! ```
//!
//! Each check uses its own groups, named `<prefix>/<check>/<n>`, so pass a
//! prefix that no other data uses (a fresh one per run if the store is
//! shared). The checks only provision, read, advance and rotate; they never
//! delete.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::version::{
    AdvanceBatch, AdvanceOutcome, Epoch, GroupId, Revision, RotateOutcome, ScopeId, VersionError,
    VersionProvider, VersionRead, VersionSnapshot,
};

/// A provider broke an invariant.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{check}: {message}")]
pub struct ConformanceFailure {
    /// The check that failed.
    pub check: &'static str,
    /// What the provider did.
    pub message: String,
}

type CheckResult = Result<(), ConformanceFailure>;

fn fail(check: &'static str, message: impl Into<String>) -> ConformanceFailure {
    ConformanceFailure {
        check,
        message: message.into(),
    }
}

fn provider_error(check: &'static str, error: VersionError) -> ConformanceFailure {
    fail(check, format!("provider error: {error}"))
}

macro_rules! ensure {
    ($check:expr, $cond:expr, $($message:tt)+) => {
        if !$cond {
            return Err(fail($check, format!($($message)+)));
        }
    };
}

struct Groups<'a> {
    prefix: &'a str,
    check: &'static str,
    next: usize,
}

impl Groups<'_> {
    fn fresh(&mut self) -> GroupId {
        self.next += 1;
        GroupId::new(format!("{}/{}/{}", self.prefix, self.check, self.next))
    }
}

/// Runs every check against `provider`.
pub async fn check_provider<P: VersionProvider>(provider: &P, prefix: &str) -> CheckResult {
    check_unknown_group_is_unverified(provider, prefix).await?;
    check_rotation_is_compare_and_set(provider, prefix).await?;
    check_reads_cover_every_scope(provider, prefix).await?;
    check_revisions_never_decrease(provider, prefix).await?;
    check_retired_epochs_apply_nothing(provider, prefix).await?;
    check_rotating_to_the_current_epoch_is_refused(provider, prefix).await?;
    check_batches_apply_atomically(provider, prefix).await?;
    check_is_current_tracks_versions(provider, prefix).await?;
    Ok(())
}

async fn provision<P: VersionProvider>(
    provider: &P,
    check: &'static str,
    group: &GroupId,
) -> Result<Epoch, ConformanceFailure> {
    let epoch = Epoch::generate();
    match provider
        .rotate_epoch(group, None, epoch)
        .await
        .map_err(|e| provider_error(check, e))?
    {
        RotateOutcome::Rotated { previous: None } => Ok(epoch),
        other => Err(fail(
            check,
            format!("provisioning a new group returned {other:?}"),
        )),
    }
}

async fn read<P: VersionProvider>(
    provider: &P,
    check: &'static str,
    group: &GroupId,
    scopes: &[&str],
) -> Result<VersionSnapshot, ConformanceFailure> {
    let scopes: Vec<ScopeId> = scopes.iter().map(|s| ScopeId::new(*s)).collect();
    match provider
        .read(group, &scopes)
        .await
        .map_err(|e| provider_error(check, e))?
    {
        VersionRead::Current(snapshot) => Ok(snapshot),
        VersionRead::Unverified(reason) => Err(fail(
            check,
            format!("a provisioned group read as unverified ({reason})"),
        )),
    }
}

fn revision_of(snapshot: &VersionSnapshot, scope: &str) -> Option<Revision> {
    snapshot.revision(&ScopeId::new(scope))
}

async fn advance<P: VersionProvider>(
    provider: &P,
    check: &'static str,
    batch: AdvanceBatch,
) -> Result<Vec<AdvanceOutcome>, ConformanceFailure> {
    let report = provider
        .advance(&batch)
        .await
        .map_err(|e| provider_error(check, e))?;
    let scopes: Vec<_> = report.outcomes().iter().map(|(s, _)| s.clone()).collect();
    let expected: Vec<_> = batch.scopes().iter().map(|(s, _)| s.clone()).collect();
    ensure!(
        check,
        scopes == expected,
        "the report lists {scopes:?}, the batch {expected:?}"
    );
    Ok(report.outcomes().iter().map(|(_, o)| *o).collect())
}

/// Invariant 6: a group without an epoch reads as `Unverified`, and reading
/// it does not create one.
pub async fn check_unknown_group_is_unverified<P: VersionProvider>(
    provider: &P,
    prefix: &str,
) -> CheckResult {
    const CHECK: &str = "unknown_group_is_unverified";
    let mut groups = Groups {
        prefix,
        check: CHECK,
        next: 0,
    };
    let group = groups.fresh();
    let read = provider
        .read(&group, &[ScopeId::new("a")])
        .await
        .map_err(|e| provider_error(CHECK, e))?;
    ensure!(
        CHECK,
        matches!(read, VersionRead::Unverified(_)),
        "an unknown group read as {read:?}"
    );
    // Provisioning with `expected_prior: None` only succeeds if the read
    // left the group without an epoch.
    provision(provider, CHECK, &group).await?;
    Ok(())
}

/// Invariant 5: rotation is a compare-and-set on the expected prior epoch.
pub async fn check_rotation_is_compare_and_set<P: VersionProvider>(
    provider: &P,
    prefix: &str,
) -> CheckResult {
    const CHECK: &str = "rotation_is_compare_and_set";
    let mut groups = Groups {
        prefix,
        check: CHECK,
        next: 0,
    };
    let group = groups.fresh();
    let first = provision(provider, CHECK, &group).await?;
    let rotate = |expected, next| provider.rotate_epoch(&group, expected, next);

    let again = rotate(None, Epoch::generate())
        .await
        .map_err(|e| provider_error(CHECK, e))?;
    ensure!(
        CHECK,
        again
            == RotateOutcome::Conflict {
                current: Some(first)
            },
        "provisioning an existing group returned {again:?}"
    );
    let stale = rotate(Some(Epoch::generate()), Epoch::generate())
        .await
        .map_err(|e| provider_error(CHECK, e))?;
    ensure!(
        CHECK,
        stale
            == RotateOutcome::Conflict {
                current: Some(first)
            },
        "rotating from a wrong prior epoch returned {stale:?}"
    );
    let second = Epoch::generate();
    let rotated = rotate(Some(first), second)
        .await
        .map_err(|e| provider_error(CHECK, e))?;
    ensure!(
        CHECK,
        rotated
            == RotateOutcome::Rotated {
                previous: Some(first)
            },
        "rotating from the current epoch returned {rotated:?}"
    );
    let snapshot = read(provider, CHECK, &group, &[]).await?;
    ensure!(
        CHECK,
        snapshot.epoch() == second,
        "after rotating, the group reads epoch {} instead of {second}",
        snapshot.epoch()
    );
    Ok(())
}

/// Invariants 4 and 7: a read covers the group and every requested scope;
/// scopes never advanced read as `Revision(0)`.
pub async fn check_reads_cover_every_scope<P: VersionProvider>(
    provider: &P,
    prefix: &str,
) -> CheckResult {
    const CHECK: &str = "reads_cover_every_scope";
    let mut groups = Groups {
        prefix,
        check: CHECK,
        next: 0,
    };
    let group = groups.fresh();
    let epoch = provision(provider, CHECK, &group).await?;
    advance(
        provider,
        CHECK,
        AdvanceBatch::new(group.clone(), epoch).scope("a", Revision(4)),
    )
    .await?;
    let snapshot = read(provider, CHECK, &group, &["b", "a", "c"]).await?;
    ensure!(
        CHECK,
        snapshot.group() == &group && snapshot.epoch() == epoch,
        "the snapshot is of {:?} in epoch {}",
        snapshot.group(),
        snapshot.epoch()
    );
    let expected = [
        ("a", Some(Revision(4))),
        ("b", Some(Revision(0))),
        ("c", Some(Revision(0))),
    ];
    for (scope, revision) in expected {
        let actual = revision_of(&snapshot, scope);
        ensure!(
            CHECK,
            actual == revision,
            "scope {scope} read as {actual:?}, expected {revision:?}"
        );
    }
    Ok(())
}

/// Invariant 1: within an epoch, revisions never decrease, and advancing to
/// a revision at or below the current one reports `AlreadyCurrent`.
pub async fn check_revisions_never_decrease<P: VersionProvider>(
    provider: &P,
    prefix: &str,
) -> CheckResult {
    const CHECK: &str = "revisions_never_decrease";
    let mut groups = Groups {
        prefix,
        check: CHECK,
        next: 0,
    };
    let group = groups.fresh();
    let epoch = provision(provider, CHECK, &group).await?;
    let to = |revision| AdvanceBatch::new(group.clone(), epoch).scope("a", Revision(revision));

    let steps = [
        (
            5,
            AdvanceOutcome::Applied {
                previous: Revision(0),
            },
        ),
        (
            3,
            AdvanceOutcome::AlreadyCurrent {
                current: Revision(5),
            },
        ),
        (
            5,
            AdvanceOutcome::AlreadyCurrent {
                current: Revision(5),
            },
        ),
        (
            6,
            AdvanceOutcome::Applied {
                previous: Revision(5),
            },
        ),
    ];
    for (revision, expected) in steps {
        let outcomes = advance(provider, CHECK, to(revision)).await?;
        ensure!(
            CHECK,
            outcomes == [expected],
            "advancing to {revision} returned {outcomes:?}, expected {expected:?}"
        );
    }
    let snapshot = read(provider, CHECK, &group, &["a"]).await?;
    ensure!(
        CHECK,
        revision_of(&snapshot, "a") == Some(Revision(6)),
        "scope a reads {:?} after advancing to 6",
        revision_of(&snapshot, "a")
    );
    Ok(())
}

/// Invariants 3 and 7: a batch for an epoch that is not current applies
/// nothing, and rotating discards the old epoch's revisions.
pub async fn check_retired_epochs_apply_nothing<P: VersionProvider>(
    provider: &P,
    prefix: &str,
) -> CheckResult {
    const CHECK: &str = "retired_epochs_apply_nothing";
    let mut groups = Groups {
        prefix,
        check: CHECK,
        next: 0,
    };
    let group = groups.fresh();
    let old = provision(provider, CHECK, &group).await?;
    advance(
        provider,
        CHECK,
        AdvanceBatch::new(group.clone(), old).scope("a", Revision(2)),
    )
    .await?;
    let new = Epoch::generate();
    let rotated = provider
        .rotate_epoch(&group, Some(old), new)
        .await
        .map_err(|e| provider_error(CHECK, e))?;
    ensure!(
        CHECK,
        matches!(rotated, RotateOutcome::Rotated { .. }),
        "rotation returned {rotated:?}"
    );

    for epoch in [old, Epoch::generate()] {
        let outcomes = advance(
            provider,
            CHECK,
            AdvanceBatch::new(group.clone(), epoch)
                .scope("a", Revision(9))
                .scope("b", Revision(9)),
        )
        .await?;
        let retired = AdvanceOutcome::RetiredEpoch { current: Some(new) };
        ensure!(
            CHECK,
            outcomes == [retired, retired],
            "a batch for a non-current epoch returned {outcomes:?}"
        );
    }
    let snapshot = read(provider, CHECK, &group, &["a", "b"]).await?;
    for scope in ["a", "b"] {
        ensure!(
            CHECK,
            revision_of(&snapshot, scope) == Some(Revision(0)),
            "scope {scope} reads {:?} in the new epoch",
            revision_of(&snapshot, scope)
        );
    }
    Ok(())
}

/// Invariant 5: an epoch is never reused, so rotating a group to the epoch
/// it already has must fail and change nothing.
pub async fn check_rotating_to_the_current_epoch_is_refused<P: VersionProvider>(
    provider: &P,
    prefix: &str,
) -> CheckResult {
    const CHECK: &str = "rotating_to_the_current_epoch_is_refused";
    let mut groups = Groups {
        prefix,
        check: CHECK,
        next: 0,
    };
    let group = groups.fresh();
    let epoch = provision(provider, CHECK, &group).await?;
    advance(
        provider,
        CHECK,
        AdvanceBatch::new(group.clone(), epoch).scope("a", Revision(3)),
    )
    .await?;
    let outcome = provider.rotate_epoch(&group, Some(epoch), epoch).await;
    ensure!(
        CHECK,
        !matches!(outcome, Ok(RotateOutcome::Rotated { .. })),
        "rotating to the current epoch succeeded"
    );
    let snapshot = read(provider, CHECK, &group, &["a"]).await?;
    ensure!(
        CHECK,
        snapshot.epoch() == epoch && revision_of(&snapshot, "a") == Some(Revision(3)),
        "a refused rotation changed the group"
    );
    Ok(())
}

/// Invariants 2 and 4: a concurrent reader sees all of a batch or none of
/// it.
pub async fn check_batches_apply_atomically<P: VersionProvider>(
    provider: &P,
    prefix: &str,
) -> CheckResult {
    const CHECK: &str = "batches_apply_atomically";
    const ROUNDS: u64 = 50;
    let mut groups = Groups {
        prefix,
        check: CHECK,
        next: 0,
    };
    let group = groups.fresh();
    let epoch = provision(provider, CHECK, &group).await?;

    let writer = async {
        for n in 1..=ROUNDS {
            advance(
                provider,
                CHECK,
                AdvanceBatch::new(group.clone(), epoch)
                    .scope("a", Revision(n))
                    .scope("b", Revision(n)),
            )
            .await?;
            tokio::task::yield_now().await;
        }
        Ok::<_, ConformanceFailure>(())
    };
    let reader = async {
        for _ in 0..ROUNDS * 2 {
            let snapshot = read(provider, CHECK, &group, &["a", "b"]).await?;
            let (a, b) = (revision_of(&snapshot, "a"), revision_of(&snapshot, "b"));
            ensure!(CHECK, a == b, "a read saw part of a batch: a={a:?} b={b:?}");
            tokio::task::yield_now().await;
        }
        Ok::<_, ConformanceFailure>(())
    };
    let (written, read_back) = tokio::join!(writer, reader);
    written?;
    read_back
}

/// `is_current` answers for exactly the snapshot's epoch and revisions.
pub async fn check_is_current_tracks_versions<P: VersionProvider>(
    provider: &P,
    prefix: &str,
) -> CheckResult {
    const CHECK: &str = "is_current_tracks_versions";
    let mut groups = Groups {
        prefix,
        check: CHECK,
        next: 0,
    };
    let group = groups.fresh();
    let epoch = provision(provider, CHECK, &group).await?;
    let is_current = |snapshot| async move {
        provider
            .is_current(snapshot)
            .await
            .map_err(|e| provider_error(CHECK, e))
    };

    let before = read(provider, CHECK, &group, &["a", "b"]).await?;
    ensure!(
        CHECK,
        is_current(&before).await?,
        "a fresh snapshot is not current"
    );
    advance(
        provider,
        CHECK,
        AdvanceBatch::new(group.clone(), epoch).scope("b", Revision(1)),
    )
    .await?;
    ensure!(
        CHECK,
        !is_current(&before).await?,
        "a snapshot is still current after one of its scopes advanced"
    );
    let after = read(provider, CHECK, &group, &["a", "b"]).await?;
    ensure!(
        CHECK,
        is_current(&after).await?,
        "a fresh snapshot is not current after an advance"
    );
    let rotated = provider
        .rotate_epoch(&group, Some(epoch), Epoch::generate())
        .await
        .map_err(|e| provider_error(CHECK, e))?;
    ensure!(
        CHECK,
        matches!(rotated, RotateOutcome::Rotated { .. }),
        "rotation returned {rotated:?}"
    );
    ensure!(
        CHECK,
        !is_current(&after).await?,
        "a snapshot is still current after its epoch was rotated"
    );
    Ok(())
}

/// A failure [`FaultInjector`] applies to reads and checks.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum Fault {
    /// Pass calls through.
    #[default]
    None,
    /// Fail with a [`VersionError`].
    Error,
    /// Answer `Unverified` (reads) or `false` (checks).
    Unverified,
    /// Wait this long before passing the call through.
    Delay(Duration),
}

/// Wraps a provider and injects failures into `read` and `is_current`, to
/// test how an application behaves when the version authority is down, slow
/// or unsure. `advance` and `rotate_epoch` pass through.
#[derive(Debug, Clone)]
pub struct FaultInjector<P> {
    inner: P,
    fault: Arc<Mutex<Fault>>,
}

impl<P> FaultInjector<P> {
    /// Wraps `inner`, passing calls through until [`set`](Self::set).
    pub fn new(inner: P) -> Self {
        Self {
            inner,
            fault: Arc::default(),
        }
    }

    /// Sets the fault for subsequent calls, on every clone.
    pub fn set(&self, fault: Fault) {
        *self.fault.lock().unwrap_or_else(|e| e.into_inner()) = fault;
    }

    /// The wrapped provider.
    pub fn inner(&self) -> &P {
        &self.inner
    }

    fn fault(&self) -> Fault {
        *self.fault.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl<P: VersionProvider> VersionProvider for FaultInjector<P> {
    async fn read(&self, group: &GroupId, scopes: &[ScopeId]) -> Result<VersionRead, VersionError> {
        match self.fault() {
            Fault::None => {}
            Fault::Error => return Err(VersionError::new("injected fault")),
            Fault::Unverified => return Ok(VersionRead::Unverified("injected_fault")),
            Fault::Delay(delay) => tokio::time::sleep(delay).await,
        }
        self.inner.read(group, scopes).await
    }

    async fn is_current(&self, snapshot: &VersionSnapshot) -> Result<bool, VersionError> {
        match self.fault() {
            Fault::None => {}
            Fault::Error => return Err(VersionError::new("injected fault")),
            Fault::Unverified => return Ok(false),
            Fault::Delay(delay) => tokio::time::sleep(delay).await,
        }
        self.inner.is_current(snapshot).await
    }

    async fn advance(
        &self,
        batch: &AdvanceBatch,
    ) -> Result<crate::version::AdvanceReport, VersionError> {
        self.inner.advance(batch).await
    }

    async fn rotate_epoch(
        &self,
        group: &GroupId,
        expected_prior: Option<Epoch>,
        next: Epoch,
    ) -> Result<RotateOutcome, VersionError> {
        self.inner.rotate_epoch(group, expected_prior, next).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::version::LocalVersionProvider;

    #[tokio::test]
    async fn local_provider_conforms() {
        check_provider(&LocalVersionProvider::new(), "local")
            .await
            .unwrap();
        check_provider(&Arc::new(LocalVersionProvider::new()), "arc")
            .await
            .unwrap();
        check_provider(&FaultInjector::new(LocalVersionProvider::new()), "faults")
            .await
            .unwrap();
    }

    /// Lets revisions move backwards.
    struct Regressing(LocalVersionProvider);

    impl VersionProvider for Regressing {
        async fn read(
            &self,
            group: &GroupId,
            scopes: &[ScopeId],
        ) -> Result<VersionRead, VersionError> {
            self.0.read(group, scopes).await
        }

        async fn advance(
            &self,
            batch: &AdvanceBatch,
        ) -> Result<crate::version::AdvanceReport, VersionError> {
            let epoch = self.0.epoch(batch.group());
            if epoch != Some(batch.epoch()) {
                return self.0.advance(batch).await;
            }
            // Reset the group, then apply: any lower revision "wins".
            let next = Epoch::generate();
            self.0.rotate_epoch(batch.group(), epoch, next).await?;
            let moved = AdvanceBatch::new(batch.group().clone(), next);
            let moved = batch
                .scopes()
                .iter()
                .fold(moved, |b, (s, r)| b.scope(s.clone(), *r));
            self.0.advance(&moved).await
        }

        async fn rotate_epoch(
            &self,
            group: &GroupId,
            expected_prior: Option<Epoch>,
            next: Epoch,
        ) -> Result<RotateOutcome, VersionError> {
            self.0.rotate_epoch(group, expected_prior, next).await
        }
    }

    #[tokio::test]
    async fn a_regressing_provider_fails() {
        let failure = check_revisions_never_decrease(&Regressing(LocalVersionProvider::new()), "r")
            .await
            .unwrap_err();
        assert_eq!(failure.check, "revisions_never_decrease");
    }

    /// Answers `Current` with epoch 0 for groups it has never seen.
    struct CreatesEpochsOnRead(LocalVersionProvider);

    impl VersionProvider for CreatesEpochsOnRead {
        async fn read(
            &self,
            group: &GroupId,
            scopes: &[ScopeId],
        ) -> Result<VersionRead, VersionError> {
            self.0.ensure_group(group);
            self.0.read(group, scopes).await
        }

        async fn advance(
            &self,
            batch: &AdvanceBatch,
        ) -> Result<crate::version::AdvanceReport, VersionError> {
            self.0.advance(batch).await
        }

        async fn rotate_epoch(
            &self,
            group: &GroupId,
            expected_prior: Option<Epoch>,
            next: Epoch,
        ) -> Result<RotateOutcome, VersionError> {
            self.0.rotate_epoch(group, expected_prior, next).await
        }
    }

    #[tokio::test]
    async fn a_provider_that_creates_epochs_on_read_fails() {
        let failure = check_unknown_group_is_unverified(
            &CreatesEpochsOnRead(LocalVersionProvider::new()),
            "c",
        )
        .await
        .unwrap_err();
        assert_eq!(failure.check, "unknown_group_is_unverified");
    }

    #[tokio::test]
    async fn fault_injector_fails_reads_and_checks() {
        let provider = FaultInjector::new(LocalVersionProvider::new());
        let group = GroupId::from("g");
        provider.inner().ensure_group(&group);
        let VersionRead::Current(snapshot) = provider.read(&group, &[]).await.unwrap() else {
            panic!("provisioned");
        };
        provider.set(Fault::Error);
        assert!(provider.read(&group, &[]).await.is_err());
        assert!(provider.is_current(&snapshot).await.is_err());
        provider.set(Fault::Unverified);
        assert!(matches!(
            provider.read(&group, &[]).await.unwrap(),
            VersionRead::Unverified(_)
        ));
        assert!(!provider.is_current(&snapshot).await.unwrap());
        provider.set(Fault::None);
        assert!(provider.is_current(&snapshot).await.unwrap());
    }
}
