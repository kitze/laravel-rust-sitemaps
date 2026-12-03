# laravel-rust-sitemaps

Hardened XML 1.0 sitemap generator (with Google Image Sitemap support, 50,000-URL & 50 MiB byte-limit enforcement, and slice chunking), strict `robots.txt` helper, and IndexNow submission client for **Laravel for Rust** (`laravel-rust = "0.1.6"`).

## Features

- Spec-compliant XML 1.0 `<urlset>` generator (`SitemapBuilder`) with automatic `xmlns:image="http://www.google.com/schemas/sitemap-image/1.1"` namespace emission when image entries are present.
- Strict post-resolution URL security:
  - Requires an origin-only `base_url` (no path, query, fragment, or credentials), falling back to `APP_URL`.
  - Rejects backslashes (`\`), control characters, protocol-relative `//`, non-`http(s)` schemes, userinfo credentials (`user:pass@`), fragments (`#...`), and URLs `>= 2048` bytes.
  - Pins every `<url><loc>` and `<sitemapindex><sitemap><loc>` to `base_url.origin()` after relative resolution.
  - Defaults `<image:loc>` to same-origin while permitting explicitly configured CDN hostnames via `SitemapBuilder::allow_image_host` or `SITEMAPS_ALLOWED_IMAGE_HOSTS`.
- Strict XML 1.0 output guarantees: escapes markup characters and strips illegal XML 1.0 control characters and noncharacters (`U+FFFE`, `U+FFFF`).
- Enforces sitemaps.org and Google Image limits: max 50,000 entries per `<urlset>` / `<sitemapindex>`, max 1,000 images per URL, max 512 bytes for optional legacy `<image:title>` / `<image:caption>`, and the exact **52,428,800-byte (50 MiB)** uncompressed XML document limit (`SitemapError::DocumentTooLarge`).
- W3C Datetime `lastmod` validation (`YYYY-MM-DD` and `YYYY-MM-DDTHH:MM[:SS[.frac]](Z|±HH:MM)`), rejecting year `0000` and normalizing lowercase `t`/`z` to uppercase `T`/`Z`.
- `<sitemapindex>` builder (`SitemapIndexBuilder`) and `split_into_chunks` helper that slices an in-memory URL slice into chunks of at most 50,000 items (rejecting `chunk_size == 0`) so your application can construct numbered child sitemaps and an index route.
- Explicit `public_xml_response` vs. `private_xml_response` (`private, no-store`), `cached_xml_response` backed by `laravel::cache` (including zero-body ETag-only `304` checks), and RFC 9110-compliant `If-None-Match` parsing (quoted commas, case-sensitive `W/`, `GET`/`HEAD` only).
- Fallible `try_robots_txt_response` rejecting CR/LF, control characters, `#` comments, empty rules, and invalid `sitemap_url` values with explicit `max_age_secs`.
- `IndexNowClient` registered in the container by `SitemapsServiceProvider`:
  - Validates IndexNow keys (`8..=128` ASCII alphanumeric + `-`) and serves `/{key}.txt` via `key_file_response(requested_key)` using constant-time comparison (`subtle::ConstantTimeEq`), returning `404` on mismatch.
  - Requires `https://` for `SITEMAPS_INDEXNOW_ENDPOINT` by default (`SITEMAPS_ALLOW_INSECURE_ENDPOINT=false`), rejects credentials/fragments, disables redirects, enforces request timeouts, never logs raw remote response bodies, and reports `submitted_urls` + `failed_batch` on partial batch failures.
- Redacted `Debug` implementations on `SitemapConfig` and `IndexNowClient`.
- `#![forbid(unsafe_code)]`.

## Security & Operations Notes

- **Public vs. private sitemaps:** `xml_response` / `public_xml_response` emit `Cache-Control: public`. Never use them for authenticated or tenant-specific sitemaps at a shared URL — use `private_xml_response` (`private, no-store`) instead.
- **Public canonical URLs only:** Sitemaps and IndexNow payloads must only contain public canonical URLs — never private signed links or URLs carrying secret query tokens.
- **Run IndexNow from a queue job:** `IndexNowClient::submit_urls` sends sequential HTTP POST batches (up to 10,000 URLs each). Dispatch submissions in an async queue job rather than inside web request handlers, and use `submitted_urls` / `failed_batch` on errors to resume without repeating accepted batches.
- **Manual chunk routing:** `split_into_chunks` slices an in-memory collection into chunks of up to 50,000 entries; your routes remain responsible for serving numbered child sitemaps and assembling the `<sitemapindex>` with `SitemapIndexBuilder`.

## Install

```toml
[dependencies]
laravel-rust-sitemaps = { git = "https://github.com/kitze/laravel-rust-sitemaps" }
```

Register `SitemapsServiceProvider` in `src/app.rs`:

```rust
Application::configure()
    .with_providers(|providers| {
        providers.add(laravel_rust_sitemaps::SitemapsServiceProvider);
    })
```

## Configuration

| Variable | Default | Notes |
| --- | --- | --- |
| `SITEMAPS_BASE_URL` | `APP_URL` | Origin-only `http://` or `https://` URL (no path, query, fragment, or userinfo). |
| `SITEMAPS_CACHE_TTL_SECS` | `3600` | Default cache max-age / `laravel::cache` TTL in seconds for sitemap responses. |
| `SITEMAPS_INDEXNOW_KEY` | — | IndexNow verification key (8–128 ASCII alphanumeric or `-` chars). Redacted in `Debug`. |
| `SITEMAPS_INDEXNOW_ENDPOINT` | `https://api.indexnow.org/indexnow` | IndexNow submission endpoint (`https://` required by default). |
| `SITEMAPS_ALLOW_INSECURE_ENDPOINT` | `false` | Set `true` only if testing against a plaintext `http://` IndexNow endpoint. |
| `SITEMAPS_ALLOWED_IMAGE_HOSTS` | `""` | Comma-separated external CDN hostnames allowed in `<image:loc>` (e.g. `cdn.example.com`). |

## Usage

### Serving `/sitemap.xml`, `/robots.txt`, and `/{key}.txt`

```rust
use laravel::config::Section;
use laravel::container::Inject;
use laravel::http::{Request, Response};
use laravel::routing::Params;
use laravel_rust_sitemaps::{
    ChangeFreq, IndexNowClient, SitemapBuilder, SitemapConfig, SitemapImage, SitemapUrl,
    cached_xml_response, try_robots_txt_response,
};

pub async fn sitemap(
    config: Section<SitemapConfig>,
    request: Request,
) -> laravel::Result<Response> {
    let ttl = config.cache_ttl_secs;
    Ok(cached_xml_response("main", &request, ttl, || async move {
        let mut builder = SitemapBuilder::from_config(&config)?;
        builder
            .allow_image_host("cdn.example.com")
            .add(
                SitemapUrl::new("/")
                    .lastmod("2026-12-03")
                    .changefreq(ChangeFreq::Daily)
                    .priority(1.0),
            )?
            .add(
                SitemapUrl::new("/blog/hello-world")
                    .lastmod("2026-12-03T12:00:00Z")
                    .priority(0.8)
                    .image(SitemapImage::new("https://cdn.example.com/images/hello.png")),
            )?;
        builder.build()
    })
    .await?)
}

pub async fn robots(config: Section<SitemapConfig>) -> laravel::Result<Response> {
    Ok(try_robots_txt_response(
        &["/"],
        &["/admin"],
        Some("https://example.com/sitemap.xml"),
        config.cache_ttl_secs,
    )?)
}

pub async fn indexnow_key_file(
    indexnow: Inject<IndexNowClient>,
    params: Params<String>,
) -> laravel::Result<Response> {
    let requested = params.trim_end_matches(".txt");
    Ok(indexnow.key_file_response(requested)?)
}
```

### Submitting URLs via IndexNow

```rust
use laravel::container::Inject;
use laravel_rust_sitemaps::IndexNowClient;

pub async fn notify_search_engines(indexnow: Inject<IndexNowClient>) -> laravel::Result<()> {
    indexnow
        .submit_urls(&["https://example.com/blog/hello-world"])
        .await?;
    Ok(())
}
```

## License

MIT — see [LICENSE](LICENSE).
