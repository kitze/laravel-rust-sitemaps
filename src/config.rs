use std::fmt;

use laravel::config::Section;
use laravel::context::Context;
use url::{Host, Url};

use crate::error::SitemapError;

pub const DEFAULT_CACHE_TTL_SECS: u64 = 3600;
pub const DEFAULT_INDEXNOW_ENDPOINT: &str = "https://api.indexnow.org/indexnow";
pub const MIN_INDEXNOW_KEY_LEN: usize = 8;
pub const MAX_INDEXNOW_KEY_LEN: usize = 128;

/// Configuration for XML sitemap generation and IndexNow submissions.
///
/// Discovered automatically when [`crate::SitemapsServiceProvider`] is registered.
#[derive(Clone, Section)]
#[non_exhaustive]
pub struct SitemapConfig {
    /// Canonical origin-only site URL (`http://` or `https://` without path, query, or fragment).
    /// Falls back to `APP_URL` / `config().app.url` when empty.
    #[env("SITEMAPS_BASE_URL", "APP_URL", default = "")]
    pub base_url: String,

    /// Default cache max-age in seconds for sitemap responses.
    #[env("SITEMAPS_CACHE_TTL_SECS", default = 3600)]
    pub cache_ttl_secs: u64,

    /// IndexNow verification key (8..=128 ASCII alphanumeric or `-`). Redacted in `Debug`.
    #[env("SITEMAPS_INDEXNOW_KEY")]
    pub indexnow_key: Option<String>,

    /// IndexNow submission endpoint URL (must use `https://` unless `allow_insecure_endpoint` is `true`).
    #[env(
        "SITEMAPS_INDEXNOW_ENDPOINT",
        default = "https://api.indexnow.org/indexnow"
    )]
    pub indexnow_endpoint: String,

    /// Allows plaintext `http://` for `SITEMAPS_INDEXNOW_ENDPOINT` (disabled by default).
    #[env("SITEMAPS_ALLOW_INSECURE_ENDPOINT", default = false)]
    pub allow_insecure_endpoint: bool,

    /// Optional comma-separated external CDN hostnames allowed in `<image:loc>` entries
    /// (e.g. `cdn.example.com,images.example.org`). Same-origin images are always allowed.
    #[env("SITEMAPS_ALLOWED_IMAGE_HOSTS", default = "")]
    pub allowed_image_hosts: String,
}

fn redact_url_for_debug(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    match Url::parse(trimmed) {
        Ok(url) => {
            let scheme = url.scheme();
            let host = url.host_str().unwrap_or("<no-host>");
            match url.port() {
                Some(port) => format!("{scheme}://{host}:{port}{}", url.path()),
                None => format!("{scheme}://{host}{}", url.path()),
            }
        }
        Err(_) => "[INVALID_URL]".to_owned(),
    }
}

impl fmt::Debug for SitemapConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SitemapConfig")
            .field("base_url", &redact_url_for_debug(&self.base_url))
            .field("cache_ttl_secs", &self.cache_ttl_secs)
            .field(
                "indexnow_key",
                &self.indexnow_key.as_ref().map(|_| "[REDACTED]"),
            )
            .field(
                "indexnow_endpoint",
                &redact_url_for_debug(&self.indexnow_endpoint),
            )
            .field("allow_insecure_endpoint", &self.allow_insecure_endpoint)
            .field("allowed_image_hosts", &self.allowed_image_hosts)
            .finish()
    }
}

/// Validates and normalizes an origin-only sitemap base URL (`http://` or `https://` with a host
/// and no path, query, fragment, userinfo, control characters, or backslashes).
pub fn validate_base_url(raw: &str) -> Result<Url, SitemapError> {
    if raw
        .chars()
        .any(|c| c.is_control() || matches!(c, '\u{FFFE}' | '\u{FFFF}'))
    {
        return Err(SitemapError::InvalidBaseUrl(
            "base URL must not contain control or illegal Unicode characters".to_owned(),
        ));
    }
    if raw.contains('\\') {
        return Err(SitemapError::InvalidBaseUrl(
            "base URL must not contain backslashes".to_owned(),
        ));
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(SitemapError::InvalidBaseUrl(
            "base URL must not be empty".to_owned(),
        ));
    }

    let parsed = Url::parse(trimmed)
        .map_err(|_| SitemapError::InvalidBaseUrl("base URL is not valid URL syntax".to_owned()))?;

    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(SitemapError::InvalidBaseUrl(format!(
            "scheme '{}' is not allowed; expected http or https",
            parsed.scheme()
        )));
    }
    if parsed.host_str().is_none() {
        return Err(SitemapError::InvalidBaseUrl(
            "base URL must include a host".to_owned(),
        ));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(SitemapError::InvalidBaseUrl(
            "base URL must not contain embedded credentials".to_owned(),
        ));
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err(SitemapError::InvalidBaseUrl(
            "base URL must not contain query parameters or fragments".to_owned(),
        ));
    }
    if parsed.path() != "/" {
        return Err(SitemapError::InvalidBaseUrl(
            "base URL must be an origin without a path component".to_owned(),
        ));
    }

    Ok(parsed)
}

/// Validates an IndexNow key per protocol rules (8..=128 ASCII alphanumeric or `-`).
pub fn validate_indexnow_key(raw: &str) -> Result<&str, SitemapError> {
    if raw.chars().any(char::is_control) {
        return Err(SitemapError::InvalidIndexNowKey);
    }
    let trimmed = raw.trim();
    if !(MIN_INDEXNOW_KEY_LEN..=MAX_INDEXNOW_KEY_LEN).contains(&trimmed.len()) {
        return Err(SitemapError::InvalidIndexNowKey);
    }
    if !trimmed
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return Err(SitemapError::InvalidIndexNowKey);
    }
    Ok(trimmed)
}

impl SitemapConfig {
    /// Resolves and strictly validates `base_url`, falling back to `laravel::config().app.url`
    /// when empty and running inside an active Laravel application context.
    pub fn resolved_base_url(&self) -> Result<Url, SitemapError> {
        if self
            .base_url
            .chars()
            .any(|c| c.is_control() || matches!(c, '\u{FFFE}' | '\u{FFFF}'))
        {
            return Err(SitemapError::InvalidBaseUrl(
                "base URL must not contain control or illegal Unicode characters".to_owned(),
            ));
        }

        let trimmed = self.base_url.trim();
        if !trimmed.is_empty() {
            return validate_base_url(trimmed);
        }

        if Context::current().is_some() {
            let app_url = laravel::config().app.url.clone();
            return validate_base_url(&app_url);
        }

        Err(SitemapError::InvalidBaseUrl(
            "SITEMAPS_BASE_URL is not configured and no Laravel app context is active".to_owned(),
        ))
    }

    /// Returns the validated IndexNow key, or an error if missing or malformed.
    pub fn validated_indexnow_key(&self) -> Result<&str, SitemapError> {
        let raw = self.indexnow_key.as_deref().ok_or(SitemapError::MissingIndexNowKey)?;
        if raw.chars().any(char::is_control) {
            return Err(SitemapError::InvalidIndexNowKey);
        }
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(SitemapError::MissingIndexNowKey);
        }
        validate_indexnow_key(trimmed)
    }

    /// Validates and returns the configured IndexNow submission endpoint URL.
    ///
    /// Requires `https://` unless [`Self::allow_insecure_endpoint`] is `true`, and rejects
    /// userinfo credentials, fragments, backslashes, and control characters.
    pub fn validated_indexnow_endpoint(&self) -> Result<Url, SitemapError> {
        if self
            .indexnow_endpoint
            .chars()
            .any(|c| c.is_control() || matches!(c, '\u{FFFE}' | '\u{FFFF}'))
        {
            return Err(SitemapError::InvalidIndexNowEndpoint(
                "endpoint URL must not contain control or illegal Unicode characters".to_owned(),
            ));
        }
        if self.indexnow_endpoint.contains('\\') {
            return Err(SitemapError::InvalidIndexNowEndpoint(
                "endpoint URL must not contain backslashes".to_owned(),
            ));
        }
        let raw = self.indexnow_endpoint.trim();
        if raw.is_empty() {
            return Err(SitemapError::InvalidIndexNowEndpoint(
                "endpoint URL must not be empty".to_owned(),
            ));
        }
        let parsed = Url::parse(raw).map_err(|_| {
            SitemapError::InvalidIndexNowEndpoint("endpoint URL is not valid URL syntax".to_owned())
        })?;
        let allowed_scheme = if self.allow_insecure_endpoint {
            matches!(parsed.scheme(), "http" | "https")
        } else {
            parsed.scheme() == "https"
        };
        if !allowed_scheme || parsed.host_str().is_none() {
            return Err(SitemapError::InvalidIndexNowEndpoint(
                if self.allow_insecure_endpoint {
                    "endpoint URL must use http or https with a valid host".to_owned()
                } else {
                    "endpoint URL must use https with a valid host (set SITEMAPS_ALLOW_INSECURE_ENDPOINT=true to allow http)"
                        .to_owned()
                },
            ));
        }
        if !parsed.username().is_empty() || parsed.password().is_some() {
            return Err(SitemapError::InvalidIndexNowEndpoint(
                "endpoint URL must not contain embedded credentials".to_owned(),
            ));
        }
        if parsed.fragment().is_some() {
            return Err(SitemapError::InvalidIndexNowEndpoint(
                "endpoint URL must not contain fragments".to_owned(),
            ));
        }
        Ok(parsed)
    }

    /// Parses comma-separated allowed external image hostnames from [`Self::allowed_image_hosts`].
    #[must_use]
    pub fn parsed_allowed_image_hosts(&self) -> Vec<String> {
        self.allowed_image_hosts
            .split(',')
            .filter_map(normalize_image_host)
            .collect()
    }
}

/// Normalizes an image allowlist host entry (`host`, `host:port`, `[ipv6]`, or `[ipv6]:port`)
/// using `url::Host::parse` so internationalized domain names match `url::Url`'s IDNA ASCII form.
pub(crate) fn normalize_image_host(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || matches!(c, '/' | '\\' | '?' | '#'))
    {
        return None;
    }

    let (host_part, port_part) = if let Some(rest) = trimmed.strip_prefix('[') {
        let close_idx = rest.find(']')?;
        let bracketed = &trimmed[..=close_idx + 1];
        let after = &rest[close_idx + 1..];
        let port = if after.is_empty() {
            None
        } else {
            let port_str = after.strip_prefix(':')?;
            if port_str.is_empty() || !port_str.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            Some(port_str.parse::<u16>().ok()?)
        };
        (bracketed, port)
    } else if let Some((h, port_str)) = trimmed.rsplit_once(':') {
        if port_str.is_empty() || !port_str.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let port = port_str.parse::<u16>().ok()?;
        (h, Some(port))
    } else {
        (trimmed, None)
    };

    if host_part.is_empty() {
        return None;
    }

    let normalized_host = match Host::parse(host_part).ok()? {
        Host::Domain(domain) => domain.to_ascii_lowercase(),
        Host::Ipv4(ip) => ip.to_string(),
        Host::Ipv6(ip) => format!("[{ip}]"),
    };

    match port_part {
        Some(port) => Some(format!("{normalized_host}:{port}")),
        None => Some(normalized_host),
    }
}
