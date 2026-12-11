//! RFC 9111 §4.1: a stored response that varies on request headers is only
//! reused for requests whose values for those headers match.
use std::convert::Infallible;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use bytes::Bytes;
use http::header::{ACCEPT_LANGUAGE, RANGE, VARY};
use http::{Request, Response, StatusCode, Version};
use http_body_util::{BodyExt, Full};
use tower::{Layer, Service, ServiceExt, service_fn};
use tower_http_cache::backend::CacheEntry;
use tower_http_cache::layer::SyncBoxBody;
use tower_http_cache::prelude::*;
use tower_http_cache::streaming::StreamingPolicy;

/// Origin whose body depends on `header`, declared through `Vary`.
fn varying_origin(
    calls: Arc<AtomicUsize>,
    header: &'static str,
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
        let value = req
            .headers()
            .get(header)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("none")
            .to_owned();
        async move {
            Ok::<_, Infallible>(
                Response::builder()
                    .status(StatusCode::OK)
                    .header(VARY, header)
                    .body(Full::from(format!("{value} #{n}")))
                    .unwrap(),
            )
        }
    })
}

async fn get<S>(
    svc: &mut S,
    header: Option<(&'static str, &'static str)>,
) -> (String, http::HeaderMap)
where
    S: Service<Request<()>, Response = Response<SyncBoxBody>>,
    S::Error: std::fmt::Debug,
{
    let mut builder = Request::get("/greeting");
    if let Some((name, value)) = header {
        builder = builder.header(name, value);
    }
    let response = svc
        .ready()
        .await
        .unwrap()
        .call(builder.body(()).unwrap())
        .await
        .unwrap();
    let headers = response.headers().clone();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    (String::from_utf8(body.to_vec()).unwrap(), headers)
}

#[tokio::test]
async fn variants_are_only_served_to_matching_requests() {
    let calls = Arc::new(AtomicUsize::new(0));
    let layer = CacheLayer::builder(InMemoryBackend::new(64))
        .ttl(Duration::from_secs(60))
        .build();
    let mut svc = layer.layer(varying_origin(calls.clone(), "accept-language"));

    let en = Some(("accept-language", "en"));
    let fr = Some(("accept-language", "fr"));

    assert_eq!(get(&mut svc, en).await.0, "en #1");
    assert_eq!(get(&mut svc, en).await.0, "en #1", "same value: hit");
    assert_eq!(get(&mut svc, fr).await.0, "fr #2", "different value: miss");
    assert_eq!(
        get(&mut svc, fr).await.0,
        "fr #2",
        "the new variant is reused"
    );
    assert_eq!(
        get(&mut svc, None).await.0,
        "none #3",
        "absent header: miss"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn a_varying_identity_header_never_crosses_callers() {
    // An application that partitions responses with `Vary` on a request
    // header must never see one caller's response served to another.
    let calls = Arc::new(AtomicUsize::new(0));
    let layer = CacheLayer::builder(InMemoryBackend::new(64))
        .ttl(Duration::from_secs(60))
        .build();
    let mut svc = layer.layer(varying_origin(calls.clone(), "x-tenant"));

    assert_eq!(get(&mut svc, Some(("x-tenant", "a"))).await.0, "a #1");
    assert_eq!(get(&mut svc, Some(("x-tenant", "b"))).await.0, "b #2");
    assert_eq!(get(&mut svc, Some(("x-tenant", "b"))).await.0, "b #2");
    assert_eq!(get(&mut svc, Some(("x-tenant", "a"))).await.0, "a #3");
}

#[tokio::test]
async fn hits_keep_vary_and_never_expose_the_internal_digest() {
    let calls = Arc::new(AtomicUsize::new(0));
    // An allowlist that omits `Vary` must not disable variant matching.
    let layer = CacheLayer::builder(InMemoryBackend::new(64))
        .ttl(Duration::from_secs(60))
        .header_allowlist(["content-type"])
        .build();
    let mut svc = layer.layer(varying_origin(calls.clone(), "accept-language"));

    get(&mut svc, Some(("accept-language", "en"))).await;
    let (body, headers) = get(&mut svc, Some(("accept-language", "en"))).await;
    assert_eq!(body, "en #1");
    assert_eq!(headers.get(VARY).unwrap(), "accept-language");
    assert!(
        headers.keys().all(|name| !name.as_str().starts_with(':')),
        "internal pseudo-headers must not be emitted: {headers:?}"
    );

    let (body, _) = get(&mut svc, Some(("accept-language", "de"))).await;
    assert_eq!(
        body, "de #2",
        "allowlist without Vary still matches variants"
    );
}

#[tokio::test]
async fn entries_stored_without_a_digest_are_refetched() {
    // Entries written before the digest existed carry `Vary` but no match
    // condition; they must not be served to a request they may not fit.
    let calls = Arc::new(AtomicUsize::new(0));
    let backend = InMemoryBackend::new(64);
    backend
        .set(
            "/greeting".to_owned(),
            CacheEntry::new(
                StatusCode::OK,
                Version::HTTP_11,
                vec![("vary".to_owned(), b"accept-language".to_vec())],
                Bytes::from_static(b"legacy"),
            ),
            Duration::from_secs(60),
            Duration::ZERO,
        )
        .await
        .unwrap();
    let layer = CacheLayer::builder(backend)
        .ttl(Duration::from_secs(60))
        .build();
    let mut svc = layer.layer(varying_origin(calls.clone(), "accept-language"));

    assert_eq!(
        get(&mut svc, Some(("accept-language", "en"))).await.0,
        "en #1"
    );
    assert_eq!(
        get(&mut svc, Some(("accept-language", "en"))).await.0,
        "en #1"
    );
}

#[tokio::test]
async fn chunk_cache_range_hits_match_variants() {
    let calls = Arc::new(AtomicUsize::new(0));
    let streaming = StreamingPolicy {
        enable_chunk_cache: true,
        min_chunk_file_size: 0,
        chunk_size: 4,
        ..StreamingPolicy::default()
    };
    let layer = CacheLayer::builder(InMemoryBackend::new(64))
        .ttl(Duration::from_secs(60))
        .policy(
            tower_http_cache::policy::CachePolicy::default()
                .with_ttl(Duration::from_secs(60))
                .with_streaming_policy(streaming),
        )
        .build();
    let mut svc = layer.layer(varying_origin(calls.clone(), "accept-language"));

    // A full GET populates the chunk cache for the `en` variant.
    assert_eq!(
        get(&mut svc, Some(("accept-language", "en"))).await.0,
        "en #1"
    );

    let range = |lang: &'static str| {
        Request::get("/greeting")
            .header(ACCEPT_LANGUAGE, lang)
            .header(RANGE, "bytes=0-1")
            .body(())
            .unwrap()
    };

    let hit = svc.ready().await.unwrap().call(range("en")).await.unwrap();
    assert_eq!(hit.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        &hit.into_body().collect().await.unwrap().to_bytes()[..],
        b"en"
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "matching range is a chunk hit"
    );

    let other = svc.ready().await.unwrap().call(range("fr")).await.unwrap();
    let body = other.into_body().collect().await.unwrap().to_bytes();
    assert!(
        !body.starts_with(b"en"),
        "a range for another variant must not be served from the en chunks: {body:?}"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}
