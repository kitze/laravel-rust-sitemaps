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

#[derive(Serialize, Deserialize)]
struct CachedSitemapXml {
    xml: String,
    etag: String,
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

    let header_values: Vec<&str> = request
        .headers()
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .collect();

    etag_headers_match(&header_values, etag)
}

fn etag_headers_match(header_values: &[&str], etag: &str) -> bool {
    if header_values.is_empty() {
        return false;
    }
    let Some(target_opaque) = parse_opaque_entity_tag(etag.trim()) else {
        return false;
    };

    if header_values.len() == 1 && header_values[0].trim() == "*" {
        return true;
    }

    for value in header_values {
        for candidate in split_entity_tag_list(value) {
            if let Some(opaque) = parse_opaque_entity_tag(candidate)
                && opaque == target_opaque
            {
                return true;
            }
        }
    }

    false
}

fn parse_opaque_entity_tag(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    // Case-sensitive weak prefix per RFC 9110 §8.8.3 (`%s"W/"`).
    let opaque = trimmed.strip_prefix("W/").unwrap_or(trimmed);
    let inner = opaque.strip_prefix('"')?.strip_suffix('"')?;
    if inner.bytes().any(|b| b == b'"' || b < 0x21 || b == 0x7F) {
        return None;
    }
    Some(opaque)
}

fn split_entity_tag_list(input: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut in_quotes = false;
    let mut start = 0;

    for (idx, b) in input.bytes().enumerate() {
        match b {
            b'"' => in_quotes = !in_quotes,
            b',' if !in_quotes => {
                let slice = input[start..idx].trim();
                if !slice.is_empty() {
                    parts.push(slice);
                }
                start = idx + 1;
            }
            _ => {}
        }
    }

    let tail = input[start..].trim();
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

/// Serves a **public** XML sitemap backed by `laravel::cache` (when `ttl_secs > 0` and inside an
/// active Laravel application context).
///
/// - On a conditional `GET`/`HEAD` request whose `If-None-Match` matches the cached `ETag`,
///   immediately returns `304 Not Modified` without invoking `build` or reading the XML body.
/// - On a cache hit, returns the cached XML and ETag without re-serializing or re-hashing.
/// - On a cache miss (or when caching is disabled), runs `build` once and caches `(xml, etag)`
///   plus the lightweight `etag` key for `ttl_secs`.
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
    let cache_control = format_public_cache_control(ttl_secs);
    let use_cache = ttl_secs > 0 && Context::current().is_some();
    let etag_key = format!("sitemaps:etag:{cache_key}");
    let xml_key = format!("sitemaps:xml:{cache_key}");

    if use_cache {
        if let Ok(Some(cached_etag)) = cache::get::<String>(&etag_key).await
            && if_none_match_matches(request, &cached_etag)
        {
            return Ok(Response::new(())
                .with_status(StatusCode::NOT_MODIFIED)
                .with_header("etag", cached_etag)
                .with_header("cache-control", cache_control)
                .with_header("x-content-type-options", "nosniff"));
        }

        if let Ok(Some(entry)) = cache::get::<CachedSitemapXml>(&xml_key).await {
            return Ok(xml_response_with_etag(
                entry.xml,
                entry.etag,
                request,
                &cache_control,
            ));
        }
    }

    let xml = build().await?;
    let etag = compute_etag(xml.as_bytes());

    if use_cache {
        let ttl = Duration::from_secs(ttl_secs);
        let entry = CachedSitemapXml {
            xml: xml.clone(),
            etag: etag.clone(),
        };
        if let Err(err) = cache::put(&xml_key, entry, ttl).await {
            tracing::warn!(cache_key = %xml_key, error = %err, "Failed to cache sitemap XML");
        } else if let Err(err) = cache::put(&etag_key, etag.clone(), ttl).await {
            tracing::warn!(cache_key = %etag_key, error = %err, "Failed to cache sitemap ETag");
        }
    }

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

/// Strictly validates all directives and optional `sitemap_url`, then builds a `robots.txt` HTTP
/// response (`text/plain; charset=utf-8`) with explicit `Cache-Control: public, max-age={max_age_secs}`.
///
/// Rejects CR/LF, NUL, other control characters, `#` comment characters, empty rules, and invalid
/// or non-`http(s)` `sitemap_url` values instead of silently stripping and concatenating text.
pub fn try_robots_txt_response(
    allow: &[&str],
    disallow: &[&str],
    sitemap_url: Option<&str>,
    max_age_secs: u64,
) -> Result<Response, SitemapError> {
    let mut body = String::from("User-agent: *\n");

    for rule in allow {
        let valid = validate_robots_directive_value("Allow", rule)?;
        let _ = writeln!(body, "Allow: {valid}");
    }

    for rule in disallow {
        let valid = validate_robots_directive_value("Disallow", rule)?;
        let _ = writeln!(body, "Disallow: {valid}");
    }

    if let Some(url) = sitemap_url {
        let valid_url = validate_robots_sitemap_url(url)?;
        let _ = writeln!(body, "\nSitemap: {valid_url}");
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
    fn rfc9110_etag_matching_handles_quoted_commas_multiple_headers_and_case_sensitive_weak() {
        assert!(etag_headers_match(&["\"a,b\", \"c,d\""], "\"c,d\""));
        assert!(!etag_headers_match(&["\"a,b\""], "\"a\""));
        assert!(etag_headers_match(&["W/\"abc\""], "\"abc\""));
        assert!(etag_headers_match(&["\"abc\""], "W/\"abc\""));
        assert!(!etag_headers_match(&["w/\"abc\""], "\"abc\""));
        assert!(etag_headers_match(&["*"], "\"abc\""));
        assert!(!etag_headers_match(&["\"x\", *"], "\"abc\""));
        assert!(etag_headers_match(&["\"first\"", "\"second\""], "\"second\""));
        assert!(!etag_headers_match(&["abc"], "\"abc\""));
    }
}
