use std::collections::BTreeSet;
use std::fmt::Write as _;

use url::Url;

use crate::config::{SitemapConfig, validate_base_url};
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

fn write_escaped_xml(out: &mut String, input: &str) {
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c if is_xml_1_0_safe_char(c) => out.push(c),
            _ => {}
        }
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
    if pos < bytes.len() && bytes[pos] == b':' {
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

    // Normalize lowercase 't' and trailing 'z' to canonical uppercase W3C Datetime.
    let mut normalized = trimmed.as_bytes().to_vec();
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

/// Spec-compliant XML `<urlset>` sitemap builder with origin pinning, Google Image Sitemap
/// support, and sitemaps.org count & 50 MiB byte limits.
#[derive(Debug, Clone)]
pub struct SitemapBuilder {
    base_url: Url,
    allowed_image_hosts: BTreeSet<String>,
    entries: Vec<ValidatedUrl>,
    has_images: bool,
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
        })
    }

    /// Explicitly allows an external hostname (e.g. `cdn.example.com` or `cdn.example.com:8443`)
    /// for `<image:loc>` entries. Same-origin image URLs are always allowed by default.
    pub fn allow_image_host(&mut self, host: impl AsRef<str>) -> &mut Self {
        let normalized = host.as_ref().trim().to_ascii_lowercase();
        if !normalized.is_empty()
            && !normalized
                .chars()
                .any(|c| c.is_control() || c.is_whitespace() || matches!(c, '/' | '\\' | '?' | '#'))
        {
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
    /// (1,000 images per URL), same-origin pinning for page URLs, same-origin or allowlisted
    /// hosts for image URLs, and [`MAX_IMAGE_METADATA_BYTES`] (512 bytes) for image metadata.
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

        if !images.is_empty() {
            self.has_images = true;
        }

        self.entries.push(ValidatedUrl {
            loc,
            lastmod,
            changefreq: entry.changefreq,
            priority,
            images,
        });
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
    /// enforcing the sitemaps.org 50 MiB ([`MAX_SITEMAP_BYTES`]) uncompressed byte limit.
    pub fn build(&self) -> Result<String, SitemapError> {
        self.build_with_max_bytes(MAX_SITEMAP_BYTES)
    }

    fn build_with_max_bytes(&self, max_bytes: usize) -> Result<String, SitemapError> {
        let reserve = 128usize
            .saturating_add(self.entries.len().saturating_mul(140))
            .min(MAX_INITIAL_XML_RESERVE)
            .min(max_bytes);
        let mut xml = String::with_capacity(reserve);

        xml.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
        if self.has_images {
            let _ = writeln!(
                xml,
                r#"<urlset xmlns="{SITEMAP_XMLNS}" xmlns:image="{IMAGE_XMLNS}">"#
            );
        } else {
            let _ = writeln!(xml, r#"<urlset xmlns="{SITEMAP_XMLNS}">"#);
        }

        if xml.len().saturating_add(URLSET_CLOSE.len()) > max_bytes {
            return Err(SitemapError::DocumentTooLarge {
                actual: xml.len().saturating_add(URLSET_CLOSE.len()),
                max: max_bytes,
            });
        }

        for entry in &self.entries {
            xml.push_str("  <url>\n    <loc>");
            write_escaped_xml(&mut xml, &entry.loc);
            xml.push_str("</loc>\n");

            if let Some(lastmod) = &entry.lastmod {
                xml.push_str("    <lastmod>");
                write_escaped_xml(&mut xml, lastmod);
                xml.push_str("</lastmod>\n");
            }
            if let Some(freq) = entry.changefreq {
                xml.push_str("    <changefreq>");
                xml.push_str(freq.as_str());
                xml.push_str("</changefreq>\n");
            }
            if let Some(priority) = &entry.priority {
                xml.push_str("    <priority>");
                xml.push_str(priority);
                xml.push_str("</priority>\n");
            }
            for image in &entry.images {
                xml.push_str("    <image:image>\n      <image:loc>");
                write_escaped_xml(&mut xml, &image.loc);
                xml.push_str("</image:loc>\n");
                if let Some(title) = &image.title {
                    xml.push_str("      <image:title>");
                    write_escaped_xml(&mut xml, title);
                    xml.push_str("</image:title>\n");
                }
                if let Some(caption) = &image.caption {
                    xml.push_str("      <image:caption>");
                    write_escaped_xml(&mut xml, caption);
                    xml.push_str("</image:caption>\n");
                }
                xml.push_str("    </image:image>\n");
                if xml.len().saturating_add(URLSET_CLOSE.len()) > max_bytes {
                    return Err(SitemapError::DocumentTooLarge {
                        actual: xml.len().saturating_add(URLSET_CLOSE.len()),
                        max: max_bytes,
                    });
                }
            }
            xml.push_str("  </url>\n");

            if xml.len().saturating_add(URLSET_CLOSE.len()) > max_bytes {
                return Err(SitemapError::DocumentTooLarge {
                    actual: xml.len().saturating_add(URLSET_CLOSE.len()),
                    max: max_bytes,
                });
            }
        }

        xml.push_str(URLSET_CLOSE);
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
}

impl SitemapIndexBuilder {
    /// Creates a new sitemap index builder with a validated origin-only base URL.
    pub fn new(base_url: impl AsRef<str>) -> Result<Self, SitemapError> {
        let base_url = validate_base_url(base_url.as_ref())?;
        Ok(Self {
            base_url,
            entries: Vec::new(),
        })
    }

    /// Creates a new sitemap index builder from [`SitemapConfig::resolved_base_url`].
    pub fn from_config(config: &SitemapConfig) -> Result<Self, SitemapError> {
        let base_url = config.resolved_base_url()?;
        Ok(Self {
            base_url,
            entries: Vec::new(),
        })
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Validates and appends a same-origin child sitemap entry (up to 50,000 entries).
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
        self.entries.push(SitemapIndexEntry { loc, lastmod });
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
    /// enforcing the sitemaps.org 50 MiB ([`MAX_SITEMAP_BYTES`]) uncompressed byte limit.
    pub fn build(&self) -> Result<String, SitemapError> {
        self.build_with_max_bytes(MAX_SITEMAP_BYTES)
    }

    fn build_with_max_bytes(&self, max_bytes: usize) -> Result<String, SitemapError> {
        let reserve = 128usize
            .saturating_add(self.entries.len().saturating_mul(110))
            .min(MAX_INITIAL_XML_RESERVE)
            .min(max_bytes);
        let mut xml = String::with_capacity(reserve);

        xml.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
        let _ = writeln!(xml, r#"<sitemapindex xmlns="{SITEMAP_XMLNS}">"#);

        if xml.len().saturating_add(SITEMAPINDEX_CLOSE.len()) > max_bytes {
            return Err(SitemapError::DocumentTooLarge {
                actual: xml.len().saturating_add(SITEMAPINDEX_CLOSE.len()),
                max: max_bytes,
            });
        }

        for entry in &self.entries {
            xml.push_str("  <sitemap>\n    <loc>");
            write_escaped_xml(&mut xml, &entry.loc);
            xml.push_str("</loc>\n");
            if let Some(lastmod) = &entry.lastmod {
                xml.push_str("    <lastmod>");
                write_escaped_xml(&mut xml, lastmod);
                xml.push_str("</lastmod>\n");
            }
            xml.push_str("  </sitemap>\n");

            if xml.len().saturating_add(SITEMAPINDEX_CLOSE.len()) > max_bytes {
                return Err(SitemapError::DocumentTooLarge {
                    actual: xml.len().saturating_add(SITEMAPINDEX_CLOSE.len()),
                    max: max_bytes,
                });
            }
        }

        xml.push_str(SITEMAPINDEX_CLOSE);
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
}
