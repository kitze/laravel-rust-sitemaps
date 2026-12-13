use std::collections::BTreeSet;
use std::fmt::{self, Write as _};

use url::Url;

use crate::config::{SitemapConfig, normalize_image_host, validate_base_url};
use crate::error::SitemapError;

/// Maximum number of `<url>` entries per sitemap or `<sitemap>` entries per sitemap index
/// per the sitemaps.org 0.9 specification.
pub const MAX_URLS_PER_SITEMAP: usize = 50_000;

/// Maximum number of `<image:image>` entries per `<url>` per Google's Image Sitemap specification.
pub const MAX_IMAGES_PER_URL: usize = 1_000;

/// Maximum uncompressed UTF-8 byte length of a sitemap or sitemap index document per sitemaps.org
/// (50 MiB = 52,428,800 bytes).
pub const MAX_SITEMAP_BYTES: usize = 52_428_800;

/// Exclusive upper bound on `<loc>` URL byte length per sitemaps.org (must be strictly `< 2048`).
pub const MAX_URL_LENGTH: usize = 2048;

/// Maximum byte length allowed for `<image:title>` and `<image:caption>` metadata.
pub const MAX_IMAGE_METADATA_BYTES: usize = 512;

const SITEMAP_XMLNS: &str = "http://www.sitemaps.org/schemas/sitemap/0.9";
const IMAGE_XMLNS: &str = "http://www.google.com/schemas/sitemap-image/1.1";
const URLSET_CLOSE: &str = "</urlset>\n";
const SITEMAPINDEX_CLOSE: &str = "</sitemapindex>\n";
const MAX_INITIAL_XML_RESERVE: usize = 1024 * 1024;

/// Standard `<changefreq>` hint values from sitemaps.org.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ChangeFreq {
    Always,
    Hourly,
    Daily,
    Weekly,
    Monthly,
    Yearly,
    Never,
}

impl ChangeFreq {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Always => "always",
            Self::Hourly => "hourly",
            Self::Daily => "daily",
            Self::Weekly => "weekly",
            Self::Monthly => "monthly",
            Self::Yearly => "yearly",
            Self::Never => "never",
        }
    }
}

/// Google Image Sitemap entry (`<image:image>`).
///
/// Note: Google deprecated `<image:title>` and `<image:caption>` in 2022; they remain supported
/// for compatibility with other consumers and are capped at [`MAX_IMAGE_METADATA_BYTES`] bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct SitemapImage {
    pub loc: String,
    pub title: Option<String>,
    pub caption: Option<String>,
}

impl SitemapImage {
    /// Creates an image entry with an absolute `http(s)` URL or relative path.
    #[must_use]
    pub fn new(loc: impl Into<String>) -> Self {
        Self {
            loc: loc.into(),
            title: None,
            caption: None,
        }
    }

    #[must_use]
    pub fn title(mut self, title: impl Into<String>) -> Self {
        self.title = Some(title.into());
        self
    }

    #[must_use]
    pub fn caption(mut self, caption: impl Into<String>) -> Self {
        self.caption = Some(caption.into());
        self
    }
}

/// A single `<url>` entry in an XML sitemap.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct SitemapUrl {
    pub loc: String,
    pub lastmod: Option<String>,
    pub changefreq: Option<ChangeFreq>,
    pub priority: Option<f32>,
    pub images: Vec<SitemapImage>,
}

impl SitemapUrl {
    /// Creates a new `<url>` entry from an absolute `http(s)` URL or relative path.
    #[must_use]
    pub fn new(loc: impl Into<String>) -> Self {
        Self {
            loc: loc.into(),
            lastmod: None,
            changefreq: None,
            priority: None,
            images: Vec::new(),
        }
    }

    /// Sets `<lastmod>` (validated as W3C Datetime `YYYY-MM-DD` or `YYYY-MM-DDTHH:MM[:SS[.frac]](Z|±HH:MM)`).
    #[must_use]
    pub fn lastmod(mut self, lastmod: impl Into<String>) -> Self {
        self.lastmod = Some(lastmod.into());
        self
    }

    #[must_use]
    pub const fn changefreq(mut self, freq: ChangeFreq) -> Self {
        self.changefreq = Some(freq);
        self
    }

    /// Sets `<priority>` (validated to be finite and within `0.0..=1.0`, rounded to hundredths).
    #[must_use]
    pub const fn priority(mut self, priority: f32) -> Self {
        self.priority = Some(priority);
        self
    }

    #[must_use]
    pub fn image(mut self, image: SitemapImage) -> Self {
        self.images.push(image);
        self
    }

    #[must_use]
    pub fn images(mut self, images: impl IntoIterator<Item = SitemapImage>) -> Self {
        self.images.extend(images);
        self
    }
}

/// Returns whether a character is allowed in XML 1.0 text (keeping `\t`, `\n`, `\r` and valid
/// XML 1.0 `Char` scalars while excluding C0/C1 control characters and Unicode noncharacters
/// `U+FFFE` and `U+FFFF`).
const fn is_xml_1_0_safe_char(ch: char) -> bool {
    matches!(ch, '\t' | '\n' | '\r')
        || (!ch.is_control() && !matches!(ch, '\u{FFFE}' | '\u{FFFF}'))
}

struct ByteCounter(usize);

impl fmt::Write for ByteCounter {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        self.0 = self.0.saturating_add(s.len());
        Ok(())
    }
}

fn write_escaped_xml<W: fmt::Write>(out: &mut W, input: &str) {
    for ch in input.chars() {
        let _ = match ch {
            '&' => out.write_str("&amp;"),
            '<' => out.write_str("&lt;"),
            '>' => out.write_str("&gt;"),
            '"' => out.write_str("&quot;"),
            '\'' => out.write_str("&apos;"),
            c if is_xml_1_0_safe_char(c) => out.write_char(c),
            _ => Ok(()),
        };
    }
}

/// Strictly escapes text for XML 1.0 text nodes, stripping disallowed C0/C1 control characters
/// and XML 1.0 illegal noncharacters (`U+FFFE`, `U+FFFF`).
#[must_use]
pub fn escape_xml(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 16);
    write_escaped_xml(&mut out, input);
    out
}

fn parse_and_resolve_url(base_url: &Url, raw: &str) -> Result<Url, SitemapError> {
    if raw
        .chars()
        .any(|c| c.is_control() || matches!(c, '\u{FFFE}' | '\u{FFFF}'))
    {
        return Err(SitemapError::InvalidUrl(
            "URL must not contain control or illegal Unicode characters".to_owned(),
        ));
    }
    if raw.contains('\\') {
        return Err(SitemapError::InvalidUrl(
            "URL must not contain backslashes".to_owned(),
        ));
    }

    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(SitemapError::InvalidUrl("URL must not be empty".to_owned()));
    }
    if trimmed.starts_with("//") {
        return Err(SitemapError::InvalidUrl(
            "protocol-relative URLs are not permitted".to_owned(),
        ));
    }

    let resolved = match Url::parse(trimmed) {
        Ok(parsed) => {
            if !matches!(parsed.scheme(), "http" | "https") {
                return Err(SitemapError::InvalidUrl(format!(
                    "disallowed URL scheme '{}'; only http and https are allowed",
                    parsed.scheme()
                )));
            }
            if parsed.host_str().is_none() {
                return Err(SitemapError::InvalidUrl(
                    "absolute URL must include a host".to_owned(),
                ));
            }
            parsed
        }
        Err(url::ParseError::RelativeUrlWithoutBase) => {
            // Reject scheme-like prefixes before path/query/fragment delimiters (e.g. `foo:bar`).
            let first_delim = trimmed.find(['/', '?', '#']).unwrap_or(trimmed.len());
            if trimmed[..first_delim].contains(':') {
                return Err(SitemapError::InvalidUrl(
                    "disallowed or malformed relative URL".to_owned(),
                ));
            }
            base_url
                .join(trimmed)
                .map_err(|_| SitemapError::InvalidUrl("failed to resolve relative URL".to_owned()))?
        }
        Err(_) => {
            return Err(SitemapError::InvalidUrl("invalid URL syntax".to_owned()));
        }
    };

    if !matches!(resolved.scheme(), "http" | "https") || resolved.host_str().is_none() {
        return Err(SitemapError::InvalidUrl(
            "resolved URL must use http or https with a valid host".to_owned(),
        ));
    }
    if !resolved.username().is_empty() || resolved.password().is_some() {
        return Err(SitemapError::InvalidUrl(
            "URL must not contain userinfo credentials".to_owned(),
        ));
    }
    if resolved.fragment().is_some() {
        return Err(SitemapError::InvalidUrl(
            "URL must not contain a fragment".to_owned(),
        ));
    }

    Ok(resolved)
}

/// Resolves a relative path or validates an absolute `http://`/`https://` URL against `base_url`.
///
/// Enforces:
/// - No control characters, illegal Unicode noncharacters, or backslashes (`\`).
/// - No protocol-relative `//`, userinfo credentials, or `#fragment` components.
/// - Post-resolution origin pinning: `resolved.origin() == base_url.origin()`.
/// - Length strictly less than [`MAX_URL_LENGTH`] (2,048 bytes).
pub fn resolve_and_validate_url(base_url: &Url, raw: &str) -> Result<String, SitemapError> {
    let resolved = parse_and_resolve_url(base_url, raw)?;
    if resolved.origin() != base_url.origin() {
        return Err(SitemapError::InvalidUrl(
            "URL origin does not match configured base_url origin".to_owned(),
        ));
    }

    let final_str = resolved.to_string();
    if final_str.len() >= MAX_URL_LENGTH {
        return Err(SitemapError::InvalidUrl(format!(
            "URL length {} must be less than sitemaps.org maximum of {MAX_URL_LENGTH} bytes",
            final_str.len()
        )));
    }

    Ok(final_str)
}

fn resolve_and_validate_image_url(
    base_url: &Url,
    allowed_image_hosts: &BTreeSet<String>,
    raw: &str,
) -> Result<String, SitemapError> {
    let resolved = parse_and_resolve_url(base_url, raw)?;

    let allowed = if resolved.origin() == base_url.origin() {
        true
    } else if let Some(host) = resolved.host_str() {
        let lower_host = host.to_ascii_lowercase();
        let host_with_port = resolved
            .port_or_known_default()
            .map(|p| format!("{lower_host}:{p}"));
        let bare_host_allowed = resolved.scheme() == base_url.scheme()
            && resolved.port().is_none()
            && allowed_image_hosts.contains(&lower_host);
        let explicit_port_allowed = host_with_port
            .as_ref()
            .is_some_and(|hp| allowed_image_hosts.contains(hp));
        bare_host_allowed || explicit_port_allowed
    } else {
        false
    };

    if !allowed {
        return Err(SitemapError::InvalidUrl(
            "image URL origin does not match base_url or any allowed image host".to_owned(),
        ));
    }

    let final_str = resolved.to_string();
    if final_str.len() >= MAX_URL_LENGTH {
        return Err(SitemapError::InvalidUrl(format!(
            "image URL length {} must be less than sitemaps.org maximum of {MAX_URL_LENGTH} bytes",
            final_str.len()
        )));
    }

    Ok(final_str)
}

/// Validates and normalizes a `lastmod` string per the sitemaps.org W3C Datetime profile
/// (`YYYY-MM-DD` or `YYYY-MM-DDTHH:MM[:SS[.frac]](Z|±HH:MM)`).
///
/// Rejects year `0000`, invalid calendar dates/times, and normalizes lowercase `t`/`z` to
/// canonical uppercase `T`/`Z`.
pub fn validate_lastmod(raw: &str) -> Result<String, SitemapError> {
    if raw
        .chars()
        .any(|c| c.is_control() || matches!(c, '\u{FFFE}' | '\u{FFFF}'))
    {
        return Err(SitemapError::InvalidLastmod(
            "contains control or illegal characters".to_owned(),
        ));
    }
    let trimmed = raw.trim();
    if trimmed.len() < 10 || trimmed.len() > 64 || !trimmed.is_ascii() {
        return Err(SitemapError::InvalidLastmod(
            "invalid length or non-ASCII characters".to_owned(),
        ));
    }

    let bytes = trimmed.as_bytes();
    let year = parse_digits(&bytes[0..4])
        .ok_or_else(|| SitemapError::InvalidLastmod("invalid year".to_owned()))?;
    if year == 0 {
        return Err(SitemapError::InvalidLastmod(
            "year 0000 is not valid".to_owned(),
        ));
    }
    if bytes[4] != b'-' {
        return Err(SitemapError::InvalidLastmod("expected '-' after year".to_owned()));
    }
    let month = parse_digits(&bytes[5..7])
        .ok_or_else(|| SitemapError::InvalidLastmod("invalid month".to_owned()))?;
    if bytes[7] != b'-' {
        return Err(SitemapError::InvalidLastmod("expected '-' after month".to_owned()));
    }
    let day = parse_digits(&bytes[8..10])
        .ok_or_else(|| SitemapError::InvalidLastmod("invalid day".to_owned()))?;

    if !(1..=12).contains(&month) || day < 1 || day > days_in_month(year, month) {
        return Err(SitemapError::InvalidLastmod(
            "calendar date out of range".to_owned(),
        ));
    }

    if bytes.len() == 10 {
        return Ok(trimmed.to_owned());
    }

    // W3C Datetime: T<HH>:<MM>[:<SS>[.<frac>]](Z|<+|->HH:MM)
    if !matches!(bytes[10], b'T' | b't') {
        return Err(SitemapError::InvalidLastmod(
            "expected 'T' date-time separator".to_owned(),
        ));
    }
    if bytes.len() < 17 {
        return Err(SitemapError::InvalidLastmod("incomplete datetime".to_owned()));
    }
    let hour = parse_digits(&bytes[11..13])
        .ok_or_else(|| SitemapError::InvalidLastmod("invalid hour".to_owned()))?;
    if bytes[13] != b':' {
        return Err(SitemapError::InvalidLastmod("expected ':' after hour".to_owned()));
    }
    let minute = parse_digits(&bytes[14..16])
        .ok_or_else(|| SitemapError::InvalidLastmod("invalid minute".to_owned()))?;
    if hour > 23 || minute > 59 {
        return Err(SitemapError::InvalidLastmod("time out of range".to_owned()));
    }

    let mut pos = 16;
    let mut has_seconds = false;
    if pos < bytes.len() && bytes[pos] == b':' {
        has_seconds = true;
        if pos + 3 > bytes.len() {
            return Err(SitemapError::InvalidLastmod("incomplete seconds".to_owned()));
        }
        let second = parse_digits(&bytes[pos + 1..pos + 3])
            .ok_or_else(|| SitemapError::InvalidLastmod("invalid second".to_owned()))?;
        if second > 59 {
            return Err(SitemapError::InvalidLastmod("second out of range".to_owned()));
        }
        pos += 3;

        if pos < bytes.len() && bytes[pos] == b'.' {
            pos += 1;
            let frac_start = pos;
            while pos < bytes.len() && bytes[pos].is_ascii_digit() {
                pos += 1;
            }
            let frac_len = pos - frac_start;
            if frac_len == 0 || frac_len > 9 {
                return Err(SitemapError::InvalidLastmod(
                    "invalid fractional seconds".to_owned(),
                ));
            }
        }
    }

    let tz = &bytes[pos..];
    match tz {
        [b'Z'] | [b'z'] => {}
        [b'+' | b'-', h1, h2, b':', m1, m2] => {
            let tz_h = parse_digits(&[*h1, *h2])
                .ok_or_else(|| SitemapError::InvalidLastmod("invalid timezone hour".to_owned()))?;
            let tz_m = parse_digits(&[*m1, *m2]).ok_or_else(|| {
                SitemapError::InvalidLastmod("invalid timezone minute".to_owned())
            })?;
            if tz_h > 14 || tz_m > 59 || (tz_h == 14 && tz_m != 0) {
                return Err(SitemapError::InvalidLastmod(
                    "timezone offset out of range (-14:00..=+14:00)".to_owned(),
                ));
            }
        }
        _ => {
            return Err(SitemapError::InvalidLastmod(
                "missing or invalid timezone designator".to_owned(),
            ));
        }
    }

    // Normalize lowercase 't'/'z' to uppercase 'T'/'Z' and insert `:00` seconds for minute-precision
    // timestamps so the output conforms to xsd:dateTime in the sitemaps.org 0.9 XML Schema.
    let mut normalized = Vec::with_capacity(bytes.len() + if has_seconds { 0 } else { 3 });
    if has_seconds {
        normalized.extend_from_slice(bytes);
    } else {
        normalized.extend_from_slice(&bytes[..16]);
        normalized.extend_from_slice(b":00");
        normalized.extend_from_slice(&bytes[16..]);
    }
    if normalized[10] == b't' {
        normalized[10] = b'T';
    }
    if let Some(last) = normalized.last_mut()
        && *last == b'z'
    {
        *last = b'Z';
    }
    Ok(String::from_utf8(normalized).expect("validated ASCII datetime"))
}

fn parse_digits(slice: &[u8]) -> Option<u32> {
    if slice.is_empty() || !slice.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let mut val = 0_u32;
    for &b in slice {
        val = val.checked_mul(10)?.checked_add(u32::from(b - b'0'))?;
    }
    Some(val)
}

const fn is_leap_year(year: u32) -> bool {
    (year.is_multiple_of(4) && !year.is_multiple_of(100)) || year.is_multiple_of(400)
}

const fn days_in_month(year: u32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap_year(year) => 29,
        2 => 28,
        _ => 0,
    }
}

fn validate_priority(priority: f32) -> Result<String, SitemapError> {
    if !priority.is_finite() || !(0.0..=1.0).contains(&priority) {
        return Err(SitemapError::InvalidPriority(priority));
    }
    let hundredths = (priority * 100.0).round() as u32;
    if hundredths.is_multiple_of(10) {
        Ok(format!("{}.{}", hundredths / 100, (hundredths % 100) / 10))
    } else {
        Ok(format!("{}.{:02}", hundredths / 100, hundredths % 100))
    }
}

fn validate_image_metadata(
    field_name: &str,
    raw: Option<String>,
) -> Result<Option<String>, SitemapError> {
    let Some(value) = raw else {
        return Ok(None);
    };
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.len() > MAX_IMAGE_METADATA_BYTES {
        return Err(SitemapError::InvalidInput(format!(
            "image {field_name} length of {} bytes exceeds maximum of {MAX_IMAGE_METADATA_BYTES} bytes",
            trimmed.len()
        )));
    }
    Ok(Some(trimmed.to_owned()))
}

#[derive(Debug, Clone)]
struct ValidatedImage {
    loc: String,
    title: Option<String>,
    caption: Option<String>,
}

#[derive(Debug, Clone)]
struct ValidatedUrl {
    loc: String,
    lastmod: Option<String>,
    changefreq: Option<ChangeFreq>,
    priority: Option<String>,
    images: Vec<ValidatedImage>,
}

fn write_urlset_header<W: fmt::Write>(out: &mut W, has_images: bool) {
    let _ = out.write_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    if has_images {
        let _ = writeln!(
            out,
            r#"<urlset xmlns="{SITEMAP_XMLNS}" xmlns:image="{IMAGE_XMLNS}">"#
        );
    } else {
        let _ = writeln!(out, r#"<urlset xmlns="{SITEMAP_XMLNS}">"#);
    }
}

fn write_url_entry<W: fmt::Write>(out: &mut W, entry: &ValidatedUrl) {
    let _ = out.write_str("  <url>\n    <loc>");
    write_escaped_xml(out, &entry.loc);
    let _ = out.write_str("</loc>\n");

    if let Some(lastmod) = &entry.lastmod {
        let _ = out.write_str("    <lastmod>");
        write_escaped_xml(out, lastmod);
        let _ = out.write_str("</lastmod>\n");
    }
    if let Some(freq) = entry.changefreq {
        let _ = out.write_str("    <changefreq>");
        let _ = out.write_str(freq.as_str());
        let _ = out.write_str("</changefreq>\n");
    }
    if let Some(priority) = &entry.priority {
        let _ = out.write_str("    <priority>");
        let _ = out.write_str(priority);
        let _ = out.write_str("</priority>\n");
    }
    for image in &entry.images {
        let _ = out.write_str("    <image:image>\n      <image:loc>");
        write_escaped_xml(out, &image.loc);
        let _ = out.write_str("</image:loc>\n");
        if let Some(title) = &image.title {
            let _ = out.write_str("      <image:title>");
            write_escaped_xml(out, title);
            let _ = out.write_str("</image:title>\n");
        }
        if let Some(caption) = &image.caption {
            let _ = out.write_str("      <image:caption>");
            write_escaped_xml(out, caption);
            let _ = out.write_str("</image:caption>\n");
        }
        let _ = out.write_str("    </image:image>\n");
    }
    let _ = out.write_str("  </url>\n");
}

fn urlset_envelope_bytes(has_images: bool) -> usize {
    let mut counter = ByteCounter(0);
    write_urlset_header(&mut counter, has_images);
    let _ = counter.write_str(URLSET_CLOSE);
    counter.0
}

fn serialized_url_entry_bytes(entry: &ValidatedUrl) -> usize {
    let mut counter = ByteCounter(0);
    write_url_entry(&mut counter, entry);
    counter.0
}

fn write_sitemapindex_header<W: fmt::Write>(out: &mut W) {
    let _ = out.write_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    let _ = writeln!(out, r#"<sitemapindex xmlns="{SITEMAP_XMLNS}">"#);
}

fn write_index_entry<W: fmt::Write>(out: &mut W, entry: &SitemapIndexEntry) {
    let _ = out.write_str("  <sitemap>\n    <loc>");
    write_escaped_xml(out, &entry.loc);
    let _ = out.write_str("</loc>\n");
    if let Some(lastmod) = &entry.lastmod {
        let _ = out.write_str("    <lastmod>");
        write_escaped_xml(out, lastmod);
        let _ = out.write_str("</lastmod>\n");
    }
    let _ = out.write_str("  </sitemap>\n");
}

fn sitemapindex_envelope_bytes() -> usize {
    let mut counter = ByteCounter(0);
    write_sitemapindex_header(&mut counter);
    let _ = counter.write_str(SITEMAPINDEX_CLOSE);
    counter.0
}

fn serialized_index_entry_bytes(entry: &SitemapIndexEntry) -> usize {
    let mut counter = ByteCounter(0);
    write_index_entry(&mut counter, entry);
    counter.0
}

/// Spec-compliant XML `<urlset>` sitemap builder with origin pinning, Google Image Sitemap
/// support, and sitemaps.org count & 50 MiB byte limits.
#[derive(Debug, Clone)]
pub struct SitemapBuilder {
    base_url: Url,
    allowed_image_hosts: BTreeSet<String>,
    entries: Vec<ValidatedUrl>,
    has_images: bool,
    entries_bytes: usize,
    max_bytes: usize,
}

impl SitemapBuilder {
    /// Creates a new sitemap builder with a strictly validated origin-only `http://` or
    /// `https://` base URL.
    pub fn new(base_url: impl AsRef<str>) -> Result<Self, SitemapError> {
        let base_url = validate_base_url(base_url.as_ref())?;
        Ok(Self {
            base_url,
            allowed_image_hosts: BTreeSet::new(),
            entries: Vec::new(),
            has_images: false,
            entries_bytes: 0,
            max_bytes: MAX_SITEMAP_BYTES,
        })
    }

    /// Creates a new sitemap builder using [`SitemapConfig::resolved_base_url`] and
    /// [`SitemapConfig::parsed_allowed_image_hosts`].
    pub fn from_config(config: &SitemapConfig) -> Result<Self, SitemapError> {
        let base_url = config.resolved_base_url()?;
        let allowed_image_hosts = config.parsed_allowed_image_hosts().into_iter().collect();
        Ok(Self {
            base_url,
            allowed_image_hosts,
            entries: Vec::new(),
            has_images: false,
            entries_bytes: 0,
            max_bytes: MAX_SITEMAP_BYTES,
        })
    }

    #[cfg(test)]
    fn with_max_bytes(mut self, max_bytes: usize) -> Self {
        self.max_bytes = max_bytes;
        self
    }

    /// Explicitly allows an external hostname (e.g. `cdn.example.com` or `cdn.example.com:8443`)
    /// for `<image:loc>` entries. Same-origin image URLs are always allowed by default.
    pub fn allow_image_host(&mut self, host: impl AsRef<str>) -> &mut Self {
        if let Some(normalized) = normalize_image_host(host.as_ref()) {
            self.allowed_image_hosts.insert(normalized);
        }
        self
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Validates and appends a [`SitemapUrl`] entry.
    ///
    /// Enforces [`MAX_URLS_PER_SITEMAP`] (50,000 entries per urlset), [`MAX_IMAGES_PER_URL`]
    /// (1,000 images per URL), incremental [`MAX_SITEMAP_BYTES`] (50 MiB) serialized document
    /// budgeting, same-origin pinning for page URLs, same-origin or allowlisted hosts for image
    /// URLs, and [`MAX_IMAGE_METADATA_BYTES`] (512 bytes) for image metadata.
    pub fn add(&mut self, entry: SitemapUrl) -> Result<&mut Self, SitemapError> {
        if self.entries.len() >= MAX_URLS_PER_SITEMAP {
            return Err(SitemapError::TooManyUrls {
                count: self.entries.len() + 1,
                max: MAX_URLS_PER_SITEMAP,
            });
        }
        if entry.images.len() > MAX_IMAGES_PER_URL {
            return Err(SitemapError::TooManyImages {
                count: entry.images.len(),
                max: MAX_IMAGES_PER_URL,
            });
        }

        let loc = resolve_and_validate_url(&self.base_url, &entry.loc)?;
        let lastmod = entry
            .lastmod
            .as_deref()
            .map(validate_lastmod)
            .transpose()?;
        let priority = entry.priority.map(validate_priority).transpose()?;

        let mut images = Vec::with_capacity(entry.images.len());
        for img in entry.images {
            let img_loc = resolve_and_validate_image_url(
                &self.base_url,
                &self.allowed_image_hosts,
                &img.loc,
            )?;
            let title = validate_image_metadata("title", img.title)?;
            let caption = validate_image_metadata("caption", img.caption)?;
            images.push(ValidatedImage {
                loc: img_loc,
                title,
                caption,
            });
        }

        let candidate = ValidatedUrl {
            loc,
            lastmod,
            changefreq: entry.changefreq,
            priority,
            images,
        };

        let entry_bytes = serialized_url_entry_bytes(&candidate);
        let next_has_images = self.has_images || !candidate.images.is_empty();
        let projected_bytes = urlset_envelope_bytes(next_has_images)
            .saturating_add(self.entries_bytes)
            .saturating_add(entry_bytes);
        if projected_bytes > self.max_bytes {
            return Err(SitemapError::DocumentTooLarge {
                actual: projected_bytes,
                max: self.max_bytes,
            });
        }

        self.has_images = next_has_images;
        self.entries_bytes = self.entries_bytes.saturating_add(entry_bytes);
        self.entries.push(candidate);
        Ok(self)
    }

    /// Validates and appends an iterator of [`SitemapUrl`] entries.
    ///
    /// Stops at the first invalid entry; entries appended earlier remain in the builder.
    pub fn add_all(
        &mut self,
        entries: impl IntoIterator<Item = SitemapUrl>,
    ) -> Result<&mut Self, SitemapError> {
        for entry in entries {
            self.add(entry)?;
        }
        Ok(self)
    }

    /// Serializes the validated entries to a UTF-8 XML 1.0 `<urlset>` document, strictly
    /// enforcing the sitemaps.org 0.9 schema requirement (at least one `<url>`) and 50 MiB
    /// ([`MAX_SITEMAP_BYTES`]) uncompressed byte limit.
    pub fn build(&self) -> Result<String, SitemapError> {
        self.build_with_max_bytes(self.max_bytes)
    }

    fn build_with_max_bytes(&self, max_bytes: usize) -> Result<String, SitemapError> {
        if self.entries.is_empty() {
            return Err(SitemapError::InvalidInput(
                "sitemap must contain at least one <url> entry".to_owned(),
            ));
        }

        let total_bytes = urlset_envelope_bytes(self.has_images).saturating_add(self.entries_bytes);
        if total_bytes > max_bytes {
            return Err(SitemapError::DocumentTooLarge {
                actual: total_bytes,
                max: max_bytes,
            });
        }

        let reserve = total_bytes.min(MAX_INITIAL_XML_RESERVE).min(max_bytes);
        let mut xml = String::with_capacity(reserve);

        write_urlset_header(&mut xml, self.has_images);
        for entry in &self.entries {
            write_url_entry(&mut xml, entry);
        }
        xml.push_str(URLSET_CLOSE);

        if xml.len() > max_bytes {
            return Err(SitemapError::DocumentTooLarge {
                actual: xml.len(),
                max: max_bytes,
            });
        }

        Ok(xml)
    }
}

/// A single `<sitemap>` reference inside a `<sitemapindex>`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct SitemapIndexEntry {
    pub loc: String,
    pub lastmod: Option<String>,
}

impl SitemapIndexEntry {
    #[must_use]
    pub fn new(loc: impl Into<String>) -> Self {
        Self {
            loc: loc.into(),
            lastmod: None,
        }
    }

    #[must_use]
    pub fn lastmod(mut self, lastmod: impl Into<String>) -> Self {
        self.lastmod = Some(lastmod.into());
        self
    }
}

/// Spec-compliant XML `<sitemapindex>` builder with same-origin pinning and 50 MiB byte cap.
#[derive(Debug, Clone)]
pub struct SitemapIndexBuilder {
    base_url: Url,
    entries: Vec<SitemapIndexEntry>,
    entries_bytes: usize,
    max_bytes: usize,
}

impl SitemapIndexBuilder {
    /// Creates a new sitemap index builder with a validated origin-only base URL.
    pub fn new(base_url: impl AsRef<str>) -> Result<Self, SitemapError> {
        let base_url = validate_base_url(base_url.as_ref())?;
        Ok(Self {
            base_url,
            entries: Vec::new(),
            entries_bytes: 0,
            max_bytes: MAX_SITEMAP_BYTES,
        })
    }

    /// Creates a new sitemap index builder from [`SitemapConfig::resolved_base_url`].
    pub fn from_config(config: &SitemapConfig) -> Result<Self, SitemapError> {
        let base_url = config.resolved_base_url()?;
        Ok(Self {
            base_url,
            entries: Vec::new(),
            entries_bytes: 0,
            max_bytes: MAX_SITEMAP_BYTES,
        })
    }

    #[cfg(test)]
    fn with_max_bytes(mut self, max_bytes: usize) -> Self {
        self.max_bytes = max_bytes;
        self
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Validates and appends a same-origin child sitemap entry (up to 50,000 entries and 50 MiB).
    pub fn add(&mut self, entry: SitemapIndexEntry) -> Result<&mut Self, SitemapError> {
        if self.entries.len() >= MAX_URLS_PER_SITEMAP {
            return Err(SitemapError::TooManyUrls {
                count: self.entries.len() + 1,
                max: MAX_URLS_PER_SITEMAP,
            });
        }
        let loc = resolve_and_validate_url(&self.base_url, &entry.loc)?;
        let lastmod = entry
            .lastmod
            .as_deref()
            .map(validate_lastmod)
            .transpose()?;
        let candidate = SitemapIndexEntry { loc, lastmod };
        let entry_bytes = serialized_index_entry_bytes(&candidate);
        let projected_bytes = sitemapindex_envelope_bytes()
            .saturating_add(self.entries_bytes)
            .saturating_add(entry_bytes);
        if projected_bytes > self.max_bytes {
            return Err(SitemapError::DocumentTooLarge {
                actual: projected_bytes,
                max: self.max_bytes,
            });
        }

        self.entries_bytes = self.entries_bytes.saturating_add(entry_bytes);
        self.entries.push(candidate);
        Ok(self)
    }

    /// Convenience helper adding a child sitemap location with optional `lastmod`.
    pub fn add_sitemap(
        &mut self,
        loc: impl Into<String>,
        lastmod: Option<String>,
    ) -> Result<&mut Self, SitemapError> {
        let mut entry = SitemapIndexEntry::new(loc);
        if let Some(lm) = lastmod {
            entry = entry.lastmod(lm);
        }
        self.add(entry)
    }

    /// Serializes the validated sitemap index into a UTF-8 XML 1.0 `<sitemapindex>` document,
    /// enforcing the sitemaps.org 0.9 schema requirement (at least one `<sitemap>`) and 50 MiB
    /// ([`MAX_SITEMAP_BYTES`]) uncompressed byte limit.
    pub fn build(&self) -> Result<String, SitemapError> {
        self.build_with_max_bytes(self.max_bytes)
    }

    fn build_with_max_bytes(&self, max_bytes: usize) -> Result<String, SitemapError> {
        if self.entries.is_empty() {
            return Err(SitemapError::InvalidInput(
                "sitemap index must contain at least one <sitemap> entry".to_owned(),
            ));
        }

        let total_bytes = sitemapindex_envelope_bytes().saturating_add(self.entries_bytes);
        if total_bytes > max_bytes {
            return Err(SitemapError::DocumentTooLarge {
                actual: total_bytes,
                max: max_bytes,
            });
        }

        let reserve = total_bytes.min(MAX_INITIAL_XML_RESERVE).min(max_bytes);
        let mut xml = String::with_capacity(reserve);

        write_sitemapindex_header(&mut xml);
        for entry in &self.entries {
            write_index_entry(&mut xml, entry);
        }
        xml.push_str(SITEMAPINDEX_CLOSE);

        if xml.len() > max_bytes {
            return Err(SitemapError::DocumentTooLarge {
                actual: xml.len(),
                max: max_bytes,
            });
        }

        Ok(xml)
    }
}

/// Splits an in-memory slice of items into sub-slices of at most [`MAX_URLS_PER_SITEMAP`]
/// (50,000) items each so callers can build numbered child sitemaps and a `<sitemapindex>`.
///
/// Rejects `chunk_size == 0` with [`SitemapError::InvalidInput`] and clamps values above
/// [`MAX_URLS_PER_SITEMAP`] down to `50_000`. Note that chunking counts entries only; each built
/// child sitemap must still satisfy the 50 MiB byte limit in [`SitemapBuilder::build`].
pub fn split_into_chunks<T>(urls: &[T], chunk_size: usize) -> Result<Vec<&[T]>, SitemapError> {
    if chunk_size == 0 {
        return Err(SitemapError::InvalidInput(
            "chunk_size must be at least 1".to_owned(),
        ));
    }
    if urls.is_empty() {
        return Ok(Vec::new());
    }
    let effective = chunk_size.min(MAX_URLS_PER_SITEMAP);
    Ok(urls.chunks(effective).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enforces_exact_serialized_byte_budget_including_closing_tag() {
        let mut builder = SitemapBuilder::new("https://acme.test").unwrap();
        builder.add(SitemapUrl::new("/a")).unwrap();
        builder.add(SitemapUrl::new("/b")).unwrap();

        let full = builder.build().unwrap();
        assert!(builder.build_with_max_bytes(full.len()).is_ok());
        assert!(matches!(
            builder.build_with_max_bytes(full.len() - 1),
            Err(SitemapError::DocumentTooLarge { .. })
        ));

        let mut idx = SitemapIndexBuilder::new("https://acme.test").unwrap();
        idx.add(SitemapIndexEntry::new("/sitemap-1.xml")).unwrap();
        idx.add(SitemapIndexEntry::new("/sitemap-2.xml")).unwrap();
        let full_idx = idx.build().unwrap();
        assert!(idx.build_with_max_bytes(full_idx.len()).is_ok());
        assert!(matches!(
            idx.build_with_max_bytes(full_idx.len() - 1),
            Err(SitemapError::DocumentTooLarge { .. })
        ));
    }

    #[test]
    fn incremental_byte_budget_rejects_oversized_addition_without_mutating_builder_state() {
        let mut probe = SitemapBuilder::new("https://acme.test").unwrap();
        probe.add(SitemapUrl::new("/a")).unwrap();
        let exact_one = probe.build().unwrap().len();

        let mut budgeted = SitemapBuilder::new("https://acme.test")
            .unwrap()
            .with_max_bytes(exact_one);
        budgeted.add(SitemapUrl::new("/a")).unwrap();
        assert_eq!(budgeted.len(), 1);
        assert!(!budgeted.has_images);

        // Oversized entry with an image must fail BEFORE mutating entries or has_images.
        let err = budgeted
            .add(SitemapUrl::new("/b").image(SitemapImage::new("/img.png")))
            .expect_err("entry exceeding max_bytes must fail incrementally");
        assert!(matches!(
            err,
            SitemapError::DocumentTooLarge { max, .. } if max == exact_one
        ));
        assert_eq!(budgeted.len(), 1);
        assert!(!budgeted.has_images);
        let built = budgeted.build().unwrap();
        assert!(!built.contains("xmlns:image"));
        assert_eq!(built.len(), exact_one);

        // Same atomic rejection for SitemapIndexBuilder.
        let mut idx_probe = SitemapIndexBuilder::new("https://acme.test").unwrap();
        idx_probe
            .add(SitemapIndexEntry::new("/sitemap-1.xml"))
            .unwrap();
        let exact_idx_one = idx_probe.build().unwrap().len();

        let mut idx_budgeted = SitemapIndexBuilder::new("https://acme.test")
            .unwrap()
            .with_max_bytes(exact_idx_one);
        idx_budgeted
            .add(SitemapIndexEntry::new("/sitemap-1.xml"))
            .unwrap();
        let idx_err = idx_budgeted
            .add(SitemapIndexEntry::new("/sitemap-2.xml"))
            .expect_err("index entry exceeding max_bytes must fail incrementally");
        assert!(matches!(
            idx_err,
            SitemapError::DocumentTooLarge { max, .. } if max == exact_idx_one
        ));
        assert_eq!(idx_budgeted.len(), 1);
        assert_eq!(idx_budgeted.build().unwrap().len(), exact_idx_one);
    }
}
