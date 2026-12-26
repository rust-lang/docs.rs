use crate::{
    extractors::RequestedHost,
    handlers::{StorageChangeDetection, rustdoc},
    metrics::WebMetrics,
    routes::{cached_static_redirect, fallback, get_internal, get_rustdoc, get_static},
    state::AppState,
};
use anyhow::Result;
use axum::{
    Router as AxumRouter,
    middleware::{self, Next},
};
use docs_rs_headers::X_ROBOTS_TAG;
use http::HeaderValue;
use std::sync::Arc;

pub(crate) fn build_subdomain_axum_routes(
    metrics: &Arc<WebMetrics>,
) -> Result<AxumRouter<AppState>> {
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
            get_static(metrics, |host: RequestedHost| async move {
                cached_static_redirect(&host, "favicon.ico")
            }),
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
        on_subdomain,
    };
    use axum_extra::headers::{AccessControlAllowOrigin, HeaderMapExt as _, Vary};
    use docs_rs_headers::X_FORWARDED_HOST;
    use docs_rs_headers::testing::SUBDOMAIN_ORIGIN;
    use http::{StatusCode, header::LINK};

    #[tokio::test(flavor = "multi_thread")]
    async fn robots_txt_disallows_everything() -> anyhow::Result<()> {
        let env = TestEnvironment::new().await?;
        let web = env.web_app().await;

        let response = web.get_with_headers("/robots.txt", on_subdomain).await?;
        assert_eq!(response.status(), StatusCode::OK);
        // `llms.txt` only exists on the apex domain
        assert!(response.headers().get(LINK).is_none());
        assert_eq!(response.text().await?, "User-agent: *\nDisallow: /");

        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn static_assets_are_served_from_the_apex() -> anyhow::Result<()> {
        let env = TestEnvironment::new().await?;
        let web = env.web_app().await;

        let static_url = format!("/-/static/v/{}/menu.js", crate::STATIC_ASSET_HASH);
        web.with_headers(on_subdomain)
            .assert_not_found(&static_url)
            .await?;

        // fonts are only loaded cross-origin with CORS
        let response = web
            .get_with_headers(&static_url, |h| {
                h.typed_insert(SUBDOMAIN_ORIGIN.clone());
            })
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().typed_get(),
            Some(AccessControlAllowOrigin::ANY)
        );
        let vary = response.headers().typed_get::<Vary>().unwrap();
        assert_eq!(
            vary.iter_strs().collect::<Vec<_>>(),
            [X_FORWARDED_HOST.as_str()]
        );

        Ok(())
    }
}
