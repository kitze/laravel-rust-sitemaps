#![forbid(unsafe_code)]
//! XML sitemap generator (with Google Image Sitemap support, 50,000-URL / 50 MiB limits, and
//! chunk slicing), strict `robots.txt` responses, and IndexNow submission client for Laravel for
//! Rust.

pub mod config;
pub mod error;
pub mod indexnow;
pub mod response;
pub mod xml;

use laravel::config::{Config, Env};
use laravel::container::Registrar;
use laravel::foundation::ServiceProvider;

pub use crate::config::{
    DEFAULT_CACHE_TTL_SECS, DEFAULT_INDEXNOW_ENDPOINT, MAX_INDEXNOW_KEY_LEN, MIN_INDEXNOW_KEY_LEN,
    SitemapConfig, validate_base_url, validate_indexnow_key,
};
pub use crate::error::SitemapError;
pub use crate::indexnow::{IndexNowClient, IndexNowResult, MAX_URLS_PER_INDEXNOW_BATCH};
pub use crate::response::{
    MAX_ROBOTS_TXT_BYTES, cached_xml_response, compute_etag, if_none_match_matches,
    private_xml_response, public_xml_response, robots_txt_response, try_robots_txt_response,
    xml_response, xml_response_with_cache_control,
};
pub use crate::xml::{
    ChangeFreq, MAX_IMAGE_METADATA_BYTES, MAX_IMAGES_PER_URL, MAX_SITEMAP_BYTES, MAX_URL_LENGTH,
    MAX_URLS_PER_SITEMAP, SitemapBuilder, SitemapImage, SitemapIndexBuilder, SitemapIndexEntry,
    SitemapUrl, escape_xml, resolve_and_validate_url, split_into_chunks, validate_lastmod,
};

/// Registers [`SitemapConfig`] discovery and a singleton [`IndexNowClient`] in the container.
pub struct SitemapsServiceProvider;

impl ServiceProvider for SitemapsServiceProvider {
    fn config(&self, config: &mut Config, env: &Env) {
        config.discover(env!("CARGO_CRATE_NAME"), env);
    }

    fn register(&self, app: &mut Registrar) {
        app.singleton(async |app| {
            let mut config = app.config().section::<SitemapConfig>().clone();
            if config.base_url.trim().is_empty() && !config.base_url.chars().any(char::is_control)
            {
                config.base_url = app.config().app.url.clone();
            }
            Ok(IndexNowClient::new(config))
        });
    }
}
