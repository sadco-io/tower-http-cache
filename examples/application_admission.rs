//! Run with `cargo run --example application_admission`.
//!
//! Two independent layers serve one public GET in the same process. The
//! application's mutex models one admission slot for that representation.
//! It serializes hits too. A real multi-process coordinator needs shared
//! ownership, bounded waits, expiry and safe release if an owner disappears.

use std::convert::Infallible;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use bytes::Bytes;
use futures_util::FutureExt;
use http::{Request, Response};
use http_body_util::Full;
use tokio::sync::{Mutex, Notify};
use tower::{Layer, Service, ServiceExt, service_fn};
use tower_http_cache::backend::CacheRead;
use tower_http_cache::error::CacheError;
use tower_http_cache::prelude::*;

// Acquire outside the cache. A permit held only by the origin would drop
// before body collection and storage. Each follower starts a new lookup.
async fn admitted_get<S>(slot: &Mutex<()>, cache: S) -> Result<S::Response, S::Error>
where
    S: Service<Request<()>>,
{
    let _permit = slot.lock().await;
    cache
        .oneshot(Request::get("/catalog").body(()).unwrap())
        .await
}

// Pause the first write before making it visible to the other replica.
#[derive(Clone)]
struct PausedStore {
    inner: InMemoryBackend,
    reads: Arc<AtomicUsize>,
    writes: Arc<AtomicUsize>,
    writing: Arc<Notify>,
    resume: Arc<Notify>,
}

impl CacheBackend for PausedStore {
    async fn get(&self, key: &str) -> Result<Option<CacheRead>, CacheError> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        self.inner.get(key).await
    }

    async fn set(
        &self,
        key: String,
        entry: CacheEntry,
        ttl: Duration,
        stale: Duration,
    ) -> Result<(), CacheError> {
        if self.writes.fetch_add(1, Ordering::SeqCst) == 0 {
            self.writing.notify_one();
            self.resume.notified().await;
        }
        self.inner.set(key, entry, ttl, stale).await
    }

    async fn invalidate(&self, key: &str) -> Result<(), CacheError> {
        self.inner.invalidate(key).await
    }
}

async fn demonstrate(cancel: bool) {
    let slot = Arc::new(Mutex::new(()));
    let backend = PausedStore {
        inner: InMemoryBackend::new(10),
        reads: Arc::default(),
        writes: Arc::default(),
        writing: Arc::default(),
        resume: Arc::default(),
    };
    let calls = Arc::new(AtomicUsize::new(0));
    let replica = || {
        let calls = calls.clone();
        CacheLayer::builder(backend.clone())
            .local_miss_coalescing(false)
            .ttl(Duration::from_secs(60))
            .build()
            .layer(service_fn(move |_: Request<()>| {
                calls.fetch_add(1, Ordering::SeqCst);
                async {
                    Ok::<_, Infallible>(Response::new(Full::new(Bytes::from_static(b"catalog"))))
                }
            }))
    };
    let owner_slot = slot.clone();
    let first = replica();
    let owner = tokio::spawn(async move { admitted_get(&owner_slot, first).await.unwrap() });
    backend.writing.notified().await;
    let mut follower = Box::pin(admitted_get(&slot, replica()));
    assert!(follower.as_mut().now_or_never().is_none());
    assert_eq!(backend.reads.load(Ordering::SeqCst), 1);

    if cancel {
        // Dropping the future releases the permit. Here set has not written
        // anything. A remote write already sent could still complete.
        owner.abort();
        assert!(owner.await.err().unwrap().is_cancelled());
    } else {
        backend.resume.notify_one();
        owner.await.unwrap();
    }
    follower.await.unwrap();
    assert_eq!(backend.reads.load(Ordering::SeqCst), 2);
    let fills = if cancel { 2 } else { 1 };
    assert_eq!(calls.load(Ordering::SeqCst), fills);
    assert_eq!(backend.writes.load(Ordering::SeqCst), fills);
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    tokio::time::timeout(Duration::from_secs(5), async {
        demonstrate(false).await;
        demonstrate(true).await;
    })
    .await
    .expect("the follower should make progress after release or cancellation");
}

#[test]
fn ownership_spans_publication_and_releases_on_cancellation() {
    main();
}
