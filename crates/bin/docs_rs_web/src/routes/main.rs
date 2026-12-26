use crate::{
    Config,
    cache::{CachePolicy, SURROGATE_KEY_DOCSRS_STATIC},
    error::AxumNope,
    extractors::{Path, RequestedHost},
    handlers::{
        StorageChangeDetection, about, build_details, build_status, builds, crate_details,
        features, health, releases, rustdoc, sitemap, source,
        statics::{build_static_router, static_root_dir},
        status,
    },
    metrics::{WebMetrics, request_recorder},
    state::AppState,
};
use anyhow::Result;
use axum::{
    Extension, Router as AxumRouter,
    extract::{Request as AxumHttpRequest, State},
    handler::Handler as AxumHandler,
    http::{Method, header::ORIGIN},
    middleware::{self, Next},
    response::{IntoResponse, Redirect},
    routing::{MethodRouter, get, post},
};
use axum_extra::{
    headers::{ContentType, HeaderMapExt as _},
    routing::RouterExt,
    typed_header::TypedHeader,
};
use docs_rs_headers::Origin;
use docs_rs_types::Duration;
use std::{convert::Infallible, sync::Arc};
use tower_http::cors::{AllowOrigin, Any, CorsLayer};
use tracing::{debug, instrument};

pub(crate) const LLMS_TXT_PATH: &str = "/llms.txt";
const LLMS_TXT: &str = include_str!("../../templates/core/llms.md");

const ROBOTS_TXT_PATH: &str = "/robots.txt";
const ROBOTS_TXT_DISALLOW_ALL: &str = "User-agent: *\nDisallow: /\n";

const INTERNAL_PREFIXES: &[&str] = &["-", "about", "crate", "releases", "sitemap.xml"];

#[instrument(skip_all)]
pub(crate) fn get_static<H, T, S>(
    metrics: &Arc<WebMetrics>,
    handler: H,
) -> MethodRouter<S, Infallible>
where
    H: AxumHandler<T, S>,
    T: 'static,
    S: Clone + Send + Sync + 'static,
{
    get(handler).route_layer(middleware::from_fn_with_state(
        metrics.clone(),
        |State(metrics), request, next| async {
            request_recorder(metrics, request, next, Some("static resource")).await
        },
    ))
}

/// like `get_internal`, but optionally with a fixed route name for the metrics.
fn get_internal_named<H, T, S>(
    metrics: &Arc<WebMetrics>,
    route_name: Option<&'static str>,
    handler: H,
) -> MethodRouter<S, Infallible>
where
    H: AxumHandler<T, S>,
    T: 'static,
    S: Clone + Send + Sync + 'static,
{
    get(handler).route_layer(middleware::from_fn_with_state(
        metrics.clone(),
        move |State(metrics), request, next| async move {
            request_recorder(metrics, request, next, route_name).await
        },
    ))
}

/// sitemaps at the site root, `/sitemap-so.xml` and `/sitemap-recent-0.xml`.
///
/// One static route each, because the router doesn't support suffixes after parameters.
fn root_sitemap_routes(metrics: &Arc<WebMetrics>) -> AxumRouter<AppState> {
    let mut router = AxumRouter::new();
    for bucket in sitemap::ALL_BUCKETS.iter() {
        router = router.route(
            &format!("/sitemap-{bucket}.xml"),
            get_internal_named(metrics, Some("/sitemap-{bucket}.xml"), move |conn| {
                sitemap::sitemap_handler(Path(bucket.clone()), conn)
            }),
        );
    }
    for days_ago in 0..sitemap::RECENT_SITEMAP_DAYS {
        router = router.route(
            &format!("/sitemap-recent-{days_ago}.xml"),
            get_internal_named(metrics, Some("/sitemap-recent-{day}.xml"), move |conn| {
                sitemap::recent_sitemap_handler(Path(days_ago.to_string()), conn)
            }),
        );
    }
    router
}

#[instrument(skip_all)]
pub(crate) fn get_internal<H, T, S>(
    metrics: &Arc<WebMetrics>,
    handler: H,
) -> MethodRouter<S, Infallible>
where
    H: AxumHandler<T, S>,
    T: 'static,
    S: Clone + Send + Sync + 'static,
{
    get_internal_named(metrics, None, handler)
}

#[instrument(skip_all)]
fn post_internal<H, T, S>(metrics: &Arc<WebMetrics>, handler: H) -> MethodRouter<S, Infallible>
where
    H: AxumHandler<T, S>,
    T: 'static,
    S: Clone + Send + Sync + 'static,
{
    post(handler).route_layer(middleware::from_fn_with_state(
        metrics.clone(),
        |State(metrics), request, next| async {
            request_recorder(metrics, request, next, None).await
        },
    ))
}

#[instrument(skip_all)]
pub(crate) fn get_rustdoc<H, T, S>(
    metrics: &Arc<WebMetrics>,
    handler: H,
) -> MethodRouter<S, Infallible>
where
    H: AxumHandler<T, S>,
    T: 'static,
    S: Clone + Send + Sync + 'static,
{
    get(handler)
        .route_layer(middleware::from_fn_with_state(
            metrics.clone(),
            |State(metrics), request, next| async {
                request_recorder(metrics, request, next, Some("rustdoc page")).await
            },
        ))
        .layer(middleware::from_fn(block_blacklisted_prefixes_middleware))
}

async fn block_blacklisted_prefixes_middleware(
    request: AxumHttpRequest,
    next: Next,
) -> impl IntoResponse {
    if let Some(first_component) = request.uri().path().trim_matches('/').split('/').next()
        && !first_component.is_empty()
        && (INTERNAL_PREFIXES.binary_search(&first_component).is_ok())
    {
        debug!(
            first_component = first_component,
            uri = ?request.uri(),
            "blocking blacklisted prefix"
        );
        return AxumNope::CrateNotFound.into_response();
    }

    next.run(request).await
}

/// generate a cdn-cached temporary redirect.
pub(crate) fn cached_static_redirect(host: &RequestedHost, uri: &str) -> impl IntoResponse + use<> {
    (
        Extension(CachePolicy::ForeverInCdn(
            SURROGATE_KEY_DOCSRS_STATIC.into(),
        )),
        Redirect::temporary(&host.build_static_url(uri).to_string()),
    )
}

/// For partials that pages on our crate subdomains fetch from the apex.
fn crate_subdomains_cors() -> CorsLayer {
    CorsLayer::new()
        .allow_origin(AllowOrigin::predicate(|_, parts| {
            let host = parts.extensions.get::<RequestedHost>();
            parts
                .headers
                .typed_get::<Origin>()
                .zip(host)
                .and_then(|(origin, host)| host.subdomain_from_origin(&origin))
                .is_some()
        }))
        .allow_methods([Method::GET])
        // the allowed origin is echoed back, and the details menu renders differently per origin.
        .vary([ORIGIN])
}

pub(crate) fn build_main_axum_routes(metrics: &Arc<WebMetrics>) -> Result<AxumRouter<AppState>> {
    // hint for naming axum routes:
    // when routes overlap, the route parameters at the same position
    // have to use the same name:
    //
    // These routes work together:
    // - `/{name}/{version}/settings.html`
    // - `/{name}/{version}/{target}`
    // and axum can prioritize the more specific route.
    //
    // This panics because of conflicting routes:
    // - `/{name}/{version}/settings.html`
    // - `/{crate}/{version}/{target}`
    //
    Ok(AxumRouter::new()
        .route("/-/health", get(health::health_check))
        // Well known resources, robots.txt and favicon.ico support redirection, the sitemap.xml
        // must live at the site root:
        //   https://developers.google.com/search/reference/robots_txt#handling-http-result-codes
        //   https://support.google.com/webmasters/answer/183668?hl=en
        .route(
            ROBOTS_TXT_PATH,
            get_static(
                metrics,
                |State(config): State<Arc<Config>>, host: RequestedHost| async move {
                    if config.disallow_search_engines {
                        (
                            Extension(CachePolicy::ForeverInCdn(
                                SURROGATE_KEY_DOCSRS_STATIC.into(),
                            )),
                            TypedHeader(ContentType::from(mime::TEXT_PLAIN_UTF_8)),
                            ROBOTS_TXT_DISALLOW_ALL,
                        )
                            .into_response()
                    } else {
                        cached_static_redirect(&host, "robots.txt").into_response()
                    }
                },
            ),
        )
        .route(
            LLMS_TXT_PATH,
            get_static(metrics, || async {
                // Served directly, see https://llmstxt.org/
                // * we don't know if agents follow redirects, so we serve directly.
                // * the scope of one `llms.txt` is the path where it's served, and below.
                // * so this file is for all of docs.rs
                (
                    Extension(CachePolicy::ForeverInCdn(
                        SURROGATE_KEY_DOCSRS_STATIC.into(),
                    )),
                    TypedHeader(ContentType::from(mime::TEXT_PLAIN_UTF_8)),
                    LLMS_TXT,
                )
            }),
        )
        .route(
            "/favicon.ico",
            get_static(metrics, |host: RequestedHost| async move {
                cached_static_redirect(&host, "favicon.ico")
            }),
        )
        // `.nest` with fallbacks is currently broken, `.nest_service works
        // https://github.com/tokio-rs/axum/issues/3138
        .nest_service(
            // serve static files without browser caching.
            // Will be purged on each deploy.
            "/-/static",
            build_static_router(
                static_root_dir()?,
                metrics,
                CachePolicy::ForeverInCdn(SURROGATE_KEY_DOCSRS_STATIC.into()),
            ),
        )
        // The hash only busts caches; older pages still receive current assets.
        .nest_service(
            // serve static files with a asset hash in the url.
            // can be cached forever in the browser & cdn.
            "/-/static/v/{asset_hash}",
            build_static_router(
                static_root_dir()?,
                metrics,
                CachePolicy::ForeverInCdnAndBrowser,
            ),
        )
        .route(
            "/opensearch.xml",
            get_static(metrics, |host: RequestedHost| async move {
                cached_static_redirect(&host, "opensearch.xml")
            }),
        )
        .route_with_tsr(
            "/sitemap.xml",
            get_internal(metrics, sitemap::sitemapindex_handler),
        )
        .merge(root_sitemap_routes(metrics))
        .route_with_tsr(
            "/-/sitemap/recent/{day}/sitemap.xml",
            get_internal(metrics, sitemap::recent_sitemap_handler),
        )
        .route_with_tsr(
            "/-/sitemap/{bucket}/sitemap.xml",
            get_internal(metrics, sitemap::sitemap_handler),
        )
        .route_with_tsr("/-/status/", get_internal(metrics, status::status_handler))
        .route_with_tsr(
            "/about/builds",
            get_internal(metrics, about::about_builds_handler),
        )
        .route_with_tsr("/about", get_internal(metrics, about::about_handler))
        .route_with_tsr(
            "/about/{subpage}",
            get_internal(metrics, about::about_handler),
        )
        .route("/", get_internal(metrics, releases::home_page))
        .route_with_tsr(
            "/releases",
            get_internal(metrics, releases::recent_releases_handler),
        )
        .route_with_tsr(
            "/releases/recent/{page}",
            get_internal(metrics, releases::recent_releases_handler),
        )
        .route_with_tsr(
            "/releases/stars",
            get_internal(metrics, releases::releases_by_stars_handler),
        )
        .route_with_tsr(
            "/releases/stars/{page}",
            get_internal(metrics, releases::releases_by_stars_handler),
        )
        .route_with_tsr(
            "/releases/recent-failures",
            get_internal(metrics, releases::releases_recent_failures_handler),
        )
        .route_with_tsr(
            "/releases/recent-failures/{page}",
            get_internal(metrics, releases::releases_recent_failures_handler),
        )
        .route_with_tsr(
            "/releases/failures",
            get_internal(metrics, releases::releases_failures_by_stars_handler),
        )
        .route_with_tsr(
            "/releases/failures/{page}",
            get_internal(metrics, releases::releases_failures_by_stars_handler),
        )
        .route(
            "/crate/{name}",
            get_internal(metrics, crate_details::crate_details_handler),
        )
        .route(
            "/crate/{name}/",
            get_internal(metrics, crate_details::crate_details_handler),
        )
        .route_with_tsr(
            "/crate/{name}/{version}",
            get_internal(metrics, crate_details::crate_details_handler),
        )
        .route_with_tsr(
            "/releases/feed",
            get_internal(metrics, releases::releases_feed_handler),
        )
        .route_with_tsr(
            "/releases/{owner}",
            get_internal(metrics, releases::owner_handler),
        )
        .route_with_tsr(
            "/releases/{owner}/{page}",
            get_internal(metrics, releases::owner_handler),
        )
        .route_with_tsr(
            "/releases/activity",
            get_internal(metrics, releases::activity_handler),
        )
        .route_with_tsr(
            "/releases/search",
            get_internal(metrics, releases::search_handler),
        )
        .route_with_tsr(
            "/releases/queue",
            get_internal(metrics, releases::build_queue_handler),
        )
        .route_with_tsr(
            "/crate/{name}/{version}/builds",
            get_internal(metrics, builds::build_list_handler),
        )
        .route(
            "/crate/{name}/{version}/rebuild",
            post_internal(metrics, builds::build_trigger_rebuild_handler),
        )
        .route(
            "/crate/{name}/{version}/status.json",
            get_internal(metrics, build_status::status_handler).layer(
                CorsLayer::new()
                    .allow_origin(Any)
                    .allow_methods([Method::GET])
                    .allow_headers(Any)
                    .max_age(*Duration::from_days(1))
                    // the response is the same for every origin, don't split the CDN cache.
                    .vary([]),
            ),
        )
        .route_with_tsr(
            "/crate/{name}/{version}/builds/{id}",
            get_internal(metrics, build_details::build_details_handler),
        )
        .route_with_tsr(
            "/crate/{name}/{version}/builds/{id}/{filename}",
            get_internal(metrics, build_details::build_details_handler),
        )
        .route_with_tsr(
            "/crate/{name}/{version}/features",
            get_internal(metrics, features::build_features_handler),
        )
        .route_with_tsr(
            "/crate/{name}/{version}/source/",
            get_internal(metrics, source::source_browser_handler),
        )
        .route(
            "/crate/{name}/{version}/source/{*path}",
            get_internal(metrics, source::source_browser_handler),
        )
        .route(
            "/crate/{name}/{version}/menus/platforms/{target}/",
            get_internal(metrics, crate_details::get_all_platforms).layer(crate_subdomains_cors()),
        )
        .route(
            "/crate/{name}/{version}/menus/platforms/{target}/{*path}",
            get_internal(metrics, crate_details::get_all_platforms).layer(crate_subdomains_cors()),
        )
        .route(
            "/crate/{name}/{version}/menus/platforms/",
            get_internal(metrics, crate_details::get_all_platforms_root)
                .layer(crate_subdomains_cors()),
        )
        .route(
            "/crate/{name}/{version}/menus/details/{*path}",
            get_internal(metrics, crate_details::get_crate_details_menu)
                .layer(crate_subdomains_cors()),
        )
        .route(
            "/-/partial/alerts/",
            get_internal(metrics, status::alerts).layer(crate_subdomains_cors()),
        )
        .route(
            "/-/partial/abnormalities/",
            get_internal(metrics, status::abnormalities).layer(crate_subdomains_cors()),
        )
        .route(
            "/-/partial/crate-warnings/{name}/{version}/",
            get_internal(metrics, status::crate_warnings).layer(crate_subdomains_cors()),
        )
        .route(
            "/-/rustdoc.static/{*path}",
            get_internal(metrics, rustdoc::static_asset_handler),
        )
        .route(
            "/-/storage-change-detection.html",
            get_internal(metrics, || async { StorageChangeDetection }),
        )
        .route_with_tsr(
            "/crate/{name}/{version}/download",
            get_internal(metrics, rustdoc::download_handler),
        )
        .route_with_tsr(
            "/crate/{name}/{version}/json.gz",
            get_internal(metrics, rustdoc::json_download_handler),
        )
        .route_with_tsr(
            "/crate/{name}/{version}/json.zst",
            get_internal(metrics, rustdoc::json_download_handler),
        )
        .route_with_tsr(
            "/crate/{name}/{version}/json",
            get_internal(metrics, rustdoc::json_download_handler),
        )
        .route_with_tsr(
            "/crate/{name}/{version}/json/{format_version}",
            get_internal(metrics, rustdoc::json_download_handler),
        )
        .route(
            "/crate/{name}/{version}/target-redirect/{*path}",
            get_internal(metrics, rustdoc::target_redirect_handler),
        )
        .route_with_tsr(
            "/crate/{name}/{version}/{target}/json.gz",
            get_internal(metrics, rustdoc::json_download_handler),
        )
        .route_with_tsr(
            "/crate/{name}/{version}/{target}/json.zst",
            get_internal(metrics, rustdoc::json_download_handler),
        )
        .route_with_tsr(
            "/crate/{name}/{version}/{target}/json",
            get_internal(metrics, rustdoc::json_download_handler),
        )
        .route_with_tsr(
            "/crate/{name}/{version}/{target}/json/{format_version}",
            get_internal(metrics, rustdoc::json_download_handler),
        )
        .route(
            "/{name}/badge.svg",
            get_internal(metrics, rustdoc::badge_handler),
        )
        .route(
            "/{name}",
            get_rustdoc(metrics, rustdoc::rustdoc_redirector_handler),
        )
        .route(
            "/{name}/",
            get_rustdoc(metrics, rustdoc::rustdoc_redirector_handler),
        )
        .route(
            "/{name}/{version}",
            get_rustdoc(metrics, rustdoc::rustdoc_redirector_handler),
        )
        .route(
            "/{name}/{version}/",
            get_rustdoc(metrics, rustdoc::rustdoc_redirector_handler),
        )
        .route(
            "/{name}/{version}/all.html",
            get_rustdoc(metrics, rustdoc::rustdoc_html_server_handler),
        )
        .route(
            "/{name}/{version}/help.html",
            get_rustdoc(metrics, rustdoc::rustdoc_html_server_handler),
        )
        .route(
            "/{name}/{version}/settings.html",
            get_rustdoc(metrics, rustdoc::rustdoc_html_server_handler),
        )
        .route(
            "/{name}/{version}/scrape-examples-help.html",
            get_rustdoc(metrics, rustdoc::rustdoc_html_server_handler),
        )
        .route(
            "/{name}/{version}/{target}",
            get_rustdoc(metrics, rustdoc::rustdoc_redirector_handler),
        )
        .route(
            "/{name}/{version}/{target}/",
            get_rustdoc(metrics, rustdoc::rustdoc_html_server_handler),
        )
        .route(
            "/{name}/{version}/{target}/{*path}",
            get_rustdoc(metrics, rustdoc::rustdoc_html_server_handler),
        )
        .fallback(fallback))
}

pub(crate) async fn fallback() -> impl IntoResponse {
    AxumNope::ResourceNotFound
}

#[cfg(test)]
mod tests {
    use super::{LLMS_TXT_PATH, ROBOTS_TXT_DISALLOW_ALL, ROBOTS_TXT_PATH};
    use crate::Config;
    use crate::cache::{CachePolicy, SURROGATE_KEY_DOCSRS_STATIC};
    use crate::testing::{
        AxumResponseTestExt, AxumRouterTestExt, TestEnvironment, TestEnvironmentExt as _,
        async_wrapper,
    };
    use anyhow::Result;
    use axum_extra::headers::ContentType;
    use docs_rs_headers::{HeaderMapExt as _, X_ROBOTS_TAG};
    use reqwest::StatusCode;
    use test_case::test_case;

    // These are "well-known" resources that will be requested from the root, but support
    // redirection
    #[test_case("/favicon.ico", "/-/static/favicon.ico")]
    #[test_case(ROBOTS_TXT_PATH, "/-/static/robots.txt")]
    // This has previously been served with a url pointing to the root, it may be
    // plausible to remove the redirects in the future, but for now we need to keep serving
    // it.
    #[test_case("/opensearch.xml", "/-/static/opensearch.xml")]
    #[tokio::test(flavor = "multi_thread")]
    async fn test_root_redirects(path: &str, target: &str) -> Result<()> {
        let env = TestEnvironment::new().await?;
        let web = env.web_app().await;
        let config = env.config();

        let target = format!(
            "/-/static/v/{}/{}",
            crate::STATIC_ASSET_HASH,
            target.strip_prefix("/-/static/").unwrap(),
        );
        let response = web
            .assert_redirect_cached(
                path,
                &target,
                CachePolicy::ForeverInCdn(SURROGATE_KEY_DOCSRS_STATIC.into()),
                config,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::TEMPORARY_REDIRECT);

        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn disallow_search_engines() -> Result<()> {
        let config = Config::builder()
            .test_config()?
            .disallow_search_engines(true)
            .build();
        let env = TestEnvironment::builder().config(config).build().await?;
        let web = env.web_app().await;

        for path in ["/", "/-/static/style.css", "/crate/does-not-exist"] {
            let response = web.get(path).await?;
            assert_eq!(
                response.headers().get(&X_ROBOTS_TAG).unwrap(),
                "noindex",
                "{path}"
            );
        }

        let response = web
            .assert_success_cached(
                ROBOTS_TXT_PATH,
                CachePolicy::ForeverInCdn(SURROGATE_KEY_DOCSRS_STATIC.into()),
                env.config(),
            )
            .await?;
        assert_eq!(
            response.headers().typed_get::<ContentType>().unwrap(),
            ContentType::from(mime::TEXT_PLAIN_UTF_8)
        );
        assert_eq!(response.text().await?, ROBOTS_TXT_DISALLOW_ALL);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn llms_txt() -> Result<()> {
        let env = TestEnvironment::new().await?;
        let response = env
            .web_app()
            .await
            .assert_success_cached(
                LLMS_TXT_PATH,
                CachePolicy::ForeverInCdn(SURROGATE_KEY_DOCSRS_STATIC.into()),
                env.config(),
            )
            .await?;
        assert_eq!(
            response.headers().get("content-type").unwrap(),
            "text/plain; charset=utf-8"
        );
        assert!(response.text().await?.starts_with("# docs.rs\n"));
        Ok(())
    }

    #[test_case("/")]
    #[test_case("/about")]
    #[test_case(LLMS_TXT_PATH; "llms.txt")]
    #[test_case("/robots.txt"; "redirect")]
    #[test_case("/-/static/style.css"; "static file")]
    #[test_case("/crate/does-not-exist"; "not found")]
    #[tokio::test(flavor = "multi_thread")]
    async fn llms_txt_link_header(path: &str) -> Result<()> {
        let env = TestEnvironment::new().await?;
        let response = env.web_app().await.get(path).await?;
        assert_eq!(
            response.headers().get("link").unwrap().to_str()?,
            format!(r#"<{LLMS_TXT_PATH}>; rel="describedby""#)
        );
        Ok(())
    }

    #[test]
    fn serve_rustdoc_content_not_found() {
        async_wrapper(|env| async move {
            let response = env
                .web_app()
                .await
                .get("/-/rustdoc.static/style.css")
                .await?;
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
            response.assert_cache_control(CachePolicy::NoCaching, env.config());
            Ok(())
        })
    }

    #[test]
    fn serve_rustdoc_content() {
        async_wrapper(|env| async move {
            let web = env.web_app().await;
            let storage = env.storage()?;
            storage
                .store_one("/rustdoc-static/style.css", "content".as_bytes())
                .await?;
            storage
                .store_one("/will_not/be_found.css", "something".as_bytes())
                .await?;

            let response = web.get("/-/rustdoc.static/style.css").await?;
            assert!(response.status().is_success());
            response.assert_cache_control(CachePolicy::ForeverInCdnAndBrowser, env.config());
            assert_eq!(response.text().await?, "content");

            assert_eq!(
                web.get("/-/rustdoc.static/will_not/be_found.css")
                    .await?
                    .status(),
                StatusCode::NOT_FOUND
            );
            Ok(())
        })
    }
}
