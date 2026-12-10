//! Which origin responses a scoped request may store.
//!
//! Shared-mode storage rules are unchanged. A response to a
//! [`Scoped`](crate::key::CacheDecision::Scoped) request is stored only if
//! **all** of the following hold:
//!
//! 1. It carries no [`CacheIneligible`] extension, which always vetoes.
//! 2. Its status is 200, 203 or 204. Denials (401, 403, 407), other client
//!    errors and server errors are never stored, and `negative_ttl` does not
//!    apply.
//! 3. Its `Cache-Control` has no `no-store`, `no-cache` or `private`, and it
//!    has no `Pragma: no-cache`, whatever
//!    [`respect_cache_control`](crate::policy::CachePolicy::respect_cache_control)
//!    says.
//! 4. It has no `Set-Cookie`, and its `Vary` names neither `*`, `Cookie` nor
//!    `Authorization`. Other `Vary` headers are matched per request.
//! 5. The body limits and streaming rules of the [`CachePolicy`] allow it, and
//!    the request was not `HEAD`.
//! 6. The layer's [`ResponseAdmission`] admits it. The default,
//!    [`RequireEligible`], admits only responses carrying the [`CacheEligible`]
//!    extension: the handler sets it on data it has explicitly decided may be
//!    cached, after masking it, and anything it did not mark is passed through
//!    and not stored.
//!
//! Rules 1--5 cannot be relaxed; a custom [`ResponseAdmission`] can only
//! replace rule 6.
//!
//! The entry lives for the policy TTL, capped by the response's `s-maxage`
//! (or `max-age` without it). A cap of zero means the response is not stored.
//!
//! The cache judges the response as the inner service returns it. Layers that
//! rewrite responses for clients (headers, masking) belong outside the cache
//! layer, so hits get the same treatment as misses.

use std::time::Duration;

use http::header::{CACHE_CONTROL, SET_COOKIE, VARY};
use http::{HeaderMap, StatusCode};

use crate::key::ScopedKey;
use crate::policy::CachePolicy;

/// Response extension marking a response as eligible for scoped caching.
///
/// Insert it in the handler, only on responses whose content may be shared
/// by every request that derives the same [`ScopedKey`]:
///
/// ```
/// use tower_http_cache::admission::CacheEligible;
///
/// let mut response = http::Response::new("masked body");
/// response.extensions_mut().insert(CacheEligible);
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CacheEligible;

/// Response extension that vetoes scoped storage, whatever else the response
/// carries. The label must be a low-cardinality constant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CacheIneligible(pub &'static str);

/// Outcome of a [`ResponseAdmission`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Admission {
    /// The response may be stored.
    Admit,
    /// The response must not be stored. The label must be a low-cardinality
    /// constant.
    Reject(&'static str),
}

/// The application's say on whether a scoped response may be stored, applied
/// after the fixed rules in the [module docs](self).
///
/// Closures of the form `Fn(&response::Parts, &ScopedKey) -> Admission` are
/// admission policies.
pub trait ResponseAdmission: Send + Sync + 'static {
    /// Decides whether `response`, fetched for `key`, may be stored.
    fn admit(&self, response: &http::response::Parts, key: &ScopedKey) -> Admission;
}

impl<F> ResponseAdmission for F
where
    F: Fn(&http::response::Parts, &ScopedKey) -> Admission + Send + Sync + 'static,
{
    fn admit(&self, response: &http::response::Parts, key: &ScopedKey) -> Admission {
        self(response, key)
    }
}

/// The default [`ResponseAdmission`]: admits only responses carrying the
/// [`CacheEligible`] extension.
#[derive(Debug, Clone, Copy, Default)]
pub struct RequireEligible;

impl ResponseAdmission for RequireEligible {
    fn admit(&self, response: &http::response::Parts, _key: &ScopedKey) -> Admission {
        if response.extensions.get::<CacheEligible>().is_some() {
            Admission::Admit
        } else {
            Admission::Reject("not_eligible")
        }
    }
}

/// Statuses a scoped response may be stored with.
const SCOPED_STATUSES: [StatusCode; 3] = [
    StatusCode::OK,
    StatusCode::NON_AUTHORITATIVE_INFORMATION,
    StatusCode::NO_CONTENT,
];

/// Applies the scoped admission rules. Returns the TTL to store the response
/// with, or the label of the first rule it failed.
pub(crate) fn admit_scoped(
    response: &http::response::Parts,
    key: &ScopedKey,
    admission: &dyn ResponseAdmission,
    policy: &CachePolicy,
    body_len: usize,
    streaming: bool,
    is_head: bool,
) -> Result<Duration, &'static str> {
    if let Some(CacheIneligible(reason)) = response.extensions.get::<CacheIneligible>() {
        return Err(reason);
    }
    if !SCOPED_STATUSES.contains(&response.status) {
        return Err("status");
    }
    let headers = &response.headers;
    if crate::layer::cache_control_disallows(headers) {
        return Err("cache_control");
    }
    if headers.contains_key(SET_COOKIE) {
        return Err("set_cookie");
    }
    if !vary_is_admissible(headers) {
        return Err("vary");
    }
    if is_head {
        return Err("head");
    }
    if policy.max_body_size().is_some_and(|max| body_len > max)
        || policy.min_body_size().is_some_and(|min| body_len < min)
    {
        return Err("body_size");
    }
    if streaming && !policy.allow_streaming_bodies() {
        return Err("streaming");
    }
    let ttl = match shared_max_age(headers) {
        Some(cap) => policy.ttl().min(cap),
        None => policy.ttl(),
    };
    if ttl.is_zero() {
        return Err("ttl");
    }
    match admission.admit(response, key) {
        Admission::Admit => Ok(ttl),
        Admission::Reject(reason) => Err(reason),
    }
}

fn vary_is_admissible(headers: &HeaderMap) -> bool {
    headers.get_all(VARY).iter().all(|value| {
        value.to_str().is_ok_and(|value| {
            value.split(',').map(str::trim).all(|token| {
                token != "*"
                    && !token.eq_ignore_ascii_case("cookie")
                    && !token.eq_ignore_ascii_case("authorization")
            })
        })
    })
}

/// The freshness lifetime a shared cache may use: `s-maxage`, else `max-age`
/// (RFC 9111 §5.2.2.10). An unparsable value counts as zero.
fn shared_max_age(headers: &HeaderMap) -> Option<Duration> {
    let mut s_maxage = None;
    let mut max_age = None;
    for value in headers.get_all(CACHE_CONTROL) {
        let Ok(value) = value.to_str() else {
            return Some(Duration::ZERO);
        };
        for directive in value.split(',') {
            let Some((name, arg)) = directive.split_once('=') else {
                continue;
            };
            let seconds = arg.trim().trim_matches('"').parse::<u64>().unwrap_or(0);
            let slot = match name.trim().to_ascii_lowercase().as_str() {
                "s-maxage" => &mut s_maxage,
                "max-age" => &mut max_age,
                _ => continue,
            };
            let seconds = Duration::from_secs(seconds);
            *slot = Some(slot.map_or(seconds, |prev: Duration| prev.min(seconds)));
        }
    }
    s_maxage.or(max_age)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parts(status: u16, headers: &[(&str, &str)], eligible: bool) -> http::response::Parts {
        let mut builder = http::Response::builder().status(status);
        for (name, value) in headers {
            builder = builder.header(*name, *value);
        }
        let mut response = builder.body(()).unwrap();
        if eligible {
            response.extensions_mut().insert(CacheEligible);
        }
        response.into_parts().0
    }

    fn admit(parts: &http::response::Parts) -> Result<Duration, &'static str> {
        admit_with(parts, &RequireEligible)
    }

    fn admit_with(
        parts: &http::response::Parts,
        admission: &dyn ResponseAdmission,
    ) -> Result<Duration, &'static str> {
        let policy = CachePolicy::default().with_ttl(Duration::from_secs(60));
        let key = ScopedKey::new("g", "app");
        admit_scoped(parts, &key, admission, &policy, 10, false, false)
    }

    #[test]
    fn eligible_ok_response_is_admitted_with_policy_ttl() {
        assert_eq!(admit(&parts(200, &[], true)), Ok(Duration::from_secs(60)));
    }

    #[test]
    fn unmarked_or_vetoed_responses_are_rejected() {
        assert_eq!(admit(&parts(200, &[], false)), Err("not_eligible"));
        let mut vetoed = parts(200, &[], true);
        vetoed.extensions.insert(CacheIneligible("masked_field"));
        assert_eq!(admit(&vetoed), Err("masked_field"));
    }

    #[test]
    fn custom_admission_replaces_only_the_eligibility_rule() {
        let admit_all = |_: &http::response::Parts, _: &ScopedKey| Admission::Admit;
        assert!(admit_with(&parts(200, &[], false), &admit_all).is_ok());
        assert_eq!(
            admit_with(&parts(403, &[], false), &admit_all),
            Err("status")
        );
        assert_eq!(
            admit_with(
                &parts(200, &[("cache-control", "private")], false),
                &admit_all
            ),
            Err("cache_control")
        );
        let mut vetoed = parts(200, &[], false);
        vetoed.extensions.insert(CacheIneligible("masked_field"));
        assert_eq!(admit_with(&vetoed, &admit_all), Err("masked_field"));

        let reject_all = |_: &http::response::Parts, _: &ScopedKey| Admission::Reject("route");
        assert_eq!(
            admit_with(&parts(200, &[], true), &reject_all),
            Err("route")
        );
    }

    #[test]
    fn denials_and_errors_are_never_stored() {
        for status in [401, 403, 404, 407, 500, 503] {
            assert_eq!(admit(&parts(status, &[], true)), Err("status"), "{status}");
        }
    }

    #[test]
    fn directives_cookies_and_credential_vary_block_storage() {
        for (name, value) in [
            ("cache-control", "private"),
            ("cache-control", "no-store"),
            ("cache-control", "max-age=60, no-cache"),
            ("pragma", "no-cache"),
        ] {
            assert_eq!(
                admit(&parts(200, &[(name, value)], true)),
                Err("cache_control")
            );
        }
        assert_eq!(
            admit(&parts(200, &[("set-cookie", "a=b")], true)),
            Err("set_cookie")
        );
        for vary in ["*", "Cookie", "accept, Authorization"] {
            assert_eq!(admit(&parts(200, &[("vary", vary)], true)), Err("vary"));
        }
        assert!(admit(&parts(200, &[("vary", "accept-language")], true)).is_ok());
    }

    #[test]
    fn declared_lifetimes_cap_the_ttl() {
        let capped = |cc| admit(&parts(200, &[("cache-control", cc)], true));
        assert_eq!(capped("max-age=5"), Ok(Duration::from_secs(5)));
        assert_eq!(
            capped("max-age=5, s-maxage=30"),
            Ok(Duration::from_secs(30))
        );
        assert_eq!(capped("s-maxage=600"), Ok(Duration::from_secs(60)));
        assert_eq!(capped("max-age=0"), Err("ttl"));
        assert_eq!(capped("max-age=soon"), Err("ttl"));
    }
}
