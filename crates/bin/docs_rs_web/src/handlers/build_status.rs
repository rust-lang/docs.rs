use crate::{
    cache::CachePolicy,
    error::{AxumNope, AxumResult},
    extractors::{DbConnection, rustdoc::RustdocParams},
    match_release::match_version,
};
use axum::{Json, extract::Extension, response::IntoResponse};

pub(crate) async fn status_handler(
    params: RustdocParams,
    mut conn: DbConnection,
) -> AxumResult<impl IntoResponse> {
    let matched_release = match_version(&mut conn, params.name(), params.req_version())
        .await?
        .into_exactly_named_or_else(|corrected_name, req_version| {
            AxumNope::Redirect(
                params
                    .clone()
                    .with_name(corrected_name.clone())
                    .with_req_version(req_version)
                    .build_status_url(),
                CachePolicy::ForeverInCdn(corrected_name.into()),
            )
        })?
        .into_canonical_req_version_or_else(|confirmed_name, version| {
            AxumNope::Redirect(
                params.clone().with_req_version(version).build_status_url(),
                CachePolicy::ForeverInCdn(confirmed_name.into()),
            )
        })?;

    let rustdoc_status = matched_release.rustdoc_status();
    let name = matched_release.name.clone();
    let version = matched_release.into_version();

    Ok((
        Extension(CachePolicy::ForeverInCdn(params.name().into())),
        Json(serde_json::json!({
            "name": name,
            "version": version.to_string(),
            "doc_status": rustdoc_status,
        })),
    ))
}

#[cfg(test)]
mod tests {
    use crate::{
        cache::CachePolicy,
        testing::{AxumResponseTestExt, AxumRouterTestExt, TestEnvironmentExt as _, async_wrapper},
    };
    use axum::{body::Body, http::Request};
    use axum_extra::headers::{HeaderMapExt as _, Vary};
    use docs_rs_headers::X_FORWARDED_HOST;
    use docs_rs_types::{KrateName, ReqVersion};
    use reqwest::StatusCode;
    use std::str::FromStr as _;
    use test_case::test_case;
    use tower::ServiceExt as _;

    #[test_case("latest")]
    #[test_case("0.1")]
    #[test_case("0.1.0")]
    #[test_case("=0.1.0"; "exact_version")]
    fn status(req_version: &str) {
        async_wrapper(|env| async move {
            let req_version: ReqVersion = req_version.parse()?;

            env.fake_release()
                .await
                .name("foo")
                .version("0.1.0")
                .create()
                .await?;

            let response = env
                .web_app()
                .await
                .get_and_follow_redirects(&format!("/crate/foo/{req_version}/status.json"))
                .await?;
            response.assert_cache_control(
                CachePolicy::ForeverInCdn(KrateName::from_str("foo")?.into()),
                env.config(),
            );
            assert_eq!(response.headers()["access-control-allow-origin"], "*");
            assert_eq!(response.status(), StatusCode::OK);
            let value: serde_json::Value = serde_json::from_str(&response.text().await?)?;

            assert_eq!(
                value,
                serde_json::json!({
                    "name": "foo",
                    "version": "0.1.0",
                    "doc_status": true,
                })
            );

            Ok(())
        });
    }

    #[test]
    fn redirect_latest() {
        async_wrapper(|env| async move {
            env.fake_release()
                .await
                .name("foo")
                .version("0.1.0")
                .create()
                .await?;

            let web = env.web_app().await;
            let redirect = web
                .assert_redirect("/crate/foo/*/status.json", "/crate/foo/latest/status.json")
                .await?;
            redirect.assert_cache_control(
                CachePolicy::ForeverInCdn(KrateName::from_str("foo")?.into()),
                env.config(),
            );
            assert_eq!(redirect.headers()["access-control-allow-origin"], "*");

            Ok(())
        });
    }

    #[test_case("0.1")]
    #[test_case("~0.1"; "semver")]
    fn redirect(req_version: &str) {
        async_wrapper(|env| async move {
            let req_version: ReqVersion = req_version.parse()?;

            env.fake_release()
                .await
                .name("foo")
                .version("0.1.0")
                .create()
                .await?;

            let web = env.web_app().await;
            let redirect = web
                .assert_redirect(
                    &format!("/crate/foo/{req_version}/status.json"),
                    "/crate/foo/0.1.0/status.json",
                )
                .await?;
            redirect.assert_cache_control(
                CachePolicy::ForeverInCdn(KrateName::from_str("foo")?.into()),
                env.config(),
            );
            assert_eq!(redirect.headers()["access-control-allow-origin"], "*");

            Ok(())
        });
    }

    #[test_case("latest")]
    #[test_case("0.1")]
    #[test_case("0.1.0")]
    #[test_case("=0.1.0"; "exact_version")]
    fn failure(req_version: &str) {
        async_wrapper(|env| async move {
            let req_version: ReqVersion = req_version.parse()?;

            env.fake_release()
                .await
                .name("foo")
                .version("0.1.0")
                .build_result_failed()
                .create()
                .await?;

            let response = env
                .web_app()
                .await
                .get_and_follow_redirects(&format!("/crate/foo/{req_version}/status.json"))
                .await?;
            response.assert_cache_control(
                CachePolicy::ForeverInCdn(KrateName::from_str("foo")?.into()),
                env.config(),
            );
            assert_eq!(response.headers()["access-control-allow-origin"], "*");
            assert_eq!(response.status(), StatusCode::OK);
            let value: serde_json::Value = serde_json::from_str(&response.text().await?)?;

            assert_eq!(
                value,
                serde_json::json!({
                    "name": "foo",
                    "version": "0.1.0",
                    "doc_status": false,
                })
            );

            Ok(())
        });
    }

    #[test]
    fn redirect_corrected_name() {
        async_wrapper(|env| async move {
            env.fake_release()
                .await
                .name("foo-bar")
                .version("0.1.0")
                .create()
                .await?;

            let web = env.web_app().await;
            let redirect = web
                .assert_redirect(
                    "/crate/foo_bar/latest/status.json",
                    "/crate/foo-bar/latest/status.json",
                )
                .await?;
            redirect.assert_cache_control(
                CachePolicy::ForeverInCdn(KrateName::from_str("foo-bar")?.into()),
                env.config(),
            );
            assert_eq!(redirect.headers()["access-control-allow-origin"], "*");

            Ok(())
        });
    }

    #[test]
    fn cors_preflight() {
        async_wrapper(|env| async move {
            let response = env
                .web_app()
                .await
                .oneshot(
                    Request::options("/crate/foo/latest/status.json")
                        .header("origin", "https://crates.io")
                        .header("access-control-request-method", "GET")
                        .header("access-control-request-headers", "sentry-trace")
                        .body(Body::empty())?,
                )
                .await?;

            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.headers()["access-control-allow-origin"], "*");
            assert_eq!(response.headers()["access-control-allow-headers"], "*");
            // the CORS layer must not split the CDN cache by origin.
            let vary = response.headers().typed_get::<Vary>().unwrap();
            assert_eq!(
                vary.iter_strs().collect::<Vec<_>>(),
                [X_FORWARDED_HOST.as_str()]
            );

            Ok(())
        });
    }

    // crate not found
    #[test_case("bar", "0.1")]
    #[test_case("bar", "0.1.0")]
    // version not found
    #[test_case("foo", "=0.1.0"; "exact_version")]
    #[test_case("foo", "0.2")]
    #[test_case("foo", "0.2.0")]
    // invalid semver
    #[test_case("foo", "0,1")]
    #[test_case("foo", "0,1,0")]
    fn not_found(krate: &str, req_version: &str) {
        async_wrapper(|env| async move {
            env.fake_release()
                .await
                .name("foo")
                .version("0.1.1")
                .create()
                .await?;

            let response = env
                .web_app()
                .await
                .get_and_follow_redirects(&format!("/crate/{krate}/{req_version}/status.json"))
                .await?;
            response.assert_cache_control(CachePolicy::NoCaching, env.config());
            assert_eq!(response.headers()["access-control-allow-origin"], "*");
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
            Ok(())
        });
    }
}
