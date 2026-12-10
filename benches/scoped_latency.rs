//! Warm-hit latency of shared and scoped keys. Every scoped request reads
//! its versions, so the version provider's latency adds to every hit; the
//! delayed variants show by how much.
//!
//! `cargo bench --bench scoped_latency --features conformance`
use std::convert::Infallible;
use std::sync::OnceLock;
use std::time::Duration;

use bytes::Bytes;
use criterion::{Criterion, criterion_group, criterion_main};
use http::request::Parts;
use http::{Request, Response};
use http_body_util::{BodyExt, Full};
use tokio::runtime::Runtime;
use tower::{Layer, Service, ServiceExt, service_fn};
use tower_http_cache::conformance::{Fault, FaultInjector};
use tower_http_cache::layer::SyncBoxBody;
use tower_http_cache::prelude::*;

fn tokio_runtime() -> &'static Runtime {
    static RUNTIME: OnceLock<Runtime> = OnceLock::new();
    RUNTIME.get_or_init(|| Runtime::new().expect("failed to build Tokio runtime"))
}

fn origin() -> impl Service<
    Request<()>,
    Response = Response<Full<Bytes>>,
    Error = Infallible,
    Future = impl std::future::Future<Output = Result<Response<Full<Bytes>>, Infallible>>
             + Send
             + 'static,
> + Clone {
    service_fn(|_req: Request<()>| async {
        let mut response = Response::new(Full::from(Bytes::from_static(b"{\"ok\":true}")));
        response.extensions_mut().insert(CacheEligible);
        Ok::<_, Infallible>(response)
    })
}

fn scoped_policy(parts: &Parts) -> CacheDecision {
    let path = parts.uri.path();
    CacheDecision::scoped(
        ScopedKey::new("tenant", format!("{path}|role=viewer"))
            .scope(format!("record:{path}"))
            .scope("role:viewer"),
    )
}

fn bench_hit<S>(c: &mut Criterion, name: &str, svc: S)
where
    S: Service<Request<()>, Response = Response<SyncBoxBody>> + Clone + Send + 'static,
    S::Future: Send,
    S::Error: std::fmt::Debug,
{
    let rt = tokio_runtime();
    let request = || Request::get("/records/7").body(()).unwrap();
    // Warm the entry.
    rt.block_on(svc.clone().oneshot(request())).unwrap();
    c.bench_function(name, |b| {
        b.iter(|| {
            rt.block_on(async {
                let response = svc.clone().oneshot(request()).await.unwrap();
                response.into_body().collect().await.unwrap();
            })
        })
    });
}

fn scoped_layer(provider: FaultInjector<LocalVersionProvider>) -> CacheLayer<InMemoryBackend> {
    provider.inner().ensure_group(&"tenant".into());
    CacheLayer::builder(InMemoryBackend::new(10_000))
        .ttl(Duration::from_secs(300))
        .scoped(scoped_policy, provider)
        .build()
}

fn bench_hit_latency(c: &mut Criterion) {
    let shared = CacheLayer::builder(InMemoryBackend::new(10_000))
        .ttl(Duration::from_secs(300))
        .build();
    bench_hit(c, "hit/shared", shared.layer(origin()));

    let local = FaultInjector::new(LocalVersionProvider::new());
    bench_hit(
        c,
        "hit/scoped_local_provider",
        scoped_layer(local).layer(origin()),
    );

    for delay_us in [200, 1_000] {
        let delayed = FaultInjector::new(LocalVersionProvider::new());
        let layer = scoped_layer(delayed.clone());
        delayed.set(Fault::Delay(Duration::from_micros(delay_us)));
        bench_hit(
            c,
            &format!("hit/scoped_provider_delay_{delay_us}us"),
            layer.layer(origin()),
        );
    }
}

criterion_group! {
    name = benches;
    config = Criterion::default().sample_size(50);
    targets = bench_hit_latency
}

criterion_main!(benches);
