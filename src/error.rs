use laravel::errors::Status;

/// Errors returned by sitemap generation, validation, `robots.txt` validation, and IndexNow
/// submission.
#[derive(Debug, Clone, PartialEq, thiserror::Error, Status)]
#[non_exhaustive]
pub enum SitemapError {
    #[error("Invalid sitemap base URL: {0}")]
    #[status(500)]
    InvalidBaseUrl(String),

    #[error("Invalid sitemap URL: {0}")]
    #[status(422)]
    InvalidUrl(String),

    #[error("Invalid sitemap input: {0}")]
    #[status(422)]
    InvalidInput(String),

    #[error(
        "Invalid lastmod timestamp; expected W3C Datetime (YYYY-MM-DD or YYYY-MM-DDTHH:MM[:SS[.frac]](Z|±HH:MM))."
    )]
    #[status(422)]
    InvalidLastmod(String),

    #[error("Invalid priority value {0}; expected a finite number in 0.0..=1.0.")]
    #[status(422)]
    InvalidPriority(f32),

    #[error("Sitemap entry limit exceeded: {count} entries exceeds maximum of {max}.")]
    #[status(422)]
    TooManyUrls { count: usize, max: usize },

    #[error("Sitemap image limit exceeded: {count} images exceeds maximum of {max} per URL.")]
    #[status(422)]
    TooManyImages { count: usize, max: usize },

    #[error(
        "Serialized XML sitemap of {actual} bytes exceeds sitemaps.org maximum of {max} bytes (50 MiB)."
    )]
    #[status(422)]
    DocumentTooLarge { actual: usize, max: usize },

    #[error("IndexNow key is not configured.")]
    #[status(503)]
    MissingIndexNowKey,

    #[error("Invalid IndexNow key; expected 8..=128 ASCII alphanumeric or '-' characters.")]
    #[status(500)]
    InvalidIndexNowKey,

    #[error("Invalid IndexNow endpoint URL: {0}")]
    #[status(500)]
    InvalidIndexNowEndpoint(String),

    #[error(
        "IndexNow URL origin '{actual_origin}' does not match configured host '{expected_host}'."
    )]
    #[status(422)]
    HostMismatch {
        actual_origin: String,
        expected_host: String,
    },

    #[error(
        "IndexNow HTTP transport error on batch {failed_batch} (after submitting {submitted_urls} URLs): {message}"
    )]
    #[status(502)]
    IndexNowTransport {
        message: String,
        submitted_urls: usize,
        failed_batch: usize,
    },

    #[error(
        "IndexNow API rate limited submission on batch {failed_batch} (after submitting {submitted_urls} URLs)."
    )]
    #[status(429)]
    IndexNowRateLimited {
        retry_after_secs: Option<u64>,
        submitted_urls: usize,
        failed_batch: usize,
    },

    #[error(
        "IndexNow API rejected batch {failed_batch} with HTTP status {status} (after submitting {submitted_urls} URLs)."
    )]
    #[status(502)]
    IndexNowApiError {
        status: u16,
        submitted_urls: usize,
        failed_batch: usize,
    },
}
