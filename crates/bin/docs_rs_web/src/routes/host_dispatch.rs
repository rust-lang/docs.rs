use crate::{config::ApexUrl, extractors::RequestedHost};
use axum::{
    Extension, Router as AxumRouter, extract::Request as AxumHttpRequest,
    response::Response as AxumResponse,
};
use http::StatusCode;
use std::convert::Infallible;
use tower::{ServiceExt as _, steer::Steer, util::BoxCloneService};
use tracing::debug;

/// The whole web app: parses the requested host, then serves the apex or the subdomain router.
pub(crate) type HostDispatchService = BoxCloneService<AxumHttpRequest, AxumResponse, Infallible>;

const MAIN: usize = 0;
const SUBDOMAIN: usize = 1;
const INVALID_HOST: usize = 2;

/// Why the requested host couldn't be parsed.
#[derive(Clone)]
struct InvalidHost(String);

/// Serves `main_router` for the apex and `subdomain_router` for crate subdomains.
pub(crate) fn host_dispatch(
    main_router: AxumRouter,
    subdomain_router: AxumRouter,
    apex_url: Option<ApexUrl>,
) -> HostDispatchService {
    // this router has no middleware, so nothing would render an error page: answer in plain text.
    let invalid_host = AxumRouter::new().fallback(
        |Extension(InvalidHost(reason)): Extension<InvalidHost>| async move {
            (StatusCode::BAD_REQUEST, reason)
        },
    );

    Steer::new(
        [main_router, subdomain_router, invalid_host],
        |request: &AxumHttpRequest, _: &[AxumRouter]| match request
            .extensions()
            .get::<RequestedHost>()
        {
            Some(host) if host.subdomain().is_some() => SUBDOMAIN,
            Some(_) => MAIN,
            None => INVALID_HOST,
        },
    )
    .map_request(move |mut request: AxumHttpRequest| {
        match RequestedHost::from_request(request.uri(), request.headers(), apex_url.as_ref()) {
            Ok(host) => {
                request.extensions_mut().insert(host);
            }
            Err(err) => {
                let reason = format!("{err:#}");
                // no request tracing here either, so this is the only trace of the 400.
                debug!(reason, "invalid host");
                request.extensions_mut().insert(InvalidHost(reason));
            }
        }
        request
    })
    .boxed_clone()
}

/// Serves `router` for the apex & crate subdomains, like the real app with `https://docs.rs`.
#[cfg(test)]
pub(crate) fn host_dispatch_for_test(router: AxumRouter) -> HostDispatchService {
    host_dispatch(router.clone(), router, Some(ApexUrl::test()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::AxumResponseTestExt;
    use axum::{body::Body, routing::get};
    use http::{Request, header::HOST};
    use test_case::test_case;

    #[test_case(Some(ApexUrl::test()), "krate.docs.rs", StatusCode::OK, "subdomain: krate"; "subdomain")]
    #[test_case(Some(ApexUrl::test()), "docs.rs", StatusCode::OK, "main"; "apex")]
    #[test_case(None, "krate.docs.rs", StatusCode::OK, "main"; "subdomains disabled")]
    #[test_case(Some(ApexUrl::test()), "bad/host", StatusCode::BAD_REQUEST, "invalid host header: invalid HTTP header"; "invalid host")]
    #[tokio::test]
    async fn dispatches_by_host(apex: Option<ApexUrl>, host: &str, status: StatusCode, body: &str) {
        let main_router = AxumRouter::new().route("/", get(|| async { "main" }));
        let subdomain_router = AxumRouter::new().route(
            "/",
            get(|host: RequestedHost| async move {
                format!("subdomain: {}", host.subdomain().unwrap())
            }),
        );
        let request = Request::builder()
            .uri("/")
            .header(HOST, host)
            .body(Body::empty())
            .unwrap();

        let response = host_dispatch(main_router, subdomain_router, apex)
            .oneshot(request)
            .await
            .unwrap();
        assert_eq!(response.status(), status);
        assert_eq!(response.text().await.unwrap(), body);
    }
}
