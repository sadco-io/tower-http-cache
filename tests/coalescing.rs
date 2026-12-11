//! Bounded waits for another request's in-flight fill.
use std::convert::Infallible;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use http::request::Parts;
use http::{Request, Response};
use http_body_util::{BodyExt, Full};
use tokio::sync::Notify;
use tower::{Layer, Service, ServiceExt, service_fn};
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
    let state = SlowFirstCall::default();
    let svc = CacheLayer::builder(InMemoryBackend::new(100))
        .ttl(Duration::from_secs(60))
        .coalesce_timeout(Duration::from_millis(50))
        .build()
        .layer(origin(state.clone()));
    let first = start_held_fill(&svc, &state, Request::get("/a").body(()).unwrap()).await;

    let waiter = Request::get("/a").body(()).unwrap();
    assert_eq!(within_5s(body(&mut svc.clone(), waiter)).await, "#2");

    state.release.notify_one();
    assert_eq!(first.await.unwrap(), "#1");
}

fn scoped_policy(parts: &Parts) -> CacheDecision {
    CacheDecision::scoped(ScopedKey::new("t1", parts.uri.path()).scope("doc"))
}

#[tokio::test]
async fn scoped_waiters_still_share_a_fill_within_the_default_bound() {
    let provider = LocalVersionProvider::new();
    provider.ensure_group(&"t1".into());
    let state = SlowFirstCall::default();
    let svc = CacheLayer::builder(InMemoryBackend::new(100))
        .ttl(Duration::from_secs(60))
        .scoped(scoped_policy, provider)
        .build()
        .layer(origin(state.clone()));
    let first = start_held_fill(&svc, &state, Request::get("/a").body(()).unwrap()).await;

    let mut waiter_svc = svc.clone();
    let waiter =
        tokio::spawn(
            async move { body(&mut waiter_svc, Request::get("/a").body(()).unwrap()).await },
        );
    tokio::time::sleep(Duration::from_millis(50)).await;
    state.release.notify_one();

    assert_eq!(first.await.unwrap(), "#1");
    assert_eq!(
        within_5s(waiter).await.unwrap(),
        "#1",
        "the waiter shares the fill"
    );
    assert_eq!(state.calls.load(Ordering::SeqCst), 1);
}
