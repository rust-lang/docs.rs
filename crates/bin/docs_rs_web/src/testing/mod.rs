pub(crate) mod axum_helpers;
pub(crate) mod headers;
mod test_env;

pub(crate) use axum_helpers::{AxumResponseTestExt, AxumRouterTestExt, assert_cache_headers_eq};
pub(crate) use test_env::{TestEnvironment, TestEnvironmentExt};

use crate::routes::host_dispatch::host_dispatch_for_test;
use anyhow::Context as _;
use axum::{Extension, Router, extract::FromRequestParts, routing::get};
use axum_extra::headers::HeaderMapExt as _;
use docs_rs_headers::{
    Host,
    testing::{APEX_HOST, SUBDOMAIN_HOST},
};
use http::HeaderMap;
use kuchikiki::traits::TendrilSink as _;
use std::{collections::BTreeMap, rc::Rc, sync::Arc};
use tokio::runtime;

pub(crate) fn on_apex(headers: &mut HeaderMap) {
    headers.typed_insert(Host::from(APEX_HOST));
}

pub(crate) fn on_subdomain(headers: &mut HeaderMap) {
    headers.typed_insert(Host::from(SUBDOMAIN_HOST));
}

/// legacy async wrapper, too much `.expect`.
/// Use `tokio::test`.
pub(crate) fn async_wrapper<F, Fut>(f: F)
where
    F: FnOnce(Rc<TestEnvironment>) -> Fut,
    Fut: Future<Output = anyhow::Result<()>>,
{
    let runtime = runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("failed to initialize runtime");

    let env = Rc::new(
        runtime
            .block_on(TestEnvironment::new())
            .expect("failed to initialize test environment"),
    );

    runtime.block_on(f(env.clone())).expect("test failed");
}

/// Requests `path` with `headers` through the host dispatch, and returns the `T` extracted
/// on `route`.
pub(crate) async fn extract<T>(
    route: &str,
    path: &str,
    headers: impl FnOnce(&mut HeaderMap),
) -> anyhow::Result<T>
where
    T: FromRequestParts<()> + Send + Sync + 'static,
{
    // the handler hands the value back in the response extensions, which have to be `Clone`.
    let app = host_dispatch_for_test(Router::new().route(
        route,
        get(|value: T| async move { Extension(Arc::new(value)) }),
    ));
    let mut response = app
        .get_with_headers(path, headers)
        .await?
        .error_for_status()?;
    response
        .extensions_mut()
        .remove::<Arc<T>>()
        .and_then(Arc::into_inner)
        .context("no extracted value in the response")
}

/// Fetch a rustdoc page, then the lazy-loaded crate dropdown it points to.
pub(crate) async fn crate_details_menu(
    env: &TestEnvironment,
    path: &str,
) -> anyhow::Result<String> {
    let page = env
        .web_app()
        .await
        .get(path)
        .await?
        .error_for_status()?
        .text()
        .await?;
    let url = kuchikiki::parse_html()
        .one(page)
        .select_first("#crate-details-menu")
        .expect("missing crate details menu")
        .attributes
        .borrow()
        .get("data-url")
        .expect("data-url")
        .to_string();
    env.web_app()
        .await
        .get(&url)
        .await?
        .error_for_status()?
        .text()
        .await
}

/// The decoded OpenGraph and twitter `<meta>` tags, by `property` or `name`.
pub(crate) fn opengraph_tags(html: &str) -> BTreeMap<String, String> {
    let mut tags = BTreeMap::new();
    for element in kuchikiki::parse_html()
        .one(html)
        .select("head > meta[content]")
        .unwrap()
    {
        let attributes = element.attributes.borrow();
        let Some(name) = attributes
            .get("property")
            .or_else(|| attributes.get("name"))
            .filter(|name| name.starts_with("og:") || name.starts_with("twitter:"))
        else {
            continue;
        };
        let previous = tags.insert(
            name.to_owned(),
            attributes.get("content").unwrap().to_owned(),
        );
        assert!(previous.is_none(), "duplicate {name}");
    }
    tags
}
