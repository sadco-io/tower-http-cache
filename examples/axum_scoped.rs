//! Scoped caching behind authentication, invalidated by advancing versions.
//!
//! Run with `cargo run --example axum_scoped`, then:
//!
//! ```text
//! curl -H 'Authorization: Bearer demo-viewer' http://127.0.0.1:3000/orders/7          # miss
//! curl -H 'Authorization: Bearer demo-viewer' http://127.0.0.1:3000/orders/7          # hit
//! curl -X POST -H 'Authorization: Bearer demo-clerk' http://127.0.0.1:3000/orders/7   # write
//! curl -H 'Authorization: Bearer demo-viewer' http://127.0.0.1:3000/orders/7          # miss: new revision
//! curl -X POST -H 'Authorization: Bearer demo-viewer' http://127.0.0.1:3000/orders/7  # 403
//! ```
//!
//! The order of the layers is the point, from the outside in:
//!
//! 1. authentication, which verifies the caller and inserts `Caller`;
//! 2. authorization, as a layer, so it runs on hits too;
//! 3. the cache layer, keyed by `from_extension::<Caller>()`;
//! 4. the handlers. The read handler marks its response `CacheEligible`; the
//!    write handler advances the order's revision after the write commits.
//!
//! `LocalVersionProvider` is process-local. With several replicas, use a
//! provider backed by the store that commits the writes.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::error_handling::HandleErrorLayer;
use axum::extract::{Path, Request, State};
use axum::http::{Method, StatusCode, header::AUTHORIZATION};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Extension, Router};
use tower::ServiceBuilder;
use tower_http_cache::layer::BoxError;
use tower_http_cache::prelude::*;

/// What authentication verified about the caller.
#[derive(Clone)]
struct Caller {
    tenant: &'static str,
    role: &'static str,
}

impl ScopedRequest for Caller {
    fn cache_decision(&self, request: &http::request::Parts) -> CacheDecision {
        let Some(id) = request.uri.path().strip_prefix("/orders/") else {
            return CacheDecision::bypass(BypassReason::NOT_CACHEABLE);
        };
        // The app key captures everything the response varies on besides its
        // scopes: the route and who may see what. The scope is the order.
        CacheDecision::scoped(
            ScopedKey::new(self.tenant, format!("order-detail|{id}|role={}", self.role))
                .scope(format!("order:{id}")),
        )
    }
}

#[derive(Clone)]
struct AppState {
    invalidation: InvalidationHandle<LocalVersionProvider>,
    /// Stands in for the database: order id to update count.
    orders: Arc<Mutex<HashMap<u32, u64>>>,
    /// Stands in for the commit sequence the database would assign.
    commit_sequence: Arc<AtomicU64>,
    origin_calls: Arc<AtomicUsize>,
}

/// Stand-in for real authentication: maps demo bearer tokens to callers.
async fn authenticate(mut request: Request, next: Next) -> Response {
    let token = request
        .headers()
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "));
    let caller = match token {
        Some("demo-viewer") => Caller {
            tenant: "acme",
            role: "viewer",
        },
        Some("demo-clerk") => Caller {
            tenant: "acme",
            role: "clerk",
        },
        _ => return StatusCode::UNAUTHORIZED.into_response(),
    };
    request.extensions_mut().insert(caller);
    next.run(request).await
}

/// Route authorization. It must be a layer outside the cache: a check in the
/// handler would be skipped on every hit.
async fn authorize(request: Request, next: Next) -> Response {
    let role = request
        .extensions()
        .get::<Caller>()
        .map(|caller| caller.role);
    let allowed = match *request.method() {
        Method::GET | Method::HEAD => role.is_some(),
        _ => role == Some("clerk"),
    };
    if allowed {
        next.run(request).await
    } else {
        StatusCode::FORBIDDEN.into_response()
    }
}

async fn read_order(State(state): State<AppState>, Path(id): Path<u32>) -> Response {
    let call = state.origin_calls.fetch_add(1, Ordering::SeqCst) + 1;
    let updates = state.orders.lock().unwrap().get(&id).copied().unwrap_or(0);
    let mut response =
        format!("order {id}: {updates} updates (origin call #{call})\n").into_response();
    // This handler has decided the response may be shared by every caller
    // with the same key.
    response.extensions_mut().insert(CacheEligible);
    response
}

async fn update_order(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    Path(id): Path<u32>,
) -> Response {
    // A real write commits the change and assigns its revision in one
    // transaction; the advance runs after the commit.
    *state.orders.lock().unwrap().entry(id).or_default() += 1;
    let revision = state.commit_sequence.fetch_add(1, Ordering::SeqCst) + 1;

    // A real application stores the group's epoch alongside its revisions.
    let group = GroupId::from(caller.tenant);
    let Some(epoch) = state.invalidation.provider().epoch(&group) else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let batch = AdvanceBatch::new(group, epoch)
        .scope(format!("order:{id}"), Revision(revision))
        .committed_at(std::time::SystemTime::now());
    match state.invalidation.advance(&batch).await {
        Ok(_) => StatusCode::NO_CONTENT.into_response(),
        Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let provider = LocalVersionProvider::new();
    let invalidation = InvalidationHandle::new(provider.clone());
    // Each group gets its epoch when it is provisioned; readers never create one.
    invalidation
        .rotate_epoch(&GroupId::from("acme"), None)
        .await?;

    let cache = CacheLayer::builder(InMemoryBackend::new(10_000))
        .ttl(Duration::from_secs(300))
        .scoped(from_extension::<Caller>(), provider.clone())
        .try_build()?;

    let state = AppState {
        invalidation,
        orders: Arc::default(),
        commit_sequence: Arc::default(),
        origin_calls: Arc::default(),
    };

    let app = Router::new()
        .route("/orders/{id}", get(read_order).post(update_order))
        .layer(
            ServiceBuilder::new()
                .layer(middleware::from_fn(authenticate))
                .layer(middleware::from_fn(authorize))
                .layer(HandleErrorLayer::new(|_: BoxError| async {
                    StatusCode::INTERNAL_SERVER_ERROR
                }))
                .layer(cache),
        )
        .with_state(state);

    let addr = SocketAddr::from(([127, 0, 0, 1], 3000));
    let listener = tokio::net::TcpListener::bind(addr).await?;
    println!("listening on http://{addr}");
    axum::serve(listener, app).await?;
    Ok(())
}
