use crate::{
    error::AxumNope, extractors::RequestedHost, middleware::csp::Csp, page::templates::TemplateData,
};
use axum::{
    body::Body,
    extract::{Request as AxumRequest, State},
    middleware::Next,
    response::{IntoResponse, Response as AxumResponse},
};
use futures_util::future::{BoxFuture, FutureExt};
use http::header::CONTENT_LENGTH;
use std::sync::Arc;

pub(crate) trait AddCspNonce: IntoResponse {
    fn render_with_request_context(
        &mut self,
        csp_nonce: String,
        requested_host: RequestedHost,
    ) -> askama::Result<String>;
}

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
        impl $crate::page::web_page::AddCspNonce for $page {
            #[tracing::instrument(skip_all, fields(template = std::any::type_name::<Self>()))]
            fn render_with_request_context(
                &mut self,
                csp_nonce: String,
                requested_host: $crate::extractors::RequestedHost,
            ) -> askama::Result<String> {
                let values = [
                    (
                        "csp_nonce",
                        Box::new(csp_nonce) as Box<dyn std::any::Any>,
                    ),
                    (
                        "requested_host",
                        Box::new(requested_host) as Box<dyn std::any::Any>,
                    ),
                ];
                self.render_with_values(&values)
            }
        }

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
                    template: std::sync::Arc::new(Box::new(self)),
                    cpu_intensive_rendering,
                });
                response
            }
        }
    };
}

/// adding this to the axum response extensions will lead
/// to the template being rendered, adding the csp_nonce to
/// the context.
#[derive(Clone)]
pub(crate) struct DelayedTemplateRender {
    pub template: Arc<Box<dyn AddCspNonce + Send + Sync>>,
    pub cpu_intensive_rendering: bool,
}

fn render_response(
    mut response: AxumResponse,
    templates: Arc<TemplateData>,
    csp_nonce: String,
    requested_host: RequestedHost,
) -> BoxFuture<'static, AxumResponse> {
    async move {
        if let Some(render) = response.extensions_mut().remove::<DelayedTemplateRender>() {
            let DelayedTemplateRender {
                template,
                cpu_intensive_rendering,
            } = render;
            let mut template = Arc::into_inner(template).unwrap();
            let csp_nonce_clone = csp_nonce.clone();
            let requested_host_clone = requested_host.clone();

            let result: Result<String, anyhow::Error> = if cpu_intensive_rendering {
                templates
                    .render_in_threadpool(move || {
                        template
                            .render_with_request_context(csp_nonce_clone, requested_host_clone)
                            .map_err(|err| err.into())
                    })
                    .await
            } else {
                template
                    .render_with_request_context(csp_nonce_clone, requested_host_clone)
                    .map_err(|err| err.into())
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
                            csp_nonce,
                            requested_host,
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

    let response = next.run(req).await;

    render_response(response, templates, csp_nonce, requested_host).await
}
