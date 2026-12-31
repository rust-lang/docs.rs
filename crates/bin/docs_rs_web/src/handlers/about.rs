use crate::{
    cache::{CachePolicy, SURROGATE_KEY_DOCSRS_STATIC},
    error::{AxumErrorPage, AxumResult},
    extractors::{DbConnection, Path},
    impl_axum_webpage,
    page::templates::{RenderBrands, RenderSolid, filters},
};
use askama::Template;
use axum::{extract::State, http::StatusCode, response::IntoResponse};
use docs_rs_build_limits::Limits;
use docs_rs_context::Context;
use docs_rs_database::build_servers::BuildServerReport;
use std::sync::Arc;

#[derive(Template)]
#[template(path = "core/about/builds.html")]
#[derive(Debug, Clone, PartialEq, Eq)]
struct AboutBuilds {
    /// Build servers that pinged recently
    build_servers: Vec<BuildServerReport>,
    /// The default crate build limits
    limits: Limits,
    /// Just for the template, since this isn't shared with AboutPage
    active_tab: &'static str,
}

impl_axum_webpage!(
    AboutBuilds,
    // NOTE: potential future improvement: serve a special surrogate key, and
    // purge that after we updated the local toolchain.
    cache_policy = |_| CachePolicy::ShortInCdnAndBrowser,
);

pub(crate) async fn about_builds_handler(
    mut conn: DbConnection,
    State(context): State<Arc<Context>>,
) -> AxumResult<impl IntoResponse> {
    let build_servers = BuildServerReport::list_active(&mut conn).await?;

    Ok(AboutBuilds {
        build_servers,
        limits: Limits::from_config(context.config().build_limits()?),
        active_tab: "builds",
    })
}

macro_rules! about_page {
    ($ty:ident, $template:literal) => {
        #[derive(Template)]
        #[template(path = $template)]
        struct $ty;

        impl_axum_webpage! {
            $ty,
            cache_policy = |_| CachePolicy::ForeverInCdn(SURROGATE_KEY_DOCSRS_STATIC.into())
        }
    };
}

about_page!(AboutPage, "core/about/index.html");
about_page!(AboutPageBadges, "core/about/badges.html");
about_page!(AboutPageMetadata, "core/about/metadata.html");
about_page!(AboutPageRedirection, "core/about/redirections.html");
about_page!(AboutPageDownload, "core/about/download.html");
about_page!(AboutPageRustdocJson, "core/about/rustdoc-json.html");

pub(crate) async fn about_handler(subpage: Option<Path<String>>) -> AxumResult<impl IntoResponse> {
    let subpage = match subpage {
        Some(subpage) => subpage.0,
        None => "index".to_string(),
    };

    let response = match &subpage[..] {
        "about" | "index" => AboutPage.into_response(),
        "badges" => AboutPageBadges.into_response(),
        "metadata" => AboutPageMetadata.into_response(),
        "redirections" => AboutPageRedirection.into_response(),
        "download" => AboutPageDownload.into_response(),
        "rustdoc-json" => AboutPageRustdocJson.into_response(),
        _ => {
            let msg = "This /about page does not exist. \
                Perhaps you are interested in <a href=\"https://github.com/rust-lang/docs.rs/tree/master/templates/core/about\">creating</a> it?";
            let page = AxumErrorPage {
                title: "The requested page does not exist",
                message: msg.into(),
                status: StatusCode::NOT_FOUND,
                recovery: Vec::new(),
                cache_policy: Some(CachePolicy::ForeverInCdn(
                    SURROGATE_KEY_DOCSRS_STATIC.into(),
                )),
            };
            page.into_response()
        }
    };
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{
        AxumResponseTestExt as _, AxumRouterTestExt, TestEnvironment, TestEnvironmentExt as _,
    };
    use anyhow::Result;

    #[tokio::test(flavor = "multi_thread")]
    async fn about_page() -> Result<()> {
        let env = TestEnvironment::new().await?;
        let web = env.web_app().await;
        for file in std::fs::read_dir("templates/core/about")? {
            use std::ffi::OsStr;

            let file_path = file?.path();
            if file_path.extension() != Some(OsStr::new("html"))
                || file_path.file_stem() == Some(OsStr::new("index"))
                || file_path.file_stem() == Some(OsStr::new("status"))
            {
                continue;
            }
            let filename = file_path.file_stem().unwrap().to_str().unwrap();
            let path = format!("/about/{filename}");
            let response = web.assert_success(&path).await?;

            if filename == "builds" {
                response.assert_cache_control(CachePolicy::ShortInCdnAndBrowser, env.config());
            } else {
                response.assert_cache_control(
                    CachePolicy::ForeverInCdn(SURROGATE_KEY_DOCSRS_STATIC.into()),
                    env.config(),
                );
            }
        }
        web.assert_success("/about").await?;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn about_builds_lists_build_servers() -> Result<()> {
        let env = TestEnvironment::new().await?;
        let mut conn = env.async_conn().await?;

        BuildServerReport::builder("builder-1")
            .rustc_version("rustc 1.97.0-nightly (abcdef123 2026-12-18)".parse()?)
            .sandbox_image("ghcr.io/rust-lang/crates-build-env/linux@sha256:61361fe0a1c2aabbccddeeff00112233445566778899aabbccddeeff00112233")
            .sandbox_image_revision("15458c19cf5eeadd48989c35dac7cd3664360390")
            .sandbox_image_repository("https://github.com/rust-lang/crates-build-env")
            .max_build_memory(docs_rs_types::ByteSize::gib(6))
            .send(&mut conn)
        .await?;

        let html = env
            .web_app()
            .await
            .assert_success("/about/builds")
            .await?
            .text()
            .await?;

        assert!(html.contains("builder-1"));
        assert!(html.contains(r#"title="Last seen "#));
        assert!(html.contains("1.97.0-nightly (2026-12-18)"));
        assert!(html.contains("linux@sha256:61361fe0a1c2<"));
        assert!(html.contains("<td>6.4 GB</td>"));
        assert!(html.contains(
            r#"(<code><a href="https://github.com/rust-lang/crates-build-env/commit/15458c19cf5eeadd48989c35dac7cd3664360390">15458c1</a></code>)"#
        ));

        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn nonexistent_about_page_is_cached() -> Result<()> {
        let env = TestEnvironment::new().await?;
        let response = env.web_app().await.get("/about/does-not-exist").await?;

        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        response.assert_cache_control(
            CachePolicy::ForeverInCdn(SURROGATE_KEY_DOCSRS_STATIC.into()),
            env.config(),
        );

        Ok(())
    }
}
