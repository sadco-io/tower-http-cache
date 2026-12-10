//! `KeyPolicy` decisions and the `BypassCache` request extension.
use std::convert::Infallible;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use bytes::Bytes;
use http::request::Parts;
use http::{Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use tower::{Layer, Service, ServiceExt, service_fn};
use tower_http_cache::layer::SyncBoxBody;
use tower_http_cache::prelude::*;

/// Set by (simulated) authentication middleware.
#[derive(Clone)]
struct Partition(&'static str);

fn counting_origin(
    calls: Arc<AtomicUsize>,
) -> impl Service<
    Request<()>,
    Response = Response<Full<Bytes>>,
    Error = Infallible,
    Future = impl std::future::Future<Output = Result<Response<Full<Bytes>>, Infallible>>
             + Send
             + 'static,
> + Clone {
    service_fn(move |req: Request<()>| {
        let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
        let partition = req.extensions().get::<Partition>().map_or("none", |p| p.0);
        async move {
            Ok::<_, Infallible>(
                Response::builder()
                    .status(StatusCode::OK)
                    .body(Full::from(format!("{partition} #{n}")))
                    .unwrap(),
            )
        }
    })
}

async fn body_of<S>(svc: &mut S, req: Request<()>) -> String
where
    S: Service<Request<()>, Response = Response<SyncBoxBody>>,
    S::Error: std::fmt::Debug,
{
    let response = svc.ready().await.unwrap().call(req).await.unwrap();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    String::from_utf8(bytes.to_vec()).unwrap()
}

fn get(path: &str, partition: Option<&'static str>) -> Request<()> {
    let mut req = Request::get(path).body(()).unwrap();
    if let Some(p) = partition {
        req.extensions_mut().insert(Partition(p));
    }
    req
}

/// Keys by the partition extension; bypasses when it is absent.
fn partition_policy(parts: &Parts) -> CacheDecision {
    match parts.extensions.get::<Partition>() {
        Some(p) => CacheDecision::shared(format!("{}|{}", p.0, parts.uri.path())),
        None => CacheDecision::bypass(BypassReason::MISSING_CONTEXT),
    }
}

#[tokio::test]
async fn policy_keys_from_request_extensions() {
    let calls = Arc::new(AtomicUsize::new(0));
    let layer = CacheLayer::builder(InMemoryBackend::new(64))
        .ttl(Duration::from_secs(60))
        .key_policy(partition_policy)
        .build();
    let mut svc = layer.layer(counting_origin(calls.clone()));

    assert_eq!(body_of(&mut svc, get("/items", Some("a"))).await, "a #1");
    assert_eq!(body_of(&mut svc, get("/items", Some("b"))).await, "b #2");
    assert_eq!(body_of(&mut svc, get("/items", Some("a"))).await, "a #1");
    assert_eq!(body_of(&mut svc, get("/items", Some("b"))).await, "b #2");
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn missing_context_bypasses_lookup_and_storage() {
    let calls = Arc::new(AtomicUsize::new(0));
    let backend = InMemoryBackend::new(64);
    let layer = CacheLayer::builder(backend.clone())
        .ttl(Duration::from_secs(60))
        .key_policy(partition_policy)
        .build();
    let mut svc = layer.layer(counting_origin(calls.clone()));

    assert_eq!(body_of(&mut svc, get("/items", None)).await, "none #1");
    assert_eq!(body_of(&mut svc, get("/items", None)).await, "none #2");
    assert!(backend.get("/items").await.unwrap().is_none());
}

#[tokio::test]
async fn bypass_cache_extension_skips_lookup_and_storage() {
    let calls = Arc::new(AtomicUsize::new(0));
    let layer = CacheLayer::builder(InMemoryBackend::new(64))
        .ttl(Duration::from_secs(60))
        .key_policy(partition_policy)
        .build();
    let mut svc = layer.layer(counting_origin(calls.clone()));

    // Warm the entry.
    assert_eq!(body_of(&mut svc, get("/items", Some("a"))).await, "a #1");

    // A held request must not be answered from the cache...
    let mut held = get("/items", Some("a"));
    held.extensions_mut()
        .insert(BypassCache::new(BypassReason::new("pending_write")));
    assert_eq!(body_of(&mut svc, held).await, "a #2");

    // ...nor replace what is stored.
    assert_eq!(body_of(&mut svc, get("/items", Some("a"))).await, "a #1");
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn layer_gates_run_before_the_policy() {
    let consulted = Arc::new(AtomicUsize::new(0));
    let calls = Arc::new(AtomicUsize::new(0));
    let policy = {
        let consulted = consulted.clone();
        move |parts: &Parts| {
            consulted.fetch_add(1, Ordering::SeqCst);
            CacheDecision::shared(parts.uri.path())
        }
    };
    let layer = CacheLayer::builder(InMemoryBackend::new(64))
        .ttl(Duration::from_secs(60))
        .key_policy(policy)
        .build();
    let mut svc = layer.layer(counting_origin(calls.clone()));

    // Uncacheable method, request no-store, and an explicit bypass never
    // reach the policy.
    body_of(&mut svc, Request::post("/items").body(()).unwrap()).await;
    body_of(
        &mut svc,
        Request::get("/items")
            .header(http::header::CACHE_CONTROL, "no-store")
            .body(())
            .unwrap(),
    )
    .await;
    let mut bypass = get("/items", None);
    bypass.extensions_mut().insert(BypassCache::default());
    body_of(&mut svc, bypass).await;
    assert_eq!(consulted.load(Ordering::SeqCst), 0);

    body_of(&mut svc, get("/items", None)).await;
    assert_eq!(consulted.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn shared_decisions_keep_the_cookie_bypass() {
    let calls = Arc::new(AtomicUsize::new(0));
    let layer = CacheLayer::builder(InMemoryBackend::new(64))
        .ttl(Duration::from_secs(60))
        .key_policy(|parts: &Parts| CacheDecision::shared(parts.uri.path()))
        .build();
    let mut svc = layer.layer(counting_origin(calls.clone()));

    let with_cookie = || {
        Request::get("/items")
            .header(http::header::COOKIE, "session=1")
            .body(())
            .unwrap()
    };
    body_of(&mut svc, with_cookie()).await;
    body_of(&mut svc, with_cookie()).await;
    assert_eq!(
        calls.load(Ordering::SeqCst),
        2,
        "default CookiePolicy::Bypass still applies to shared decisions"
    );
}

#[tokio::test]
async fn shared_keys_cannot_address_scoped_entries() {
    let calls = Arc::new(AtomicUsize::new(0));
    let backend = InMemoryBackend::new(64);
    let layer = CacheLayer::builder(backend.clone())
        .ttl(Duration::from_secs(60))
        .key_policy(|_: &Parts| CacheDecision::shared(format!("thc:scoped:{}", "0".repeat(64))))
        .build();
    let mut svc = layer.layer(counting_origin(calls.clone()));

    body_of(&mut svc, get("/items", None)).await;
    body_of(&mut svc, get("/items", None)).await;
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}
