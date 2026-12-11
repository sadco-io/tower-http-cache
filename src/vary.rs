//! Secondary cache keys for `Vary` (RFC 9111 §4.1).
//!
//! A stored response whose `Vary` names request headers may only be reused
//! for a request whose values for those headers match the ones that produced
//! it. The layer records that match condition with the stored entry as a
//! digest of the varying request values -- never the values themselves -- in
//! a crate-internal pseudo-header ([`VARY_DIGEST_HEADER`]). Its name starts
//! with `:`, which is not a valid HTTP field-name character, so it can never
//! be emitted on a response.
//!
//! Three tokens are handled elsewhere and excluded from the digest:
//! - `*` never matches (the layer refuses to store or serve such entries);
//! - `Accept-Encoding` is negotiated against the stored `Content-Encoding`;
//! - `Cookie` and `Authorization` follow the shared-cache rules: an entry that
//!   varies on them is only stored from, and served to, requests that carry
//!   neither. Excluding them keeps credentials out of the digest input.

use http::HeaderMap;
use sha2::{Digest, Sha256};

/// Crate-internal pseudo-header carrying the secondary-key digest.
pub(crate) const VARY_DIGEST_HEADER: &str = ":thc-vary-digest";

const DIGEST_DOMAIN: &[u8] = b"tower-http-cache/vary/v1";

/// Request header names a response varies on that the digest must cover:
/// lowercased, deduplicated and sorted. Returns `None` when `Vary` contains
/// `*` or an unreadable value (the response can never be reused).
fn secondary_names<'a>(vary_values: impl Iterator<Item = &'a [u8]>) -> Option<Vec<String>> {
    let mut names = Vec::new();
    for raw in vary_values {
        let value = std::str::from_utf8(raw).ok()?;
        for token in value.split(',').map(str::trim).filter(|t| !t.is_empty()) {
            if token == "*" {
                return None;
            }
            let lower = token.to_ascii_lowercase();
            if matches!(
                lower.as_str(),
                "accept-encoding" | "cookie" | "authorization"
            ) {
                continue;
            }
            names.push(lower);
        }
    }
    names.sort_unstable();
    names.dedup();
    Some(names)
}

/// Digest of `request`'s values for `names`, distinguishing an absent header
/// from an empty one. Multiple field lines are combined in order, each with
/// surrounding whitespace removed (RFC 9111 §4.1 normalisation).
fn request_digest(names: &[String], request: &HeaderMap) -> String {
    let mut hasher = Sha256::new();
    hasher.update(DIGEST_DOMAIN);
    for name in names {
        hasher.update((name.len() as u64).to_be_bytes());
        hasher.update(name.as_bytes());
        let mut values = request.get_all(name.as_str()).iter().peekable();
        if values.peek().is_none() {
            hasher.update([0u8]);
            continue;
        }
        hasher.update([1u8]);
        let mut combined: Vec<u8> = Vec::new();
        for (i, value) in values.enumerate() {
            if i > 0 {
                combined.extend_from_slice(b", ");
            }
            combined.extend_from_slice(value.as_bytes().trim_ascii());
        }
        hasher.update((combined.len() as u64).to_be_bytes());
        hasher.update(&combined);
    }
    hex::encode(hasher.finalize())
}

/// Records the secondary-key digest for a response about to be stored.
///
/// `cached_headers` must already hold the response's `Vary` lines (callers
/// preserve them regardless of the header allowlist). Adds nothing when the
/// response varies on no header the digest covers.
pub(crate) fn record(cached_headers: &mut Vec<(String, Vec<u8>)>, request: &HeaderMap) {
    cached_headers.retain(|(name, _)| name != VARY_DIGEST_HEADER);
    let vary_values = cached_headers
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("vary"))
        .map(|(_, value)| value.as_slice());
    let Some(names) = secondary_names(vary_values) else {
        return;
    };
    if names.is_empty() {
        return;
    }
    let digest = request_digest(&names, request);
    cached_headers.push((VARY_DIGEST_HEADER.to_owned(), digest.into_bytes()));
}

/// Reports whether a stored entry's `Vary` secondary key matches `request`.
///
/// Entries that vary on a covered header but carry no digest -- written before
/// the digest existed -- never match, so they are refetched rather than served
/// to a request they may not fit.
pub(crate) fn entry_matches_request(
    entry_headers: &[(String, Vec<u8>)],
    request: &HeaderMap,
) -> bool {
    let vary_values = entry_headers
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("vary"))
        .map(|(_, value)| value.as_slice());
    let Some(names) = secondary_names(vary_values) else {
        return false;
    };
    if names.is_empty() {
        return true;
    }
    let Some(stored) = entry_headers
        .iter()
        .find(|(name, _)| name == VARY_DIGEST_HEADER)
        .map(|(_, value)| value.as_slice())
    else {
        return false;
    };
    stored == request_digest(&names, request).as_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;
    use http::HeaderValue;

    fn request(pairs: &[(&'static str, &'static str)]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for (name, value) in pairs {
            headers.append(*name, HeaderValue::from_static(value));
        }
        headers
    }

    fn stored(vary: &str, req: &HeaderMap) -> Vec<(String, Vec<u8>)> {
        let mut headers = vec![("vary".to_owned(), vary.as_bytes().to_vec())];
        record(&mut headers, req);
        headers
    }

    #[test]
    fn matching_values_match_and_different_values_do_not() {
        let en = request(&[("accept-language", "en")]);
        let fr = request(&[("accept-language", "fr")]);
        let entry = stored("Accept-Language", &en);
        assert!(entry_matches_request(&entry, &en));
        assert!(!entry_matches_request(&entry, &fr));
    }

    #[test]
    fn absent_header_differs_from_empty_header() {
        let absent = request(&[]);
        let empty = request(&[("x-variant", "")]);
        let entry = stored("X-Variant", &absent);
        assert!(entry_matches_request(&entry, &absent));
        assert!(!entry_matches_request(&entry, &empty));
    }

    #[test]
    fn names_are_case_insensitive_and_order_independent() {
        let req = request(&[("accept-language", "en"), ("x-api-version", "2")]);
        let entry = stored("X-Api-Version, accept-language", &req);
        let mut reordered = vec![(
            "Vary".to_owned(),
            b"Accept-Language, x-api-version".to_vec(),
        )];
        reordered.push(
            entry
                .iter()
                .find(|(n, _)| n == VARY_DIGEST_HEADER)
                .cloned()
                .unwrap(),
        );
        assert!(entry_matches_request(&reordered, &req));
    }

    #[test]
    fn field_lines_are_combined_and_trimmed() {
        let split = request(&[("x-variant", " a"), ("x-variant", "b ")]);
        let joined = request(&[("x-variant", "a, b")]);
        let entry = stored("X-Variant", &split);
        assert!(entry_matches_request(&entry, &joined));
    }

    #[test]
    fn negotiated_and_credential_tokens_need_no_digest() {
        let req = request(&[("accept-encoding", "gzip")]);
        let entry = stored("Accept-Encoding, Cookie, Authorization", &req);
        assert!(
            !entry.iter().any(|(n, _)| n == VARY_DIGEST_HEADER),
            "no covered names, so nothing is recorded"
        );
        assert!(entry_matches_request(&entry, &request(&[])));
    }

    #[test]
    fn legacy_entry_without_digest_never_matches() {
        let legacy = vec![("vary".to_owned(), b"Accept-Language".to_vec())];
        assert!(!entry_matches_request(
            &legacy,
            &request(&[("accept-language", "en")])
        ));
    }

    #[test]
    fn star_never_matches() {
        let entry = vec![("vary".to_owned(), b"*".to_vec())];
        assert!(!entry_matches_request(&entry, &request(&[])));
    }

    #[test]
    fn digest_never_contains_the_raw_value() {
        let req = request(&[("x-tenant", "tenant-secret-value")]);
        let entry = stored("X-Tenant", &req);
        let digest = &entry
            .iter()
            .find(|(n, _)| n == VARY_DIGEST_HEADER)
            .unwrap()
            .1;
        assert!(!digest.windows(6).any(|w| w == b"secret"));
    }
}
