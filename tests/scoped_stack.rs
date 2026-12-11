//! End to end: authentication and authorization middleware around a scoped
//! cache layer, keyed through `from_extension`.
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::error_handling::HandleErrorLayer;
use axum::extract::{Path, Request, State};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use http::StatusCode;
use http::header::AUTHORIZATION;
use http_body_util::BodyExt;
use tower::{ServiceBuilder, ServiceExt};
use tower_http_cache::layer::BoxError;
use tower_http_cache::prelude::*;

/// What authentication verified about the caller.
#[derive(Clone)]
struct Caller {
    tenant: &'static str,
    user: &'static str,
    role: &'static str,
}

impl ScopedRequest for Caller {
    fn cache_decision(&self, request: &http::request::Parts) -> CacheDecision {
        let path = request.uri.path();
        CacheDecision::scoped(
            ScopedKey::new(self.tenant, format!("{path}|role={}", self.role))
                .scope(format!("record:{path}"))
                .scope(format!("role:{}", self.role)),
        )
    }
}

#[derive(Clone)]
struct App {
    tokens: Arc<HashMap<&'static str, Caller>>,
    revoked: Arc<Mutex<HashSet<&'static str>>>,
    handler_calls: Arc<AtomicUsize>,
}

impl App {
    fn new() -> Self {
        let callers = [
            ("token-alice", "alice", "viewer"),
            ("token-bob", "bob", "viewer"),
            ("token-carol", "carol", "auditor"),
        ];
        let tokens = callers
            .into_iter()
            .map(|(token, user, role)| {
                let caller = Caller {
                    tenant: "t1",
                    user,
                    role,
                };
                (token, caller)
            })
            .collect();
        Self {
            tokens: Arc::new(tokens),
            revoked: Arc::default(),
            handler_calls: Arc::default(),
        }
    }

    fn calls(&self) -> usize {
        self.handler_calls.load(Ordering::SeqCst)
    }
}

async fn authenticate(State(app): State<App>, mut req: Request, next: Next) -> Response {
    let caller = req
        .headers()
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .and_then(|token| app.tokens.get(token))
        .cloned();
    match caller {
        Some(caller) => {
            req.extensions_mut().insert(caller);
            next.run(req).await
        }
        None => StatusCode::UNAUTHORIZED.into_response(),
    }
}

async fn authorize(State(app): State<App>, req: Request, next: Next) -> Response {
    let allowed = req
        .extensions()
        .get::<Caller>()
        .is_some_and(|caller| !app.revoked.lock().unwrap().contains(caller.user));
    if allowed {
        next.run(req).await
    } else {
        StatusCode::FORBIDDEN.into_response()
    }
}

async fn record(State(app): State<App>, Path(id): Path<u32>) -> Response {
    let n = app.handler_calls.fetch_add(1, Ordering::SeqCst) + 1;
    let mut response = format!("record {id} #{n}").into_response();
    response.extensions_mut().insert(CacheEligible);
    response
}

fn cache(provider: LocalVersionProvider) -> CacheLayer<InMemoryBackend> {
    CacheLayer::builder(InMemoryBackend::new(100))
        .ttl(Duration::from_secs(60))
        .scoped(from_extension::<Caller>(), provider)
        .try_build()
        .unwrap()
}

/// Authentication, then authorization, then the cache, then the handler.
fn ordered(app: App, cache: CacheLayer<InMemoryBackend>) -> Router {
    Router::new()
        .route("/records/{id}", get(record))
        .layer(
            ServiceBuilder::new()
                .layer(middleware::from_fn_with_state(app.clone(), authenticate))
                .layer(middleware::from_fn_with_state(app.clone(), authorize))
                .layer(HandleErrorLayer::new(|_: BoxError| async {
                    StatusCode::INTERNAL_SERVER_ERROR
                }))
                .layer(cache),
        )
        .with_state(app)
}

async fn fetch(router: &Router, token: &str) -> (StatusCode, String) {
    let request = http::Request::get("/records/7")
        .header(AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap();
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

fn ok(body: &str) -> (StatusCode, String) {
    (StatusCode::OK, body.to_owned())
}

#[tokio::test]
async fn authorization_runs_before_every_hit() {
    let provider = LocalVersionProvider::new();
    provider.ensure_group(&"t1".into());
    let app = App::new();
    let router = ordered(app.clone(), cache(provider));

    assert_eq!(fetch(&router, "token-alice").await, ok("record 7 #1"));
    assert_eq!(fetch(&router, "token-alice").await, ok("record 7 #1"));
    // Same role, same key: bob shares alice's entry.
    assert_eq!(fetch(&router, "token-bob").await, ok("record 7 #1"));
    // Another role gets its own entry.
    assert_eq!(fetch(&router, "token-carol").await, ok("record 7 #2"));

    // Revoked access is denied in front of the cache, even with a warm entry.
    app.revoked.lock().unwrap().insert("alice");
    assert_eq!(fetch(&router, "token-alice").await.0, StatusCode::FORBIDDEN);
    assert_eq!(
        fetch(&router, "no-such-token").await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(fetch(&router, "token-bob").await, ok("record 7 #1"));
    assert_eq!(app.calls(), 2);
}

#[tokio::test]
async fn a_permission_change_gives_a_new_key() {
    let provider = LocalVersionProvider::new();
    let epoch = provider.ensure_group(&"t1".into());
    let app = App::new();
    let router = ordered(app.clone(), cache(provider.clone()));

    assert_eq!(fetch(&router, "token-alice").await, ok("record 7 #1"));
    assert_eq!(fetch(&router, "token-carol").await, ok("record 7 #2"));

    // The viewer role's permissions changed (say, a field is now hidden).
    provider
        .advance(&AdvanceBatch::new("t1", epoch).scope("role:viewer", Revision(1)))
        .await
        .unwrap();

    assert_eq!(fetch(&router, "token-alice").await, ok("record 7 #3"));
    assert_eq!(fetch(&router, "token-alice").await, ok("record 7 #3"));
    // Other roles keep their entries.
    assert_eq!(fetch(&router, "token-carol").await, ok("record 7 #2"));
}

#[tokio::test]
async fn a_cache_layer_before_authentication_bypasses() {
    let provider = LocalVersionProvider::new();
    provider.ensure_group(&"t1".into());
    let app = App::new();
    // Misordered: the cache runs before authentication has set `Caller`.
    let router = Router::new()
        .route("/records/{id}", get(record))
        .layer(
            ServiceBuilder::new()
                .layer(HandleErrorLayer::new(|_: BoxError| async {
                    StatusCode::INTERNAL_SERVER_ERROR
                }))
                .layer(cache(provider))
                .layer(middleware::from_fn_with_state(app.clone(), authenticate))
                .layer(middleware::from_fn_with_state(app.clone(), authorize)),
        )
        .with_state(app.clone());

    assert_eq!(fetch(&router, "token-alice").await, ok("record 7 #1"));
    assert_eq!(fetch(&router, "token-alice").await, ok("record 7 #2"));
    assert_eq!(fetch(&router, "token-bob").await, ok("record 7 #3"));
}

#[test]
fn try_build_rejects_configurations_that_cannot_work() {
    let scoped_with_refresh = CacheLayer::builder(InMemoryBackend::new(10))
        .scoped(from_extension::<Caller>(), LocalVersionProvider::new())
        .auto_refresh(tower_http_cache::refresh::AutoRefreshConfig {
            enabled: true,
            ..Default::default()
        })
        .try_build();
    assert_eq!(
        scoped_with_refresh.err(),
        Some(tower_http_cache::error::BuildError::ScopedWithAutoRefresh)
    );

    let admission_alone = CacheLayer::builder(InMemoryBackend::new(10))
        .response_admission(|_: &http::response::Parts, _: &ScopedKey| Admission::Admit)
        .try_build();
    assert_eq!(
        admission_alone.err(),
        Some(tower_http_cache::error::BuildError::AdmissionWithoutVersionProvider)
    );
}
