//! Scoped requests keep URIs, app keys, groups and scopes out of logs.
use std::convert::Infallible;
use std::io;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use http::{Request, Response};
use http_body_util::{BodyExt, Full};
use tower::{Layer, Service, ServiceExt, service_fn};
use tower_http_cache::prelude::*;

#[derive(Clone, Default)]
struct Capture(Arc<Mutex<Vec<u8>>>);

impl io::Write for Capture {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[derive(Clone)]
struct Caller;

impl ScopedRequest for Caller {
    fn cache_decision(&self, request: &http::request::Parts) -> CacheDecision {
        CacheDecision::scoped(
            ScopedKey::new("tenant-xyz", format!("{}|app-key-marker", request.uri))
                .scope("scope-marker"),
        )
    }
}

#[tokio::test]
async fn scoped_requests_keep_identifiers_out_of_logs() {
    let capture = Capture::default();
    let writer = capture.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);

    let provider = LocalVersionProvider::new();
    provider.ensure_group(&"tenant-xyz".into());
    let streaming = StreamingPolicy {
        enable_chunk_cache: true,
        min_chunk_file_size: 0,
        chunk_size: 4,
        ..StreamingPolicy::default()
    };
    let layer = CacheLayer::builder(InMemoryBackend::new(100))
        .policy(
            CachePolicy::default()
                .with_ttl(Duration::from_secs(60))
                .with_streaming_policy(streaming),
        )
        .scoped(from_extension::<Caller>(), provider)
        .build();
    let origin = service_fn(|_req: Request<()>| async {
        let mut response = Response::new(Full::from(Bytes::from_static(b"0123456789")));
        response.extensions_mut().insert(CacheEligible);
        Ok::<_, Infallible>(response)
    });
    let mut svc = layer.layer(origin);

    let request = |range: Option<&str>| {
        let mut builder = Request::get("/patients/secret-123?q=private-query");
        if let Some(range) = range {
            builder = builder.header(http::header::RANGE, range);
        }
        let mut request = builder.body(()).unwrap();
        request.extensions_mut().insert(Caller);
        request
    };
    for range in [None, None, Some("bytes=0-3")] {
        let response = svc
            .ready()
            .await
            .unwrap()
            .call(request(range))
            .await
            .unwrap();
        response.into_body().collect().await.unwrap();
    }

    let logs = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
    for expected in ["cache_call", "chunk_cache_populated", "chunk_cache_hit"] {
        assert!(logs.contains(expected), "no {expected} event in:\n{logs}");
    }
    for secret in [
        "patients",
        "secret-123",
        "private-query",
        "tenant-xyz",
        "app-key-marker",
        "scope-marker",
    ] {
        assert!(!logs.contains(secret), "{secret} leaked into:\n{logs}");
    }
    // Scoped keys appear only as an eight-character digest prefix.
    for (at, _) in logs.match_indices("thc:scoped:") {
        let digest: String = logs[at + "thc:scoped:".len()..]
            .chars()
            .take_while(char::is_ascii_hexdigit)
            .collect();
        assert_eq!(digest.len(), 8, "{logs}");
    }
}
