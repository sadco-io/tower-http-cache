//! Publishing changes to scoped cache entries.
//!
//! Applications do not delete scoped entries. They tell the version
//! authority that the scopes a change touched have moved forward, and every
//! replica that reads the authority stops reaching the old entries at once.
//! The old entries expire through TTL and eviction.
//!
//! ```
//! # async fn demo() -> Result<(), tower_http_cache::invalidation::InvalidationError> {
//! use tower_http_cache::invalidation::InvalidationHandle;
//! use tower_http_cache::version::{AdvanceBatch, GroupId, LocalVersionProvider, Revision};
//!
//! let provider = LocalVersionProvider::new();
//! let handle = InvalidationHandle::new(provider.clone());
//! let group = GroupId::from("tenant-1");
//! let epoch = handle.rotate_epoch(&group, None).await?; // provision the group
//!
//! // After the write that assigned revision 42 has committed:
//! let report = handle
//!     .advance(
//!         &AdvanceBatch::new(group, epoch)
//!             .scope("order:7", Revision(42))
//!             .scope("order-list", Revision(42)),
//!     )
//!     .await?;
//! assert_eq!(report.outcomes().len(), 2);
//! # Ok(())
//! # }
//! ```
//!
//! Retries are safe: repeating a batch reports
//! [`AlreadyCurrent`](crate::version::AdvanceOutcome::AlreadyCurrent), and a
//! late batch from a retired epoch reports
//! [`RetiredEpoch`](crate::version::AdvanceOutcome::RetiredEpoch) and changes
//! nothing.

use crate::version::{
    AdvanceBatch, AdvanceReport, Epoch, GroupId, RotateOutcome, VersionError, VersionProvider,
};

#[cfg(feature = "metrics")]
use metrics::{counter, histogram};

/// Default limit on the scopes in one batch.
pub const DEFAULT_MAX_BATCH_SCOPES: usize = 1024;

/// Validates and publishes [`AdvanceBatch`]es and epoch rotations through a
/// [`VersionProvider`], recording outcome and delay metrics.
#[derive(Debug, Clone)]
pub struct InvalidationHandle<P> {
    provider: P,
    max_batch_scopes: usize,
}

/// Error returned by an [`InvalidationHandle`].
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum InvalidationError {
    /// The batch names no scopes.
    #[error("the advance batch names no scopes")]
    EmptyBatch,
    /// The batch names more scopes than the handle accepts.
    #[error("the advance batch names {len} scopes; the limit is {max}")]
    BatchTooLarge {
        /// Scopes in the batch.
        len: usize,
        /// The handle's limit.
        max: usize,
    },
    /// The group's epoch was not the expected prior epoch, so it was not
    /// rotated.
    #[error("the group's epoch changed concurrently")]
    EpochConflict {
        /// The group's current epoch, if it has one.
        current: Option<Epoch>,
    },
    /// The provider failed; the batch may or may not have been applied, and
    /// can be retried.
    #[error(transparent)]
    Provider(#[from] VersionError),
}

impl<P: VersionProvider> InvalidationHandle<P> {
    /// Creates a handle over `provider`.
    pub fn new(provider: P) -> Self {
        Self {
            provider,
            max_batch_scopes: DEFAULT_MAX_BATCH_SCOPES,
        }
    }

    /// Sets the largest number of scopes one batch may name (default
    /// [`DEFAULT_MAX_BATCH_SCOPES`]).
    pub fn with_max_batch_scopes(mut self, max: usize) -> Self {
        self.max_batch_scopes = max;
        self
    }

    /// The provider.
    pub fn provider(&self) -> &P {
        &self.provider
    }

    /// Publishes `batch`: once this returns `Ok`, every reader of the
    /// provider derives keys from the new revisions.
    ///
    /// Check the report:
    /// [`RetiredEpoch`](crate::version::AdvanceOutcome::RetiredEpoch) means
    /// nothing was applied because the batch's epoch is no longer current.
    pub async fn advance(&self, batch: &AdvanceBatch) -> Result<AdvanceReport, InvalidationError> {
        let len = batch.scopes().len();
        if len == 0 {
            return Err(InvalidationError::EmptyBatch);
        }
        if len > self.max_batch_scopes {
            return Err(InvalidationError::BatchTooLarge {
                len,
                max: self.max_batch_scopes,
            });
        }
        match self.provider.advance(batch).await {
            Ok(report) => {
                record_report(batch, &report);
                Ok(report)
            }
            Err(error) => {
                #[cfg(feature = "metrics")]
                counter!("tower_http_cache.invalidation.outcome", "result" => "failed")
                    .increment(len as u64);
                Err(error.into())
            }
        }
    }

    /// Gives `group` a new random epoch, if its current epoch is
    /// `expected_prior` (`None` provisions a group that has none), and
    /// returns it. Every entry stored under the old epoch becomes
    /// unreachable, and the group's revisions start again from zero.
    ///
    /// Use it to provision a group, and whenever its revisions can no longer
    /// be trusted to be complete: after restoring the store from a backup,
    /// rebuilding it, or losing change events.
    pub async fn rotate_epoch(
        &self,
        group: &GroupId,
        expected_prior: Option<Epoch>,
    ) -> Result<Epoch, InvalidationError> {
        let next = Epoch::generate();
        match self
            .provider
            .rotate_epoch(group, expected_prior, next)
            .await?
        {
            RotateOutcome::Rotated { .. } => {
                #[cfg(feature = "metrics")]
                counter!("tower_http_cache.invalidation.epoch_rotated").increment(1);
                Ok(next)
            }
            RotateOutcome::Conflict { current } => {
                Err(InvalidationError::EpochConflict { current })
            }
        }
    }
}

#[cfg_attr(not(feature = "metrics"), allow(unused_variables))]
fn record_report(batch: &AdvanceBatch, report: &AdvanceReport) {
    #[cfg(feature = "metrics")]
    {
        for (_, outcome) in report.outcomes() {
            let result = match outcome {
                crate::version::AdvanceOutcome::Applied { .. } => "applied",
                crate::version::AdvanceOutcome::AlreadyCurrent { .. } => "already_current",
                crate::version::AdvanceOutcome::RetiredEpoch { .. } => "retired_epoch",
            };
            counter!("tower_http_cache.invalidation.outcome", "result" => result).increment(1);
        }
        if let Some(delay) = batch
            .commit_time()
            .and_then(|at| std::time::SystemTime::now().duration_since(at).ok())
        {
            histogram!("tower_http_cache.invalidation.delay_seconds").record(delay.as_secs_f64());
        }
    }
    #[cfg(feature = "tracing")]
    {
        let retired = report.outcomes().iter().any(|(_, outcome)| {
            matches!(outcome, crate::version::AdvanceOutcome::RetiredEpoch { .. })
        });
        if retired {
            tracing::debug!(scopes = report.outcomes().len(), "advance_retired_epoch");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::version::{AdvanceOutcome, LocalVersionProvider, Revision};

    #[tokio::test]
    async fn batches_are_validated_before_reaching_the_provider() {
        let handle = InvalidationHandle::new(LocalVersionProvider::new()).with_max_batch_scopes(2);
        let group = GroupId::from("g");
        let epoch = handle.rotate_epoch(&group, None).await.unwrap();
        assert!(matches!(
            handle
                .advance(&AdvanceBatch::new(group.clone(), epoch))
                .await,
            Err(InvalidationError::EmptyBatch)
        ));
        let large = AdvanceBatch::new(group, epoch)
            .scope("a", Revision(1))
            .scope("b", Revision(1))
            .scope("c", Revision(1));
        assert!(matches!(
            handle.advance(&large).await,
            Err(InvalidationError::BatchTooLarge { len: 3, max: 2 })
        ));
    }

    #[tokio::test]
    async fn rotation_returns_the_new_epoch_or_the_conflict() {
        let handle = InvalidationHandle::new(LocalVersionProvider::new());
        let group = GroupId::from("g");
        let first = handle.rotate_epoch(&group, None).await.unwrap();
        assert_eq!(handle.provider().epoch(&group), Some(first));
        match handle.rotate_epoch(&group, None).await {
            Err(InvalidationError::EpochConflict { current }) => assert_eq!(current, Some(first)),
            other => panic!("expected a conflict, got {other:?}"),
        }
        let second = handle.rotate_epoch(&group, Some(first)).await.unwrap();
        assert_ne!(first, second);
    }

    #[tokio::test]
    async fn retries_and_late_events_are_safe() {
        let handle = InvalidationHandle::new(LocalVersionProvider::new());
        let group = GroupId::from("g");
        let old = handle.rotate_epoch(&group, None).await.unwrap();
        let batch = AdvanceBatch::new(group.clone(), old).scope("a", Revision(3));
        handle.advance(&batch).await.unwrap();
        let retry = handle.advance(&batch).await.unwrap();
        assert_eq!(
            retry.outcomes()[0].1,
            AdvanceOutcome::AlreadyCurrent {
                current: Revision(3)
            }
        );
        let new = handle.rotate_epoch(&group, Some(old)).await.unwrap();
        let late = handle.advance(&batch).await.unwrap();
        assert_eq!(
            late.outcomes()[0].1,
            AdvanceOutcome::RetiredEpoch { current: Some(new) }
        );
    }
}
