//! Metrics for decisions, the version provider, scoped admission and
//! invalidation. One test: the debugging recorder is process-global.
use std::collections::HashMap;
use std::convert::Infallible;
use std::time::{Duration, SystemTime};

use bytes::Bytes;
use http::request::Parts;
use http::{Request, Response};
use http_body_util::{BodyExt, Full};
use metrics_util::debugging::{DebugValue, DebuggingRecorder};
use tower::{Layer, Service, ServiceExt, service_fn};
use tower_http_cache::conformance::{Fault, FaultInjector};
use tower_http_cache::layer::SyncBoxBody;
use tower_http_cache::prelude::*;

fn policy(parts: &Parts) -> CacheDecision {
    match parts.uri.path() {
        "/shared" => CacheDecision::shared("/shared"),
        "/none" => CacheDecision::bypass(BypassReason::MISSING_CONTEXT),
        path => CacheDecision::scoped(ScopedKey::new("t1", path).scope("doc")),
    }
}

async fn call<S>(svc: &mut S, req: Request<()>) -> String
where
    S: Service<Request<()>, Response = Response<SyncBoxBody>>,
    S::Error: std::fmt::Debug,
{
    let response = svc.ready().await.unwrap().call(req).await.unwrap();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    String::from_utf8(bytes.to_vec()).unwrap()
}

fn get(path: &str) -> Request<()> {
    Request::get(path).body(()).unwrap()
}

/// (name, sorted labels) -> value
type Snapshot = HashMap<(String, Vec<(String, String)>), DebugValue>;

fn counter(snapshot: &Snapshot, name: &str, labels: &[(&str, &str)]) -> u64 {
    let mut labels: Vec<(String, String)> = labels
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    labels.sort();
    match snapshot.get(&(name.to_owned(), labels)) {
        Some(DebugValue::Counter(n)) => *n,
        _ => 0,
    }
}

fn histogram_len(snapshot: &Snapshot, name: &str) -> usize {
    match snapshot.get(&(name.to_owned(), Vec::new())) {
        Some(DebugValue::Histogram(values)) => values.len(),
        _ => 0,
    }
}

#[tokio::test]
async fn scoped_caching_reports_decisions_versions_and_invalidations() {
    let recorder = DebuggingRecorder::new();
    let snapshotter = recorder.snapshotter();
    recorder.install().expect("one recorder per test binary");

    let provider = FaultInjector::new(LocalVersionProvider::new());
    let handle = InvalidationHandle::new(provider.clone());
    let epoch = handle.rotate_epoch(&"t1".into(), None).await.unwrap();

    let origin_provider = provider.clone();
    let origin = service_fn(move |req: Request<()>| {
        let provider = origin_provider.clone();
        async move {
            let mut response = Response::new(Full::from(Bytes::from_static(b"ok")));
            match req.uri().path() {
                "/unmarked" => {}
                // The versions become unverifiable while the response is
                // being produced, so the fill check fails.
                "/check-fails" => {
                    provider.set(Fault::Error);
                    response.extensions_mut().insert(CacheEligible);
                }
                _ => {
                    response.extensions_mut().insert(CacheEligible);
                }
            }
            Ok::<_, Infallible>(response)
        }
    });
    let mut svc = CacheLayer::builder(InMemoryBackend::new(100))
        .ttl(Duration::from_secs(60))
        .scoped(policy, provider.clone())
        .version_timeout(Duration::from_millis(20))
        .build()
        .layer(origin);

    call(&mut svc, get("/shared")).await;
    call(&mut svc, get("/none")).await;
    call(&mut svc, Request::post("/doc").body(()).unwrap()).await;
    call(&mut svc, get("/doc")).await; // scoped miss: read + check
    call(&mut svc, get("/doc")).await; // scoped hit: read
    call(&mut svc, get("/unmarked")).await; // admission rejects
    call(&mut svc, get("/check-fails")).await; // read ok, check errors
    provider.set(Fault::Unverified);
    call(&mut svc, get("/doc")).await;
    provider.set(Fault::Delay(Duration::from_millis(200)));
    call(&mut svc, get("/doc")).await;
    provider.set(Fault::None);

    handle
        .advance(
            &AdvanceBatch::new("t1", epoch)
                .scope("doc", Revision(1))
                .committed_at(SystemTime::now() - Duration::from_millis(5)),
        )
        .await
        .unwrap();

    let snapshot: Snapshot = snapshotter
        .snapshot()
        .into_vec()
        .into_iter()
        .map(|(key, _, _, value)| {
            let mut labels: Vec<(String, String)> = key
                .key()
                .labels()
                .map(|l| (l.key().to_owned(), l.value().to_owned()))
                .collect();
            labels.sort();
            ((key.key().name().to_owned(), labels), value)
        })
        .collect();

    let decision = |outcome, reason| {
        counter(
            &snapshot,
            "tower_http_cache.decision",
            &[("outcome", outcome), ("reason", reason)],
        )
    };
    assert_eq!(decision("shared", "key"), 1);
    assert_eq!(decision("bypass", "missing_context"), 1);
    assert_eq!(decision("bypass", "method"), 1);
    assert_eq!(decision("scoped", "current"), 4);
    assert_eq!(decision("bypass", "version_unverified"), 1);
    assert_eq!(decision("bypass", "version_timeout"), 1);

    assert_eq!(
        counter(
            &snapshot,
            "tower_http_cache.version_provider.unverified",
            &[("reason", "injected_fault")]
        ),
        1
    );
    assert_eq!(
        counter(
            &snapshot,
            "tower_http_cache.version_provider.error",
            &[("op", "read"), ("kind", "timeout")]
        ),
        1
    );
    assert_eq!(
        counter(
            &snapshot,
            "tower_http_cache.version_provider.error",
            &[("op", "check"), ("kind", "error")]
        ),
        1
    );
    assert_eq!(
        counter(
            &snapshot,
            "tower_http_cache.scoped.fill_discarded",
            &[("reason", "version_error")]
        ),
        1
    );
    assert_eq!(
        counter(
            &snapshot,
            "tower_http_cache.scoped.admission_rejected",
            &[("reason", "not_eligible")]
        ),
        1
    );
    // Six scoped requests read versions; two admitted fills were checked.
    assert_eq!(
        histogram_len(&snapshot, "tower_http_cache.version_provider.read_seconds"),
        6
    );
    assert_eq!(
        histogram_len(&snapshot, "tower_http_cache.version_provider.check_seconds"),
        2
    );
    assert_eq!(
        counter(
            &snapshot,
            "tower_http_cache.invalidation.outcome",
            &[("result", "applied")]
        ),
        1
    );
    assert_eq!(
        histogram_len(&snapshot, "tower_http_cache.invalidation.delay_seconds"),
        1
    );
}
