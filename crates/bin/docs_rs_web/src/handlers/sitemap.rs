use crate::{
    error::{AxumNope, AxumResult},
    extractors::{DbConnection, Path},
    impl_axum_webpage,
    page::templates::filters,
};
use askama::Template;
use async_stream::stream;
use axum::{
    body::{Body, Bytes},
    extract::Query,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use axum_extra::{TypedHeader, headers::ContentType};
use bytes::BytesMut;
use docs_rs_mimes as mimes;
use docs_rs_types::timestamp;
use futures_util::{StreamExt as _, pin_mut, stream::BoxStream};
use jiff::{Timestamp, civil::Date, tz::TimeZone};
use jiff_sqlx::ToSqlx as _;
use rand::seq::SliceRandom as _;
use serde::Deserialize;
use std::{iter, sync::LazyLock};
use tracing::{Span, error};
use tracing_futures::Instrument as _;

pub(crate) const RECENT_SITEMAP_DAYS: u64 = 7;

/// sitemap index
#[derive(Template)]
#[template(path = "core/sitemap/index.xml")]
#[derive(Debug, Clone, PartialEq, Eq)]
struct SitemapIndex {
    sitemaps: Vec<String>,
}

impl_axum_webpage! {
    SitemapIndex,
    content_type = "application/xml",
}

/// bucket for all crates with single-character names, like `1/` in the crates.io index.
const SINGLE_CHAR_BUCKET: &str = "1";

/// all sitemap buckets, sorted.
///
/// Inspired by the crates.io index folder layout: `1` for single-character names,
/// otherwise the first two characters of the normalized name.
/// If a bucket ever gets close to the 50k URL limit, split further the same way the
/// index does (e.g. `se/rd`).
///
/// static: on prod nearly all of these buckets have crates, and it avoids a full-table query.
pub(crate) static ALL_BUCKETS: LazyLock<Vec<String>> = LazyLock::new(|| {
    iter::once(SINGLE_CHAR_BUCKET.to_string())
        .chain(('a'..='z').flat_map(|first| {
            // second chars of normalized names, in byte order so the list stays sorted
            iter::once('-')
                .chain('0'..='9')
                .chain('a'..='z')
                .map(move |second| format!("{first}{second}"))
        }))
        .collect()
});

#[derive(Debug, Deserialize)]
#[serde(default)]
pub(crate) struct IndexParams {
    /// link to `/sitemap-*.xml` instead of `/-/sitemap/`
    root: bool,
    letters: bool,
    recent: bool,
    random: bool,
    /// maximum number of linked sitemaps, applied after `random`
    limit: Option<usize>,
}

impl Default for IndexParams {
    fn default() -> Self {
        Self {
            root: false,
            letters: true,
            recent: true,
            random: false,
            limit: None,
        }
    }
}

pub(crate) async fn sitemapindex_handler(Query(params): Query<IndexParams>) -> impl IntoResponse {
    let letters = ALL_BUCKETS.iter().filter(|_| params.letters).map(|bucket| {
        if params.root {
            format!("https://docs.rs/sitemap-{bucket}.xml")
        } else {
            format!("https://docs.rs/-/sitemap/{bucket}/sitemap.xml")
        }
    });
    let recent = (0..RECENT_SITEMAP_DAYS)
        .filter(|_| params.recent)
        .map(|days_ago| {
            if params.root {
                format!("https://docs.rs/sitemap-recent-{days_ago}.xml")
            } else {
                format!("https://docs.rs/-/sitemap/recent/{days_ago}/sitemap.xml")
            }
        });

    let mut sitemaps: Vec<String> = letters.chain(recent).collect();
    if params.random {
        sitemaps.shuffle(&mut rand::rng());
    }
    if let Some(limit) = params.limit {
        sitemaps.truncate(limit);
    }

    SitemapIndex { sitemaps }
}

#[derive(Template)]
#[template(path = "core/sitemap/_item.xml")]
#[derive(Debug, Clone, PartialEq, Eq)]
struct SitemapItem {
    crate_name: String,
    target_name: String,
    last_build_time: Timestamp,
}

impl SitemapItem {
    fn last_modified(&self) -> String {
        self.last_build_time
            // On Aug 27 2022 we added `<link rel="canonical">` to all pages,
            // so they should all get recrawled if they haven't been since then.
            .max(timestamp(2022, 8, 28, 0, 0, 0))
            .to_string()
    }
}

/// Current date in UTC.
fn today() -> Date {
    TimeZone::UTC.to_datetime(Timestamp::now()).date()
}

const SITEMAP_HEADER: &[u8] = br#"<?xml version="1.0" encoding="UTF-8"?>
<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">
"#;

const SITEMAP_FOOTER: &[u8] = b"</urlset>\n";

const SITEMAP_CHUNK_SIZE: usize = 64 * 1024;

type SitemapQueryStream<'a> = BoxStream<'a, Result<SitemapItem, sqlx::Error>>;

fn stream_sitemap<Query>(mut conn: DbConnection, query: Query) -> impl IntoResponse
where
    Query: for<'a> FnOnce(&'a mut DbConnection) -> SitemapQueryStream<'a> + Send + 'static,
{
    let stream_span = Span::current();
    let stream = stream!({
        let mut urls: usize = 0;
        let mut streamed_bytes: usize = SITEMAP_HEADER.len();

        yield Ok(Bytes::from_static(SITEMAP_HEADER));

        let mut buf = BytesMut::with_capacity(SITEMAP_CHUNK_SIZE);
        let result = query(&mut conn);
        pin_mut!(result);
        while let Some(item) = result.next().await {
            let item = match item {
                Ok(item) => item,
                Err(err) => {
                    error!(?err, "error fetching row from database");
                    yield Err(AxumNope::InternalError(err.into()));
                    break;
                }
            };

            match item.render_into(&mut buf) {
                Ok(_) => {
                    // `_item.xml` renders two URLs per crate
                    urls += 2;
                    if buf.len() >= SITEMAP_CHUNK_SIZE {
                        streamed_bytes += buf.len();
                        yield Ok(buf.split().freeze());
                    }
                }
                Err(err) => {
                    error!(?err, "error when rendering sitemap item xml");
                    yield Err(AxumNope::InternalError(err.into()));
                    break;
                }
            }
        }

        if !buf.is_empty() {
            streamed_bytes += buf.len();
            yield Ok(buf.freeze());
        }

        streamed_bytes += SITEMAP_FOOTER.len();
        yield Ok(Bytes::from_static(SITEMAP_FOOTER));

        if urls > 50_000 || streamed_bytes > 50 * 1024 * 1024 {
            // alert when sitemap limits are reached
            // https://developers.google.com/search/docs/crawling-indexing/sitemaps/build-sitemap#general-guidelines
            error!(urls, streamed_bytes, "sitemap limits exceeded");
        }
    })
    .instrument(stream_span);

    (
        StatusCode::OK,
        TypedHeader(ContentType::from(mimes::APPLICATION_XML.clone())),
        Body::from_stream(stream),
    )
}

pub(crate) async fn sitemap_handler(
    Path(bucket): Path<String>,
    conn: DbConnection,
) -> AxumResult<Response> {
    if ALL_BUCKETS
        .binary_search_by(|b| b.as_str().cmp(&bucket))
        .is_err()
    {
        return Err(AxumNope::ResourceNotFound);
    }

    if bucket == SINGLE_CHAR_BUCKET {
        // crate names always start with a letter
        let names: Vec<String> = ('a'..='z').map(String::from).collect();
        Ok(stream_sitemap(conn, move |conn| {
            Box::pin(
                sqlx::query_as!(
                    SitemapItem,
                    r#"SELECT crates.name as "crate_name",
                              -- when we have rustdoc_status=true, both these fields are always filled,
                              -- so forcing them as non-option is ok.
                              releases.target_name as "target_name!",
                              release_build_status.last_build_time as "last_build_time!"
                         FROM crates
                         INNER JOIN releases ON crates.latest_version_id = releases.id
                         INNER JOIN release_build_status ON release_build_status.rid = releases.id
                         WHERE
                             rustdoc_status = true AND
                             normalize_crate_name(crates.name) = ANY($1)
                          "#,
                    &names,
                )
                .fetch(&mut **conn),
            )
        })
        .into_response())
    } else {
        Ok(stream_sitemap(conn, move |conn| {
            Box::pin(
                sqlx::query_as!(
                    SitemapItem,
                    r#"SELECT crates.name as "crate_name",
                          -- when we have rustdoc_status=true, both these fields are always filled,
                          -- so forcing them as non-option is ok.
                          releases.target_name as "target_name!",
                          release_build_status.last_build_time as "last_build_time!"
                     FROM crates
                     INNER JOIN releases ON crates.latest_version_id = releases.id
                     INNER JOIN release_build_status ON release_build_status.rid = releases.id
                     WHERE
                         rustdoc_status = true AND
                         -- uses `crates_sitemap_bucket_idx`
                         left(normalize_crate_name(crates.name), 2) = $1
                      "#,
                    bucket,
                )
                .fetch(&mut **conn),
            )
        })
        .into_response())
    }
}

/// `day` is either a number of days ago, or a date.
///
/// The index only lists the days-ago URLs: they are stable, so crawlers that rarely
/// refetch the index still see new builds. Dates stay for URLs crawlers already know.
pub(crate) async fn recent_sitemap_handler(
    Path(day): Path<String>,
    conn: DbConnection,
) -> AxumResult<impl IntoResponse> {
    let date = match day.parse::<u32>() {
        Ok(days_ago) => jiff::Span::new()
            .try_days(days_ago)
            .ok()
            .and_then(|days| today().checked_sub(days).ok())
            .ok_or(AxumNope::ResourceNotFound)?,
        Err(_) => day
            .parse::<Date>()
            .map_err(|err| AxumNope::BadRequest(err.into()))?,
    };

    let start_of = |date: Date| TimeZone::UTC.to_timestamp(date.at(0, 0, 0, 0));
    let day_start = start_of(date).map_err(|_| AxumNope::ResourceNotFound)?;
    let day_end = date
        .tomorrow()
        .and_then(start_of)
        .map_err(|_| AxumNope::ResourceNotFound)?;

    Ok(stream_sitemap(conn, move |conn| {
        Box::pin(
            sqlx::query_as!(
                SitemapItem,
                r#"SELECT crates.name as "crate_name",
                          -- when we have rustdoc_status=true, both these fields are always filled,
                          -- so forcing them as non-option is ok.
                          releases.target_name as "target_name!",
                          release_build_status.last_build_time as "last_build_time!"
                     FROM crates
                     INNER JOIN releases ON crates.latest_version_id = releases.id
                     INNER JOIN release_build_status ON release_build_status.rid = releases.id
                     WHERE
                         releases.rustdoc_status = true AND
                         release_build_status.last_build_time >= $1 AND
                         release_build_status.last_build_time < $2
                     ORDER BY release_build_status.last_build_time DESC
                      "#,
                day_start.to_sqlx(),
                day_end.to_sqlx(),
            )
            .fetch(&mut **conn),
        )
    }))
}

#[cfg(test)]
mod tests {
    use super::{RECENT_SITEMAP_DAYS, today};
    use crate::testing::{
        AxumResponseTestExt, AxumRouterTestExt, TestEnvironment, TestEnvironmentExt as _,
    };
    use anyhow::Result;
    use axum::http::StatusCode;
    use docs_rs_types::timestamp;
    use jiff::ToSpan as _;
    use jiff_sqlx::ToSqlx as _;
    use test_case::test_case;

    #[test]
    fn buckets_sorted() {
        // the buckets need to be sorted because we want to use
        // `slice::binary_search_by`.
        assert!(super::ALL_BUCKETS.is_sorted());
    }

    /// fetch a sitemap and check it doesn't contain literal escape sequences.
    async fn sitemap(web: &impl AxumRouterTestExt, path: &str) -> Result<String> {
        let content = web.assert_success(path).await?.text().await?;
        assert!(!content.contains("\\n"), "escaped newline in {path}");
        Ok(content)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn sitemap_index_buckets() -> Result<()> {
        let env = TestEnvironment::new().await?;
        let content = sitemap(&env.web_app().await, "/sitemap.xml").await?;

        for bucket in ["1", "so", "a-", "z9"] {
            assert!(content.contains(&format!("https://docs.rs/-/sitemap/{bucket}/sitemap.xml")));
        }
        assert!(!content.contains("https://docs.rs/-/sitemap/s/sitemap.xml"));
        assert_eq!(
            content.matches("<sitemap>").count(),
            super::ALL_BUCKETS.len() + RECENT_SITEMAP_DAYS as usize
        );
        Ok(())
    }

    #[test_case("", 963 + 7, "/-/sitemap/so/sitemap.xml"; "default")]
    #[test_case("?root=true", 963 + 7, "/sitemap-so.xml"; "root")]
    #[test_case("?root=true&letters=false", 7, "/sitemap-recent-0.xml"; "only recent")]
    #[test_case("?recent=false", 963, "/-/sitemap/so/sitemap.xml"; "only letters")]
    #[test_case("?letters=false&recent=false", 0, ""; "nothing")]
    #[test_case("?limit=3", 3, "/-/sitemap/a-/sitemap.xml"; "limit")]
    #[test_case("?random=true", 963 + 7, "/-/sitemap/so/sitemap.xml"; "random")]
    #[tokio::test(flavor = "multi_thread")]
    async fn sitemap_index_params(query: &str, count: usize, contains: &str) -> Result<()> {
        let env = TestEnvironment::new().await?;
        let content = sitemap(&env.web_app().await, &format!("/sitemap.xml{query}")).await?;

        assert_eq!(content.matches("<sitemap>").count(), count);
        assert!(content.contains(contains), "{content}");
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn sitemap_index_random_order() -> Result<()> {
        let env = TestEnvironment::new().await?;
        let web = env.web_app().await;

        // with 970 entries, two equal shuffles are practically impossible
        assert_ne!(
            sitemap(&web, "/sitemap.xml?random=true").await?,
            sitemap(&web, "/sitemap.xml?random=true").await?
        );
        Ok(())
    }

    #[test_case("/sitemap-so.xml")]
    #[test_case("/sitemap-recent-0.xml")]
    #[tokio::test(flavor = "multi_thread")]
    async fn sitemap_at_root(path: &str) -> Result<()> {
        let env = TestEnvironment::new().await?;
        env.fake_release().await.name("some_crate").create().await?;

        let content = sitemap(&env.web_app().await, path).await?;
        assert!(content.contains("docs.rs/some_crate/"));
        Ok(())
    }

    #[test_case(0, true; "today")]
    #[test_case(1, true; "yesterday")]
    #[test_case(RECENT_SITEMAP_DAYS - 1, true; "oldest")]
    #[test_case(RECENT_SITEMAP_DAYS, false; "too old")]
    #[tokio::test(flavor = "multi_thread")]
    async fn sitemap_index_recent(days_ago: u64, listed: bool) -> Result<()> {
        let env = TestEnvironment::new().await?;
        let content = sitemap(&env.web_app().await, "/sitemap.xml").await?;

        assert_eq!(
            content.contains(&format!(
                "https://docs.rs/-/sitemap/recent/{days_ago}/sitemap.xml"
            )),
            listed
        );
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn sitemap_index_without_dated_recent() -> Result<()> {
        let env = TestEnvironment::new().await?;
        let content = sitemap(&env.web_app().await, "/sitemap.xml").await?;

        // dated URLs are only served for crawlers that already know them
        assert!(!content.contains(&format!(
            "https://docs.rs/-/sitemap/recent/{}/sitemap.xml",
            today()
        )));
        Ok(())
    }

    #[test_case("a")]
    #[test_case("2")]
    #[test_case("abc")]
    #[test_case("a_")]
    #[test_case("Ab")]
    #[test_case("1a")]
    #[test_case("A")]
    #[test_case("")]
    #[tokio::test(flavor = "multi_thread")]
    async fn sitemap_invalid_buckets(invalid_bucket: &str) -> Result<()> {
        let env = TestEnvironment::new().await?;
        let web = env.web_app().await;

        assert_eq!(
            web.get(&format!("/-/sitemap/{invalid_bucket}/sitemap.xml"))
                .await?
                .status(),
            StatusCode::NOT_FOUND
        );

        Ok(())
    }

    #[test_case("so", &["some_random_crate", "Some-Other_Crate", "so"]; "letters, case and separators")]
    #[test_case("1", &["s"]; "single char")]
    #[test_case("a-", &["a-b", "a_c"]; "dash and underscore")]
    #[test_case("z9", &["z9x"]; "digit")]
    #[test_case("za", &[]; "empty")]
    #[tokio::test(flavor = "multi_thread")]
    async fn sitemap_bucket(bucket: &str, expected: &[&str]) -> Result<()> {
        const CRATES: &[&str] = &[
            "some_random_crate",
            "Some-Other_Crate",
            "so",
            "s",
            "a-b",
            "a_c",
            "ab",
            "z9x",
        ];
        const FAILED: &str = "some_random_crate_that_failed";

        let env = TestEnvironment::new().await?;
        for name in CRATES {
            env.fake_release().await.name(*name).create().await?;
        }
        env.fake_release()
            .await
            .name(FAILED)
            .build_result_failed()
            .create()
            .await?;

        let content = sitemap(
            &env.web_app().await,
            &format!("/-/sitemap/{bucket}/sitemap.xml"),
        )
        .await?;

        for name in CRATES.iter().chain(&[FAILED]) {
            assert_eq!(
                content.contains(&format!("docs.rs/{name}/")),
                expected.contains(name),
                "{name} in bucket {bucket}"
            );
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn sitemap_max_age() -> Result<()> {
        let env = TestEnvironment::new().await?;
        let web = env.web_app().await;
        let db = env.pool()?;

        let ts = timestamp(2020, 1, 1, 0, 0, 0);

        env.fake_release()
            .await
            .name("some_random_crate")
            .release_time(ts)
            .create()
            .await?;

        sqlx::query!(
            r#"UPDATE release_build_status
                   SET last_build_time = $1
                   FROM releases
                   INNER JOIN crates ON crates.id = releases.crate_id
                   WHERE release_build_status.rid = releases.id
                     AND crates.name = $2"#,
            ts.to_sqlx(),
            "some_random_crate",
        )
        .execute(&mut *db.get_async().await?)
        .await?;

        let content = sitemap(&web, "/-/sitemap/so/sitemap.xml").await?;
        assert!(content.contains("2022-08-28T00:00:00Z"));
        Ok(())
    }

    #[test_case(0, false, true; "today")]
    #[test_case(0, true, true; "today dated")]
    #[test_case(1, false, false; "yesterday")]
    #[test_case(1, true, false; "yesterday dated")]
    #[test_case(100_000, false, false; "far past")]
    #[test_case(100_000, true, false; "far past dated")]
    #[tokio::test(flavor = "multi_thread")]
    async fn sitemap_recent(days_ago: i64, dated: bool, listed: bool) -> Result<()> {
        let env = TestEnvironment::new().await?;
        let web = env.web_app().await;

        env.fake_release()
            .await
            .name("recent_sitemap_crate")
            .create()
            .await?;
        env.fake_release()
            .await
            .name("recent_sitemap_crate_failed")
            .build_result_failed()
            .create()
            .await?;

        let day = if dated {
            (today() - days_ago.days()).to_string()
        } else {
            days_ago.to_string()
        };
        let content = sitemap(&web, &format!("/-/sitemap/recent/{day}/sitemap.xml")).await?;
        assert_eq!(content.contains("recent_sitemap_crate/"), listed);
        assert!(!content.contains("recent_sitemap_crate_failed"));

        Ok(())
    }

    #[test_case("invalid-date", StatusCode::BAD_REQUEST)]
    #[test_case("2024-13-40", StatusCode::BAD_REQUEST)]
    #[test_case("-1", StatusCode::BAD_REQUEST)]
    #[test_case("9999999999", StatusCode::BAD_REQUEST; "beyond u32")]
    #[test_case("4294967295", StatusCode::NOT_FOUND; "u32 max days ago")]
    #[tokio::test(flavor = "multi_thread")]
    async fn sitemap_recent_invalid(day: &str, expected: StatusCode) -> Result<()> {
        let env = TestEnvironment::new().await?;

        assert_eq!(
            env.web_app()
                .await
                .get(&format!("/-/sitemap/recent/{day}/sitemap.xml"))
                .await?
                .status(),
            expected
        );
        Ok(())
    }
}
