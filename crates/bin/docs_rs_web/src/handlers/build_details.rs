use crate::{
    cache::CachePolicy,
    error::{AxumNope, AxumResult},
    extractors::{DbConnection, Path, rustdoc::RustdocParams},
    impl_axum_webpage,
    match_release::match_version,
    metadata::MetaData,
    page::templates::{RenderBrands, RenderRegular, RenderSolid, filters},
};
use anyhow::Context as _;
use askama::Template;
use axum::{extract::State, response::IntoResponse};
use docs_rs_database::build::{Build, BuildLog, BuildLogKind, BuildState, build_log_filename};
use docs_rs_storage::AsyncStorage;
use docs_rs_types::{BuildId, BuildStatus};
use serde::Deserialize;
use std::sync::Arc;

#[derive(Template)]
#[template(path = "crate/build_details.html")]
#[derive(Debug)]
struct BuildDetailsPage {
    metadata: MetaData,
    build: Build,
    output: String,
    logs: Vec<BuildLog>,
    current_filename: Option<String>,
    params: RustdocParams,
}

impl_axum_webpage! { BuildDetailsPage }

// Used for template rendering.
impl BuildDetailsPage {
    pub(crate) fn use_direct_platform_links(&self) -> bool {
        true
    }
}

#[derive(Clone, Debug, Deserialize)]
pub(crate) struct BuildDetailsParams {
    pub(crate) id: String,
    pub(crate) filename: Option<String>,
}

pub(crate) async fn build_details_handler(
    params: RustdocParams,
    Path(build_params): Path<BuildDetailsParams>,
    mut conn: DbConnection,
    State(storage): State<Arc<AsyncStorage>>,
) -> AxumResult<impl IntoResponse> {
    let id = build_params
        .id
        .parse()
        .map(BuildId)
        .map_err(|_| AxumNope::BuildNotFound)?;

    let version = match_version(&mut conn, params.name(), params.req_version())
        .await?
        .assume_exact_name()?
        .into_canonical_req_version_or_else(|confirmed_name, version| {
            let params = params
                .clone()
                .with_name(confirmed_name)
                .with_req_version(version);
            AxumNope::Redirect(
                params.build_details_url(id, build_params.filename.as_deref()),
                CachePolicy::ForeverInCdn(confirmed_name.into()),
            )
        })?
        .into_version();

    let build = Build::find_for_release(&mut conn, params.name(), &version, id)
        .await?
        .ok_or(AxumNope::BuildNotFound)?;

    let metadata = MetaData::from_crate(
        &mut conn,
        params.name(),
        &version,
        Some(params.req_version().clone()),
    )
    .await?;
    let params = params.apply_metadata(&metadata);

    let (output, logs, current_filename) =
        if let Some(output) = build.fetch_legacy_output(&mut conn).await? {
            // legacy case, for old builds the build log was stored in the database.
            (output, Vec::new(), None)
        } else {
            let mut logs = build.registered_logs(&mut conn).await?;

            // NOTE: we want to give back the db connection to the pool
            // before we do the long S3 requests.
            drop(conn);

            if logs.is_empty() {
                logs = build.stored_logs(&storage).await?;
            }

            let current_filename = if let Some(filename) = build_params.filename {
                // if we have a given filename in the URL, we use that one.
                Some(filename)
            } else if let Some(default_target) = &metadata.default_target {
                // without a filename in the URL, we try to show the build log
                // for the default target, if we have one.
                let default_filename = build_log_filename(default_target, BuildLogKind::Html);
                logs.iter()
                    .any(|log| log.filename() == default_filename)
                    .then_some(default_filename)
            } else {
                // this can only happen when `releases.default_target` is NULL,
                // which is the case for in-progress builds or builds which errored
                // before we could determine the target.
                // For early failures we show the build's error instead.
                None
            };

            let output = if let Some(ref filename) = current_filename {
                let blob = build.fetch_log(&storage, filename).await?;
                String::from_utf8(blob.content.into()).context("non-utf8 build log")?
            } else {
                "".to_string()
            };

            (output, logs, current_filename)
        };

    Ok(BuildDetailsPage {
        metadata,
        build,
        output,
        logs,
        current_filename,
        params,
    }
    .into_response())
}

#[cfg(test)]
mod tests {
    use crate::testing::{
        AxumResponseTestExt, AxumRouterTestExt, TestEnvironment, TestEnvironmentExt as _,
        async_wrapper,
    };
    use docs_rs_test_fakes::{FakeBuild, fake_release_that_failed_before_build};
    use docs_rs_types::{BuildId, ReleaseId, SimpleBuildError, testing::V0_1};
    use kuchikiki::traits::TendrilSink;
    use test_case::test_case;

    fn get_all_log_links(page: &kuchikiki::NodeRef) -> Vec<(String, String)> {
        page.select("ul > li a.release")
            .unwrap()
            .map(|el| {
                let attributes = el.attributes.borrow();
                (
                    el.text_contents().trim().to_owned(),
                    attributes.get("href").unwrap().to_string(),
                )
            })
            .collect()
    }

    async fn build_ids_for_release(
        conn: &mut sqlx::PgConnection,
        release_id: ReleaseId,
    ) -> Vec<BuildId> {
        sqlx::query!(
            "SELECT id FROM builds WHERE rid = $1 ORDER BY id ASC",
            release_id as _
        )
        .fetch_all(conn)
        .await
        .unwrap()
        .into_iter()
        .map(|row| BuildId(row.id))
        .collect()
    }

    #[test]
    fn test_partial_build_result() {
        async_wrapper(|env| async move {
            let mut conn = env.async_conn().await?;
            let (_, build_id) = fake_release_that_failed_before_build(
                &mut conn,
                "foo",
                "0.1.0",
                SimpleBuildError("some random error".into()),
            )
            .await?;

            let page = kuchikiki::parse_html().one(
                env.web_app()
                    .await
                    .get(&format!("/crate/foo/0.1.0/builds/{build_id}"))
                    .await?
                    .error_for_status()?
                    .text()
                    .await?,
            );

            let info_text = page.select("pre").unwrap().next().unwrap().text_contents();

            assert!(info_text.contains("# error kind"), "{}", info_text);
            assert!(info_text.contains("SimpleBuildError"), "{}", info_text);

            assert!(info_text.contains("# pre-build errors"), "{}", info_text);
            assert!(info_text.contains("some random error"), "{}", info_text);

            Ok(())
        });
    }

    #[test]
    fn test_partial_build_result_plus_default_target_from_previous_build() {
        async_wrapper(|env| async move {
            let mut conn = env.async_conn().await?;
            let (release_id, build_id) = fake_release_that_failed_before_build(
                &mut conn,
                "foo",
                "0.1.0",
                SimpleBuildError("some random error".into()),
            )
            .await?;

            sqlx::query!(
                "UPDATE releases SET default_target = 'x86_64-unknown-linux-gnu' WHERE id = $1",
                release_id.0
            )
            .execute(&mut *conn)
            .await?;

            let page = kuchikiki::parse_html().one(
                env.web_app()
                    .await
                    .get(&format!("/crate/foo/0.1.0/builds/{build_id}"))
                    .await?
                    .error_for_status()?
                    .text()
                    .await?,
            );

            let info_text = page.select("pre").unwrap().next().unwrap().text_contents();

            assert!(info_text.contains("# error kind"), "{}", info_text);
            assert!(info_text.contains("SimpleBuildError"), "{}", info_text);

            assert!(info_text.contains("# pre-build errors"), "{}", info_text);
            assert!(info_text.contains("some random error"), "{}", info_text);

            Ok(())
        });
    }

    #[test]
    fn db_build_logs() {
        async_wrapper(|env| async move {
            env.fake_release()
                .await
                .name("foo")
                .version("0.1.0")
                .builds(vec![
                    FakeBuild::finished()
                        .no_s3_build_log()
                        .db_build_log("A build log")
                        .build(),
                ])
                .create()
                .await?;

            let web = env.web_app().await;

            let page = kuchikiki::parse_html().one(
                web.get("/crate/foo/0.1.0/builds")
                    .await?
                    .error_for_status()?
                    .text()
                    .await?,
            );

            let node = page.select("ul > li a.release").unwrap().next().unwrap();
            let url = {
                let attrs = node.attributes.borrow();
                attrs.get("href").unwrap().to_owned()
            };

            let page = kuchikiki::parse_html().one(web.get(&url).await?.text().await?);
            assert!(get_all_log_links(&page).is_empty());

            let log = page.select("pre").unwrap().next().unwrap().text_contents();

            assert!(log.contains("A build log"));

            Ok(())
        });
    }

    #[test]
    fn s3_build_logs() {
        async_wrapper(|env| async move {
            env.fake_release()
                .await
                .name("foo")
                .version("0.1.0")
                .builds(vec![
                    FakeBuild::finished()
                        .s3_build_log("A build log", true)
                        .build(),
                ])
                .create()
                .await?;

            let web = env.web_app().await;

            let page = kuchikiki::parse_html()
                .one(web.get("/crate/foo/0.1.0/builds").await?.text().await?);

            let node = page.select("ul > li a.release").unwrap().next().unwrap();
            let build_url = {
                let attrs = node.attributes.borrow();
                attrs.get("href").unwrap().to_owned()
            };

            let page = kuchikiki::parse_html().one(web.get(&build_url).await?.text().await?);

            let log = page.select("pre").unwrap().next().unwrap().text_contents();

            assert!(log.contains("A build log"));

            let all_log_links = get_all_log_links(&page);
            assert_eq!(
                all_log_links,
                vec![(
                    "x86_64-unknown-linux-gnu.txt".into(),
                    format!("{build_url}/x86_64-unknown-linux-gnu.txt")
                )]
            );

            // now get the log with the specific filename in the URL
            let log = kuchikiki::parse_html()
                .one(web.get(&all_log_links[0].1).await?.text().await?)
                .select("pre")
                .unwrap()
                .next()
                .unwrap()
                .text_contents();

            assert!(log.contains("A build log"));

            Ok(())
        });
    }

    #[test]
    fn s3_build_logs_multiple_targets() {
        async_wrapper(|env| async move {
            env.fake_release()
                .await
                .name("foo")
                .version("0.1.0")
                .builds(vec![
                    FakeBuild::finished()
                        .s3_build_log("A build log", true)
                        .build_log_for_other_target("other_target", "other target build log", true)
                        .build(),
                ])
                .create()
                .await?;

            let web = env.web_app().await;

            let page = kuchikiki::parse_html()
                .one(web.get("/crate/foo/0.1.0/builds").await?.text().await?);

            let node = page.select("ul > li a.release").unwrap().next().unwrap();
            let build_url = {
                let attrs = node.attributes.borrow();
                attrs.get("href").unwrap().to_owned()
            };

            let page = kuchikiki::parse_html().one(web.get(&build_url).await?.text().await?);

            let log = page.select("pre").unwrap().next().unwrap().text_contents();

            assert!(log.contains("A build log"));

            let mut all_log_links = get_all_log_links(&page);
            all_log_links.sort_unstable();
            assert_eq!(
                all_log_links,
                vec![
                    (
                        "other_target.txt".into(),
                        format!("{build_url}/other_target.txt")
                    ),
                    (
                        "x86_64-unknown-linux-gnu.txt".into(),
                        format!("{build_url}/x86_64-unknown-linux-gnu.txt"),
                    )
                ]
            );

            for (url, expected_content) in &[
                (&all_log_links[0].1, "other target build log"),
                (&all_log_links[1].1, "A build log"),
            ] {
                let other_log = kuchikiki::parse_html()
                    .one(web.get(url).await?.text().await?)
                    .select("pre")
                    .unwrap()
                    .next()
                    .unwrap()
                    .text_contents();

                assert!(other_log.contains(expected_content));
            }

            Ok(())
        });
    }

    #[test]
    fn both_build_logs() {
        async_wrapper(|env| async move {
            env.fake_release()
                .await
                .name("foo")
                .version("0.1.0")
                .builds(vec![
                    FakeBuild::finished()
                        .s3_build_log("A build log", true)
                        .db_build_log("Another build log")
                        .build(),
                ])
                .create()
                .await?;

            let web = env.web_app().await;

            let page = kuchikiki::parse_html().one(
                web.assert_success("/crate/foo/0.1.0/builds")
                    .await?
                    .text()
                    .await?,
            );

            let node = page.select("ul > li a.release").unwrap().next().unwrap();
            let url = {
                let attrs = node.attributes.borrow();
                attrs.get("href").unwrap().to_owned()
            };

            let page = kuchikiki::parse_html().one(web.get(&url).await?.text().await?);

            let log = page.select("pre").unwrap().next().unwrap().text_contents();

            // Relatively arbitrarily the DB is prioritised
            assert!(log.contains("Another build log"));

            Ok(())
        });
    }

    #[test_case("42")]
    #[test_case("nan")]
    fn non_existing_build(build_id: &str) {
        async_wrapper(|env| async move {
            env.fake_release()
                .await
                .name("foo")
                .version("0.1.0")
                .create()
                .await?;

            let res = env
                .web_app()
                .await
                .get(&format!("/crate/foo/0.1.0/builds/{build_id}"))
                .await?;
            assert_eq!(res.status(), 404);
            assert!(res.text().await?.contains("no such build"));

            Ok(())
        });
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn build_detail_via_latest() -> anyhow::Result<()> {
        let env = TestEnvironment::new().await?;
        let rid = env
            .fake_release()
            .await
            .name("foo")
            .version(V0_1)
            .create()
            .await?;

        let mut conn = env.async_conn().await?;
        let build_id = {
            let ids = build_ids_for_release(&mut conn, rid).await;
            assert_eq!(ids.len(), 1);
            ids[0]
        };

        env.web_app()
            .await
            .assert_success(&format!("/crate/foo/latest/builds/{build_id}"))
            .await?;

        Ok(())
    }
}
