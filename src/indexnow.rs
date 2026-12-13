use std::fmt;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use laravel::context::Context;
use laravel::http::{Response, StatusCode, client};
use laravel::time::ToSpan;
use serde::Serialize;
use subtle::ConstantTimeEq;
use url::Url;

use crate::config::SitemapConfig;
use crate::error::SitemapError;
use crate::xml::MAX_URL_LENGTH;

/// Maximum URLs allowed per IndexNow POST payload per the IndexNow protocol specification.
pub const MAX_URLS_PER_INDEXNOW_BATCH: usize = 10_000;

const INDEXNOW_REQUEST_TIMEOUT_SECS: i64 = 15;

/// Summary of a completed IndexNow batch submission.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct IndexNowResult {
    /// Total number of URLs submitted across all batches.
    pub submitted_urls: usize,
    /// Number of HTTP POST batches sent.
    pub batches: usize,
    /// HTTP status codes returned by the IndexNow endpoint for each batch (e.g. `200` or `202`).
    pub statuses: Vec<u16>,
}

/// Client for submitting updated URLs to IndexNow (`https://api.indexnow.org/indexnow`)
/// and serving the `/{key}.txt` ownership verification file.
///
/// Redacts `indexnow_key` in its [`fmt::Debug`] implementation. Recommend executing
/// [`Self::submit_urls`] from an asynchronous queue job rather than blocking HTTP handlers.
#[derive(Clone)]
pub struct IndexNowClient {
    config: SitemapConfig,
}

impl fmt::Debug for IndexNowClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IndexNowClient")
            .field("config", &self.config)
            .finish()
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct IndexNowPayload<'a> {
    host: &'a str,
    key: &'a str,
    key_location: &'a str,
    url_list: &'a [String],
}

impl IndexNowClient {
    /// Creates a new IndexNow client from [`SitemapConfig`].
    #[must_use]
    pub fn new(config: SitemapConfig) -> Self {
        Self { config }
    }

    #[must_use]
    pub fn config(&self) -> &SitemapConfig {
        &self.config
    }

    /// Returns the public key verification URL (`{base_url}/{key}.txt`).
    pub fn key_location(&self) -> Result<String, SitemapError> {
        let base = self.config.resolved_base_url()?;
        let key = self.config.validated_indexnow_key()?;
        build_key_location(&base, key)
    }

    /// Serves the plain-text IndexNow verification key for `GET /{key}.txt`.
    ///
    /// Compares `requested_key` against the configured IndexNow key in constant time
    /// (`subtle::ConstantTimeEq`) and returns `404 Not Found` on any mismatch, making it safe to
    /// mount behind a parameterized route like `/{key}.txt`.
    pub fn key_file_response(&self, requested_key: &str) -> Result<Response, SitemapError> {
        let configured_key = self.config.validated_indexnow_key()?;
        let matches = bool::from(
            requested_key
                .as_bytes()
                .ct_eq(configured_key.as_bytes()),
        );

        if !matches {
            return Ok(Response::new(())
                .with_status(StatusCode::NOT_FOUND)
                .with_header("cache-control", "no-store")
                .with_header("x-content-type-options", "nosniff"));
        }

        Ok(Response::new(configured_key.to_owned())
            .with_status(StatusCode::OK)
            .with_header("content-type", "text/plain; charset=utf-8")
            .with_header("cache-control", "public, max-age=86400")
            .with_header("x-content-type-options", "nosniff"))
    }

    /// Validates all URLs against the configured origin and submits them to IndexNow in
    /// batches of at most 10,000 URLs using `laravel::http::client`.
    ///
    /// - Validates every URL upfront before transmitting any batch.
    /// - Rejects control characters, backslashes, userinfo credentials, fragments, URLs
    ///   `>= 2048` bytes, and origin mismatches.
    /// - Enforces an explicit per-request timeout and disables outbound HTTP redirects.
    /// - On partial batch failure, returns the number of already-submitted URLs (`submitted_urls`)
    ///   and the zero-based `failed_batch` index in the error so callers can resume cleanly.
    pub async fn submit_urls<S: AsRef<str>>(
        &self,
        urls: &[S],
    ) -> Result<IndexNowResult, SitemapError> {
        if urls.is_empty() {
            return Ok(IndexNowResult {
                submitted_urls: 0,
                batches: 0,
                statuses: Vec::new(),
            });
        }

        let base = self.config.resolved_base_url()?;
        let key = self.config.validated_indexnow_key()?;
        let endpoint = self.config.validated_indexnow_endpoint()?;
        let expected_host = host_with_optional_port(&base)?;
        let key_location = build_key_location(&base, key)?;

        // Pass 1: validate every URL upfront without accumulating owned normalized strings,
        // preserving atomic validate-before-transmit guarantees with O(1) validation memory.
        for raw in urls {
            let _ = validate_same_origin_url(&base, &expected_host, raw.as_ref())?;
        }

        if Context::current().is_none() {
            return Err(SitemapError::IndexNowTransport {
                message: "no active Laravel application context for outbound HTTP client"
                    .to_owned(),
                submitted_urls: 0,
                failed_batch: 0,
            });
        }

        let mut statuses = Vec::new();
        let mut submitted_urls: usize = 0;

        // Pass 2: normalize and transmit one bounded batch (<= 10,000 URLs) at a time.
        for (batch_idx, chunk) in urls.chunks(MAX_URLS_PER_INDEXNOW_BATCH).enumerate() {
            let mut batch = Vec::with_capacity(chunk.len());
            for raw in chunk {
                batch.push(validate_same_origin_url(&base, &expected_host, raw.as_ref())?);
            }
            let payload = IndexNowPayload {
                host: &expected_host,
                key,
                key_location: &key_location,
                url_list: &batch,
            };

            // Use `.stream()` so we only read response status and headers without buffering an
            // arbitrarily large remote response body into memory.
            let response = client::post(endpoint.as_str())
                .accept_json()
                .timeout(INDEXNOW_REQUEST_TIMEOUT_SECS.seconds())
                .configure_transport(|transport| {
                    transport.redirect(client::reqwest::redirect::Policy::none())
                })
                .json(&payload)
                .stream()
                .await
                .map_err(|_| {
                    tracing::warn!(
                        failed_batch = batch_idx,
                        submitted_urls,
                        host = %expected_host,
                        batch_len = batch.len(),
                        "IndexNow HTTP transport error"
                    );
                    SitemapError::IndexNowTransport {
                        message: "failed to deliver IndexNow batch to endpoint".to_owned(),
                        submitted_urls,
                        failed_batch: batch_idx,
                    }
                })?;

            let status = response.status().as_u16();
            if status == 200 || status == 202 {
                statuses.push(status);
                submitted_urls += batch.len();
                continue;
            }

            // Never log raw remote response body text (prevents log forging / reflection leaks).
            tracing::warn!(
                status,
                failed_batch = batch_idx,
                submitted_urls,
                host = %expected_host,
                batch_len = batch.len(),
                "IndexNow batch submission rejected by endpoint"
            );

            if status == 429 {
                let now = current_system_time();
                let retry_after_secs = response
                    .header("retry-after")
                    .and_then(|v| parse_retry_after(v, now));
                return Err(SitemapError::IndexNowRateLimited {
                    retry_after_secs,
                    submitted_urls,
                    failed_batch: batch_idx,
                });
            }

            return Err(SitemapError::IndexNowApiError {
                status,
                submitted_urls,
                failed_batch: batch_idx,
            });
        }

        Ok(IndexNowResult {
            submitted_urls,
            batches: statuses.len(),
            statuses,
        })
    }
}

fn build_key_location(base: &Url, key: &str) -> Result<String, SitemapError> {
    let joined = base
        .join(&format!("{key}.txt"))
        .map_err(|_| SitemapError::InvalidBaseUrl("could not derive IndexNow key URL".to_owned()))?;
    Ok(joined.to_string())
}

fn host_with_optional_port(url: &Url) -> Result<String, SitemapError> {
    let host = url
        .host_str()
        .ok_or_else(|| SitemapError::InvalidBaseUrl("base URL must include a host".to_owned()))?;
    match url.port() {
        Some(port) => Ok(format!("{host}:{port}")),
        None => Ok(host.to_owned()),
    }
}

fn format_origin_for_error(url: &Url) -> String {
    let scheme = url.scheme();
    let host = url.host_str().unwrap_or("<no-host>");
    match url.port() {
        Some(port) => format!("{scheme}://{host}:{port}"),
        None => format!("{scheme}://{host}"),
    }
}

fn validate_same_origin_url(
    base: &Url,
    expected_host: &str,
    raw: &str,
) -> Result<String, SitemapError> {
    if raw
        .chars()
        .any(|c| c.is_control() || matches!(c, '\u{FFFE}' | '\u{FFFF}'))
    {
        return Err(SitemapError::InvalidUrl(
            "IndexNow URL must not contain control or illegal Unicode characters".to_owned(),
        ));
    }
    if raw.contains('\\') {
        return Err(SitemapError::InvalidUrl(
            "IndexNow URL must not contain backslashes".to_owned(),
        ));
    }

    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(SitemapError::InvalidUrl(
            "IndexNow URL must not be empty".to_owned(),
        ));
    }

    let parsed = Url::parse(trimmed)
        .map_err(|_| SitemapError::InvalidUrl("invalid IndexNow URL syntax".to_owned()))?;

    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err(SitemapError::InvalidUrl(format!(
            "disallowed URL scheme '{}' for IndexNow submission",
            parsed.scheme()
        )));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(SitemapError::InvalidUrl(
            "IndexNow URL must not contain userinfo credentials".to_owned(),
        ));
    }
    if parsed.fragment().is_some() {
        return Err(SitemapError::InvalidUrl(
            "IndexNow URL must not contain a fragment".to_owned(),
        ));
    }

    if parsed.origin() != base.origin() {
        return Err(SitemapError::HostMismatch {
            actual_origin: format_origin_for_error(&parsed),
            expected_host: expected_host.to_owned(),
        });
    }

    let final_str = parsed.to_string();
    if final_str.len() >= MAX_URL_LENGTH {
        return Err(SitemapError::InvalidUrl(format!(
            "IndexNow URL length {} must be less than {MAX_URL_LENGTH} bytes",
            final_str.len()
        )));
    }

    Ok(final_str)
}

fn current_system_time() -> SystemTime {
    if Context::current().is_some() {
        let ts = laravel::now().timestamp();
        let secs = ts.as_second();
        let subsec_nanos = ts.subsec_nanosecond();
        if secs >= 0 {
            return UNIX_EPOCH
                + Duration::new(secs as u64, u32::try_from(subsec_nanos).unwrap_or(0));
        }
    }
    SystemTime::now()
}

fn parse_retry_after(raw: &str, now: SystemTime) -> Option<u64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(seconds) = trimmed.parse::<u64>() {
        return Some(seconds);
    }
    let target = httpdate::parse_http_date(trimmed).ok()?;
    match target.duration_since(now) {
        Ok(remaining) => {
            let secs = remaining.as_secs();
            if remaining.subsec_nanos() > 0 {
                Some(secs.saturating_add(1))
            } else {
                Some(secs)
            }
        }
        Err(_) => Some(0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_numeric_and_http_date_retry_after_values() {
        let base = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        assert_eq!(parse_retry_after("120", base), Some(120));
        assert_eq!(parse_retry_after(" 0 ", base), Some(0));

        // Future HTTP-date (exactly +90 seconds).
        let future = httpdate::fmt_http_date(base + Duration::from_secs(90));
        assert_eq!(parse_retry_after(&future, base), Some(90));

        // Fractional remaining seconds round up.
        let future_with_frac = base + Duration::from_millis(500);
        let future_target = httpdate::fmt_http_date(base + Duration::from_secs(10));
        assert_eq!(parse_retry_after(&future_target, future_with_frac), Some(10));

        // Past HTTP-date clamps to 0.
        let past = httpdate::fmt_http_date(base - Duration::from_secs(30));
        assert_eq!(parse_retry_after(&past, base), Some(0));

        // Malformed values return None.
        assert_eq!(parse_retry_after("", base), None);
        assert_eq!(parse_retry_after("not-a-date", base), None);
        assert_eq!(parse_retry_after("-5", base), None);
    }
}
