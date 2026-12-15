//! Local coordination, independent fills and guarded publication.
use std::convert::Infallible;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use futures_util::FutureExt;
use http::request::Parts;
use http::{Request, Response};
use http_body_util::{BodyExt, Full};
use tokio::sync::Notify;
use tower::{Layer, Service, ServiceExt, service_fn};
use tower_http_cache::backend::CacheRead;
use tower_http_cache::error::CacheError;
use tower_http_cache::layer::SyncBoxBody;
use tower_http_cache::prelude::*;

/// Holds the first origin call until released.
#[derive(Clone, Default)]
struct SlowFirstCall {
    calls: Arc<AtomicUsize>,
    entered: Arc<Notify>,
    release: Arc<Notify>,
    held: Arc<Mutex<bool>>,
}

fn origin(
    state: SlowFirstCall,
) -> impl Service<
    Request<()>,
    Response = Response<Full<Bytes>>,
    Error = Infallible,
    Future = impl std::future::Future<Output = Result<Response<Full<Bytes>>, Infallible>>
             + Send
             + 'static,
> + Clone {
    service_fn(move |_req: Request<()>| {
        let state = state.clone();
        async move {
            let n = state.calls.fetch_add(1, Ordering::SeqCst) + 1;
            let hold = !std::mem::replace(&mut *state.held.lock().unwrap(), true);
            if hold {
                state.entered.notify_one();
                state.release.notified().await;
            }
            let mut response = Response::new(Full::from(format!("#{n}")));
            response.extensions_mut().insert(CacheEligible);
            Ok::<_, Infallible>(response)
        }
    })
}

async fn body<S>(svc: &mut S, req: Request<()>) -> String
where
    S: Service<Request<()>, Response = Response<SyncBoxBody>>,
    S::Error: std::fmt::Debug,
{
    let response = svc.ready().await.unwrap().call(req).await.unwrap();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    String::from_utf8(bytes.to_vec()).unwrap()
}

/// Starts a request whose origin call is held, and waits until it is.
async fn start_held_fill<S>(
    svc: &S,
    state: &SlowFirstCall,
    req: Request<()>,
) -> tokio::task::JoinHandle<String>
where
    S: Service<Request<()>, Response = Response<SyncBoxBody>> + Clone + Send + 'static,
    S::Future: Send,
    S::Error: std::fmt::Debug,
{
    let mut first = svc.clone();
    let task = tokio::spawn(async move { body(&mut first, req).await });
    state.entered.notified().await;
    task
}

async fn within_5s<F: std::future::Future>(future: F) -> F::Output {
    tokio::time::timeout(Duration::from_secs(5), future)
        .await
        .expect("the waiter did not give up on the held fill")
}

#[tokio::test]
async fn a_waiter_past_its_deadline_fetches_for_itself() {
    let state = SlowFirstCall::default();
    let svc = CacheLayer::builder(InMemoryBackend::new(100))
        .ttl(Duration::from_secs(60))
        .build()
        .layer(origin(state.clone()));
    let first = start_held_fill(&svc, &state, Request::get("/a").body(()).unwrap()).await;

    let mut waiter = Request::get("/a").body(()).unwrap();
    waiter
        .extensions_mut()
        .insert(CoalesceDeadline(Instant::now() + Duration::from_millis(50)));
    assert_eq!(within_5s(body(&mut svc.clone(), waiter)).await, "#2");

    state.release.notify_one();
    assert_eq!(first.await.unwrap(), "#1");
}

#[tokio::test]
async fn coalesce_timeout_bounds_every_waiter() {
    for scoped in [false, true] {
        let state = SlowFirstCall::default();
        let svc = builder(&Counting::default(), scoped)
            .coalesce_timeout(Duration::from_millis(50))
            .build()
            .layer(origin(state.clone()));
        let first = start_held_fill(&svc, &state, Request::get("/a").body(()).unwrap()).await;

        let waiter = Request::get("/a").body(()).unwrap();
        assert_eq!(within_5s(body(&mut svc.clone(), waiter)).await, "#2");

        state.release.notify_one();
        assert_eq!(first.await.unwrap(), "#1");
    }
}

fn scoped_policy(parts: &Parts) -> CacheDecision {
    CacheDecision::scoped(ScopedKey::new("t1", parts.uri.path()).scope("doc"))
}

#[tokio::test]
async fn default_waiters_share_a_fill_or_retry_after_cancellation() {
    for scoped in [false, true] {
        for cancel in [false, true] {
            let state = SlowFirstCall::default();
            let backend = Counting::default();
            let mut svc = builder(&backend, scoped)
                .build()
                .layer(origin(state.clone()));
            let first = start_held_fill(&svc, &state, request()).await;
            let mut waiter = Box::pin(body(&mut svc, request()));
            assert!(waiter.as_mut().now_or_never().is_none());
            // Two reads by the owner, then the follower's initial lookup.
            assert_eq!(backend.counts(), (3, 0));
            assert_eq!(state.calls.load(Ordering::SeqCst), 1);
            if cancel {
                first.abort();
                assert!(first.await.unwrap_err().is_cancelled());
                assert_eq!(within_5s(waiter).await, "#2");
            } else {
                state.release.notify_one();
                assert_eq!(first.await.unwrap(), "#1");
                assert_eq!(within_5s(waiter).await, "#1");
            }
            assert_eq!(backend.counts().1, 1);
        }
    }
}

fn request() -> Request<()> {
    Request::get("/a").body(()).unwrap()
}

// Synchronous operations make one poll enough to distinguish waiting from fetching.
#[derive(Default)]
struct Storage {
    entries: std::collections::HashMap<String, CacheEntry>,
    gets: usize,
    sets: usize,
    fail: bool,
}

#[derive(Clone, Default)]
struct Counting(Arc<Mutex<Storage>>);

impl Counting {
    fn counts(&self) -> (usize, usize) {
        let s = self.0.lock().unwrap();
        (s.gets, s.sets)
    }
}

impl CacheBackend for Counting {
    async fn get(&self, key: &str) -> Result<Option<CacheRead>, CacheError> {
        let mut s = self.0.lock().unwrap();
        s.gets += 1;
        if s.fail {
            return Err(CacheError::Backend("read failed".into()));
        }
        Ok(s.entries.get(key).cloned().map(|entry| CacheRead {
            entry,
            expires_at: Some(std::time::SystemTime::now() + Duration::from_secs(60)),
            stale_until: None,
        }))
    }

    async fn set(
        &self,
        key: String,
        entry: CacheEntry,
        _: Duration,
        _: Duration,
    ) -> Result<(), CacheError> {
        let mut s = self.0.lock().unwrap();
        s.sets += 1;
        if s.fail {
            return Err(CacheError::Backend("write failed".into()));
        }
        s.entries.insert(key, entry);
        Ok(())
    }

    async fn invalidate(&self, key: &str) -> Result<(), CacheError> {
        self.0.lock().unwrap().entries.remove(key);
        Ok(())
    }
}

fn builder(backend: &Counting, scoped: bool) -> CacheLayerBuilder<Counting> {
    let builder = CacheLayer::builder(backend.clone()).ttl(Duration::from_secs(60));
    if scoped {
        let provider = LocalVersionProvider::new();
        provider.ensure_group(&"t1".into());
        builder.scoped(scoped_policy, provider)
    } else {
        builder
    }
}

#[tokio::test]
async fn independent_misses_never_wait_or_time_out_and_warm_hits_skip_origin() {
    #[cfg(feature = "metrics")]
    let recorder = metrics_util::debugging::DebuggingRecorder::new();
    #[cfg(feature = "metrics")]
    let _guard = metrics::set_default_local_recorder(&recorder);
    for scoped in [false, true] {
        for cancel in [false, true] {
            let state = SlowFirstCall::default();
            let backend = Counting::default();
            let builder = builder(&backend, scoped);
            let layer = if scoped {
                builder
                    .coalesce_timeout(Duration::MAX)
                    .local_miss_coalescing(false)
            } else {
                builder
                    .local_miss_coalescing(false)
                    .coalesce_timeout(Duration::MAX)
            }
            .build();
            let mut svc = layer.layer(origin(state.clone()));
            let first = start_held_fill(&svc, &state, request()).await;
            let mut second = request();
            second
                .extensions_mut()
                .insert(CoalesceDeadline(Instant::now()));
            assert_eq!(body(&mut svc, second).now_or_never().as_deref(), Some("#2"));
            assert_eq!(backend.counts(), (2, 1));
            assert!(!first.is_finished());
            if cancel {
                first.abort();
                assert!(first.await.unwrap_err().is_cancelled());
            } else {
                state.release.notify_one();
                assert_eq!(first.await.unwrap(), "#1");
            }
            assert_eq!(
                body(&mut svc, request()).await,
                if cancel { "#2" } else { "#1" }
            );
            assert_eq!(backend.counts(), (3, if cancel { 1 } else { 2 }));
            assert_eq!(state.calls.load(Ordering::SeqCst), 2);
        }
    }
    #[cfg(feature = "metrics")]
    {
        let metrics = recorder.snapshotter().snapshot().into_vec();
        assert!(!metrics.is_empty());
        assert!(
            !metrics
                .iter()
                .any(|(key, _, _, _)| key.key().name() == "tower_http_cache.coalesce_timeout")
        );
    }
}

#[tokio::test]
async fn replicas_reject_superseded_fills_and_isolate_dependencies() {
    let provider = LocalVersionProvider::new();
    let backend = Counting::default();
    let state = SlowFirstCall::default();
    let replica = || {
        CacheLayer::builder(backend.clone())
            .local_miss_coalescing(false)
            .scoped(
                |parts: &Parts| {
                    CacheDecision::scoped(
                        ScopedKey::new("t1", "same").scope(parts.uri.path().to_owned()),
                    )
                },
                provider.clone(),
            )
            .build()
            .layer(origin(state.clone()))
    };
    let (mut a, mut b) = (replica(), replica());
    let old = start_held_fill(&a, &state, request()).await;
    // No epoch yet. Both calls bypass storage.
    assert_eq!(body(&mut b, request()).await, "#2");
    state.release.notify_one();
    assert_eq!(old.await.unwrap(), "#1");
    assert_eq!(backend.counts(), (0, 0));

    let epoch = provider.ensure_group(&"t1".into());
    *state.held.lock().unwrap() = false;
    let old = start_held_fill(&a, &state, request()).await;
    assert_eq!(
        body(&mut b, Request::get("/b").body(()).unwrap()).await,
        "#4"
    );
    // Same logical key and revision, different dependency.
    assert_eq!(body(&mut b, request()).await, "#5");
    provider
        .advance(&AdvanceBatch::new("t1", epoch).scope("/a", Revision(1)))
        .await
        .unwrap();
    assert_eq!(body(&mut b, request()).await, "#6");
    state.release.notify_one();
    assert_eq!(old.await.unwrap(), "#3");
    assert_eq!(backend.counts(), (4, 3));
    assert_eq!(body(&mut a, request()).await, "#6");
    assert_eq!(
        body(&mut a, Request::get("/b").body(()).unwrap()).await,
        "#4"
    );
}

#[tokio::test]
async fn rejected_failed_and_retried_fills_remain_independent() {
    let backend = Counting::default();
    let calls = Arc::new(AtomicUsize::new(0));
    let mut svc = builder(&backend, true)
        .local_miss_coalescing(false)
        .build()
        .layer(service_fn(move |_: Request<()>| {
            let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
            async move {
                let mut res = Response::new(Full::from(format!("#{n}")));
                res.extensions_mut().insert(CacheEligible);
                match n {
                    1 => {
                        res.extensions_mut().insert(CacheIneligible("veto"));
                    }
                    2 => {
                        res.headers_mut()
                            .insert("cache-control", "no-store".parse().unwrap());
                    }
                    3 => return Err("origin failed"),
                    _ => {}
                }
                Ok(res)
            }
        }));
    assert_eq!(body(&mut svc, request()).await, "#1");
    assert_eq!(body(&mut svc, request()).await, "#2");
    assert_eq!(
        svc.clone()
            .oneshot(request())
            .await
            .err()
            .unwrap()
            .to_string(),
        "origin failed"
    );
    assert_eq!(backend.counts(), (3, 0));
    backend.0.lock().unwrap().fail = true;
    assert_eq!(body(&mut svc, request()).await, "#4");
    assert_eq!(backend.counts(), (4, 1));
    backend.0.lock().unwrap().fail = false;
    assert_eq!(body(&mut svc, request()).await, "#5");
    assert_eq!(body(&mut svc, request()).await, "#5");
    assert_eq!(backend.counts(), (6, 2));
}

#[tokio::test]
async fn disabled_followers_fetch_independently_in_the_refresh_window() {
    let backend = Counting::default();
    let state = SlowFirstCall::default();
    let mut svc = builder(&backend, false)
        .refresh_before(Duration::from_secs(120))
        .local_miss_coalescing(false)
        .build()
        .layer(origin(state.clone()));
    // Seed a hit whose 60 s lifetime falls inside the refresh window.
    *state.held.lock().unwrap() = true;
    assert_eq!(body(&mut svc, request()).await, "#1");
    *state.held.lock().unwrap() = false;
    let first = start_held_fill(&svc, &state, request()).await;
    assert_eq!(
        body(&mut svc, request()).now_or_never().as_deref(),
        Some("#3")
    );
    state.release.notify_one();
    assert_eq!(first.await.unwrap(), "#2");
    assert_eq!(backend.counts(), (3, 3));
}
