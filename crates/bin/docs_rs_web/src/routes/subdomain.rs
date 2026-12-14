use anyhow::Result;
use axum::{
    Router as AxumRouter,
    middleware::{self, Next},
};
use docs_rs_headers::X_ROBOTS_TAG;
use http::HeaderValue;

use crate::{
    cache::{CachePolicy, SURROGATE_KEY_DOCSRS_STATIC},
    handlers::{
        StorageChangeDetection, crate_details, rustdoc,
        statics::{build_static_router, static_root_dir},
        status,
    },
    metrics::WebMetrics,
    routes::{cached_static_redirect, fallback, get_internal, get_rustdoc, get_static},
    state::AppState,
};
use std::sync::Arc;

pub(crate) fn build_subdomain_axum_routes(
    metrics: &Arc<WebMetrics>,
) -> Result<AxumRouter<AppState>> {
    // NOTE: sitemaps
    // * sitemaps have to be limited to one domain name
    // * so we still serve the main sitemap from the apex domain,
    // * pointing to apex domain URLs.
    // * these redirect to the subdomain urls.
    // * canonical URLs will be the subdomain url.
    //
    // TODO: when this is outside testing mode
    // * serve robots.txt, currently forbid, later for crate?

    // Keep this separate from the main router so we can evolve subdomain-only behavior
    // without changing the non-subdomain route tree.
    Ok(AxumRouter::new()
        .route(
            "/robots.txt",
            get_static(metrics, || async {
                // for now, forbid everyone to crawl on subdomains
                "User-agent: *\nDisallow: /"
            }),
        )
        .route(
            "/favicon.ico",
            get_static(metrics, || async { cached_static_redirect("favicon.ico") }),
        )
        // `.nest` with fallbacks is currently broken, `.nest_service works
        // https://github.com/tokio-rs/axum/issues/3138
        .nest_service(
            "/-/static",
            build_static_router(
                static_root_dir()?,
                metrics,
                CachePolicy::ForeverInCdn(SURROGATE_KEY_DOCSRS_STATIC.into()),
            ),
        )
        .nest_service(
            "/-/static/v/{asset_hash}",
            build_static_router(
                static_root_dir()?,
                metrics,
                CachePolicy::ForeverInCdnAndBrowser,
            ),
        )
        .route(
            "/-/rustdoc.static/{*path}",
            get_internal(metrics, rustdoc::static_asset_handler),
        )
        .route(
            "/-/storage-change-detection.html",
            get_internal(metrics, || async { StorageChangeDetection }),
        )
        .route(
            "/-/partial/crate-warnings/{name}/{version}/",
            get_internal(metrics, status::crate_warnings),
        )
        .route(
            "/",
            get_rustdoc(metrics, rustdoc::rustdoc_redirector_handler),
        )
        .route(
            "/{version}",
            get_rustdoc(metrics, rustdoc::rustdoc_redirector_handler),
        )
        .route(
            "/{version}/",
            get_rustdoc(metrics, rustdoc::rustdoc_redirector_handler),
        )
        .route(
            "/{version}/all.html",
            get_rustdoc(metrics, rustdoc::rustdoc_html_server_handler),
        )
        .route(
            "/{version}/help.html",
            get_rustdoc(metrics, rustdoc::rustdoc_html_server_handler),
        )
        .route(
            "/{version}/settings.html",
            get_rustdoc(metrics, rustdoc::rustdoc_html_server_handler),
        )
        .route(
            "/{version}/scrape-examples-help.html",
            get_rustdoc(metrics, rustdoc::rustdoc_html_server_handler),
        )
        .route(
            "/{version}/{target}",
            get_rustdoc(metrics, rustdoc::rustdoc_redirector_handler),
        )
        .route(
            "/{version}/{target}/",
            get_rustdoc(metrics, rustdoc::rustdoc_html_server_handler),
        )
        .route(
            "/{version}/{target}/{*path}",
            get_rustdoc(metrics, rustdoc::rustdoc_html_server_handler),
        )
        .route(
            "/crate/{version}/target-redirect/{*path}",
            get_internal(metrics, rustdoc::target_redirect_handler),
        )
        .route(
            "/crate/{version}/menus/platforms/{target}/",
            get_internal(metrics, crate_details::get_all_platforms),
        )
        .route(
            "/crate/{version}/menus/platforms/{target}/{*path}",
            get_internal(metrics, crate_details::get_all_platforms),
        )
        .route(
            "/crate/{version}/menus/platforms/",
            get_internal(metrics, crate_details::get_all_platforms_root),
        )
        .route(
            "/crate/{version}/menus/details/{*path}",
            get_internal(metrics, crate_details::get_crate_details_menu),
        )
        .fallback(fallback)
        .layer(middleware::from_fn(|request, next: Next| async {
            let mut response = next.run(request).await;
            let headers = response.headers_mut();

            // for now, forbid everyone to crawl on subdomains
            headers.insert(
                &X_ROBOTS_TAG,
                HeaderValue::from_static("noindex, nofollow, noarchive"),
            );

            response
        })))
}

#[cfg(test)]
mod tests {
    use crate::testing::{
        AxumResponseTestExt as _, AxumRouterTestExt as _, TestEnvironment, TestEnvironmentExt as _,
    };
    use docs_rs_headers::X_ROBOTS_TAG;
    use http::{
        StatusCode,
        header::{HOST, LINK},
    };

    #[tokio::test(flavor = "multi_thread")]
    async fn subdomain_responses_are_not_indexed() -> anyhow::Result<()> {
        let env = TestEnvironment::new().await?;
        let web = env.web_app().await;

        let response = web
            .get_with_headers("/robots.txt", |h| {
                h.insert(HOST, "krate.docs.rs".parse().unwrap());
            })
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get(&X_ROBOTS_TAG).unwrap(),
            "noindex, nofollow, noarchive"
        );
        // `llms.txt` only exists on the apex domain
        assert!(response.headers().get(LINK).is_none());
        assert_eq!(response.text().await?, "User-agent: *\nDisallow: /");

        Ok(())
    }
}
