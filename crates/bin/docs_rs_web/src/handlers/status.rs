use crate::{
    cache::CachePolicy,
    error::AxumResult,
    extractors::{DbConnection, Path},
    impl_axum_webpage,
    page::{
        templates::{RenderBrands, RenderSolid},
        warnings::{self, ActiveAbnormalities},
    },
    state::AppState,
};
use askama::Template;
use axum::{
    extract::State,
    response::{IntoResponse, Response as AxumResponse},
};
use docs_rs_build_queue::AsyncBuildQueue;
use docs_rs_database::service_config::{Abnormality, Alert};
use docs_rs_std_replacements::ReplacementDetails;
use docs_rs_types::{KrateName, Version};
use std::sync::Arc;

#[derive(Debug, Clone, PartialEq, Template)]
#[template(path = "core/about/status.html")]
struct AboutStatus {
    abnormalities: Vec<Abnormality>,
}

impl_axum_webpage!(
    AboutStatus,
    cache_policy = |_| CachePolicy::ShortInCdnAndBrowser
);

#[derive(Template)]
#[template(path = "header/abnormalities.html")]
#[derive(Debug, Clone)]
struct Abnormalities {
    abnormalities: ActiveAbnormalities,
}

impl_axum_webpage! {
    Abnormalities,
    cache_policy = |_| CachePolicy::LongerInCdnAndBrowser
}

pub(crate) async fn status_handler(
    State(build_queue): State<Arc<AsyncBuildQueue>>,
    mut conn: DbConnection,
) -> AxumResult<impl IntoResponse> {
    Ok(AboutStatus {
        abnormalities: warnings::load_abnormalities(&mut conn, &build_queue).await?,
    })
}

pub(crate) async fn abnormalities(
    State(build_queue): State<Arc<AsyncBuildQueue>>,
    mut conn: DbConnection,
) -> AxumResult<AxumResponse> {
    Ok(Abnormalities {
        abnormalities: warnings::load_abnormalities(&mut conn, &build_queue).await?,
    }
    .into_response())
}

/// subset of `rustsec::Advisory` that we
/// currently show in the crate-warnings.
///
/// So we don't have to clone the whole advisory.
struct AdvisoryWarning {
    id: String,
    title: String,
}

impl From<&docs_rs_rustsec::Advisory> for AdvisoryWarning {
    fn from(advisory: &docs_rs_rustsec::Advisory) -> Self {
        Self {
            id: advisory.id().to_string(),
            title: advisory.title().to_string(),
        }
    }
}

#[derive(Template)]
#[template(path = "header/crate_warnings.html")]
struct CrateWarnings {
    name: KrateName,
    replacement: Option<Arc<ReplacementDetails>>,
    unmaintained: Option<AdvisoryWarning>,
    unsound: Vec<AdvisoryWarning>,
    vulnerabilities: Vec<AdvisoryWarning>,
    cache_policy: CachePolicy,
}

impl_axum_webpage! {
    CrateWarnings,
    cache_policy = |page| page.cache_policy.clone()
}

/// Render crate warnings for insertion into the documentation topbar.
pub(crate) async fn crate_warnings(
    State(state): State<AppState>,
    Path((name, version)): Path<(KrateName, Version)>,
) -> AxumResult<impl IntoResponse> {
    // default cache policy for this endpoint.
    // Should be used:
    // - when we have results
    // - when we don't have results for that crate, but the database was loaded.
    let mut cache_policy = CachePolicy::LongerInCdnAndBrowser;

    let (unmaintained, unsound, vulnerabilities) =
        if let Some(database) = state.rustsec()?.database() {
            (
                database.find_unmaintained(&name, &version).map(Into::into),
                database
                    .find_unsound(&name, &version)
                    .map(Into::into)
                    .collect(),
                database
                    .find_vulnerabilities(&name, &version)
                    .map(Into::into)
                    .collect(),
            )
        } else {
            // when the database wasn't available, don't cache for long.
            cache_policy = CachePolicy::ShortInCdnAndBrowser;
            (None, Vec::new(), Vec::new())
        };

    let replacement = if let Some(database) = state.std_replacements()?.database() {
        database.get(&name).cloned()
    } else {
        // The first background refresh has not completed yet.
        cache_policy = CachePolicy::ShortInCdnAndBrowser;
        None
    };

    Ok(CrateWarnings {
        name,
        replacement,
        unmaintained,
        unsound,
        vulnerabilities,
        cache_policy,
    })
}

#[derive(Template)]
#[template(path = "header/alerts.html")]
#[derive(Debug, Clone)]
struct Alerts {
    alerts: Option<Alert>,
}

impl_axum_webpage! {
    Alerts,
    cache_policy = |_| CachePolicy::LongerInCdnAndBrowser
}

pub(crate) async fn alerts(mut conn: DbConnection) -> AxumResult<impl IntoResponse> {
    Ok(Alerts {
        alerts: warnings::load_alerts(&mut conn).await?,
    })
}

#[cfg(test)]
mod tests {
    use crate::{
        cache::CachePolicy,
        testing::{
            AxumResponseTestExt, AxumRouterTestExt, TestEnvironment, TestEnvironmentExt as _,
        },
    };
    use anyhow::Result;
    use axum_extra::headers::{AccessControlAllowOrigin, HeaderMapExt as _, Vary};
    use docs_rs_config::AppConfig as _;
    use docs_rs_database::service_config::{Abnormality, Alert, ConfigName, set_config};
    use docs_rs_headers::{Origin, X_FORWARDED_HOST};
    use docs_rs_rustsec::{RustsecClient, testing};
    use docs_rs_std_replacements::testing::{StdReplacementMockServer, std_replacement};
    use docs_rs_types::{KrateName, testing::V1};
    use docs_rs_uri::EscapedURI;
    use http::{StatusCode, header::ORIGIN};
    use kuchikiki::traits::TendrilSink;
    use std::{str::FromStr, sync::Arc};
    use test_case::test_case;

    const OWNED_ALLOC: KrateName = KrateName::from_static("owned-alloc");

    fn rustsec_client() -> Result<Arc<RustsecClient>> {
        Ok(Arc::new(testing::client([testing::unmaintained(
            &OWNED_ALLOC,
        )])?))
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn crate_warnings_renders_separate_menu_items() -> Result<()> {
        let std_server = StdReplacementMockServer::new()
            .await
            .mock()
            .replacement(OWNED_ALLOC, std_replacement("Use std"))
            .start()
            .await;

        let rustsec = rustsec_client()?;

        let env = TestEnvironment::builder()
            .std_replacements_config(std_server.config().build())
            .rustsec(rustsec)
            .build()
            .await?;

        let html = env
            .web_app()
            .await
            .get_with_headers("/-/partial/crate-warnings/owned-alloc/1.0.0/", |h| {
                h.typed_insert("https://owned-alloc.docs.rs".parse::<Origin>().unwrap());
            })
            .await?;
        assert_eq!(html.status(), StatusCode::OK);
        assert_eq!(
            html.headers().typed_get(),
            AccessControlAllowOrigin::try_from("https://owned-alloc.docs.rs").ok()
        );
        let html = html.text().await?;

        let page = kuchikiki::parse_html().one(format!("<ul>{html}</ul>"));
        let labels: Vec<_> = page
            .select("ul > li.crate-warning > a.warn")
            .unwrap()
            .map(|link| link.text_contents().trim().to_owned())
            .collect();

        assert_eq!(labels, ["Std alternative", "Unmaintained"]);
        assert_eq!(
            page.select("li.crate-warning + li.crate-warning")
                .unwrap()
                .count(),
            1
        );

        std_server.assert_async().await;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn crate_warnings_unmaintained_depends_on_version() -> Result<()> {
        let std_server = StdReplacementMockServer::new()
            .await
            .mock()
            .status_code(StatusCode::NOT_FOUND)
            .start()
            .await;

        let env = TestEnvironment::builder()
            .std_replacements_config(std_server.config().build())
            .rustsec(Arc::new(testing::client([
                testing::unmaintained_unaffected(&OWNED_ALLOC, ">= 1.0.0"),
            ])?))
            .build()
            .await?;

        let html = env
            .web_app()
            .await
            .assert_success("/-/partial/crate-warnings/owned-alloc/0.1.0/")
            .await?
            .text()
            .await?;
        assert!(html.contains("Unmaintained"));

        let html = env
            .web_app()
            .await
            .assert_success("/-/partial/crate-warnings/owned-alloc/1.0.0/")
            .await?
            .text()
            .await?;
        assert!(!html.contains("Unmaintained"));

        Ok(())
    }

    async fn crate_warnings_links(
        advisories: impl IntoIterator<Item = docs_rs_rustsec::Advisory>,
    ) -> Result<Vec<(String, String)>> {
        let std_server = StdReplacementMockServer::new()
            .await
            .mock()
            .status_code(StatusCode::NOT_FOUND)
            .start()
            .await;

        let env = TestEnvironment::builder()
            .std_replacements_config(std_server.config().build())
            .rustsec(Arc::new(testing::client(advisories)?))
            .build()
            .await?;

        let html = env
            .web_app()
            .await
            .assert_success("/-/partial/crate-warnings/owned-alloc/1.0.0/")
            .await?
            .text()
            .await?;

        let page = kuchikiki::parse_html().one(format!("<ul>{html}</ul>"));
        Ok(page
            .select("li.crate-warning > a.warn")
            .unwrap()
            .map(|link| {
                (
                    link.text_contents().trim().to_owned(),
                    link.attributes.borrow().get("href").unwrap().to_owned(),
                )
            })
            .collect())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn crate_warnings_renders_single_advisories_in_order() -> Result<()> {
        let unmaintained = testing::unmaintained(&OWNED_ALLOC);
        let unsound = testing::unsound(&OWNED_ALLOC);
        let vulnerability = testing::vulnerability(&OWNED_ALLOC);
        let link = |advisory: &docs_rs_rustsec::Advisory| {
            format!("https://rustsec.org/advisories/{}.html", advisory.id())
        };
        let expected = [
            ("Unmaintained".to_owned(), link(&unmaintained)),
            ("Unsound".to_owned(), link(&unsound)),
            ("Security advisory".to_owned(), link(&vulnerability)),
        ];

        assert_eq!(
            crate_warnings_links([vulnerability, unsound, unmaintained]).await?,
            expected
        );
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn crate_warnings_renders_multiple_vulnerabilities() -> Result<()> {
        assert_eq!(
            crate_warnings_links([
                testing::vulnerability(&OWNED_ALLOC),
                testing::vulnerability(&OWNED_ALLOC),
            ])
            .await?,
            [(
                "2 security advisories".to_owned(),
                "https://rustsec.org/packages/owned-alloc.html".to_owned()
            )]
        );
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn crate_warnings_caches_replacement_404() -> Result<()> {
        let std_server = StdReplacementMockServer::new()
            .await
            .mock()
            .status_code(StatusCode::NOT_FOUND)
            .start()
            .await;

        let env = TestEnvironment::builder()
            .std_replacements_config(std_server.config().build())
            .rustsec(rustsec_client()?)
            .build()
            .await?;

        let response = env
            .web_app()
            .await
            .assert_success("/-/partial/crate-warnings/owned-alloc/1.0.0/")
            .await?;

        response.assert_cache_control(CachePolicy::ShortInCdnAndBrowser, env.config());

        let html = response.text().await?;
        assert!(html.contains("Unmaintained"));
        assert!(!html.contains("Std alternative"));

        std_server.assert_async().await;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn crate_warnings_renders_rustsec_warning_when_replacements_are_unavailable() -> Result<()>
    {
        let std_server = StdReplacementMockServer::new()
            .await
            .mock()
            .replacement(OWNED_ALLOC, std_replacement("Use std"))
            .status_code(StatusCode::SERVICE_UNAVAILABLE)
            .start()
            .await;

        let env = TestEnvironment::builder()
            .std_replacements_config(std_server.config().build())
            .rustsec(rustsec_client()?)
            .build()
            .await?;

        let response = env
            .web_app()
            .await
            .assert_success("/-/partial/crate-warnings/owned-alloc/1.0.0/")
            .await?;

        response.assert_cache_control(CachePolicy::ShortInCdnAndBrowser, env.config());

        let html = response.text().await?;
        assert!(html.contains("Unmaintained"));
        assert!(!html.contains("Std alternative"));

        std_server.assert_async().await;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn alerts_partial_is_empty_without_alert() -> Result<()> {
        let env = TestEnvironment::new().await?;
        let web = env.web_app().await;
        let response = web
            .assert_success_cached(
                "/-/partial/alerts/",
                CachePolicy::LongerInCdnAndBrowser,
                env.config(),
            )
            .await?;
        let html = response.text().await?;

        assert!(html.trim().is_empty());
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn alerts_partial_renders_configured_html() -> Result<()> {
        let env = TestEnvironment::new().await?;
        let mut conn = env.async_conn().await?;
        set_config(
            &mut conn,
            ConfigName::Alert,
            Alert {
                alert_id: 123,
                text: "Scheduled <em>maintenance</em>. <a href=\"/details\">Learn more</a>".into(),
            },
        )
        .await?;
        drop(conn);

        let web = env.web_app().await;
        let page = kuchikiki::parse_html().one(
            web.assert_success_cached(
                "/-/partial/alerts/",
                CachePolicy::LongerInCdnAndBrowser,
                env.config(),
            )
            .await?
            .text()
            .await?,
        );

        let input = page.select_first("#docsrs-alert-input").unwrap();
        assert_eq!(input.attributes.borrow().get("data-id"), Some("123"));
        assert!(page.select_first("label[for='docsrs-alert-input']").is_ok());
        assert_eq!(
            page.select_first("#docsrs-alert em")
                .unwrap()
                .text_contents(),
            "maintenance"
        );
        assert_eq!(
            page.select_first("#docsrs-alert a[href='/details']")
                .unwrap()
                .text_contents(),
            "Learn more"
        );
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn abnormalities_partial_renders_configured_link() -> Result<()> {
        let env = TestEnvironment::new().await?;

        let mut conn = env.async_conn().await?;
        set_config(
            &mut conn,
            ConfigName::Abnormality,
            Abnormality {
                url: "https://example.com/maintenance"
                    .parse::<EscapedURI>()
                    .unwrap(),
                text: "Scheduled maintenance".into(),
                explanation: Some("Planned maintenance is in progress.".into()),
            },
        )
        .await?;

        let web = env.web_app().await;
        let page = kuchikiki::parse_html().one(
            web.assert_success_cached(
                "/-/partial/abnormalities/",
                CachePolicy::LongerInCdnAndBrowser,
                env.config(),
            )
            .await?
            .text()
            .await?,
        );
        let alert = page
            .select("a.pure-menu-link.warn")
            .unwrap()
            .next()
            .expect("missing abnormality");

        assert_eq!(
            alert.attributes.borrow().get("href"),
            Some("https://docs.rs/-/status/")
        );
        assert!(alert.text_contents().trim().is_empty());
        Ok(())
    }

    #[test_case("/-/partial/alerts/", "https://krate.docs.rs", true; "alerts")]
    #[test_case("/-/partial/abnormalities/", "https://krate.docs.rs", true; "abnormalities")]
    #[test_case("/-/partial/abnormalities/", "http://krate.docs.rs", false; "other scheme")]
    #[test_case("/-/partial/abnormalities/", "https://docs.rs", false; "apex is same-origin")]
    #[test_case("/-/partial/abnormalities/", "https://evil.example", false; "foreign origin")]
    #[tokio::test(flavor = "multi_thread")]
    async fn partials_allow_only_crate_subdomains(
        path: &str,
        origin: &'static str,
        allowed: bool,
    ) -> Result<()> {
        let env = TestEnvironment::new().await?;
        let response = env
            .web_app()
            .await
            .get_with_headers(path, |h| {
                h.typed_insert(origin.parse::<Origin>().unwrap());
            })
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().typed_get(),
            allowed.then(|| AccessControlAllowOrigin::try_from(origin).unwrap())
        );
        let vary = response.headers().typed_get::<Vary>().unwrap();
        assert_eq!(
            vary.iter_strs().collect::<Vec<_>>(),
            [ORIGIN.as_str(), X_FORWARDED_HOST.as_str()]
        );
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn abnormalities_partial_renders_queue_alert() -> Result<()> {
        let mut queue_config = docs_rs_build_queue::Config::test_config()?;
        queue_config.length_warning_threshold = 1;
        let env = TestEnvironment::builder()
            .build_queue_config(queue_config)
            .build()
            .await?;
        let queue = env.build_queue()?.clone();

        for idx in 0..2 {
            let name = KrateName::from_str(&format!("queued-crate-{idx}"))?;
            queue.add_crate(&name, &V1, 0.into()).await?;
        }

        let web = env.web_app().await;
        let page = kuchikiki::parse_html().one(
            web.assert_success_cached(
                "/-/partial/abnormalities/",
                CachePolicy::LongerInCdnAndBrowser,
                env.config(),
            )
            .await?
            .text()
            .await?,
        );
        let alert = page
            .select("a.pure-menu-link.warn")
            .unwrap()
            .next()
            .expect("missing queue alert");

        assert_eq!(
            alert.attributes.borrow().get("href"),
            Some("https://docs.rs/-/status/")
        );
        assert!(alert.text_contents().trim().is_empty());
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn about_status_page_renders_abnormality_details() -> Result<()> {
        let env = TestEnvironment::new().await?;

        let mut conn = env.async_conn().await?;
        set_config(
            &mut conn,
            ConfigName::Abnormality,
            Abnormality {
                url: "https://example.com/maintenance"
                    .parse::<EscapedURI>()
                    .unwrap(),
                text: "Scheduled maintenance".into(),
                explanation: Some("Planned maintenance is in progress.".into()),
            },
        )
        .await?;
        drop(conn);

        let web = env.web_app().await;
        let page = kuchikiki::parse_html().one(
            web.assert_success_cached(
                "/-/status/",
                CachePolicy::ShortInCdnAndBrowser,
                env.config(),
            )
            .await?
            .text()
            .await?,
        );

        let body_text = page.text_contents();
        assert!(body_text.contains("Scheduled maintenance"));
        assert!(body_text.contains("Planned maintenance is in progress."));

        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn about_status_page_shows_no_abnormalities_when_clean() -> Result<()> {
        let env = TestEnvironment::new().await?;
        let web = env.web_app().await;

        let page = kuchikiki::parse_html().one(
            web.assert_success_cached(
                "/-/status/",
                CachePolicy::ShortInCdnAndBrowser,
                env.config(),
            )
            .await?
            .text()
            .await?,
        );

        let body_text = page.text_contents();
        assert!(body_text.contains("No abnormalities detected currently."));
        assert_eq!(
            page.select(".about h3").unwrap().count(),
            0,
            "should not render any abnormality headings"
        );

        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn about_status_page_renders_html_explanation() -> Result<()> {
        let env = TestEnvironment::new().await?;

        let mut conn = env.async_conn().await?;
        set_config(
            &mut conn,
            ConfigName::Abnormality,
            Abnormality {
                url: "https://example.com/maintenance"
                    .parse::<EscapedURI>()
                    .unwrap(),
                text: "Scheduled maintenance".into(),
                explanation: Some(
                    "Planned maintenance is <em>in progress</em>. See <a href=\"/details\">details</a>.".into(),
                ),
            },
        )
        .await?;
        drop(conn);

        let web = env.web_app().await;
        let html = web
            .assert_success_cached(
                "/-/status/",
                CachePolicy::ShortInCdnAndBrowser,
                env.config(),
            )
            .await?
            .text()
            .await?;
        let page = kuchikiki::parse_html().one(html.clone());

        // The <em> tag should be rendered as an actual HTML element, not escaped.
        assert!(
            html.contains("<em>in progress</em>"),
            "HTML in explanation should be rendered unescaped"
        );

        // The <a> tag should be rendered as an actual link.
        let link = page
            .select(".about p a[href='/details']")
            .unwrap()
            .next()
            .expect("explanation should contain a rendered <a> link");
        assert!(link.text_contents().contains("details"));

        Ok(())
    }
}
