use crate::{
    config::Config,
    error::AxumNope,
    extractors::RequestedHost,
    middleware::csp::Csp,
    page::templates::{Globals, TemplateData},
};
use askama::DynTemplate;
use axum::{
    body::Body,
    extract::{Request as AxumRequest, State},
    middleware::Next,
    response::{IntoResponse, Response as AxumResponse},
};
use futures_util::future::{BoxFuture, FutureExt};
use http::header::CONTENT_LENGTH;
use std::sync::Arc;
use tracing::info_span;

#[macro_export]
macro_rules! impl_axum_webpage {
    (
        $page:ty
        $(, status = $status:expr)?
        $(, content_type = $content_type:expr)?
        $(, cache_policy  = $cache_policy:expr)?
        $(, cpu_intensive_rendering = $cpu_intensive_rendering:expr)?
        $(,)?
    ) => {
        impl axum::response::IntoResponse for $page
        {
            fn into_response(self) -> ::axum::response::Response {
                // set a default content type, eventually override from the page
                #[allow(unused_mut, unused_assignments)]
                let mut ct: &'static str = ::mime::TEXT_HTML_UTF_8.as_ref();
                $(
                    ct = $content_type;
                )?

                #[allow(unused_mut, unused_assignments)]
                let mut cpu_intensive_rendering = false;
                $(
                    cpu_intensive_rendering = $cpu_intensive_rendering;
                )?

                let mut response = ::axum::http::Response::builder()
                    .header(::axum::http::header::CONTENT_TYPE, ct)
                    $(
                        .status({
                            let status: fn(&$page) -> ::axum::http::StatusCode = $status;
                            (status)(&self)
                        })
                    )?
                    // this empty body will be replaced in `render_templates_middleware` using
                    // the data from `DelayedTemplateRender` below.
                    .body(::axum::body::Body::empty())
                    .unwrap();

                $(
                    response.extensions_mut().insert({
                        let cache_policy: fn(&$page) -> $crate::cache::CachePolicy = $cache_policy;
                        (cache_policy)(&self)
                    });
                )?

                response.extensions_mut().insert($crate::page::web_page::DelayedTemplateRender {
                    template: std::sync::Arc::new(self),
                    template_name: std::any::type_name::<$page>(),
                    cpu_intensive_rendering,
                });
                response
            }
        }
    };
}

/// adding this to the axum response extensions will lead
/// to the template being rendered with the [`Globals`].
#[derive(Clone)]
pub(crate) struct DelayedTemplateRender {
    pub template: Arc<dyn DynTemplate + Send + Sync>,
    pub template_name: &'static str,
    pub cpu_intensive_rendering: bool,
}

fn render_response(
    mut response: AxumResponse,
    templates: Arc<TemplateData>,
    globals: Globals,
) -> BoxFuture<'static, AxumResponse> {
    async move {
        if let Some(render) = response.extensions_mut().remove::<DelayedTemplateRender>() {
            let DelayedTemplateRender {
                template,
                template_name,
                cpu_intensive_rendering,
            } = render;
            let render = move |globals: &Globals| {
                let _span = info_span!("render_template", template = template_name).entered();
                template.dyn_render_with_values(globals).map_err(Into::into)
            };

            let result: Result<String, anyhow::Error> = if cpu_intensive_rendering {
                let globals = globals.clone();
                templates
                    .render_in_threadpool(move || render(&globals))
                    .await
            } else {
                render(&globals)
            };

            let rendered = match result {
                Ok(content) => content,
                Err(err) => {
                    if response.status().is_server_error() {
                        // avoid infinite loop if error.html somehow fails to load
                        panic!("error while serving error page: {err:?}");
                    } else {
                        return render_response(
                            AxumNope::InternalError(err).into_response(),
                            templates,
                            globals,
                        )
                        .await;
                    }
                }
            };
            let content_length = rendered.len();
            *response.body_mut() = Body::from(rendered);
            response
                .headers_mut()
                .insert(CONTENT_LENGTH, content_length.into());
            response
        } else {
            response
        }
    }
    .boxed()
}

pub(crate) async fn render_templates_middleware(
    State(templates): State<Arc<TemplateData>>,
    State(config): State<Arc<Config>>,
    requested_host: RequestedHost,
    req: AxumRequest,
    next: Next,
) -> AxumResponse {
    let csp_nonce = req
        .extensions()
        .get::<Arc<Csp>>()
        .expect("csp request extension not found")
        .nonce()
        .to_owned();

    let globals = Globals {
        csp_nonce,
        requested_host,
        config,
    };

    let response = next.run(req).await;

    render_response(response, templates, globals).await
}

#[cfg(test)]
mod tests {
    use crate::{
        Config,
        testing::{
            AxumResponseTestExt, AxumRouterTestExt, TestEnvironment, TestEnvironmentExt as _,
        },
    };
    use anyhow::Result;
    use http::header::CONTENT_SECURITY_POLICY;
    use kuchikiki::traits::TendrilSink as _;
    use test_case::test_case;

    const FIRST: &str = "/first.js";
    const SECOND: &str = "https://example.com/second.js";

    #[test_case("/about", &[Some(FIRST), Some(SECOND)]; "normal page")]
    #[test_case("/does/not/exist", &[Some(FIRST), Some(SECOND)]; "error page")]
    // rustdoc pages load this in an iframe, and already have the scripts themselves.
    #[test_case("/-/storage-change-detection.html", &[None]; "only its own inline script")]
    #[tokio::test(flavor = "multi_thread")]
    async fn head_scripts_come_first_and_are_allowed_by_csp(
        path: &str,
        expected: &[Option<&str>],
    ) -> Result<()> {
        let env = TestEnvironment::builder()
            .config(
                Config::builder()
                    .test_config()?
                    .head_scripts([FIRST.parse()?, SECOND.parse()?])
                    .build(),
            )
            .build()
            .await?;

        let response = env.web_app().await.get(path).await?;
        let csp = response.headers()[CONTENT_SECURITY_POLICY]
            .to_str()?
            .to_owned();
        assert!(csp.contains("; worker-src blob:"), "{csp}");

        let scripts: Vec<_> = kuchikiki::parse_html()
            .one(response.text().await?)
            .select("script")
            .unwrap()
            .take(2)
            .map(|script| {
                let attributes = script.attributes.borrow();
                let nonce = attributes.get("nonce").unwrap();
                assert!(csp.contains(&format!("'nonce-{nonce}'")), "{csp}");
                attributes.get("src").map(ToOwned::to_owned)
            })
            .collect();
        let scripts: Vec<_> = scripts.iter().map(Option::as_deref).collect();
        assert_eq!(scripts, expected);
        Ok(())
    }
}
