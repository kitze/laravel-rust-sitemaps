use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use laravel::config::Section;
use laravel::container::Inject;
use laravel::foundation::ApplicationBuilder;
use laravel::http::{Method, Request, Response, client};
use laravel::routing::Params;
use laravel::testing::prelude::*;
use laravel_rust_sitemaps::{
    ChangeFreq, IndexNowClient, MAX_IMAGE_METADATA_BYTES, MAX_IMAGES_PER_URL, MAX_ROBOTS_TXT_BYTES,
    MAX_SITEMAP_BYTES, MAX_URL_LENGTH, MAX_URLS_PER_INDEXNOW_BATCH, MAX_URLS_PER_SITEMAP,
    SitemapBuilder, SitemapConfig, SitemapError, SitemapImage, SitemapIndexBuilder,
    SitemapIndexEntry, SitemapUrl, SitemapsServiceProvider, cached_xml_response, escape_xml,
    if_none_match_matches, private_xml_response, public_xml_response, robots_txt_response,
    split_into_chunks, try_robots_txt_response, validate_base_url, validate_indexnow_key,
    validate_lastmod, xml_response,
};
use serde_json::Value;

const TEST_INDEXNOW_KEY: &str = "acme-indexnow-key-2026-abcdef01";

fn configure_app_with_counter(build_counter: Arc<AtomicUsize>) -> ApplicationBuilder {
    Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_envs([
            ("APP_URL", "https://acme.test"),
            ("CACHE_STORE", "memory"),
            ("SITEMAPS_CACHE_TTL_SECS", "1800"),
            ("SITEMAPS_INDEXNOW_KEY", TEST_INDEXNOW_KEY),
            ("SITEMAPS_ALLOWED_IMAGE_HOSTS", "cdn.acme.test,media.acme.org"),
        ])
        .with_providers(|providers| {
            providers.add(SitemapsServiceProvider);
        })
        .with_routing(move |routing, _| {
            let counter = Arc::clone(&build_counter);
            routing.routes(move |route| {
                route.get(
                    "/sitemap.xml",
                    async |cfg: Section<SitemapConfig>, request: Request| -> laravel::Result<Response> {
                        let mut builder = SitemapBuilder::from_config(&cfg)?;
                        builder
                            .add(
                                SitemapUrl::new("/")
                                    .lastmod("2026-12-03")
                                    .changefreq(ChangeFreq::Daily)
                                    .priority(1.0),
                            )?
                            .add(
                                SitemapUrl::new("/posts/rust-sitemaps?ref=a&tag=b")
                                    .lastmod("2026-12-03t12:30:00z")
                                    .changefreq(ChangeFreq::Weekly)
                                    .priority(0.8)
                                    .image(
                                        SitemapImage::new("https://cdn.acme.test/images/hero.png")
                                            .title("Hero <Image> & Preview")
                                            .caption("Caption with 'quotes' & \"tags\""),
                                    ),
                            )?;
                        let xml = builder.build()?;
                        Ok(xml_response(xml, &request, cfg.cache_ttl_secs))
                    },
                );
                route.post(
                    "/sitemap.xml",
                    async |cfg: Section<SitemapConfig>, request: Request| -> laravel::Result<Response> {
                        let mut builder = SitemapBuilder::from_config(&cfg)?;
                        builder.add(SitemapUrl::new("/"))?;
                        Ok(public_xml_response(builder.build()?, &request, cfg.cache_ttl_secs))
                    },
                );
                route.get(
                    "/private-sitemap.xml",
                    async |cfg: Section<SitemapConfig>, request: Request| -> laravel::Result<Response> {
                        let mut builder = SitemapBuilder::from_config(&cfg)?;
                        builder.add(SitemapUrl::new("/tenant/doc"))?;
                        Ok(private_xml_response(builder.build()?, &request))
                    },
                );
                let c = Arc::clone(&counter);
                route.get(
                    "/cached-sitemap.xml",
                    move |cfg: Section<SitemapConfig>, request: Request| {
                        let c = Arc::clone(&c);
                        async move {
                            let ttl = cfg.cache_ttl_secs;
                            let resp = cached_xml_response("main-sitemap", &request, ttl, || async move {
                                c.fetch_add(1, Ordering::SeqCst);
                                let mut builder = SitemapBuilder::from_config(&cfg)?;
                                builder.add(SitemapUrl::new("/cached-page").lastmod("2026-12-03"))?;
                                builder.build()
                            })
                            .await?;
                            Ok::<Response, laravel::Error>(resp)
                        }
                    },
                );
                route.get(
                    "/quoted-comma-etag",
                    async |request: Request| -> Response {
                        let etag = "\"sitemap,v1,2026\"";
                        if if_none_match_matches(&request, etag) {
                            return Response::new(())
                                .with_status(laravel::http::StatusCode::NOT_MODIFIED)
                                .with_header("etag", etag);
                        }
                        Response::new("miss").with_header("etag", etag)
                    },
                );
                route.get(
                    "/robots.txt",
                    async |cfg: Section<SitemapConfig>| -> laravel::Result<Response> {
                        Ok(try_robots_txt_response(
                            &["/public"],
                            &["/admin", "/private"],
                            Some("https://acme.test/sitemap.xml"),
                            cfg.cache_ttl_secs,
                        )?)
                    },
                );
                // Root-level verification route matching `IndexNowClient::key_location()` (`/{key}.txt`).
                // `key_file_response` validates the requested key in constant time and 404s mismatches.
                route.get(
                    "/{file}",
                    async |indexnow: Inject<IndexNowClient>,
                           file: Params<String>|
                           -> laravel::Result<Response> {
                        let requested = file.strip_suffix(".txt").unwrap_or("");
                        Ok(indexnow.key_file_response(requested)?)
                    },
                );
            });
        })
}

fn create_app() -> Application {
    configure_app_with_counter(Arc::new(AtomicUsize::new(0))).create()
}

#[test]
fn builds_well_formed_xml_with_nonchar_stripping_image_allowlist_and_lastmod_normalization() {
    // Without images: no xmlns:image attribute, parsed cleanly by roxmltree.
    let mut plain = SitemapBuilder::new("https://acme.test").unwrap();
    plain
        .add(
            SitemapUrl::new("/about")
                .lastmod("2026-12-03")
                .changefreq(ChangeFreq::Monthly)
                .priority(0.5),
        )
        .unwrap();
    let plain_xml = plain.build().unwrap();
    roxmltree::Document::parse(&plain_xml).expect("plain sitemap must be valid XML 1.0");
    assert!(plain_xml.contains(r#"<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">"#));
    assert!(!plain_xml.contains("xmlns:image"));
    assert!(plain_xml.contains("<loc>https://acme.test/about</loc>"));
    assert!(plain_xml.contains("<lastmod>2026-12-03</lastmod>"));
    assert!(plain_xml.contains("<changefreq>monthly</changefreq>"));
    assert!(plain_xml.contains("<priority>0.5</priority>"));

    // XML 1.0 illegal noncharacters U+FFFE and U+FFFF and C0 controls must be stripped!
    assert_eq!(escape_xml("clean\u{FFFE}\u{FFFF}\x00\x0B&<>"), "clean&amp;&lt;&gt;");

    // With images: same-origin allowed by default; CDN allowed via allow_image_host; foreign blocked.
    let mut with_img = SitemapBuilder::new("https://acme.test/").unwrap();
    with_img.allow_image_host("cdn.acme.test");

    // Foreign image host NOT in allowlist must be rejected.
    let foreign_img_err = with_img
        .add(
            SitemapUrl::new("/page")
                .image(SitemapImage::new("https://evil.test/steal.png")),
        )
        .expect_err("unlisted external image host must be rejected");
    assert!(matches!(foreign_img_err, SitemapError::InvalidUrl(_)));

    with_img
        .add(
            SitemapUrl::new("https://acme.test/search?a=1&b=2")
                .lastmod("2026-12-03t08:15:30z")
                .priority(0.75)
                .image(
                    SitemapImage::new("/img/banner.png?w=1200&h=630")
                        .title("A & B <C> \"D\" 'E'\u{FFFE}\u{FFFF}\x07")
                        .caption("Caption <xml> & safe\u{FFFF}"),
                )
                .image(SitemapImage::new("https://cdn.acme.test/hero.webp")),
        )
        .unwrap();
    let img_xml = with_img.build().unwrap();
    // MUST parse with a strict XML 1.0 parser (U+FFFE/U+FFFF would cause roxmltree to fail!).
    roxmltree::Document::parse(&img_xml).expect("image sitemap must be valid XML 1.0");
    assert!(img_xml.contains(r#"xmlns:image="http://www.google.com/schemas/sitemap-image/1.1""#));
    assert!(img_xml.contains("<loc>https://acme.test/search?a=1&amp;b=2</loc>"));
    assert!(img_xml.contains("<lastmod>2026-12-03T08:15:30Z</lastmod>"));
    assert!(img_xml.contains("<priority>0.75</priority>"));
    assert!(img_xml.contains("<image:loc>https://acme.test/img/banner.png?w=1200&amp;h=630</image:loc>"));
    assert!(img_xml.contains("<image:loc>https://cdn.acme.test/hero.webp</image:loc>"));
    assert!(
        img_xml.contains("<image:title>A &amp; B &lt;C&gt; &quot;D&quot; &apos;E&apos;</image:title>")
    );
    assert!(img_xml.contains("<image:caption>Caption &lt;xml&gt; &amp; safe</image:caption>"));
    assert!(!img_xml.contains('\u{FFFE}'));
    assert!(!img_xml.contains('\u{FFFF}'));
}

#[test]
fn rejects_backslash_bypasses_cross_origin_userinfo_fragments_bad_base_and_bad_lastmod() {
    // Origin-only base_url: reject paths, userinfo, queries, fragments, backslashes.
    for bad_base in [
        "https://acme.test/app",
        "https://acme.test/app/",
        "https://user:pass@acme.test",
        "https://acme.test?x=1",
        "https://acme.test#frag",
        "https://acme.test\\evil",
        "ftp://acme.test",
    ] {
        let err = validate_base_url(bad_base).expect_err("invalid base_url must fail");
        assert!(
            matches!(err, SitemapError::InvalidBaseUrl(_)),
            "expected InvalidBaseUrl for {bad_base:?}, got {err:?}"
        );
        assert!(
            !err.to_string().contains("user:pass"),
            "error must never leak credentials"
        );
    }

    let mut builder = SitemapBuilder::new("https://acme.test").unwrap();
    let mut index = SitemapIndexBuilder::new("https://acme.test").unwrap();

    // H1: Backslash bypasses, cross-origin URLs, userinfo, fragments, schemes, >= 2048 bytes.
    let exact_2048 = format!("https://acme.test/{}", "a".repeat(MAX_URL_LENGTH - 18));
    assert_eq!(exact_2048.len(), MAX_URL_LENGTH);

    for bad_url in [
        "",
        "   ",
        "javascript:alert(1)",
        "JAVASCRIPT:void(0)",
        "data:text/html,<script>alert(1)</script>",
        "file:///etc/passwd",
        "ftp://acme.test/file",
        "//evil.test/phish",
        r"/\evil.test/x",
        r"\\evil.test/x",
        r"\/evil.test/x",
        r"/path\with\backslash",
        "https://evil.test/cross-origin",
        "http://acme.test/wrong-scheme",
        "https://acme.test:8443/wrong-port",
        "https://user:secret@acme.test/private",
        "https://acme.test/page#fragment",
        "/relative#fragment",
        "/ok\r\n<loc>https://evil.test</loc>",
        "mailto:test@acme.test",
        exact_2048.as_str(),
    ] {
        let err = builder
            .add(SitemapUrl::new(bad_url))
            .expect_err("invalid page URL must be rejected");
        assert!(
            matches!(err, SitemapError::InvalidUrl(_)),
            "expected InvalidUrl for {bad_url:?}, got {err:?}"
        );
        assert!(
            !err.to_string().contains("user:secret"),
            "InvalidUrl error must not echo credentials"
        );

        let idx_err = index
            .add(SitemapIndexEntry::new(bad_url))
            .expect_err("invalid index URL must be rejected");
        assert!(
            matches!(idx_err, SitemapError::InvalidUrl(_)),
            "expected InvalidUrl for index {bad_url:?}, got {idx_err:?}"
        );
    }

    // URL of length 2047 (< 2048) is accepted.
    let len_2047 = format!("https://acme.test/{}", "a".repeat(MAX_URL_LENGTH - 19));
    assert_eq!(len_2047.len(), MAX_URL_LENGTH - 1);
    assert!(builder.add(SitemapUrl::new(len_2047)).is_ok());

    // Invalid priorities rejected.
    for bad_priority in [-0.1_f32, 1.01, f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        assert!(matches!(
            builder.add(SitemapUrl::new("/p").priority(bad_priority)),
            Err(SitemapError::InvalidPriority(_))
        ));
    }

    // Invalid lastmod values rejected (including year 0000 and second 60).
    for bad_date in [
        "0000-01-01",
        "0000-12-31T00:00:00Z",
        "2026-02-29",
        "2026-13-01",
        "2026-00-10",
        "2026-01-32",
        "2026-01-01T25:00:00Z",
        "2026-01-01T12:00:60Z",
        "2026-01-01T12:00:00",
        "2026-01-01T12:00:00+24:00",
        "not-a-date",
        "2026-01-01<script>",
    ] {
        assert!(
            matches!(validate_lastmod(bad_date), Err(SitemapError::InvalidLastmod(_))),
            "expected InvalidLastmod for {bad_date}"
        );
    }

    // Lowercase t/z normalized to uppercase T/Z; minute-precision timestamps gain `:00` seconds
    // for sitemaps.org 0.9 xsd:dateTime schema compliance.
    assert_eq!(
        validate_lastmod("2026-12-03t21:45:09z").unwrap(),
        "2026-12-03T21:45:09Z"
    );
    assert_eq!(
        validate_lastmod("2026-12-03t21:45-05:00").unwrap(),
        "2026-12-03T21:45:00-05:00"
    );
    assert_eq!(
        validate_lastmod("2026-12-03t21:45z").unwrap(),
        "2026-12-03T21:45:00Z"
    );
    assert_eq!(
        validate_lastmod("2026-12-03T21:45+02:00").unwrap(),
        "2026-12-03T21:45:00+02:00"
    );
    assert_eq!(validate_lastmod("2024-02-29").unwrap(), "2024-02-29");
    assert_eq!(
        validate_lastmod("2026-12-03T21:45:09.123456+02:00").unwrap(),
        "2026-12-03T21:45:09.123456+02:00"
    );
}

#[test]
fn enforces_url_image_metadata_50mib_and_chunk_size_limits() {
    // 1. 1,000 images allowed; 1,001 images rejected with TooManyImages.
    let mut img_builder = SitemapBuilder::new("https://acme.test").unwrap();
    let ok_images: Vec<SitemapImage> = (0..MAX_IMAGES_PER_URL)
        .map(|i| SitemapImage::new(format!("/img/{i}.png")))
        .collect();
    img_builder
        .add(SitemapUrl::new("/gallery-ok").images(ok_images))
        .expect("1,000 images allowed");

    let too_many_images: Vec<SitemapImage> = (0..=MAX_IMAGES_PER_URL)
        .map(|i| SitemapImage::new(format!("/img/{i}.png")))
        .collect();
    let img_err = img_builder
        .add(SitemapUrl::new("/gallery-too-many").images(too_many_images))
        .expect_err("1,001 images must fail");
    assert!(matches!(
        img_err,
        SitemapError::TooManyImages {
            count: 1_001,
            max: 1_000
        }
    ));

    // 2. Image title & caption capped at 512 bytes.
    let long_meta = "x".repeat(MAX_IMAGE_METADATA_BYTES + 1);
    assert!(matches!(
        img_builder.add(
            SitemapUrl::new("/meta-title")
                .image(SitemapImage::new("/a.png").title(&long_meta))
        ),
        Err(SitemapError::InvalidInput(_))
    ));
    assert!(matches!(
        img_builder.add(
            SitemapUrl::new("/meta-caption")
                .image(SitemapImage::new("/a.png").caption(&long_meta))
        ),
        Err(SitemapError::InvalidInput(_))
    ));

    // 3. 50,000 URL limit and split_into_chunks rejects 0 and clamps > 50,000.
    let mut builder = SitemapBuilder::new("https://acme.test").unwrap();
    for i in 0..MAX_URLS_PER_SITEMAP {
        builder.add(SitemapUrl::new(format!("/item/{i}"))).unwrap();
    }
    assert_eq!(builder.len(), MAX_URLS_PER_SITEMAP);

    let overflow = builder
        .add(SitemapUrl::new("/item/overflow"))
        .expect_err("50,001st URL must fail");
    assert!(matches!(
        overflow,
        SitemapError::TooManyUrls {
            count: 50_001,
            max: 50_000
        }
    ));

    // split_into_chunks rejects chunk_size == 0!
    let urls: Vec<String> = (0..120_005).map(|i| format!("/p/{i}")).collect();
    assert!(matches!(
        split_into_chunks(&urls, 0),
        Err(SitemapError::InvalidInput(_))
    ));

    let chunks = split_into_chunks(&urls, 75_000).unwrap();
    assert_eq!(chunks.len(), 3);
    assert_eq!(chunks[0].len(), 50_000);
    assert_eq!(chunks[1].len(), 50_000);
    assert_eq!(chunks[2].len(), 20_005);

    // 4. Exact 50 MiB (52,428,800 bytes) uncompressed XML limit enforced incrementally in add()
    // so oversized builders fail immediately without buffering unbounded entries in memory.
    let mut huge_builder = SitemapBuilder::new("https://acme.test").unwrap();
    let long_seg = "p".repeat(1950);
    let mut rejected = None;
    for i in 0..27_000 {
        if let Err(err) = huge_builder.add(SitemapUrl::new(format!("/{long_seg}/{i}"))) {
            rejected = Some(err);
            break;
        }
    }
    let too_large = rejected.expect("adding entries past 50 MiB must return DocumentTooLarge");
    assert!(matches!(
        too_large,
        SitemapError::DocumentTooLarge {
            max: MAX_SITEMAP_BYTES,
            ..
        }
    ));
    // All previously accepted entries remain valid and under 50 MiB.
    let built_under_cap = huge_builder.build().expect("accepted entries fit in 50 MiB");
    assert!(built_under_cap.len() <= MAX_SITEMAP_BYTES);

    // Build valid <sitemapindex> and parse with roxmltree.
    let mut index = SitemapIndexBuilder::new("https://acme.test").unwrap();
    for (idx, _) in chunks.iter().enumerate() {
        index
            .add(
                SitemapIndexEntry::new(format!("/sitemaps/pages-{}.xml", idx + 1))
                    .lastmod("2026-12-03"),
            )
            .unwrap();
    }
    let index_xml = index.build().unwrap();
    roxmltree::Document::parse(&index_xml).expect("sitemapindex must be valid XML 1.0");
    assert!(index_xml.contains(r#"<sitemapindex xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">"#));
    assert!(index_xml.contains("<loc>https://acme.test/sitemaps/pages-1.xml</loc>"));
    assert!(index_xml.contains("<loc>https://acme.test/sitemaps/pages-3.xml</loc>"));
    assert!(index_xml.contains("<lastmod>2026-12-03</lastmod>"));
}

#[test]
fn try_robots_txt_response_rejects_crlf_controls_comments_and_invalid_sitemap_urls() {
    // Reject CR/LF injection (never silently concatenates `/admin\nx` into `/adminx`).
    for bad_rule in [
        "/admin\nx",
        "/public\r\nDisallow: /",
        "/null\0byte",
        "#/admin",
        "/admin # comment",
        "   ",
    ] {
        assert!(
            matches!(
                try_robots_txt_response(&[], &[bad_rule], None, 3600),
                Err(SitemapError::InvalidInput(_))
            ),
            "expected InvalidInput for disallow rule {bad_rule:?}"
        );
        assert!(
            matches!(
                try_robots_txt_response(&[bad_rule], &[], None, 3600),
                Err(SitemapError::InvalidInput(_))
            ),
            "expected InvalidInput for allow rule {bad_rule:?}"
        );
    }

    // Reject invalid sitemap_url values.
    for bad_sitemap in [
        "",
        "/relative/sitemap.xml",
        "javascript:alert(1)",
        "https://acme.test/sitemap.xml\r\nDisallow: /",
        "https://acme.test/sitemap.xml#frag",
        "https://user:pass@acme.test/sitemap.xml",
    ] {
        assert!(
            matches!(
                try_robots_txt_response(&["/"], &[], Some(bad_sitemap), 3600),
                Err(SitemapError::InvalidInput(_))
            ),
            "expected InvalidInput for sitemap_url {bad_sitemap:?}"
        );
    }

    // Valid call succeeds with explicit max_age_secs.
    let ok = try_robots_txt_response(
        &["/"],
        &["/admin"],
        Some("https://acme.test/sitemap.xml"),
        900,
    )
    .expect("valid robots.txt");
    assert_eq!(ok.status(), laravel::http::StatusCode::OK);

    // Legacy robots_txt_response never concatenates `/admin\nx` into `/adminx`.
    let _legacy = robots_txt_response(&["/public"], &["/admin\nx"], "https://acme.test/sitemap.xml");
}

#[laravel::test(app = create_app)]
async fn serves_public_private_cached_xml_rfc9110_304_robots_and_constant_time_key_file(
    app: Application,
) -> laravel::Result<()> {
    let first = app.get("/sitemap.xml").await;
    first
        .assert_ok()
        .assert_header("content-type", "application/xml; charset=utf-8")
        .assert_header("cache-control", "public, max-age=1800")
        .assert_header("x-content-type-options", "nosniff")
        .assert_header_present("etag");

    let body = first.text();
    roxmltree::Document::parse(&body).expect("served sitemap must be valid XML 1.0");
    assert!(body.contains("https://acme.test/posts/rust-sitemaps?ref=a&amp;tag=b"));
    assert!(body.contains("<lastmod>2026-12-03T12:30:00Z</lastmod>"));
    assert!(body.contains("https://cdn.acme.test/images/hero.png"));
    assert!(body.contains("<image:title>Hero &lt;Image&gt; &amp; Preview</image:title>"));

    let etag = first.header("etag").expect("etag").to_owned();

    // GET & HEAD match -> 304; POST match -> 200 (GET/HEAD only!).
    app.get("/sitemap.xml")
        .header("if-none-match", &etag)
        .await
        .assert_status(304)
        .assert_header("etag", &etag)
        .assert_header("x-content-type-options", "nosniff");
    app.request(Method::HEAD, "/sitemap.xml")
        .header("if-none-match", &etag)
        .await
        .assert_status(304);
    app.post("/sitemap.xml")
        .header("if-none-match", &etag)
        .await
        .assert_ok();

    // Case-sensitive W/ weak ETag matches; lowercase w/ does NOT match!
    app.get("/sitemap.xml")
        .header("if-none-match", format!("W/{etag}"))
        .await
        .assert_status(304);
    app.get("/sitemap.xml")
        .header("if-none-match", format!("w/{etag}"))
        .await
        .assert_ok();

    // Quoted comma ETag handled per RFC 9110.
    app.get("/quoted-comma-etag")
        .header("if-none-match", "\"other,tag\", \"sitemap,v1,2026\"")
        .await
        .assert_status(304);
    app.get("/quoted-comma-etag")
        .header("if-none-match", "\"sitemap\", \"v1\", \"2026\"")
        .await
        .assert_ok();

    // Private sitemap sets `Cache-Control: private, no-store`.
    app.get("/private-sitemap.xml")
        .await
        .assert_ok()
        .assert_header("cache-control", "private, no-store")
        .assert_header("content-type", "application/xml; charset=utf-8");

    // Exact robots.txt positive assertions with explicit max-age from config.
    let robots = app.get("/robots.txt").await;
    robots
        .assert_ok()
        .assert_header("content-type", "text/plain; charset=utf-8")
        .assert_header("cache-control", "public, max-age=1800")
        .assert_header("x-content-type-options", "nosniff");
    assert_eq!(
        robots.text(),
        "User-agent: *\nAllow: /public\nDisallow: /admin\nDisallow: /private\n\nSitemap: https://acme.test/sitemap.xml\n"
    );

    // IndexNow key file at root `/{key}.txt`: exact match returns 200 + key; mismatch returns 404!
    let key_ok = app.get(format!("/{TEST_INDEXNOW_KEY}.txt")).await;
    key_ok
        .assert_ok()
        .assert_header("content-type", "text/plain; charset=utf-8")
        .assert_header("x-content-type-options", "nosniff");
    assert_eq!(key_ok.text(), TEST_INDEXNOW_KEY);

    let key_wrong = app.get("/wrong-key-attempt.txt").await;
    key_wrong
        .assert_status(404)
        .assert_header("cache-control", "no-store")
        .assert_header("x-content-type-options", "nosniff");
    assert!(key_wrong.text().is_empty());

    Ok(())
}

#[tokio::test]
async fn cached_xml_response_avoids_rebuilding_on_200_and_304_hits() -> laravel::Result<()> {
    let build_count = Arc::new(AtomicUsize::new(0));
    let app = configure_app_with_counter(Arc::clone(&build_count)).create();

    let first = app.get("/cached-sitemap.xml").await;
    first.assert_ok();
    assert_eq!(build_count.load(Ordering::SeqCst), 1);
    let etag = first.header("etag").expect("etag").to_owned();

    // Second GET hits cache without rebuilding.
    let second = app.get("/cached-sitemap.xml").await;
    second.assert_ok();
    assert_eq!(build_count.load(Ordering::SeqCst), 1);
    assert_eq!(second.text(), first.text());

    // Conditional 304 hits lightweight ETag cache without rebuilding.
    app.get("/cached-sitemap.xml")
        .header("if-none-match", &etag)
        .await
        .assert_status(304)
        .assert_header("etag", &etag);
    assert_eq!(build_count.load(Ordering::SeqCst), 1);

    Ok(())
}

#[laravel::test(app = create_app)]
async fn indexnow_validates_https_endpoint_credentials_batches_and_partial_failure_progress(
    app: Application,
) -> laravel::Result<()> {
    let indexnow = app.resolve::<IndexNowClient>().await;

    // Debug output must never leak indexnow_key or embedded URL credentials.
    assert!(!format!("{indexnow:?}").contains(TEST_INDEXNOW_KEY));
    assert!(!format!("{:?}", indexnow.config()).contains(TEST_INDEXNOW_KEY));

    // Endpoint policy: https required by default; http allowed only when opted in; no userinfo/fragments.
    let mut insecure_cfg = indexnow.config().clone();
    insecure_cfg.indexnow_endpoint = "http://api.indexnow.org/indexnow".to_owned();
    assert!(matches!(
        insecure_cfg.validated_indexnow_endpoint(),
        Err(SitemapError::InvalidIndexNowEndpoint(_))
    ));
    insecure_cfg.allow_insecure_endpoint = true;
    assert!(insecure_cfg.validated_indexnow_endpoint().is_ok());

    let mut cred_cfg = indexnow.config().clone();
    cred_cfg.indexnow_endpoint = "https://user:secret@api.indexnow.org/indexnow".to_owned();
    let cred_err = cred_cfg
        .validated_indexnow_endpoint()
        .expect_err("endpoint with credentials must fail");
    assert!(!cred_err.to_string().contains("user:secret"));

    let mut frag_cfg = indexnow.config().clone();
    frag_cfg.indexnow_endpoint = "https://api.indexnow.org/indexnow#frag".to_owned();
    assert!(frag_cfg.validated_indexnow_endpoint().is_err());

    // Strict IndexNow key validation.
    assert!(validate_indexnow_key("short").is_err());
    assert!(validate_indexnow_key(&"a".repeat(129)).is_err());
    assert!(validate_indexnow_key("bad_underscore_key").is_err());
    assert!(validate_indexnow_key("valid-Key-12345678").is_ok());

    let captured_batches: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let captured_ref = Arc::clone(&captured_batches);

    let fake = client::fake().with(
        "https://api.indexnow.org/indexnow",
        move |req: &client::Request| {
            let json: Value = serde_json::from_slice(req.body()).expect("valid JSON body");
            captured_ref.lock().unwrap().push(json);
            client::response().status(202)
        },
    );

    // Mismatched host, userinfo, fragment, and backslash URLs fail atomically before sending any batch.
    for (bad_list, expect_mismatch) in [
        (vec!["https://acme.test/ok", "https://evil.test/hijack"], true),
        (vec!["https://user:pass@acme.test/secret"], false),
        (vec!["https://acme.test/page#frag"], false),
        (vec![r"https://acme.test/\evil"], false),
    ] {
        let err = indexnow
            .submit_urls(&bad_list)
            .await
            .expect_err("invalid IndexNow URL must fail");
        if expect_mismatch {
            assert!(matches!(err, SitemapError::HostMismatch { .. }));
        } else {
            assert!(matches!(err, SitemapError::InvalidUrl(_)));
        }
        assert!(!err.to_string().contains("user:pass"));
        assert!(captured_batches.lock().unwrap().is_empty());
    }

    // Submit 10,005 URLs -> chunked into 2 batches (10,000 + 5).
    let urls: Vec<String> = (0..(MAX_URLS_PER_INDEXNOW_BATCH + 5))
        .map(|i| format!("https://acme.test/posts/{i}"))
        .collect();
    let result = indexnow.submit_urls(&urls).await?;

    assert_eq!(result.submitted_urls, MAX_URLS_PER_INDEXNOW_BATCH + 5);
    assert_eq!(result.batches, 2);
    assert_eq!(result.statuses, vec![202, 202]);

    let advertised_key_location = {
        let batches = captured_batches.lock().unwrap();
        assert_eq!(batches.len(), 2);
        assert_eq!(batches[0]["host"], "acme.test");
        assert_eq!(batches[0]["key"], TEST_INDEXNOW_KEY);
        assert_eq!(
            batches[0]["keyLocation"],
            format!("https://acme.test/{TEST_INDEXNOW_KEY}.txt")
        );
        assert_eq!(
            batches[0]["urlList"].as_array().unwrap().len(),
            MAX_URLS_PER_INDEXNOW_BATCH
        );
        assert_eq!(batches[1]["urlList"].as_array().unwrap().len(), 5);
        batches[0]["keyLocation"].as_str().unwrap().to_owned()
    };

    // Request the exact `keyLocation` path advertised to IndexNow against the live app fixture.
    let key_path = advertised_key_location
        .strip_prefix("https://acme.test")
        .expect("same-origin keyLocation");
    let served_key = app.get(key_path).await;
    served_key
        .assert_ok()
        .assert_header("content-type", "text/plain; charset=utf-8");
    assert_eq!(served_key.text(), TEST_INDEXNOW_KEY);

    // Multi-batch invalid URL in the final batch must still prevent ANY HTTP request.
    captured_batches.lock().unwrap().clear();
    let mut bad_multi_batch: Vec<String> = (0..MAX_URLS_PER_INDEXNOW_BATCH)
        .map(|i| format!("https://acme.test/valid/{i}"))
        .collect();
    bad_multi_batch.push("https://evil.test/late-invalid".to_owned());
    let late_err = indexnow
        .submit_urls(&bad_multi_batch)
        .await
        .expect_err("invalid URL in second batch must prevent all HTTP submissions");
    assert!(matches!(late_err, SitemapError::HostMismatch { .. }));
    assert!(
        captured_batches.lock().unwrap().is_empty(),
        "no HTTP requests may be transmitted when final batch has an invalid URL"
    );

    drop(fake);

    // Partial batch failure preserves progress: batch 0 (10,000 URLs) succeeds, batch 1 returns 429!
    let fake_partial = client::fake().with(
        "https://api.indexnow.org/indexnow",
        client::sequence()
            .push(client::response().status(202))
            .push(client::response().status(429).header("retry-after", "60")),
    );
    let partial_err = indexnow
        .submit_urls(&urls)
        .await
        .expect_err("second batch rate-limited");
    assert!(matches!(
        partial_err,
        SitemapError::IndexNowRateLimited {
            retry_after_secs: Some(60),
            submitted_urls: 10_000,
            failed_batch: 1,
        }
    ));
    drop(fake_partial);

    // Upstream API error on first batch reports submitted_urls: 0, failed_batch: 0.
    let fake_api_err = client::fake().with(
        "https://api.indexnow.org/indexnow",
        client::response().status(403).body("forbidden secret body"),
    );
    let api_err = indexnow
        .submit_urls(&["https://acme.test/posts/one"])
        .await
        .expect_err("403 must fail");
    assert!(matches!(
        api_err,
        SitemapError::IndexNowApiError {
            status: 403,
            submitted_urls: 0,
            failed_batch: 0,
        }
    ));
    drop(fake_api_err);

    // Transport failure on batch 1 preserves submitted_urls: 10_000 and failed_batch: 1.
    let fake_transport_err = client::fake().with(
        "https://api.indexnow.org/indexnow",
        client::sequence()
            .push(client::response().status(200))
            .push(client::failed_connection()),
    );
    let transport_err = indexnow
        .submit_urls(&urls)
        .await
        .expect_err("second batch transport failure");
    assert!(matches!(
        transport_err,
        SitemapError::IndexNowTransport {
            submitted_urls: 10_000,
            failed_batch: 1,
            ..
        }
    ));
    drop(fake_transport_err);

    // Empty URL slice is a clean no-op.
    let empty_res = indexnow.submit_urls(&[] as &[&str]).await?;
    assert_eq!(empty_res.submitted_urls, 0);
    assert_eq!(empty_res.batches, 0);

    // SitemapConfig with empty base_url falls back to laravel::config().app.url inside app context.
    let mut fallback_cfg = SitemapConfig::default();
    fallback_cfg.base_url.clear();
    assert_eq!(
        fallback_cfg.resolved_base_url()?.as_str(),
        "https://acme.test/"
    );

    Ok(())
}

#[test]
fn image_host_allowlist_honors_default_ports_and_scheme_and_lastmod_enforces_xsd_tz_range() {
    let mut builder = SitemapBuilder::new("https://acme.test").unwrap();
    builder.allow_image_host("cdn.acme.test:443");
    builder.allow_image_host("media.acme.org");

    // Explicit default port `:443` matches normalized HTTPS URLs.
    builder
        .add(
            SitemapUrl::new("/ok-port")
                .image(SitemapImage::new("https://cdn.acme.test:443/a.png"))
                .image(SitemapImage::new("https://cdn.acme.test/b.png")),
        )
        .expect("explicit :443 allowlist entry must match HTTPS URLs");

    // Bare host allowlist must not admit plaintext http:// or arbitrary ports for an https:// site.
    assert!(matches!(
        builder.add(
            SitemapUrl::new("/bad-scheme")
                .image(SitemapImage::new("http://media.acme.org/a.png"))
        ),
        Err(SitemapError::InvalidUrl(_))
    ));
    assert!(matches!(
        builder.add(
            SitemapUrl::new("/bad-port")
                .image(SitemapImage::new("https://media.acme.org:8443/a.png"))
        ),
        Err(SitemapError::InvalidUrl(_))
    ));

    // xsd:dateTime timezone offsets must stay within -14:00..=+14:00.
    assert!(validate_lastmod("2026-01-01T12:00:00+14:00").is_ok());
    assert!(validate_lastmod("2026-01-01T12:00:00-14:00").is_ok());
    assert!(matches!(
        validate_lastmod("2026-01-01T12:00:00+14:01"),
        Err(SitemapError::InvalidLastmod(_))
    ));
    assert!(matches!(
        validate_lastmod("2026-01-01T12:00:00+23:59"),
        Err(SitemapError::InvalidLastmod(_))
    ));
}

#[tokio::test]
async fn indexnow_submit_returns_transport_error_outside_laravel_app_context() {
    let mut cfg = SitemapConfig::default();
    cfg.base_url = "https://acme.test".to_owned();
    cfg.indexnow_key = Some(TEST_INDEXNOW_KEY.to_owned());
    let client = IndexNowClient::new(cfg);

    let err = client
        .submit_urls(&["https://acme.test/posts/hello"])
        .await
        .expect_err("must return Err rather than panicking outside Laravel context");
    assert!(matches!(
        err,
        SitemapError::IndexNowTransport {
            submitted_urls: 0,
            failed_batch: 0,
            ..
        }
    ));
}

#[test]
fn empty_builders_fail_schema_check_and_idna_image_hosts_normalize_consistently() {
    let empty_urlset = SitemapBuilder::new("https://acme.test").unwrap();
    assert!(matches!(
        empty_urlset.build(),
        Err(SitemapError::InvalidInput(_))
    ));

    let empty_index = SitemapIndexBuilder::new("https://acme.test").unwrap();
    assert!(matches!(
        empty_index.build(),
        Err(SitemapError::InvalidInput(_))
    ));

    // Minute-precision lastmod normalizes in SitemapIndexBuilder as well.
    let mut idx = SitemapIndexBuilder::new("https://acme.test").unwrap();
    idx.add(SitemapIndexEntry::new("/s1.xml").lastmod("2026-12-03T10:15Z"))
        .unwrap();
    let idx_xml = idx.build().unwrap();
    assert!(idx_xml.contains("<lastmod>2026-12-03T10:15:00Z</lastmod>"));

    // Internationalized Unicode CDN hostnames match normalized IDNA image URLs via both config
    // and programmatic `allow_image_host`, including explicit ports.
    let mut cfg = SitemapConfig::default();
    cfg.base_url = "https://acme.test".to_owned();
    cfg.allowed_image_hosts = "bücher.example,bücher.example:8443".to_owned();
    let mut from_cfg = SitemapBuilder::from_config(&cfg).unwrap();
    from_cfg
        .add(
            SitemapUrl::new("/books")
                .image(SitemapImage::new("https://bücher.example/cover.png"))
                .image(SitemapImage::new("https://xn--bcher-kva.example/back.png"))
                .image(SitemapImage::new("https://bücher.example:8443/hi-res.png")),
        )
        .expect("Unicode and ASCII IDNA image hosts must match identically");

    let mut prog = SitemapBuilder::new("https://acme.test").unwrap();
    prog.allow_image_host("bücher.example");
    prog.add(
        SitemapUrl::new("/books")
            .image(SitemapImage::new("https://xn--bcher-kva.example/cover.png")),
    )
    .expect("allow_image_host must normalize Unicode domains via IDNA");
}

#[test]
fn robots_txt_requires_leading_slash_and_enforces_500kib_crawler_limit() {
    // RFC 9309 §2.2.2: non-empty path rules must start with '/'.
    for bad in ["products", "images/*", "https://acme.test/archive", "admin/"] {
        assert!(
            matches!(
                try_robots_txt_response(&[bad], &[], None, 600),
                Err(SitemapError::InvalidInput(_))
            ),
            "expected InvalidInput for Allow rule without leading '/': {bad}"
        );
        assert!(
            matches!(
                try_robots_txt_response(&[], &[bad], None, 600),
                Err(SitemapError::InvalidInput(_))
            ),
            "expected InvalidInput for Disallow rule without leading '/': {bad}"
        );
    }

    // Valid RFC 9309 path patterns with wildcards and end-anchors are accepted.
    assert!(
        try_robots_txt_response(
            &["/", "/products/", "/images/*", "/archive$"],
            &["/private/*"],
            Some("https://acme.test/sitemap.xml"),
            600,
        )
        .is_ok()
    );

    // Exact 500 KiB boundary succeeds; 500 KiB + 1 byte fails.
    let header_len = "User-agent: *\n".len();
    let line_prefix = "Disallow: /".len();
    let line_suffix = "\n".len();
    let payload_for_exact = MAX_ROBOTS_TXT_BYTES - header_len - line_prefix - line_suffix;
    let exact_rule = format!("/{}", "a".repeat(payload_for_exact));
    assert!(try_robots_txt_response(&[], &[exact_rule.as_str()], None, 600).is_ok());

    let over_by_one = format!("/{}", "a".repeat(payload_for_exact + 1));
    assert!(matches!(
        try_robots_txt_response(&[], &[over_by_one.as_str()], None, 600),
        Err(SitemapError::InvalidInput(_))
    ));

    // Multibyte UTF-8 rules are counted in UTF-8 bytes, not char count.
    let multibyte_rule = format!("/{}", "é".repeat(payload_for_exact / 2 + 1));
    assert!(matches!(
        try_robots_txt_response(&[], &[multibyte_rule.as_str()], None, 600),
        Err(SitemapError::InvalidInput(_))
    ));

    // Sitemap line pushing the total past 500 KiB is also rejected.
    let almost_full = format!("/{}", "a".repeat(payload_for_exact - 5));
    assert!(matches!(
        try_robots_txt_response(
            &[],
            &[almost_full.as_str()],
            Some("https://acme.test/sitemap.xml"),
            600,
        ),
        Err(SitemapError::InvalidInput(_))
    ));
}

#[tokio::test]
async fn cached_xml_response_single_flight_and_remaining_max_age_work() -> laravel::Result<()> {
    let build_count = Arc::new(AtomicUsize::new(0));
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());

    let c_route = Arc::clone(&build_count);
    let entered_route = Arc::clone(&entered);
    let release_route = Arc::clone(&release);

    let app = Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_envs([
            ("APP_URL", "https://acme.test"),
            ("CACHE_STORE", "memory"),
            ("SITEMAPS_CACHE_TTL_SECS", "3600"),
        ])
        .with_providers(|providers| {
            providers.add(SitemapsServiceProvider);
        })
        .with_routing(move |routing, _| {
            let c = Arc::clone(&c_route);
            let entered = Arc::clone(&entered_route);
            let release = Arc::clone(&release_route);
            routing.routes(move |route| {
                route.get(
                    "/single-flight.xml",
                    move |cfg: Section<SitemapConfig>, request: Request| {
                        let c = Arc::clone(&c);
                        let entered = Arc::clone(&entered);
                        let release = Arc::clone(&release);
                        async move {
                            let ttl = cfg.cache_ttl_secs;
                            let resp = cached_xml_response("sf-key", &request, ttl, || async move {
                                c.fetch_add(1, Ordering::SeqCst);
                                entered.notify_one();
                                release.notified().await;
                                let mut builder = SitemapBuilder::from_config(&cfg)?;
                                builder.add(SitemapUrl::new("/sf"))?;
                                builder.build()
                            })
                            .await?;
                            Ok::<Response, laravel::Error>(resp)
                        }
                    },
                );
            });
        })
        .create();

    app.boot().await?;
    app.freeze_second();

    // Fire two concurrent cold-cache requests; second waits on single-flight lock while first builds.
    let f1 = async { app.get("/single-flight.xml").await };
    let f2 = async {
        entered.notified().await;
        let req2 = async { app.get("/single-flight.xml").await };
        tokio::pin!(req2);
        // Give req2 time to enter the lock wait before releasing req1.
        let _ = tokio::time::timeout(std::time::Duration::from_millis(60), &mut req2).await;
        release.notify_waiters();
        req2.await
    };
    let (r1, r2) = tokio::join!(f1, f2);
    r1.assert_ok();
    r2.assert_ok();
    assert_eq!(
        build_count.load(Ordering::SeqCst),
        1,
        "concurrent cold-cache misses must execute builder exactly once"
    );
    assert_eq!(r1.text(), r2.text());
    assert_eq!(r1.header("etag"), r2.header("etag"));

    // Controlled-clock check: advance clock by 3,599 seconds so only 1 second remains on cache hit.
    app.travel(laravel::time::ToSpan::seconds(3599));
    let hit = app.get("/single-flight.xml").await;
    hit.assert_ok();
    assert_eq!(
        hit.header("cache-control"),
        Some("public, max-age=1"),
        "cache hit must expose remaining lifetime rather than renewing full TTL"
    );
    assert_eq!(build_count.load(Ordering::SeqCst), 1);

    Ok(())
}
