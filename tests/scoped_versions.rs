//! Scoped caching: version-checked keys, guarded fills, bypass on an
//! unavailable authority, and scoped admission.
use std::convert::Infallible;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use http::request::Parts;
use http::{Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use tokio::sync::Notify;
use tower::{Layer, Service, ServiceExt, service_fn};
use tower_http_cache::backend::CacheRead;
use tower_http_cache::error::CacheError;
use tower_http_cache::layer::SyncBoxBody;
use tower_http_cache::prelude::*;
use tower_http_cache::version::{
    AdvanceReport, RotateOutcome, VersionError, VersionRead, VersionSnapshot,
};

/// What authentication middleware would put on the request.
#[derive(Clone)]
struct Caller {
    tenant: &'static str,
    role: &'static str,
}

/// Keys by tenant (group), route and role; depends on one scope per path.
fn policy(parts: &Parts) -> CacheDecision {
    let Some(caller) = parts.extensions.get::<Caller>() else {
        return CacheDecision::bypass(BypassReason::MISSING_CONTEXT);
    };
    let path = parts.uri.path();
    CacheDecision::scoped(
        ScopedKey::new(caller.tenant, format!("{path} role={}", caller.role))
            .scope(format!("doc:{path}")),
    )
}

fn get(path: &str, tenant: &'static str, role: &'static str) -> Request<()> {
    let mut req = Request::get(path).body(()).unwrap();
    req.extensions_mut().insert(Caller { tenant, role });
    req
}

type Respond = Arc<dyn Fn(&mut Response<Full<Bytes>>) + Send + Sync>;

/// Pauses the first origin call until released.
#[derive(Default)]
struct Hold {
    entered: Notify,
    release: Notify,
}

#[derive(Clone)]
struct Origin {
    calls: Arc<AtomicUsize>,
    bypassed: Arc<Mutex<Vec<&'static str>>>,
    respond: Respond,
    hold: Arc<Mutex<Option<Arc<Hold>>>>,
}

impl Origin {
    fn new() -> Self {
        Self::responding(|_| {})
    }

    /// Eligible 200s, adjusted by `respond`.
    fn responding(respond: impl Fn(&mut Response<Full<Bytes>>) + Send + Sync + 'static) -> Self {
        Self {
            calls: Arc::default(),
            bypassed: Arc::default(),
            respond: Arc::new(respond),
            hold: Arc::default(),
        }
    }

    fn hold_first_call(&self) -> Arc<Hold> {
        let hold = Arc::new(Hold::default());
        *self.hold.lock().unwrap() = Some(hold.clone());
        hold
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    fn bypassed(&self) -> Vec<&'static str> {
        self.bypassed.lock().unwrap().clone()
    }
}

fn serve(
    origin: Origin,
) -> impl Service<
    Request<()>,
    Response = Response<Full<Bytes>>,
    Error = Infallible,
    Future = impl std::future::Future<Output = Result<Response<Full<Bytes>>, Infallible>>
             + Send
             + 'static,
> + Clone {
    service_fn(move |req: Request<()>| {
        let origin = origin.clone();
        async move {
            let n = origin.calls.fetch_add(1, Ordering::SeqCst) + 1;
            if let Some(bypassed) = req.extensions().get::<CacheBypassed>() {
                origin
                    .bypassed
                    .lock()
                    .unwrap()
                    .push(bypassed.reason().as_str());
            }
            let who = req
                .extensions()
                .get::<Caller>()
                .map_or("anonymous".to_owned(), |c| {
                    format!("{} {}", c.tenant, c.role)
                });
            let hold = origin.hold.lock().unwrap().take();
            if let Some(hold) = hold {
                hold.entered.notify_one();
                hold.release.notified().await;
            }
            let mut response = Response::new(Full::from(format!("{who} #{n}")));
            response.extensions_mut().insert(CacheEligible);
            (origin.respond)(&mut response);
            Ok::<_, Infallible>(response)
        }
    })
}

/// In-memory backend that counts stores.
#[derive(Clone)]
struct Recording {
    inner: InMemoryBackend,
    sets: Arc<AtomicUsize>,
}

impl Recording {
    fn new() -> Self {
        Self {
            inner: InMemoryBackend::new(1_000),
            sets: Arc::default(),
        }
    }

    fn sets(&self) -> usize {
        self.sets.load(Ordering::SeqCst)
    }
}

impl CacheBackend for Recording {
    async fn get(&self, key: &str) -> Result<Option<CacheRead>, CacheError> {
        self.inner.get(key).await
    }

    async fn set(
        &self,
        key: String,
        entry: CacheEntry,
        ttl: Duration,
        stale_for: Duration,
    ) -> Result<(), CacheError> {
        self.sets.fetch_add(1, Ordering::SeqCst);
        self.inner.set(key, entry, ttl, stale_for).await
    }

    async fn invalidate(&self, key: &str) -> Result<(), CacheError> {
        self.inner.invalidate(key).await
    }
}

#[derive(Clone, Copy, Default)]
enum Fault {
    #[default]
    None,
    Error,
    Unverified,
    Delay(Duration),
}

/// Wraps a `LocalVersionProvider` and injects failures into reads.
#[derive(Clone, Default)]
struct FaultyProvider {
    inner: LocalVersionProvider,
    fault: Arc<Mutex<Fault>>,
}

impl FaultyProvider {
    fn set(&self, fault: Fault) {
        *self.fault.lock().unwrap() = fault;
    }
}

impl VersionProvider for FaultyProvider {
    async fn read(&self, group: &GroupId, scopes: &[ScopeId]) -> Result<VersionRead, VersionError> {
        let fault = *self.fault.lock().unwrap();
        match fault {
            Fault::None => self.inner.read(group, scopes).await,
            Fault::Error => Err(VersionError::new("injected")),
            Fault::Unverified => Ok(VersionRead::Unverified("injected")),
            Fault::Delay(delay) => {
                tokio::time::sleep(delay).await;
                self.inner.read(group, scopes).await
            }
        }
    }

    async fn is_current(&self, snapshot: &VersionSnapshot) -> Result<bool, VersionError> {
        self.inner.is_current(snapshot).await
    }

    async fn advance(&self, batch: &AdvanceBatch) -> Result<AdvanceReport, VersionError> {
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

async fn body<S>(svc: &mut S, req: Request<()>) -> String
where
    S: Service<Request<()>, Response = Response<SyncBoxBody>>,
    S::Error: std::fmt::Debug,
{
    let response = svc.ready().await.unwrap().call(req).await.unwrap();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    String::from_utf8(bytes.to_vec()).unwrap()
}

fn scoped_layer<B: CacheBackend, P: VersionProvider>(backend: B, provider: P) -> CacheLayer<B> {
    CacheLayer::builder(backend)
        .ttl(Duration::from_secs(60))
        .scoped(policy, provider)
        .build()
}

fn advance_doc(epoch: Epoch, path: &str, revision: u64) -> AdvanceBatch {
    AdvanceBatch::new("t1", epoch).scope(format!("doc:{path}"), Revision(revision))
}

#[tokio::test]
async fn entries_are_shared_only_within_a_scoped_key() {
    let provider = LocalVersionProvider::new();
    provider.ensure_group(&"t1".into());
    provider.ensure_group(&"t2".into());
    let origin = Origin::new();
    let mut svc = scoped_layer(InMemoryBackend::new(100), provider).layer(serve(origin.clone()));

    assert_eq!(
        body(&mut svc, get("/doc/1", "t1", "admin")).await,
        "t1 admin #1"
    );
    assert_eq!(
        body(&mut svc, get("/doc/1", "t1", "admin")).await,
        "t1 admin #1"
    );
    assert_eq!(
        body(&mut svc, get("/doc/1", "t1", "viewer")).await,
        "t1 viewer #2"
    );
    assert_eq!(
        body(&mut svc, get("/doc/1", "t2", "admin")).await,
        "t2 admin #3"
    );

    // The key partitions callers, so credentials do not trigger the
    // shared-cache bypass.
    let mut with_credentials = get("/doc/1", "t1", "admin");
    with_credentials
        .headers_mut()
        .insert(http::header::AUTHORIZATION, "Bearer x".parse().unwrap());
    with_credentials
        .headers_mut()
        .insert(http::header::COOKIE, "session=1".parse().unwrap());
    assert_eq!(body(&mut svc, with_credentials).await, "t1 admin #1");
    assert_eq!(origin.calls(), 3);
    assert!(origin.bypassed().is_empty());
}

#[tokio::test]
async fn missing_context_bypasses_and_stores_nothing() {
    let provider = LocalVersionProvider::new();
    provider.ensure_group(&"t1".into());
    let backend = Recording::new();
    let origin = Origin::new();
    let mut svc = scoped_layer(backend.clone(), provider).layer(serve(origin.clone()));

    let anonymous = || Request::get("/doc/1").body(()).unwrap();
    assert_eq!(body(&mut svc, anonymous()).await, "anonymous #1");
    assert_eq!(body(&mut svc, anonymous()).await, "anonymous #2");
    assert_eq!(backend.sets(), 0);
}

#[tokio::test]
async fn an_advance_invalidates_every_replica_without_notification() {
    let provider = LocalVersionProvider::new();
    let epoch = provider.ensure_group(&"t1".into());
    let shared_l2 = InMemoryBackend::new(100);
    let origin = Origin::new();
    let mut replica_b =
        scoped_layer(shared_l2.clone(), provider.clone()).layer(serve(origin.clone()));

    assert_eq!(
        body(&mut replica_b, get("/doc/1", "t1", "admin")).await,
        "t1 admin #1"
    );
    assert_eq!(
        body(&mut replica_b, get("/doc/1", "t1", "admin")).await,
        "t1 admin #1"
    );

    // Replica A's write path publishes the new revision.
    provider
        .advance(&advance_doc(epoch, "/doc/1", 1))
        .await
        .unwrap();

    assert_eq!(
        body(&mut replica_b, get("/doc/1", "t1", "admin")).await,
        "t1 admin #2"
    );
    // Other paths in the group keep their entries.
    assert_eq!(
        body(&mut replica_b, get("/doc/2", "t1", "admin")).await,
        "t1 admin #3"
    );
    assert_eq!(
        body(&mut replica_b, get("/doc/2", "t1", "admin")).await,
        "t1 admin #3"
    );

    // A rebuilt replica on the same L2 sees only post-advance entries.
    let mut rebuilt = scoped_layer(shared_l2, provider).layer(serve(origin.clone()));
    assert_eq!(
        body(&mut rebuilt, get("/doc/1", "t1", "admin")).await,
        "t1 admin #2"
    );
    assert_eq!(origin.calls(), 3);
}

#[tokio::test]
async fn a_fill_fetched_before_an_advance_is_discarded() {
    let provider = LocalVersionProvider::new();
    let epoch = provider.ensure_group(&"t1".into());
    let backend = Recording::new();
    let origin = Origin::new();
    let svc = scoped_layer(backend.clone(), provider.clone()).layer(serve(origin.clone()));

    let hold = origin.hold_first_call();
    let mut first = svc.clone();
    let in_flight =
        tokio::spawn(async move { body(&mut first, get("/doc/1", "t1", "admin")).await });
    hold.entered.notified().await;
    provider
        .advance(&advance_doc(epoch, "/doc/1", 1))
        .await
        .unwrap();
    hold.release.notify_one();

    // The caller still gets its response; the cache does not keep it.
    assert_eq!(in_flight.await.unwrap(), "t1 admin #1");
    assert_eq!(backend.sets(), 0);

    let mut svc = svc;
    assert_eq!(
        body(&mut svc, get("/doc/1", "t1", "admin")).await,
        "t1 admin #2"
    );
    assert_eq!(
        body(&mut svc, get("/doc/1", "t1", "admin")).await,
        "t1 admin #2"
    );
    assert_eq!(backend.sets(), 1);
}

#[tokio::test]
async fn epoch_rotation_makes_old_entries_unreachable() {
    let provider = LocalVersionProvider::new();
    let epoch = provider.ensure_group(&"t1".into());
    let origin = Origin::new();
    let mut svc =
        scoped_layer(InMemoryBackend::new(100), provider.clone()).layer(serve(origin.clone()));

    assert_eq!(
        body(&mut svc, get("/doc/1", "t1", "admin")).await,
        "t1 admin #1"
    );
    let rotated = provider
        .rotate_epoch(&"t1".into(), Some(epoch), Epoch::generate())
        .await
        .unwrap();
    assert!(matches!(rotated, RotateOutcome::Rotated { .. }));
    assert_eq!(
        body(&mut svc, get("/doc/1", "t1", "admin")).await,
        "t1 admin #2"
    );
    assert_eq!(
        body(&mut svc, get("/doc/1", "t1", "admin")).await,
        "t1 admin #2"
    );
}

#[tokio::test]
async fn an_unavailable_authority_bypasses_and_marks_the_request() {
    let provider = FaultyProvider::default();
    provider.inner.ensure_group(&"t1".into());
    let backend = Recording::new();
    let origin = Origin::new();
    let mut svc = CacheLayer::builder(backend.clone())
        .ttl(Duration::from_secs(60))
        .scoped(policy, provider.clone())
        .version_timeout(Duration::from_millis(20))
        .build()
        .layer(serve(origin.clone()));

    for fault in [
        Fault::Error,
        Fault::Unverified,
        Fault::Delay(Duration::from_millis(500)),
    ] {
        provider.set(fault);
        body(&mut svc, get("/doc/1", "t1", "admin")).await;
    }
    // A group with no epoch is unverified too.
    provider.set(Fault::None);
    body(&mut svc, get("/doc/1", "t2", "admin")).await;

    assert_eq!(
        origin.bypassed(),
        [
            "version_error",
            "version_unverified",
            "version_timeout",
            "version_unverified"
        ]
    );
    assert_eq!(backend.sets(), 0);

    // Once the authority answers again, the cache is used.
    assert_eq!(
        body(&mut svc, get("/doc/1", "t1", "admin")).await,
        "t1 admin #5"
    );
    assert_eq!(
        body(&mut svc, get("/doc/1", "t1", "admin")).await,
        "t1 admin #5"
    );
    assert_eq!(backend.sets(), 1);
}

#[tokio::test]
async fn scoped_decisions_without_a_provider_bypass() {
    let origin = Origin::new();
    let mut svc = CacheLayer::builder(InMemoryBackend::new(100))
        .key_policy(policy)
        .build()
        .layer(serve(origin.clone()));

    body(&mut svc, get("/doc/1", "t1", "admin")).await;
    body(&mut svc, get("/doc/1", "t1", "admin")).await;
    assert_eq!(origin.calls(), 2);
    assert_eq!(origin.bypassed(), ["no_version_provider"; 2]);
}

#[tokio::test]
async fn bypass_cache_extension_skips_a_warm_scoped_entry() {
    let provider = LocalVersionProvider::new();
    provider.ensure_group(&"t1".into());
    let origin = Origin::new();
    let mut svc = scoped_layer(InMemoryBackend::new(100), provider).layer(serve(origin.clone()));

    assert_eq!(
        body(&mut svc, get("/doc/1", "t1", "admin")).await,
        "t1 admin #1"
    );
    let mut held = get("/doc/1", "t1", "admin");
    held.extensions_mut().insert(BypassCache::default());
    assert_eq!(body(&mut svc, held).await, "t1 admin #2");
    assert_eq!(
        body(&mut svc, get("/doc/1", "t1", "admin")).await,
        "t1 admin #1"
    );
    assert!(
        origin.bypassed().is_empty(),
        "an explicit bypass is not a failure"
    );
}

#[tokio::test]
async fn scoped_admission_stores_only_eligible_cacheable_responses() {
    type Adjust = fn(&mut Response<Full<Bytes>>);
    let cases: [(&str, Adjust); 7] = [
        ("unmarked", |r| {
            r.extensions_mut().remove::<CacheEligible>();
        }),
        ("vetoed", |r| {
            r.extensions_mut().insert(CacheIneligible("masked"));
        }),
        ("forbidden", |r| *r.status_mut() = StatusCode::FORBIDDEN),
        ("not found", |r| *r.status_mut() = StatusCode::NOT_FOUND),
        ("no-store", |r| {
            r.headers_mut()
                .insert(http::header::CACHE_CONTROL, "no-store".parse().unwrap());
        }),
        ("private", |r| {
            r.headers_mut()
                .insert(http::header::CACHE_CONTROL, "private".parse().unwrap());
        }),
        ("set-cookie", |r| {
            r.headers_mut()
                .insert(http::header::SET_COOKIE, "a=b".parse().unwrap());
        }),
    ];
    for (name, adjust) in cases {
        let provider = LocalVersionProvider::new();
        provider.ensure_group(&"t1".into());
        let backend = Recording::new();
        let origin = Origin::responding(adjust);
        let mut svc = CacheLayer::builder(backend.clone())
            .ttl(Duration::from_secs(60))
            .negative_ttl(Duration::from_secs(60))
            .scoped(policy, provider)
            .build()
            .layer(serve(origin.clone()));
        body(&mut svc, get("/doc/1", "t1", "admin")).await;
        body(&mut svc, get("/doc/1", "t1", "admin")).await;
        assert_eq!(backend.sets(), 0, "{name}");
        assert_eq!(origin.calls(), 2, "{name}");
    }
}
