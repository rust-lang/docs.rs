//! Web interface of docs.rs

pub(crate) mod about;
pub(crate) mod build_details;
pub(crate) mod build_status;
pub(crate) mod builds;
pub(crate) mod crate_details;
pub(crate) mod features;
pub(crate) mod health;
pub(crate) mod releases;
pub(crate) mod rustdoc;
pub(crate) mod sitemap;
pub(crate) mod source;
pub(crate) mod statics;
pub(crate) mod status;

use crate::cache::CachePolicy;
use crate::extractors::requested_hostname;
use crate::middleware::csp;
use crate::page::{self, TemplateData};
use crate::state::AppState;
use crate::{Config, impl_axum_webpage};
use crate::{
    cache, routes,
    routes::LLMS_TXT_PATH,
    routes::host_dispatch::{HostDispatchService, host_dispatch},
};
use anyhow::{Context as _, Error, Result, anyhow, bail};
use askama::Template;
use axum::{
    Router as AxumRouter,
    extract::{MatchedPath, Request as AxumRequest},
    http::{HeaderName, HeaderValue, StatusCode, header::LINK},
    middleware,
    middleware::Next,
    response::{IntoResponse, Response as AxumResponse},
};
use axum_extra::middleware::option_layer;
use docs_rs_context::Context;
use docs_rs_headers::X_ROBOTS_TAG;
use sentry::integrations::tower as sentry_tower;
use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::Arc,
};
use tokio_util::sync::CancellationToken;
use tower::ServiceBuilder;
use tower_http::{
    catch_panic::CatchPanicLayer, set_header::SetResponseHeaderLayer, timeout::TimeoutLayer,
    trace::TraceLayer,
};
use tracing::{info, instrument};

const DEFAULT_BIND: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(0, 0, 0, 0)), 3000);

async fn log_timeouts_to_sentry(req: AxumRequest, next: Next) -> AxumResponse {
    let uri = req.uri().clone();

    let response = next.run(req).await;

    if response.status() == StatusCode::REQUEST_TIMEOUT {
        tracing::error!(?uri, "request timeout");
    }

    response
}

/// picked up by the Fastly access logs.
/// See `simpleinfra` -> `fastly-compute-docs-rs`
const X_DOCSRS_ROUTE: HeaderName = HeaderName::from_static("x-docsrs-route");

async fn set_route_header(request: AxumRequest, next: Next) -> AxumResponse {
    let route = request
        .extensions()
        .get::<MatchedPath>()
        .and_then(|path| HeaderValue::from_str(path.as_str()).ok());

    let mut response = next.run(request).await;
    if let Some(route) = route {
        response.headers_mut().insert(X_DOCSRS_ROUTE, route);
    }
    response
}

fn apply_middleware(router: AxumRouter<AppState>, state: AppState) -> AxumRouter {
    let config = state.config();
    router
        .layer(
            ServiceBuilder::new()
                .layer(
                    TraceLayer::new_for_http()
                        .make_span_with(|request: &AxumRequest| {
                            let route = request
                                .extensions()
                                .get::<MatchedPath>()
                                .map(|path| path.as_str());
                            let name = match route {
                                Some(route) => format!("{} {route}", request.method()),
                                None => request.method().to_string(),
                            };
                            // The web listener serves HTTP behind a TLS-terminating proxy.
                            // Forwarded values are diagnostic metadata, not authorization inputs.
                            let scheme = request
                                .headers()
                                .get("x-forwarded-proto")
                                .and_then(|value| value.to_str().ok())
                                .filter(|value| matches!(*value, "http" | "https"))
                                .or_else(|| request.uri().scheme_str())
                                .unwrap_or("http");
                            // `url.path` alone is ambiguous between the apex and crate subdomains.
                            let host = requested_hostname(request.uri(), request.headers())
                                .ok()
                                .flatten();
                            // Set by our Fastly service, also logged there as `request_id`.
                            let request_id = request
                                .headers()
                                .get("x-request-id")
                                .and_then(|value| value.to_str().ok());
                            // Root span: an incoming `traceparent` header is intentionally
                            // ignored, so every request starts a new trace.
                            tracing::info_span!(parent: None, "http.request",
                                otel.name = name,
                                otel.kind = "server",
                                http.request.method = %request.method(),
                                http.route = route,
                                http.response.status_code = tracing::field::Empty,
                                server.address = host,
                                url.path = %request.uri().path(),
                                url.scheme = scheme,
                                request_id = request_id,
                                error.type = tracing::field::Empty,
                                otel.status_code = tracing::field::Empty,
                            )
                        })
                        .on_response(
                            |response: &AxumResponse,
                             _latency: std::time::Duration,
                             span: &tracing::Span| {
                                span.record(
                                    "http.response.status_code",
                                    i64::from(response.status().as_u16()),
                                );
                                if response.status().is_server_error() {
                                    span.record("otel.status_code", "ERROR");
                                    span.record("error.type", response.status().as_str());
                                }
                            },
                        ),
                )
                .layer(sentry_tower::NewSentryLayer::new_from_top())
                .layer(sentry_tower::SentryHttpLayer::new())
                .layer(middleware::from_fn(set_route_header))
                // crate subdomains already set a stricter value
                .layer(SetResponseHeaderLayer::if_not_present(
                    X_ROBOTS_TAG.clone(),
                    config
                        .disallow_search_engines
                        .then_some(HeaderValue::from_static("noindex")),
                ))
                .layer(CatchPanicLayer::new())
                .layer(option_layer(
                    config
                        .report_request_timeouts
                        .then_some(middleware::from_fn(log_timeouts_to_sentry)),
                ))
                .layer(option_layer(config.request_timeout.map(|to| {
                    TimeoutLayer::with_status_code(StatusCode::REQUEST_TIMEOUT, to.into())
                })))
                .layer(middleware::from_fn_with_state(
                    config.clone(),
                    csp::csp_middleware,
                ))
                .layer(middleware::from_fn_with_state(
                    state.templates().clone(),
                    page::web_page::render_templates_middleware,
                ))
                .layer(middleware::from_fn_with_state(
                    config.clone(),
                    crate::cache::cache_middleware,
                )),
        )
        .with_state(state)
}

pub(crate) async fn build_axum_app(
    config: Arc<Config>,
    context: Arc<Context>,
    template_data: Arc<TemplateData>,
) -> Result<HostDispatchService, Error> {
    let apex_url = config.apex_url.clone();
    let state = AppState::new(config, context, template_data)?;
    let main_router = apply_middleware(
        routes::main::build_main_axum_routes(state.metrics())?,
        state.clone(),
    )
    // only the apex domain serves `llms.txt`
    .layer(SetResponseHeaderLayer::appending(
        LINK,
        HeaderValue::from_str(&format!(r#"<{LLMS_TXT_PATH}>; rel="describedby""#))
            .expect("valid header value"),
    ));
    let subdomain_router = apply_middleware(
        routes::subdomain::build_subdomain_axum_routes(state.metrics())?,
        state,
    );

    Ok(host_dispatch(main_router, subdomain_router, apex_url))
}

/// Run the web server until `shutdown` is cancelled, then shut down gracefully.
///
/// For the standalone server this is the token from
/// [`docs_rs_utils::install_shutdown_signal_handlers`].
#[instrument(skip_all)]
pub async fn run_web_server(
    addr: Option<SocketAddr>,
    config: Arc<Config>,
    context: Arc<Context>,
    shutdown_token: CancellationToken,
) -> Result<(), Error> {
    let template_data = Arc::new(TemplateData::new(config.render_threads)?);

    let axum_addr = addr.unwrap_or(DEFAULT_BIND);

    let app = tower::make::Shared::new(build_axum_app(config, context, template_data).await?);
    // The inherited listener takes precedence over the configured bind address.
    let mut listenfd = listenfd::ListenFd::from_env();
    if listenfd.len() > 1 {
        bail!("expected exactly one socket activation descriptor");
    }
    let listener = match listenfd
        .take_tcp_listener(0)
        .context("error acquiring socket activation listener")?
    {
        Some(listener) => {
            listener
                .set_nonblocking(true)
                .context("error making socket activation listener nonblocking")?;
            tokio::net::TcpListener::from_std(listener)
                .context("error registering socket activation listener with Tokio")?
        }
        None => tokio::net::TcpListener::bind(axum_addr)
            .await
            .context("error binding socket for web server")?,
    };

    tracing::info!("Starting web server on `{}`", listener.local_addr()?);

    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            shutdown_token.cancelled().await;
            info!("starting graceful shutdown of web server");
        })
        .await?;

    Ok(())
}

#[instrument]
pub(crate) fn axum_redirect<U>(uri: U) -> Result<impl IntoResponse, Error>
where
    U: TryInto<http::Uri> + std::fmt::Debug,
    <U as TryInto<http::Uri>>::Error: std::fmt::Debug,
{
    let uri: http::Uri = uri
        .try_into()
        .map_err(|err| anyhow!("invalid URI: {:?}", err))?;

    if let Some(path_and_query) = uri.path_and_query() {
        if path_and_query.as_str().starts_with("//") {
            bail!("protocol relative redirects are forbidden");
        }
    } else {
        // we always want a path to redirect to, even when it's just `/`
        bail!("missing path in URI");
    }

    Ok((
        StatusCode::FOUND,
        [(
            http::header::LOCATION,
            http::HeaderValue::try_from(uri.to_string()).context("invalid uri for redirect")?,
        )],
    ))
}

#[instrument]
pub(crate) fn axum_cached_redirect<U>(
    uri: U,
    cache_policy: cache::CachePolicy,
) -> Result<axum::response::Response, Error>
where
    U: TryInto<http::Uri> + std::fmt::Debug,
    <U as TryInto<http::Uri>>::Error: std::fmt::Debug,
{
    let mut resp = axum_redirect(uri)?.into_response();
    resp.extensions_mut().insert(cache_policy);
    Ok(resp)
}

#[derive(Template)]
#[template(path = "storage-change-detection.html")]
#[derive(Debug, Clone)]
pub(crate) struct StorageChangeDetection;

impl_axum_webpage!(
    StorageChangeDetection,
    cache_policy = |_| CachePolicy::ForeverInCdnAndBrowser,
);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{
        AxumResponseTestExt, AxumRouterTestExt, TestEnvironment, TestEnvironmentExt as _,
        async_wrapper, crate_details_menu,
    };
    use docs_rs_types::{DocCoverage, ReleaseId, Version};
    use kuchikiki::traits::TendrilSink;
    use pretty_assertions::assert_eq;
    use test_case::test_case;

    async fn release(version: &str, env: &TestEnvironment) -> ReleaseId {
        let version = Version::parse(version).unwrap();
        env.fake_release()
            .await
            .name("foo")
            .version(version)
            .create()
            .await
            .unwrap()
    }

    async fn clipboard_is_present_for_path(path: &str, web: &impl AxumRouterTestExt) -> bool {
        let data = web.get(path).await.unwrap().text().await.unwrap();
        let node = kuchikiki::parse_html().one(data);
        node.select("#clipboard").unwrap().count() == 1
    }

    #[test]
    fn test_index_returns_success() {
        async_wrapper(|env| async move {
            let web = env.web_app().await;
            assert!(web.get("/").await?.status().is_success());
            Ok(())
        });
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_route_header() -> Result<()> {
        let env = TestEnvironment::new().await?;
        let web = env.web_app().await;

        let response = web.get("/about").await?;
        assert_eq!(response.headers().get(X_DOCSRS_ROUTE).unwrap(), "/about");

        let response = web.get("/some/unknown/path/").await?;
        assert_eq!(
            response.headers().get(X_DOCSRS_ROUTE).unwrap(),
            "/{name}/{version}/{target}/"
        );
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_abnormalities_placeholder_is_rendered() -> Result<()> {
        let env = TestEnvironment::new().await?;

        let web = env.web_app().await;
        let page = kuchikiki::parse_html().one(web.assert_success("/").await?.text().await?);
        let placeholder = page
            .select("#abnormalities")
            .unwrap()
            .next()
            .expect("missing abnormalities placeholder");

        assert_eq!(placeholder.attributes.borrow().get("class"), Some("hidden"));
        assert_eq!(page.select("a.pure-menu-link.error").unwrap().count(), 0);
        Ok(())
    }

    #[test]
    fn test_doc_coverage_for_crate_pages() {
        async_wrapper(|env| async move {
            env.fake_release()
                .await
                .name("foo")
                .version("0.0.1")
                .source_file("test.rs", &[])
                .doc_coverage(DocCoverage {
                    total_items: 10,
                    documented_items: 6,
                    total_items_needing_examples: 2,
                    items_with_examples: 1,
                })
                .create()
                .await?;
            let web = env.web_app().await;

            let foo_crate = kuchikiki::parse_html()
                .one(web.assert_success("/crate/foo/0.0.1").await?.text().await?);

            for (idx, value) in ["60%", "6", "10", "2", "1"].iter().enumerate() {
                let mut menu_items = foo_crate.select(".pure-menu-item b").unwrap();
                assert!(
                    menu_items.any(|e| e.text_contents().contains(value)),
                    "({idx}, {value:?})"
                );
            }

            let foo_doc =
                kuchikiki::parse_html().one(crate_details_menu(&env, "/foo/0.0.1/foo/").await?);
            assert!(
                foo_doc
                    .select(".pure-menu-link b")
                    .unwrap()
                    .any(|e| e.text_contents().contains("60%"))
            );

            Ok(())
        });
    }

    #[test]
    fn test_show_clipboard_for_crate_pages() {
        async_wrapper(|env| async move {
            env.fake_release()
                .await
                .name("fake_crate")
                .version("0.0.1")
                .source_file("test.rs", &[])
                .create()
                .await?;
            let web = env.web_app().await;
            assert!(clipboard_is_present_for_path("/crate/fake_crate/0.0.1", &web).await);
            assert!(clipboard_is_present_for_path("/crate/fake_crate/0.0.1/source/", &web).await);
            // on rustdoc pages it's in the lazy-loaded crate dropdown
            let menu = kuchikiki::parse_html()
                .one(crate_details_menu(&env, "/fake_crate/0.0.1/fake_crate/").await?);
            assert_eq!(menu.select("#clipboard").unwrap().count(), 1);
            Ok(())
        });
    }

    #[test]
    fn test_hide_clipboard_for_non_crate_pages() {
        async_wrapper(|env| async move {
            env.fake_release()
                .await
                .name("fake_crate")
                .version("0.0.1")
                .create()
                .await?;
            let web = env.web_app().await;
            assert!(!clipboard_is_present_for_path("/about", &web).await);
            assert!(!clipboard_is_present_for_path("/releases", &web).await);
            assert!(!clipboard_is_present_for_path("/", &web).await);
            assert!(!clipboard_is_present_for_path("/not/a/real/path", &web).await);
            Ok(())
        });
    }

    #[test]
    fn standard_library_redirects() {
        async fn assert_external_redirect_success(
            web: &impl AxumRouterTestExt,
            path: &str,
            expected_target: &str,
        ) -> Result<()> {
            let redirect_response = web.assert_redirect_unchecked(path, expected_target).await?;

            let external_target_url = redirect_response.redirect_target().unwrap();

            let response = reqwest::get(external_target_url).await?;
            let status = response.status();
            assert!(
                status.is_success(),
                "failed to GET {external_target_url}: {status}"
            );
            Ok(())
        }

        async_wrapper(|env| async move {
            let web = env.web_app().await;
            for krate in &["std", "alloc", "core", "proc_macro", "test"] {
                let target = format!("https://doc.rust-lang.org/stable/{krate}/");

                // with or without slash
                assert_external_redirect_success(&web, &format!("/{krate}"), &target).await?;
                assert_external_redirect_success(&web, &format!("/{krate}/"), &target).await?;
            }

            let target = "https://doc.rust-lang.org/stable/proc_macro/";
            // with or without slash
            assert_external_redirect_success(&web, "/proc-macro", target).await?;
            assert_external_redirect_success(&web, "/proc-macro/", target).await?;

            let target = "https://doc.rust-lang.org/nightly/nightly-rustc/";
            // with or without slash
            assert_external_redirect_success(&web, "/rustc", target).await?;
            assert_external_redirect_success(&web, "/rustc/", target).await?;

            let target = "https://doc.rust-lang.org/nightly/nightly-rustc/rustdoc/";
            // with or without slash
            assert_external_redirect_success(&web, "/rustdoc", target).await?;
            assert_external_redirect_success(&web, "/rustdoc/", target).await?;

            // queries are supported
            assert_external_redirect_success(
                &web,
                "/std?search=foobar",
                "https://doc.rust-lang.org/stable/std/?search=foobar",
            )
            .await?;

            Ok(())
        })
    }

    #[test]
    fn double_slash_does_redirect_to_latest_version() {
        async_wrapper(|env| async move {
            env.fake_release()
                .await
                .name("bat")
                .version("0.2.0")
                .create()
                .await?;
            let web = env.web_app().await;
            web.assert_redirect("/bat//", "/bat/latest/bat/").await?;
            Ok(())
        })
    }

    #[test]
    fn binary_docs_redirect_to_crate() {
        async_wrapper(|env| async move {
            env.fake_release()
                .await
                .name("bat")
                .version("0.2.0")
                .binary(true)
                .create()
                .await?;
            let web = env.web_app().await;
            web.assert_redirect("/bat/0.2.0", "/crate/bat/0.2.0")
                .await?;
            web.assert_redirect("/bat/0.2.0/aarch64-unknown-linux-gnu", "/crate/bat/0.2.0")
                .await?;
            /* TODO: this should work (https://github.com/rust-lang/docs.rs/issues/603)
            assert_redirect("/bat/0.2.0/aarch64-unknown-linux-gnu/bat", "/crate/bat/0.2.0", web)?;
            assert_redirect("/bat/0.2.0/aarch64-unknown-linux-gnu/bat/", "/crate/bat/0.2.0/", web)?;
            */
            Ok(())
        })
    }

    #[test]
    fn can_view_source() {
        async_wrapper(|env| async move {
            env.fake_release()
                .await
                .name("regex")
                .version("0.3.0")
                .source_file("src/main.rs", br#"println!("definitely valid rust")"#)
                .create()
                .await?;

            let web = env.web_app().await;
            web.assert_success("/crate/regex/0.3.0/source/src/main.rs")
                .await?;
            web.assert_success("/crate/regex/0.3.0/source/").await?;
            web.assert_success("/crate/regex/0.3.0/source/src").await?;
            web.assert_success("/regex/0.3.0/src/regex/main.rs.html")
                .await?;
            Ok(())
        })
    }

    #[test]
    fn platform_dropdown_not_shown_with_no_targets() {
        async_wrapper(|env| async move {
            release("0.1.0", &env).await;
            let web = env.web_app().await;
            let text = web.get("/foo/0.1.0/foo").await?.text().await?;
            let platform = kuchikiki::parse_html()
                .one(text)
                .select(r#"ul > li > a[aria-label="Platform"]"#)
                .unwrap()
                .count();
            assert_eq!(platform, 0);

            // sanity check the test is doing something
            env.fake_release()
                .await
                .name("foo")
                .version("0.2.0")
                .add_platform("x86_64-unknown-linux-musl")
                .create()
                .await?;
            let text = web.assert_success("/foo/0.2.0/foo/").await?.text().await?;
            let platform = kuchikiki::parse_html()
                .one(text)
                .select(r#"ul > li > a[aria-label="Platform"]"#)
                .unwrap()
                .count();
            assert_eq!(platform, 1);
            Ok(())
        });
    }

    #[test]
    fn test_tabindex_is_present_on_topbar_crate_search_input() {
        async_wrapper(|env| async move {
            release("0.1.0", &env).await;
            let web = env.web_app().await;
            let text = web.assert_success("/foo/0.1.0/foo/").await?.text().await?;
            let tabindex = kuchikiki::parse_html()
                .one(text)
                .select(r#"#nav-search[tabindex="-1"]"#)
                .unwrap()
                .count();
            assert_eq!(tabindex, 1);
            Ok(())
        });
    }

    #[test]
    fn test_axum_redirect() {
        let response = axum_redirect("/something").unwrap().into_response();
        assert_eq!(response.status(), StatusCode::FOUND);
        assert_eq!(
            response.headers().get(http::header::LOCATION).unwrap(),
            "/something"
        );
        assert!(
            response
                .headers()
                .get(http::header::CACHE_CONTROL)
                .is_none()
        );
        assert!(response.extensions().get::<cache::CachePolicy>().is_none());
    }

    #[test]
    fn test_axum_redirect_cached() {
        let response = axum_cached_redirect("/something", cache::CachePolicy::NoCaching)
            .unwrap()
            .into_response();
        assert_eq!(response.status(), StatusCode::FOUND);
        assert_eq!(
            response.headers().get(http::header::LOCATION).unwrap(),
            "/something"
        );
        assert!(matches!(
            response.extensions().get::<cache::CachePolicy>().unwrap(),
            cache::CachePolicy::NoCaching,
        ))
    }

    #[test_case("without_leading_slash")]
    #[test_case("//with_double_leading_slash")]
    fn test_axum_redirect_failure(path: &str) {
        assert!(axum_redirect(path).is_err());
        assert!(axum_cached_redirect(path, cache::CachePolicy::NoCaching).is_err());
    }
}
