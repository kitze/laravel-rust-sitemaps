use std::fmt::Write as _;
use std::future::Future;
use std::time::Duration;

use laravel::cache;
use laravel::context::Context;
use laravel::http::{Method, Request, Response, StatusCode, header};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use url::Url;

use crate::error::SitemapError;

const PRIVATE_CACHE_CONTROL: &str = "private, no-store";
const SINGLE_FLIGHT_LOCK_TTL_SECS: u64 = 60;
const SINGLE_FLIGHT_LOCK_WAIT_SECS: u64 = 15;
const SINGLE_FLIGHT_POLL_INTERVAL_MS: u64 = 25;

/// Maximum serialized UTF-8 byte length of a generated `robots.txt` file (500 KiB = 512,000 bytes),
/// matching Google's crawler processing limit.
pub const MAX_ROBOTS_TXT_BYTES: usize = 500 * 1024;

#[derive(Serialize, Deserialize)]
struct CachedSitemapXml {
    xml: String,
    etag: String,
    #[serde(default)]
    expires_at_unix: Option<i64>,
}

/// Computes a deterministic strong quoted SHA-256 ETag (`"<32-hex>"`).
#[must_use]
pub fn compute_etag(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let encoded = hex::encode(&digest[..16]);
    format!("\"{encoded}\"")
}

/// Returns whether a `GET` or `HEAD` request's `If-None-Match` header(s) match `etag` per
/// RFC 9110 §13.1.2 (weak comparison).
///
/// - Inspects all `If-None-Match` header values on the request.
/// - Handles quoted commas inside opaque entity tags (e.g. `"a,b", "c,d"`).
/// - Treats the `W/` weak prefix as strictly case-sensitive per RFC 9110 §8.8.3.
/// - Treats `*` as a wildcard only when it is the sole `If-None-Match` value.
/// - Returns `false` for methods other than `GET` and `HEAD`.
#[must_use]
pub fn if_none_match_matches(request: &Request, etag: &str) -> bool {
    if !matches!(*request.method(), Method::GET | Method::HEAD) {
        return false;
    }

    let header_values: Vec<&[u8]> = request
        .headers()
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .map(|v| v.as_bytes())
        .collect();

    etag_headers_match_bytes(&header_values, etag.as_bytes())
}

fn trim_http_ows(mut bytes: &[u8]) -> &[u8] {
    while let Some(&first) = bytes.first() {
        if first == b' ' || first == b'\t' {
            bytes = &bytes[1..];
        } else {
            break;
        }
    }
    while let Some(&last) = bytes.last() {
        if last == b' ' || last == b'\t' {
            bytes = &bytes[..bytes.len() - 1];
        } else {
            break;
        }
    }
    bytes
}

fn etag_headers_match_bytes(header_values: &[&[u8]], etag: &[u8]) -> bool {
    if header_values.is_empty() {
        return false;
    }
    let Some(target_opaque) = parse_opaque_entity_tag_bytes(etag) else {
        return false;
    };

    if header_values.len() == 1 && trim_http_ows(header_values[0]) == b"*" {
        return true;
    }

    for value in header_values {
        for candidate in split_entity_tag_list_bytes(value) {
            if let Some(opaque) = parse_opaque_entity_tag_bytes(candidate)
                && opaque == target_opaque
            {
                return true;
            }
        }
    }

    false
}

fn parse_opaque_entity_tag_bytes(raw: &[u8]) -> Option<&[u8]> {
    let trimmed = trim_http_ows(raw);
    // Case-sensitive weak prefix per RFC 9110 §8.8.3 (`%s"W/"`).
    let opaque = trimmed.strip_prefix(b"W/").unwrap_or(trimmed);
    let inner = opaque.strip_prefix(b"\"")?.strip_suffix(b"\"")?;
    // RFC 9110 §8.8.3 etagc = %x21 / %x23-7E / obs-text (%x80-FF)
    if inner.iter().any(|&b| b == b'"' || b < 0x21 || b == 0x7F) {
        return None;
    }
    Some(opaque)
}

fn split_entity_tag_list_bytes(input: &[u8]) -> Vec<&[u8]> {
    let mut parts = Vec::new();
    let mut in_quotes = false;
    let mut start = 0;

    for (idx, &b) in input.iter().enumerate() {
        match b {
            b'"' => in_quotes = !in_quotes,
            b',' if !in_quotes => {
                let slice = trim_http_ows(&input[start..idx]);
                if !slice.is_empty() {
                    parts.push(slice);
                }
                start = idx + 1;
            }
            _ => {}
        }
    }

    let tail = trim_http_ows(&input[start..]);
    if !tail.is_empty() {
        parts.push(tail);
    }

    parts
}

fn format_public_cache_control(max_age_secs: u64) -> String {
    if max_age_secs == 0 {
        "public, max-age=0, must-revalidate".to_owned()
    } else {
        format!("public, max-age={max_age_secs}")
    }
}

fn xml_response_with_etag(
    xml: String,
    etag: String,
    request: &Request,
    cache_control: &str,
) -> Response {
    if if_none_match_matches(request, &etag) {
        return Response::new(())
            .with_status(StatusCode::NOT_MODIFIED)
            .with_header("etag", etag)
            .with_header("cache-control", cache_control)
            .with_header("x-content-type-options", "nosniff");
    }

    Response::new(xml)
        .with_status(StatusCode::OK)
        .with_header("content-type", "application/xml; charset=utf-8")
        .with_header("etag", etag)
        .with_header("cache-control", cache_control)
        .with_header("x-content-type-options", "nosniff")
}

/// Serves a **publicly cacheable** XML sitemap or sitemap index with `ETag`, `If-None-Match`
/// (`304`), `Content-Type: application/xml; charset=utf-8`, `Cache-Control: public, max-age=...`,
/// and `X-Content-Type-Options: nosniff`.
///
/// # Security Note
///
/// Use only for public, non-personalized sitemaps. For authenticated or tenant-specific sitemaps
/// served at a shared URL, use [`private_xml_response`] instead.
pub fn public_xml_response(xml: String, request: &Request, max_age_secs: u64) -> Response {
    let cache_control = format_public_cache_control(max_age_secs);
    xml_response_with_cache_control(xml, request, &cache_control)
}

/// Serves a **private, non-shared** XML sitemap response with `Cache-Control: private, no-store`,
/// `ETag`, `If-None-Match` (`304`), `Content-Type: application/xml; charset=utf-8`, and
/// `X-Content-Type-Options: nosniff`.
pub fn private_xml_response(xml: String, request: &Request) -> Response {
    xml_response_with_cache_control(xml, request, PRIVATE_CACHE_CONTROL)
}

/// Serves a **publicly cacheable** XML sitemap or sitemap index.
///
/// Equivalent to [`public_xml_response`]. For authenticated or tenant-specific sitemaps, use
/// [`private_xml_response`] instead.
pub fn xml_response(xml: String, request: &Request, max_age_secs: u64) -> Response {
    public_xml_response(xml, request, max_age_secs)
}

/// Serves an XML sitemap or sitemap index with a caller-specified `Cache-Control` header.
pub fn xml_response_with_cache_control(
    xml: String,
    request: &Request,
    cache_control: &str,
) -> Response {
    let etag = compute_etag(xml.as_bytes());
    xml_response_with_etag(xml, etag, request, cache_control)
}

fn remaining_cache_ttl(expires_at_unix: Option<i64>, configured_ttl: u64) -> u64 {
    match expires_at_unix {
        Some(expires_at) => {
            let now = laravel::now().timestamp().as_second();
            u64::try_from(expires_at.saturating_sub(now))
                .unwrap_or(0)
                .min(configured_ttl)
        }
        None => configured_ttl,
    }
}

async fn read_cached_sitemap(xml_key: &str) -> Option<CachedSitemapXml> {
    match cache::get::<CachedSitemapXml>(xml_key).await {
        Ok(Some(entry)) => Some(entry),
        Ok(None) => None,
        Err(err) => {
            tracing::warn!(
                cache_key = %xml_key,
                error = %err,
                "Failed to read sitemap XML from cache; falling back to rebuild"
            );
            None
        }
    }
}

/// Serves a **public** XML sitemap backed by `laravel::cache` (when `ttl_secs > 0` and inside an
/// active Laravel application context).
///
/// - Uses per-cache-key single-flight locking on misses so concurrent requests do not trigger
///   duplicate rebuilds or stale cache overwrites.
/// - Stores `(xml, etag, expires_at_unix)` atomically under a single cache key so conditional
///   `304 Not Modified` responses never diverge from the cached body and HTTP `max-age` reflects
///   the remaining application-cache lifetime rather than doubling staleness.
/// - On a cache hit, returns `304 Not Modified` or `200 OK` without invoking `build` or
///   re-hashing.
pub async fn cached_xml_response<F, Fut>(
    cache_key: &str,
    request: &Request,
    ttl_secs: u64,
    build: F,
) -> Result<Response, SitemapError>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<String, SitemapError>>,
{
    let use_cache = ttl_secs > 0 && Context::current().is_some();
    let xml_key = format!("sitemaps:xml:{cache_key}");

    if use_cache && let Some(entry) = read_cached_sitemap(&xml_key).await {
        let remaining = remaining_cache_ttl(entry.expires_at_unix, ttl_secs);
        let cache_control = format_public_cache_control(remaining);
        return Ok(xml_response_with_etag(
            entry.xml,
            entry.etag,
            request,
            &cache_control,
        ));
    }

    if use_cache {
        let lock_key = format!("sitemaps:lock:{cache_key}");
        let mut build_opt = Some(build);
        let mut build_err: Option<SitemapError> = None;

        let lock_result = match cache::lock(&lock_key, Duration::from_secs(SINGLE_FLIGHT_LOCK_TTL_SECS)) {
            Ok(lock) => {
                lock.between_attempts(Duration::from_millis(SINGLE_FLIGHT_POLL_INTERVAL_MS))
                    .block(Duration::from_secs(SINGLE_FLIGHT_LOCK_WAIT_SECS))
                    .get(|| async {
                        if let Some(entry) = read_cached_sitemap(&xml_key).await {
                            let remaining = remaining_cache_ttl(entry.expires_at_unix, ttl_secs);
                            return Ok(Some((entry.xml, entry.etag, remaining)));
                        }

                        let builder = build_opt.take().expect("single-flight closure runs once");
                        let xml = match builder().await {
                            Ok(xml) => xml,
                            Err(err) => {
                                build_err = Some(err);
                                return Ok(None);
                            }
                        };
                        let etag = compute_etag(xml.as_bytes());
                        let now = laravel::now().timestamp().as_second();
                        let expires_at_unix = Some(
                            now.saturating_add(i64::try_from(ttl_secs).unwrap_or(i64::MAX)),
                        );
                        let entry = CachedSitemapXml {
                            xml: xml.clone(),
                            etag: etag.clone(),
                            expires_at_unix,
                        };
                        if let Err(err) =
                            cache::put(&xml_key, entry, Duration::from_secs(ttl_secs)).await
                        {
                            tracing::warn!(
                                cache_key = %xml_key,
                                error = %err,
                                "Failed to cache sitemap XML"
                            );
                        }
                        Ok(Some((xml, etag, ttl_secs)))
                    })
                    .await
            }
            Err(err) => Err(err),
        };

        match lock_result {
            Ok(Some((xml, etag, remaining))) => {
                let cache_control = format_public_cache_control(remaining);
                return Ok(xml_response_with_etag(xml, etag, request, &cache_control));
            }
            Ok(None) => {
                if let Some(err) = build_err {
                    return Err(err);
                }
            }
            Err(err) => {
                tracing::warn!(
                    cache_key = %xml_key,
                    error = %err,
                    "Failed to acquire sitemap single-flight lock; falling back"
                );
                if let Some(entry) = read_cached_sitemap(&xml_key).await {
                    let remaining = remaining_cache_ttl(entry.expires_at_unix, ttl_secs);
                    let cache_control = format_public_cache_control(remaining);
                    return Ok(xml_response_with_etag(
                        entry.xml,
                        entry.etag,
                        request,
                        &cache_control,
                    ));
                }
            }
        }

        if let Some(builder) = build_opt {
            let xml = builder().await?;
            let etag = compute_etag(xml.as_bytes());
            let cache_control = format_public_cache_control(ttl_secs);
            return Ok(xml_response_with_etag(xml, etag, request, &cache_control));
        }

        unreachable!("either single-flight closure succeeded/errored or fallback ran");
    }

    let xml = build().await?;
    let etag = compute_etag(xml.as_bytes());
    let cache_control = format_public_cache_control(ttl_secs);
    Ok(xml_response_with_etag(xml, etag, request, &cache_control))
}

fn validate_robots_directive_value<'a>(
    kind: &str,
    raw: &'a str,
) -> Result<&'a str, SitemapError> {
    if raw
        .chars()
        .any(|c| c.is_control() || matches!(c, '\u{FFFE}' | '\u{FFFF}'))
    {
        return Err(SitemapError::InvalidInput(format!(
            "robots.txt {kind} rule must not contain control characters or CR/LF"
        )));
    }
    if raw.contains('#') {
        return Err(SitemapError::InvalidInput(format!(
            "robots.txt {kind} rule must not contain '#' comment characters"
        )));
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(SitemapError::InvalidInput(format!(
            "robots.txt {kind} rule must not be empty"
        )));
    }
    if !trimmed.starts_with('/') {
        return Err(SitemapError::InvalidInput(format!(
            "robots.txt {kind} rule must start with '/'"
        )));
    }
    Ok(trimmed)
}

fn validate_robots_sitemap_url(raw: &str) -> Result<String, SitemapError> {
    if raw
        .chars()
        .any(|c| c.is_control() || matches!(c, '\u{FFFE}' | '\u{FFFF}'))
    {
        return Err(SitemapError::InvalidInput(
            "robots.txt sitemap_url must not contain control characters or CR/LF".to_owned(),
        ));
    }
    if raw.contains('#') || raw.contains('\\') {
        return Err(SitemapError::InvalidInput(
            "robots.txt sitemap_url must not contain '#' or backslashes".to_owned(),
        ));
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(SitemapError::InvalidInput(
            "robots.txt sitemap_url must not be empty".to_owned(),
        ));
    }
    let parsed = Url::parse(trimmed).map_err(|_| {
        SitemapError::InvalidInput("robots.txt sitemap_url must be a valid absolute URL".to_owned())
    })?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err(SitemapError::InvalidInput(
            "robots.txt sitemap_url must use http or https with a valid host".to_owned(),
        ));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(SitemapError::InvalidInput(
            "robots.txt sitemap_url must not contain userinfo credentials".to_owned(),
        ));
    }
    if parsed.fragment().is_some() {
        return Err(SitemapError::InvalidInput(
            "robots.txt sitemap_url must not contain fragments".to_owned(),
        ));
    }
    Ok(parsed.to_string())
}

fn push_robots_line(body: &mut String, line: &str, max_bytes: usize) -> Result<(), SitemapError> {
    let next_len = body.len().saturating_add(line.len());
    if next_len > max_bytes {
        return Err(SitemapError::InvalidInput(format!(
            "robots.txt size of {next_len} bytes exceeds maximum of {max_bytes} bytes"
        )));
    }
    body.push_str(line);
    Ok(())
}

/// Strictly validates all directives and optional `sitemap_url`, then builds a `robots.txt` HTTP
/// response (`text/plain; charset=utf-8`) with explicit `Cache-Control: public, max-age={max_age_secs}`.
///
/// Rejects CR/LF, NUL, other control characters, `#` comment characters, empty or non-`/` rules,
/// invalid or non-`http(s)` `sitemap_url` values, and documents exceeding [`MAX_ROBOTS_TXT_BYTES`]
/// (500 KiB).
pub fn try_robots_txt_response(
    allow: &[&str],
    disallow: &[&str],
    sitemap_url: Option<&str>,
    max_age_secs: u64,
) -> Result<Response, SitemapError> {
    let mut body = String::from("User-agent: *\n");

    for rule in allow {
        let valid = validate_robots_directive_value("Allow", rule)?;
        let line = format!("Allow: {valid}\n");
        push_robots_line(&mut body, &line, MAX_ROBOTS_TXT_BYTES)?;
    }

    for rule in disallow {
        let valid = validate_robots_directive_value("Disallow", rule)?;
        let line = format!("Disallow: {valid}\n");
        push_robots_line(&mut body, &line, MAX_ROBOTS_TXT_BYTES)?;
    }

    if let Some(url) = sitemap_url {
        let valid_url = validate_robots_sitemap_url(url)?;
        let line = format!("\nSitemap: {valid_url}\n");
        push_robots_line(&mut body, &line, MAX_ROBOTS_TXT_BYTES)?;
    }

    Ok(Response::new(body)
        .with_status(StatusCode::OK)
        .with_header("content-type", "text/plain; charset=utf-8")
        .with_header("cache-control", format_public_cache_control(max_age_secs))
        .with_header("x-content-type-options", "nosniff"))
}

/// Infallible convenience wrapper for trusted static `robots.txt` rules (`max-age=3600`).
///
/// Any malformed rule or invalid `sitemap_url` (containing control chars, CR/LF, or `#`) is
/// omitted rather than silently concatenated into corrupted directives. Prefer
/// [`try_robots_txt_response`] to reject invalid inputs explicitly and configure `max_age_secs`.
pub fn robots_txt_response(allow: &[&str], disallow: &[&str], sitemap_url: &str) -> Response {
    let mut body = String::from("User-agent: *\n");

    for rule in allow {
        if let Ok(valid) = validate_robots_directive_value("Allow", rule) {
            let _ = writeln!(body, "Allow: {valid}");
        }
    }

    for rule in disallow {
        if let Ok(valid) = validate_robots_directive_value("Disallow", rule) {
            let _ = writeln!(body, "Disallow: {valid}");
        }
    }

    if !sitemap_url.trim().is_empty()
        && let Ok(valid_url) = validate_robots_sitemap_url(sitemap_url)
    {
        let _ = writeln!(body, "\nSitemap: {valid_url}");
    }

    Response::new(body)
        .with_status(StatusCode::OK)
        .with_header("content-type", "text/plain; charset=utf-8")
        .with_header("cache-control", "public, max-age=3600")
        .with_header("x-content-type-options", "nosniff")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc9110_etag_matching_handles_quoted_commas_obs_text_multiple_headers_and_weak() {
        assert!(etag_headers_match_bytes(&[b"\"a,b\", \"c,d\""], b"\"c,d\""));
        assert!(!etag_headers_match_bytes(&[b"\"a,b\""], b"\"a\""));
        assert!(etag_headers_match_bytes(&[b"W/\"abc\""], b"\"abc\""));
        assert!(etag_headers_match_bytes(&[b"\"abc\""], b"W/\"abc\""));
        assert!(!etag_headers_match_bytes(&[b"w/\"abc\""], b"\"abc\""));
        assert!(etag_headers_match_bytes(&[b"*"], b"\"abc\""));
        assert!(!etag_headers_match_bytes(&[b"\"x\", *"], b"\"abc\""));
        assert!(etag_headers_match_bytes(
            &[b"\"first\"", b"\"second\""],
            b"\"second\""
        ));
        assert!(!etag_headers_match_bytes(&[b"abc"], b"\"abc\""));

        // Non-ASCII obs-text opaque tag alongside an ASCII matching tag must NOT discard the header.
        let obs_header: &[u8] = b"\"v\x80\xff\", \"abc\"";
        assert!(etag_headers_match_bytes(&[obs_header], b"\"abc\""));
        assert!(etag_headers_match_bytes(&[obs_header], b"\"v\x80\xff\""));
    }
}
