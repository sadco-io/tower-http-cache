//! Scoped caching across replicas that share Redis. A shared
//! `LocalVersionProvider` stands in for the shared version authority.
//!
//! Skipped unless `REDIS_URL` is set (the CI `redis integration` job sets
//! it).
#![cfg(all(feature = "redis-backend", feature = "in-memory"))]

use std::convert::Infallible;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use bytes::Bytes;
use http::request::Parts;
use http::{Request, Response};
use http_body_util::{BodyExt, Full};
use redis::Client;
use redis::aio::{ConnectionManager, ConnectionManagerConfig};
use tower::{Layer, Service, ServiceExt, service_fn};
use tower_http_cache::layer::SyncBoxBody;
use tower_http_cache::prelude::*;

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn manager_config() -> ConnectionManagerConfig {
    ConnectionManagerConfig::new()
        .set_response_timeout(Some(Duration::from_secs(10)))
        .set_connection_timeout(Some(Duration::from_secs(5)))
}

async fn connect() -> Result<Option<ConnectionManager>, Box<dyn std::error::Error>> {
    let Ok(url) = std::env::var("REDIS_URL") else {
        eprintln!("skipping redis integration test: set REDIS_URL");
        return Ok(None);
    };
    let client = Client::open(url)?;
    Ok(Some(
        client
            .get_connection_manager_with_config(manager_config())
            .await?,
    ))
}

fn unique_namespace(prefix: &str) -> String {
    format!("{prefix}_{}", uuid::Uuid::new_v4().simple())
}

async fn cleanup_namespace(conn: &mut ConnectionManager, namespace: &str) -> TestResult {
    let pattern = format!("{namespace}:*");
    let mut cursor: u64 = 0;
    loop {
        let (next, keys): (u64, Vec<String>) = redis::cmd("SCAN")
            .arg(cursor)
            .arg("MATCH")
            .arg(&pattern)
            .arg("COUNT")
            .arg(100)
            .query_async(conn)
            .await?;
        if !keys.is_empty() {
            redis::cmd("DEL").arg(&keys).query_async::<()>(conn).await?;
        }
        cursor = next;
        if cursor == 0 {
            return Ok(());
        }
    }
}

#[derive(Clone)]
struct Tenant(&'static str);

fn policy(parts: &Parts) -> CacheDecision {
    match parts.extensions.get::<Tenant>() {
        Some(Tenant(tenant)) => {
            let path = parts.uri.path();
            CacheDecision::scoped(ScopedKey::new(*tenant, path).scope(format!("doc:{path}")))
        }
        None => CacheDecision::bypass(BypassReason::MISSING_CONTEXT),
    }
}

fn origin(
    calls: Arc<AtomicUsize>,
) -> impl Service<
    Request<()>,
    Response = Response<Full<Bytes>>,
    Error = Infallible,
    Future = impl std::future::Future<Output = Result<Response<Full<Bytes>>, Infallible>>
             + Send
             + 'static,
> + Clone {
    service_fn(move |_req: Request<()>| {
        let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
        async move {
            let mut response = Response::new(Full::from(format!("#{n}")));
            response.extensions_mut().insert(CacheEligible);
            Ok::<_, Infallible>(response)
        }
    })
}

async fn get<S>(svc: &mut S) -> String
where
    S: Service<Request<()>, Response = Response<SyncBoxBody>>,
    S::Error: std::fmt::Debug,
{
    let mut request = Request::get("/doc/1").body(()).unwrap();
    request.extensions_mut().insert(Tenant("t1"));
    let response = svc.ready().await.unwrap().call(request).await.unwrap();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    String::from_utf8(bytes.to_vec()).unwrap()
}

fn advance(epoch: Epoch, revision: u64) -> AdvanceBatch {
    AdvanceBatch::new("t1", epoch).scope("doc:/doc/1", Revision(revision))
}

#[tokio::test]
async fn an_advance_reaches_replicas_with_their_own_l1_and_a_shared_redis_l2() -> TestResult {
    let Some(manager) = connect().await? else {
        return Ok(());
    };
    let namespace = unique_namespace("thc_scoped_l2");
    let redis = RedisBackend::new(manager.clone()).with_namespace(&namespace);
    let provider = LocalVersionProvider::new();
    let handle = InvalidationHandle::new(provider.clone());
    let epoch = handle.rotate_epoch(&"t1".into(), None).await?;
    let calls = Arc::new(AtomicUsize::new(0));
    let replica = || {
        CacheLayer::builder(MultiTierBackend::new(
            InMemoryBackend::new(100),
            redis.clone(),
        ))
        .ttl(Duration::from_secs(60))
        .scoped(policy, provider.clone())
        .build()
        .layer(origin(calls.clone()))
    };
    let (mut a, mut b) = (replica(), replica());

    assert_eq!(get(&mut a).await, "#1");
    assert_eq!(get(&mut b).await, "#1", "B is served from the shared L2");

    handle.advance(&advance(epoch, 1)).await?;

    assert_eq!(get(&mut b).await, "#2", "B's L1 entry is unreachable");
    assert_eq!(get(&mut a).await, "#2", "A's L1 entry is unreachable");
    assert_eq!(calls.load(Ordering::SeqCst), 2);

    // A replica started after the advance never sees the old entry.
    let mut rebuilt = replica();
    assert_eq!(get(&mut rebuilt).await, "#2");

    cleanup_namespace(&mut manager.clone(), &namespace).await
}

#[tokio::test]
async fn an_advance_reaches_replicas_sharing_only_redis() -> TestResult {
    let Some(manager) = connect().await? else {
        return Ok(());
    };
    for coalesce in [true, false] {
        check_shared_redis(manager.clone(), coalesce).await?;
    }
    Ok(())
}

async fn check_shared_redis(manager: ConnectionManager, coalesce: bool) -> TestResult {
    let namespace = unique_namespace("thc_scoped_redis");
    let redis = RedisBackend::new(manager.clone()).with_namespace(&namespace);
    let provider = LocalVersionProvider::new();
    let handle = InvalidationHandle::new(provider.clone());
    let epoch = handle.rotate_epoch(&"t1".into(), None).await?;
    let calls = Arc::new(AtomicUsize::new(0));
    let replica = || {
        CacheLayer::builder(redis.clone())
            .local_miss_coalescing(coalesce)
            .ttl(Duration::from_secs(60))
            .scoped(policy, provider.clone())
            .build()
            .layer(origin(calls.clone()))
    };
    let (mut a, mut b) = (replica(), replica());

    assert_eq!(get(&mut a).await, "#1");
    assert_eq!(get(&mut b).await, "#1");
    handle.advance(&advance(epoch, 1)).await?;
    assert_eq!(get(&mut b).await, "#2");
    assert_eq!(get(&mut a).await, "#2");

    // Rotating the epoch (say, after restoring the store) also moves every
    // replica to new keys.
    handle.rotate_epoch(&"t1".into(), Some(epoch)).await?;
    assert_eq!(get(&mut a).await, "#3");
    assert_eq!(get(&mut b).await, "#3");
    assert_eq!(calls.load(Ordering::SeqCst), 3);

    cleanup_namespace(&mut manager.clone(), &namespace).await
}
