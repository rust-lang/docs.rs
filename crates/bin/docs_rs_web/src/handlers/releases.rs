//! Releases web handlersrelease

use crate::{
    Config,
    cache::CachePolicy,
    error::{AxumNope, AxumResult},
    extractors::{DbConnection, Path, rustdoc::RustdocParams},
    handlers::{axum_redirect, rustdoc::OfficialCrateDescription},
    impl_axum_webpage,
    match_release::match_version,
    metrics::WebMetrics,
    middleware::csp::Csp,
    page::templates::{RenderBrands, RenderRegular, RenderSolid, filters},
};
use anyhow::{Context as _, Result, anyhow};
use askama::Template;
use axum::{
    Extension,
    extract::{Query, State},
    response::{IntoResponse, Response as AxumResponse},
};
use base64::{Engine, engine::general_purpose::STANDARD as b64};
use docs_rs_build_queue::{AsyncBuildQueue, QueuedCrate};
use docs_rs_database::service_config::{ConfigName, DocumentationStatistics, get_config};
use docs_rs_registry_api::{self as registry_api, RegistryApi};
use docs_rs_types::{Duration, KrateName, Priority, ReqVersion, Version};
use docs_rs_uri::encode_url_path;
use futures_util::stream::TryStreamExt;
use http::StatusCode;
use jiff::Timestamp;
use serde::Deserialize;
use sqlx::Row;
use std::{
    collections::{BTreeMap, HashMap},
    str,
    sync::Arc,
};
use strum::IntoEnumIterator;
use tracing::{error, trace, warn};
use url::Url;

/// Number of release in home page
const RELEASES_IN_HOME: i64 = 15;
/// Releases in /releases page
const RELEASES_IN_RELEASES: i64 = 30;
/// Releases in recent releases feed
const RELEASES_IN_FEED: i64 = 150;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    pub(crate) name: KrateName,
    pub(crate) version: Version,
    pub(crate) description: Option<String>,
    pub(crate) target_name: Option<String>,
    pub(crate) rustdoc_status: bool,
    pub(crate) build_time: Option<Timestamp>,
    pub(crate) release_time: Option<Timestamp>,
    pub(crate) stars: i32,
    pub(crate) has_unyanked_releases: Option<bool>,
}

impl Release {
    pub fn rustdoc_params(&self) -> RustdocParams {
        RustdocParams::new(self.name.clone())
            .with_req_version(self.version.clone())
            .with_maybe_target_name(self.target_name.clone())
    }

    fn time_info(&self, ty: &ReleaseType) -> Option<TimeInfo> {
        let build_time = self.build_time.map(|time| TimeInfo {
            time,
            label: "Docs built",
        });
        let release_time = self.release_time.map(|time| TimeInfo {
            time,
            label: "Published",
        });

        // return preferred timestamp, falling back to other one if it's empty
        if ty.prefer_doc_build_time() {
            build_time.or(release_time)
        } else {
            release_time.or(build_time)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TimeInfo {
    time: Timestamp,
    label: &'static str,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, Default)]
pub(crate) enum Order {
    #[default]
    ReleaseTime,
    GithubStars,
    RecentFailures,
    FailuresByGithubStars,
}

pub(crate) async fn get_releases(
    conn: &mut sqlx::PgConnection,
    page: i64,
    limit: i64,
    order: Order,
    latest_only: bool,
) -> Result<Vec<Release>> {
    let offset = (page - 1) * limit;

    // WARNING: it is _crucial_ that this always be hard-coded and NEVER be user input
    let (ordering, filter_failed): (&'static str, _) = match order {
        Order::ReleaseTime => ("releases.release_time", false),
        Order::GithubStars => ("repositories.stars", false),
        Order::RecentFailures => ("release_build_status.last_build_time", true),
        Order::FailuresByGithubStars => ("repositories.stars", true),
    };

    let query = format!(
        r#"SELECT crates.name,
            releases.version as "version: Version",
            releases.description,
            releases.target_name,
            releases.rustdoc_status,
            release_build_status.last_build_time,
            repositories.stars,
            releases.release_time
        FROM crates
        {1}
        INNER JOIN release_build_status ON releases.id = release_build_status.rid
        LEFT JOIN repositories ON releases.repository_id = repositories.id
        WHERE
            ((NOT $3) OR (release_build_status.build_status = 'failure' AND releases.is_library = TRUE))
            AND {0} IS NOT NULL AND
            release_build_status.build_status != 'in_progress'

        ORDER BY {0} DESC
        LIMIT $1 OFFSET $2"#,
        ordering,
        if latest_only {
            "INNER JOIN releases ON crates.latest_version_id = releases.id"
        } else {
            "INNER JOIN releases ON crates.id = releases.crate_id"
        }
    );

    Ok(sqlx::query(sqlx::AssertSqlSafe(query))
        .bind(limit)
        .bind(offset)
        .bind(filter_failed)
        .fetch(conn)
        .map_ok(|row| Release {
            name: row.get(0),
            version: row.get(1),
            description: row.get(2),
            target_name: row.get(3),
            rustdoc_status: row.get::<Option<bool>, _>(4).unwrap_or(false),
            build_time: row
                .get::<Option<jiff_sqlx::Timestamp>, _>(5)
                .map(jiff_sqlx::Timestamp::to_jiff),
            release_time: row
                .get::<Option<jiff_sqlx::Timestamp>, _>(7)
                .map(jiff_sqlx::Timestamp::to_jiff),
            stars: row.get::<Option<i32>, _>(6).unwrap_or(0),
            has_unyanked_releases: None,
        })
        .try_collect()
        .await?)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ReleaseStatus {
    Available(Release),
    External(&'static OfficialCrateDescription),
    /// Only contains the crate name.
    NotAvailable(KrateName),
}

struct SearchResult {
    pub results: Vec<ReleaseStatus>,
    pub prev_page: Option<registry_api::SearchCursor>,
    pub next_page: Option<registry_api::SearchCursor>,
}

/// Get the search results for a crate search query
///
/// This delegates to the crates.io search API.
async fn get_search_results(
    conn: &mut sqlx::PgConnection,
    registry: &RegistryApi,
    cursor: registry_api::SearchCursor,
) -> Result<SearchResult, registry_api::Error> {
    let registry_api::Search { crates, meta } = registry.search(&cursor).await?;

    let names = Arc::new(
        crates
            .into_iter()
            .map(|krate| {
                krate
                    .name
                    .parse::<KrateName>()
                    .expect("results from crates.io always pass the check")
            })
            .collect::<Vec<_>>(),
    );

    // now we're trying to get the docs.rs data for the crates
    // returned by the search.
    // Docs.rs might not know about crates or `max_version` shortly after
    // they were published on crates.io, or while the build is running.
    // So for now we are using the version with the youngest release_time.
    // This is different from all other release-list views where we show
    // our latest build.
    let mut crates: HashMap<KrateName, Release> = sqlx::query!(
        r#"SELECT
               crates.name as "name: KrateName",
               releases.version as "version: Version",
               releases.description,
               release_build_status.last_build_time,
               releases.release_time,
               releases.target_name,
               releases.rustdoc_status,
               repositories.stars as "stars?",
               EXISTS (
                   SELECT 1
                   FROM releases AS all_releases
                   WHERE
                       all_releases.crate_id = crates.id AND
                       all_releases.yanked = false
               ) AS has_unyanked_releases

           FROM crates
           INNER JOIN releases ON crates.latest_version_id = releases.id
           INNER JOIN release_build_status ON releases.id = release_build_status.rid
           LEFT JOIN repositories ON releases.repository_id = repositories.id

           WHERE
               crates.name = ANY($1) AND
               release_build_status.build_status <> 'in_progress'"#,
        &names[..] as _,
    )
    .fetch(&mut *conn)
    .map_ok(|row| {
        (
            row.name.clone(),
            Release {
                name: row.name,
                version: row.version,
                description: row.description,
                build_time: row.last_build_time.map(jiff_sqlx::Timestamp::to_jiff),
                release_time: row.release_time.map(jiff_sqlx::Timestamp::to_jiff),
                target_name: row.target_name,
                rustdoc_status: row.rustdoc_status.unwrap_or(false),
                stars: row.stars.unwrap_or(0),
                has_unyanked_releases: row.has_unyanked_releases,
            },
        )
    })
    .try_collect()
    .await
    .map_err(|err| anyhow!(err))?;

    // start with the original names from crates.io to keep the original ranking,
    // extend with the release/build information from docs.rs
    // Crates that are not on docs.rs yet will not be returned.
    let mut results = Vec::new();
    if let Some(query) = cursor.query()
        && let Ok(krate) = query.parse::<KrateName>()
        && let Some(desc) = super::rustdoc::DOC_RUST_LANG_ORG_REDIRECTS.get(&krate)
    {
        results.push(ReleaseStatus::External(desc));
    }

    let names: Vec<KrateName> =
        Arc::into_inner(names).expect("Arc still borrowed in `get_search_results`");
    results.extend(names.into_iter().map(|name| {
        if let Some(release) = crates.remove(&name) {
            ReleaseStatus::Available(release)
        } else {
            ReleaseStatus::NotAvailable(name)
        }
    }));

    Ok(SearchResult {
        results,
        prev_page: meta.prev_page().cloned(),
        next_page: meta.next_page().cloned(),
    })
}

#[derive(Template)]
#[template(path = "core/home.html")]
#[derive(Debug, Clone, PartialEq, Eq)]
struct HomePage {
    recent_releases: Vec<Release>,
    documentation_statistics: Option<DocumentationStatistics>,
}

impl_axum_webpage! {
    HomePage,
    cache_policy = |_| CachePolicy::ShortInCdnAndBrowser,
}

pub(crate) async fn home_page(mut conn: DbConnection) -> AxumResult<impl IntoResponse> {
    let recent_releases =
        get_releases(&mut conn, 1, RELEASES_IN_HOME, Order::ReleaseTime, true).await?;
    let documentation_statistics: Option<DocumentationStatistics> =
        get_config(&mut conn, ConfigName::DocumentationStatistics).await?;

    Ok(HomePage {
        recent_releases,
        documentation_statistics,
    })
}

#[derive(Template)]
#[template(path = "releases/feed.xml")]
#[derive(Debug, Clone, PartialEq, Eq)]
struct ReleaseFeed {
    recent_releases: Vec<Release>,
}

impl_axum_webpage! {
    ReleaseFeed,
    content_type = "application/xml",
}

pub(crate) async fn releases_feed_handler(mut conn: DbConnection) -> AxumResult<impl IntoResponse> {
    let recent_releases =
        get_releases(&mut conn, 1, RELEASES_IN_FEED, Order::ReleaseTime, true).await?;
    Ok(ReleaseFeed { recent_releases })
}

#[derive(Template)]
#[template(path = "releases/releases.html")]
#[derive(Debug, Clone, PartialEq, Eq)]
struct ViewReleases {
    releases: Vec<ReleaseStatus>,
    description: String,
    release_type: ReleaseType,
    show_next_page: bool,
    show_previous_page: bool,
    page_number: i64,
    owner: Option<String>,
}

impl_axum_webpage! { ViewReleases }

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub(crate) enum ReleaseType {
    Recent,
    Stars,
    RecentFailures,
    Failures,
    Search,
}

impl PartialEq<&str> for ReleaseType {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}
impl PartialEq<str> for ReleaseType {
    fn eq(&self, other: &str) -> bool {
        self.as_str() == other
    }
}

impl ReleaseType {
    fn as_str(&self) -> &str {
        match self {
            Self::Recent => "recent",
            Self::Stars => "stars",
            Self::RecentFailures => "recent-failures",
            Self::Failures => "failures",
            Self::Search => "search",
        }
    }

    /// Whether templates should show the build time of the release's docs instead of the release
    /// time.
    ///
    /// By default, all pages show the release time instead of the docs build time
    /// because rebuilds lead to confusing timestamps otherwise (e.g. a release is shown as 3min
    /// ago after a rebuild even if the crate was not updated in months). The exception are the
    /// pages that focus on doc build failures, there it makes sense to show the build times of the
    /// failed builds.
    fn prefer_doc_build_time(&self) -> bool {
        match self {
            ReleaseType::Recent | ReleaseType::Stars | ReleaseType::Search => false,
            ReleaseType::RecentFailures | ReleaseType::Failures => true,
        }
    }
}

pub(crate) async fn releases_handler(
    conn: &mut sqlx::PgConnection,
    page: Option<i64>,
    release_type: ReleaseType,
    max_page: i64,
) -> AxumResult<impl IntoResponse + use<>> {
    let page_number = page.unwrap_or(1);
    if !(1..=max_page).contains(&page_number) {
        return Err(AxumNope::ResourceNotFound);
    }

    let (description, release_order, latest_only) = match release_type {
        ReleaseType::Recent => ("Recently uploaded crates", Order::ReleaseTime, false),
        ReleaseType::Stars => ("Crates with most stars", Order::GithubStars, true),
        ReleaseType::RecentFailures => (
            "Recent crates failed to build",
            Order::RecentFailures,
            false,
        ),
        ReleaseType::Failures => (
            "Crates with most stars failed to build",
            Order::FailuresByGithubStars,
            true,
        ),

        ReleaseType::Search => {
            panic!("The search page has special requirements and cannot use this handler",)
        }
    };

    let releases = get_releases(
        &mut *conn,
        page_number,
        RELEASES_IN_RELEASES,
        release_order,
        latest_only,
    )
    .await?;

    // Show next and previous page buttons
    let (show_next_page, show_previous_page) = (
        page_number < max_page && releases.len() == RELEASES_IN_RELEASES as usize,
        page_number != 1,
    );

    Ok(ViewReleases {
        releases: releases
            .into_iter()
            .map(ReleaseStatus::Available)
            .collect::<Vec<_>>(),
        description: description.into(),
        release_type,
        show_next_page,
        show_previous_page,
        page_number,
        owner: None,
    })
}

pub(crate) async fn recent_releases_handler(
    page: Option<Path<i64>>,
    mut conn: DbConnection,
    State(config): State<Arc<Config>>,
) -> AxumResult<impl IntoResponse> {
    releases_handler(
        &mut conn,
        page.map(|p| p.0),
        ReleaseType::Recent,
        config.release_lists_max_page,
    )
    .await
}

pub(crate) async fn releases_by_stars_handler(
    page: Option<Path<i64>>,
    mut conn: DbConnection,
    State(config): State<Arc<Config>>,
) -> AxumResult<impl IntoResponse> {
    releases_handler(
        &mut conn,
        page.map(|p| p.0),
        ReleaseType::Stars,
        config.release_lists_max_page,
    )
    .await
}

pub(crate) async fn releases_recent_failures_handler(
    page: Option<Path<i64>>,
    mut conn: DbConnection,
    State(config): State<Arc<Config>>,
) -> AxumResult<impl IntoResponse> {
    releases_handler(
        &mut conn,
        page.map(|p| p.0),
        ReleaseType::RecentFailures,
        config.release_lists_max_page,
    )
    .await
}

pub(crate) async fn releases_failures_by_stars_handler(
    page: Option<Path<i64>>,
    mut conn: DbConnection,
    State(config): State<Arc<Config>>,
) -> AxumResult<impl IntoResponse> {
    releases_handler(
        &mut conn,
        page.map(|p| p.0),
        ReleaseType::Failures,
        config.release_lists_max_page,
    )
    .await
}

pub(crate) async fn owner_handler(Path(owner): Path<String>) -> AxumResult<impl IntoResponse> {
    axum_redirect(format!(
        "https://crates.io/users/{}",
        encode_url_path(owner.strip_prefix('@').unwrap_or(&owner))
    ))
    .map_err(|_| AxumNope::OwnerNotFound)
}

#[derive(Template)]
#[template(path = "releases/search_results.html")]
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Search {
    pub(crate) title: String,
    pub(crate) message: Option<String>,
    pub(crate) releases: Vec<ReleaseStatus>,
    pub(crate) search_query: Option<String>,
    pub(crate) search_sort_by: Option<registry_api::SearchSort>,
    pub(crate) previous_page_link: Option<String>,
    pub(crate) next_page_link: Option<String>,
    /// This should always be `ReleaseType::Search`
    pub(crate) release_type: ReleaseType,
    pub(crate) status: http::StatusCode,
}

impl Default for Search {
    fn default() -> Self {
        Self {
            title: String::default(),
            message: None,
            releases: Vec::default(),
            search_query: None,
            previous_page_link: None,
            next_page_link: None,
            search_sort_by: None,
            release_type: ReleaseType::Search,
            status: http::StatusCode::OK,
        }
    }
}

async fn redirect_to_random_crate(
    config: Arc<Config>,
    otel_metrics: Arc<WebMetrics>,
    conn: &mut sqlx::PgConnection,
) -> AxumResult<impl IntoResponse + use<>> {
    // We try to find a random crate and redirect to it.
    //
    // The query is efficient, but relies on a static factor which depends
    // on the amount of crates with > 100 GH stars over the amount of all crates.
    //
    // If random-crate-searches end up being empty, increase that value.
    let row = sqlx::query!(
        r#"WITH params AS (
            -- get maximum possible id-value in crates-table
            SELECT last_value AS max_id FROM crates_id_seq
        )
        SELECT
            crates.name as "name: KrateName",
            releases.version as "version: Version",
            releases.target_name
        FROM (
            -- generate random numbers in the ID-range.
            SELECT DISTINCT 1 + trunc(random() * params.max_id)::INTEGER AS id
            FROM params, generate_series(1, $1)
        ) AS r
        INNER JOIN crates ON r.id = crates.id
        INNER JOIN releases ON crates.latest_version_id = releases.id
        INNER JOIN repositories ON releases.repository_id = repositories.id
        WHERE
            releases.rustdoc_status = TRUE AND
            repositories.stars >= 100
        LIMIT 1"#,
        config.random_crate_search_view_size as i32,
    )
    .fetch_optional(&mut *conn)
    .await
    .context("error fetching random crate")?;

    if let Some(row) = row {
        otel_metrics.im_feeling_lucky_searches.add(1, &[]);

        let params = RustdocParams::new(row.name.clone())
            .with_req_version(ReqVersion::Exact(row.version.clone()))
            .with_maybe_target_name(row.target_name.as_deref());

        trace!(?row, ?params, "redirecting to random crate result");

        Ok(axum_redirect(params.rustdoc_url())?)
    } else {
        error!("found no result in random crate search");
        Err(AxumNope::NoResults)
    }
}

impl_axum_webpage! {
    Search,
    status = |search| search.status,
}

pub(crate) async fn search_handler(
    mut conn: DbConnection,
    State(config): State<Arc<Config>>,
    State(registry): State<Arc<RegistryApi>>,
    State(otel_metrics): State<Arc<WebMetrics>>,
    Query(mut query_params): Query<HashMap<String, String>>,
) -> AxumResult<AxumResponse> {
    let mut query = query_params
        .get("query")
        .map(|q| q.to_string())
        .unwrap_or_else(|| "".to_string());

    let mut sort_by = query_params
        .get("sort")
        .and_then(|sort| {
            sort.parse()
                .inspect_err(|err| {
                    warn!(%sort, ?err, "invalid search sort from user");
                })
                .ok()
        })
        .unwrap_or_default();

    // check if I am feeling lucky button pressed and redirect user to crate page
    // if there is a match. Also check for paths to items within crates.
    if query_params.remove("i-am-feeling-lucky").is_some() || query.contains("::") {
        // redirect to a random crate if query is empty
        if query.is_empty() {
            return Ok(redirect_to_random_crate(config, otel_metrics, &mut conn)
                .await?
                .into_response());
        }

        let mut queries = BTreeMap::new();

        let krate = match query.split_once("::") {
            Some((krate, query)) => {
                queries.insert("search".into(), query.into());
                krate
            }
            None => &query,
        };

        // since we never pass a version into `match_version` here, we'll never get
        // `MatchVersion::Exact`, so the distinction between `Exact` and `Semver` doesn't
        // matter
        if let Ok(krate) = krate.parse::<KrateName>()
            && let Ok(matchver) = match_version(&mut conn, &krate, &ReqVersion::Latest)
                .await
                .map(|matched_release| matched_release.into_exactly_named())
        {
            query_params.remove("query");
            queries.extend(query_params);

            let rustdoc_status = matchver.rustdoc_status();
            let params = RustdocParams::from_matched_release(&matchver);

            trace!(
                %krate,
                ?params,
                "redirecting I'm feeling lucky search to crate page"
            );

            let uri = if rustdoc_status {
                params.rustdoc_url().append_query_pairs(queries)
            } else {
                params.crate_details_url()
            };

            return Ok(super::axum_redirect(uri)?.into_response());
        }
    }

    let search_result = if let Some(paginate) = query_params.get("paginate") {
        let decoded = b64.decode(paginate.as_bytes()).map_err(|err| {
            warn!(
                paginate,
                ?err,
                "error when decoding pagination base64 string"
            );
            AxumNope::NoResults
        })?;
        let query_params = String::from_utf8_lossy(&decoded);
        let search_cursor: registry_api::SearchCursor = query_params.parse().map_err(|err| {
            // sometimes we see plain bytes being passed to `paginate`.
            // In these cases we just return `NoResults` and don't call
            // the crates.io API.
            // The whole point of the `paginate` design is that we don't
            // know anything about the pagination args and crates.io can
            // change them as they wish, so we cannot do any more checks here.
            warn!(
                %query_params,
                ?err,
                "didn't get query args in `paginate` arguments for search"
            );
            AxumNope::NoResults
        })?;

        if let Some(new_query) = search_cursor.query() {
            query = new_query.into();
        }

        if let Some(new_sort_by) = search_cursor
            .sort_by()
            .inspect_err(|err| {
                error!(
                    cursor = %search_cursor.as_params(),
                    ?err,
                    "unknown search-ordering from crates.io"
                )
            })
            .ok()
            .flatten()
        {
            sort_by = new_sort_by;
        }

        get_search_results(&mut conn, &registry, search_cursor).await
    } else if !query.is_empty() {
        let search_query = registry_api::SearchQuery::builder(&query)
            .sort_by(sort_by)
            .per_page(RELEASES_IN_RELEASES as u32)
            .build();

        get_search_results(&mut conn, &registry, search_query.into()).await
    } else {
        return Err(AxumNope::NoResults);
    };

    match search_result {
        Ok(search_result) => {
            let title = if search_result.results.is_empty() {
                format!("No results found for '{query}'")
            } else {
                format!("Search results for '{query}'")
            };

            Ok(Search {
                title,
                releases: search_result.results,
                search_query: Some(query),
                search_sort_by: Some(sort_by),
                next_page_link: search_result.next_page.map(|params| {
                    format!(
                        "/releases/search?paginate={}",
                        b64.encode(params.as_params())
                    )
                }),
                previous_page_link: search_result.prev_page.map(|params| {
                    format!(
                        "/releases/search?paginate={}",
                        b64.encode(params.as_params())
                    )
                }),
                ..Default::default()
            }
            .into_response())
        }
        Err(err) => {
            warn!(%query, ?err, "error during crate search");

            Ok(Search {
                title: format!("Error searching for '{query}'"),
                message: Some(err.to_string()),
                status: err.status().unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
                ..Default::default()
            }
            .into_response())
        }
    }
}

#[derive(Template)]
#[template(path = "releases/activity.html")]
#[derive(Debug, Clone, PartialEq)]
struct ReleaseActivity {
    description: &'static str,
    dates: Vec<String>,
    counts: Vec<i64>,
    failures: Vec<i64>,
}

impl_axum_webpage! { ReleaseActivity }

pub(crate) async fn activity_handler(mut conn: DbConnection) -> AxumResult<impl IntoResponse> {
    let rows: Vec<_> = sqlx::query!(
        r#"WITH dates AS (
               -- we need this series so that days in the statistic that don't have any releases are included
               SELECT generate_series(
                       CURRENT_DATE - INTERVAL '30 days',
                       CURRENT_DATE - INTERVAL '1 day',
                       '1 day'::interval
                   )::date AS date_
           ),
           release_stats AS (
               SELECT
                   release_time::date AS date_,
                   SUM(CAST(
                       release_build_status.build_status != 'in_progress' AS INT
                   )) AS counts,
                   SUM(CAST((
                       is_library = TRUE AND
                       release_build_status.build_status = 'failure'
                   ) AS INT)) AS failures
               FROM releases
               INNER JOIN release_build_status ON releases.id = release_build_status.rid

               WHERE
                   release_time >= CURRENT_DATE - INTERVAL '30 days' AND
                   release_time < CURRENT_DATE
               GROUP BY
                   release_time::date
           )
           SELECT
               dates.date_ AS "date!",
               COALESCE(rs.counts, 0) AS "counts!",
               COALESCE(rs.failures, 0) AS "failures!"
           FROM
               dates
               LEFT OUTER JOIN Release_stats AS rs ON dates.date_ = rs.date_

               ORDER BY
                   dates.date_
        "#)
        .fetch(&mut *conn)
        .try_collect().await.context("error fetching data")?;

    Ok(ReleaseActivity {
        description: "Monthly release activity",
        dates: rows
            .iter()
            .map(|row| row.date.to_jiff().strftime("%d %b").to_string())
            .collect(),
        counts: rows.iter().map(|rows| rows.counts).collect(),
        failures: rows.iter().map(|rows| rows.failures).collect(),
    })
}

#[derive(Template)]
#[template(path = "releases/build_queue.html")]
#[derive(Debug, Clone, PartialEq)]
struct BuildQueuePage {
    description: &'static str,
    queue: Vec<PriorityQueue>,
    rebuild_queue: Vec<QueuedCrate>,
    rebuild_queue_start: usize,
    in_progress_builds: Vec<InProgressBuild>,
    expand_rebuild_queue: bool,
    show_length_warning: bool,
    graph_urls: Vec<Url>,
}

impl_axum_webpage! { BuildQueuePage }

#[derive(Debug, Clone, PartialEq)]
struct PriorityQueue {
    priority: Priority,
    start: usize,
    crates: Vec<QueuedCrate>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct InProgressBuild {
    name: KrateName,
    version: Version,
    elapsed: Option<Duration>,
    average_duration: Option<Duration>,
}

#[derive(Deserialize)]
pub(crate) struct BuildQueueParams {
    expand: Option<String>,
}

pub(crate) async fn build_queue_handler(
    State(config): State<Arc<Config>>,
    State(build_queue): State<Arc<AsyncBuildQueue>>,
    Extension(csp): Extension<Arc<Csp>>,
    mut conn: DbConnection,
    Query(params): Query<BuildQueueParams>,
) -> AxumResult<impl IntoResponse> {
    let in_progress_builds: Vec<_> = sqlx::query_as!(
        InProgressBuild,
        r#"SELECT
            crates.name as "name: KrateName",
            releases.version as "version: Version",
            CASE
                WHEN builds.build_started IS NULL THEN NULL
                ELSE (CURRENT_TIMESTAMP - builds.build_started)
            END AS "elapsed: Duration",
            (
                SELECT AVG(prev_builds.build_finished - prev_builds.build_started)
                FROM crates AS prev_crates
                INNER JOIN releases AS prev_releases ON prev_crates.id = prev_releases.crate_id
                INNER JOIN builds AS prev_builds ON prev_releases.id = prev_builds.rid
                WHERE
                    prev_crates.id = releases.crate_id
                    AND prev_builds.id <> builds.id
                    AND prev_builds.build_status = 'success'
                    AND prev_builds.build_started IS NOT NULL
            ) AS "average_duration: Duration"
         FROM builds
         INNER JOIN releases ON releases.id = builds.rid
         INNER JOIN crates ON releases.crate_id = crates.id
         WHERE
            builds.build_status = 'in_progress'
         ORDER BY builds.id ASC"#,
    )
    .fetch_all(&mut *conn)
    .await?;

    let queued_crates = build_queue
        .queued_crates()
        .await?
        .into_iter()
        .filter(|krate| {
            !in_progress_builds.iter().any(|in_progress| {
                // use `.any` instead of `.contains` to avoid cloning name& version for the match
                in_progress.name == krate.name && in_progress.version == krate.version
            })
        })
        .collect::<Vec<_>>();

    let show_length_warning = build_queue.build_queue_is_too_long(queued_crates.iter());

    // `queued_crates()` is ordered by priority, so equal priorities are adjacent.
    let mut queued_crates = queued_crates;
    let rebuild_queue = queued_crates
        .split_off(queued_crates.partition_point(|k| k.priority < Priority::CONTINUOUS));
    let rebuild_queue_start = queued_crates.len() + 1;

    let mut start = 1;
    let queue = queued_crates
        .chunk_by(|a, b| a.priority == b.priority)
        .map(|crates| {
            let group = PriorityQueue {
                priority: crates[0].priority,
                start,
                crates: crates.to_vec(),
            };
            start += crates.len();
            group
        })
        .collect();

    for url in &config.build_queue_graph_urls {
        csp.allow_frame(url);
    }

    Ok(BuildQueuePage {
        description: "Crate documentation scheduled to build and deploy",
        queue,
        rebuild_queue,
        rebuild_queue_start,
        in_progress_builds,
        expand_rebuild_queue: params.expand.is_some(),
        show_length_warning,
        graph_urls: config.build_queue_graph_urls.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{
        AxumResponseTestExt, AxumRouterTestExt, TestEnvironment, TestEnvironmentExt as _,
        async_wrapper,
    };
    use crate::{extractors::RequestedHost, page::web_page::AddCspNonce};
    use anyhow::Error;
    use docs_rs_database::releases::{
        finish_build, initialize_build, initialize_crate, initialize_release,
    };
    use docs_rs_database::service_config::set_config;
    use docs_rs_headers::testing::APEX_HOST;
    use docs_rs_registry_api::{CrateOwner, OwnerKind, SearchQuery, testing::TestRegistry};
    use docs_rs_test_fakes::{FakeBuild, fake_release_that_failed_before_build};
    use docs_rs_types::timestamp;
    use docs_rs_types::{
        BuildStatus, SimpleBuildError,
        testing::{BAR, BAZ, FOO, V0_1, V1, V2, V3},
    };
    use jiff::SignedDuration;
    use kuchikiki::traits::TendrilSink;
    use reqwest::StatusCode;
    use std::collections::HashSet;
    use std::str::FromStr;
    use test_case::test_case;

    #[test_case(0)]
    #[test_case(1)]
    #[test_case(3)]
    fn test_build_queue_optional_graphs(count: usize) {
        let urls: Vec<url::Url> = (0..count)
            .map(|index| {
                format!("https://app.datadoghq.com/graph/embed?token={index}&legend=true")
                    .parse()
                    .unwrap()
            })
            .collect();
        let mut page = BuildQueuePage {
            description: "test",
            queue: Vec::new(),
            rebuild_queue: Vec::new(),
            rebuild_queue_start: 1,
            in_progress_builds: Vec::new(),
            expand_rebuild_queue: false,
            show_length_warning: false,
            graph_urls: urls.clone(),
        };
        let html = kuchikiki::parse_html().one(
            page.render_with_request_context("test-nonce".into(), RequestedHost::test(APEX_HOST))
                .unwrap(),
        );
        let frames: Vec<_> = html
            .select(".build-queue-metrics iframe")
            .unwrap()
            .collect();
        assert_eq!(frames.len(), count);
        for (frame, url) in frames.iter().zip(&urls) {
            assert_eq!(frame.attributes.borrow().get("src"), Some(url.as_str()));
        }
        assert_eq!(
            html.select(".build-queue-layout").unwrap().count(),
            usize::from(count > 0)
        );
    }

    #[test]
    fn test_release_list_with_incomplete_release_and_successful_build() {
        async_wrapper(|env| async move {
            let mut conn = env.async_conn().await?;

            let crate_id = initialize_crate(&mut conn, &FOO).await?;
            let release_id = initialize_release(&mut conn, crate_id, &V1).await?;
            let build_id = initialize_build(&mut conn, release_id, None).await?;

            finish_build(
                &mut conn,
                build_id,
                &"rustc 1.0.0-nightly (blabla 2022-01-01)".parse()?,
                "docs.rs 4.0.0",
                BuildStatus::Success,
                None,
                None,
                None,
                None::<&SimpleBuildError>,
            )
            .await?;

            // releases without a `release_time` are hidden when sorting by release time
            let releases = get_releases(&mut conn, 1, 10, Order::ReleaseTime, false).await?;
            assert!(releases.is_empty());

            // set a dummy release time so that can check the handling of the other empty fields
            sqlx::query("UPDATE releases SET release_time = NOW() WHERE id = $1")
                .bind(release_id.0)
                .execute(&mut *conn)
                .await?;

            // the otherwise incomplete release is listed once it has a `release_time`
            let releases = get_releases(&mut conn, 1, 10, Order::ReleaseTime, false).await?;

            assert_eq!(
                vec!["foo"],
                releases
                    .iter()
                    .map(|release| release.name.to_string())
                    .collect::<Vec<_>>(),
            );

            Ok(())
        })
    }

    #[test]
    fn get_releases_by_stars() {
        async_wrapper(|env| async move {
            let db = env.pool()?;

            env.fake_release()
                .await
                .name("foo")
                .version(V1)
                .github_stats("ghost/foo", 10, 10, 10)
                .create()
                .await?;
            env.fake_release()
                .await
                .name("bar")
                .version(V1)
                .github_stats("ghost/bar", 20, 20, 20)
                .create()
                .await?;
            env.fake_release()
                .await
                .name("bar")
                .version(V1)
                .github_stats("ghost/bar", 20, 20, 20)
                .create()
                .await?;
            // release without stars will not be shown
            env.fake_release()
                .await
                .name("baz")
                .version(V1)
                .create()
                .await?;

            // release with only in-progress build (= in progress release) will not be shown
            env.fake_release()
                .await
                .name("in_progress")
                .version(V0_1)
                .builds(vec![
                    FakeBuild::default()
                        .build_status(BuildStatus::InProgress)
                        .rustc_version_date(2022, 1, 1)
                        .docsrs_version("docs.rs 4.0.0"),
                ])
                .create()
                .await?;

            let releases =
                get_releases(&mut *db.get_async().await?, 1, 10, Order::GithubStars, true)
                    .await
                    .unwrap();
            assert_eq!(
                vec![
                    "bar", // 20 stars
                    "foo", // 10 stars
                ],
                releases
                    .iter()
                    .map(|release| release.name.to_string())
                    .collect::<Vec<_>>(),
            );

            Ok(())
        })
    }

    #[test]
    fn search_im_feeling_lucky_with_query_redirect_to_crate_page() {
        async_wrapper(|env| async move {
            let web = env.web_app().await;
            env.fake_release()
                .await
                .name("some_random_crate")
                .version(V1)
                .build_result_failed()
                .create()
                .await?;
            env.fake_release()
                .await
                .name("some_other_crate")
                .version(V1)
                .create()
                .await?;

            web.assert_redirect(
                "/releases/search?query=some_random_crate&i-am-feeling-lucky=1",
                "/crate/some_random_crate/latest",
            )
            .await?;
            Ok(())
        })
    }

    #[test]
    fn search_im_feeling_lucky_with_query_redirect_to_docs() {
        async_wrapper(|env| async move {
            let web = env.web_app().await;
            env.fake_release()
                .await
                .name("some_random_crate")
                .version(V1)
                .create()
                .await?;
            env.fake_release()
                .await
                .name("some_other_crate")
                .version(V1)
                .create()
                .await?;

            web.assert_redirect(
                "/releases/search?query=some_random_crate&i-am-feeling-lucky=1",
                "/some_random_crate/latest/some_random_crate/",
            )
            .await?;
            Ok(())
        })
    }

    #[test]
    fn im_feeling_lucky_with_stars() {
        async_wrapper(|env| async move {
            // The normal test-setup will offset all primary sequences by 10k
            // to prevent errors with foreign key relations.
            // Random-crate-search relies on the sequence for the crates-table
            // to find a maximum possible ID. This combined with only one actual
            // crate in the db breaks this test.
            // That's why we reset the id-sequence to zero for this test.

            let mut conn = env.async_conn().await?;
            sqlx::query!(r#"ALTER SEQUENCE crates_id_seq RESTART WITH 1"#)
                .execute(&mut *conn)
                .await?;

            let web = env.web_app().await;
            env.fake_release()
                .await
                .github_stats("some/repo", 333, 22, 11)
                .name("some_random_crate")
                .version(V1)
                .create()
                .await?;
            web.assert_redirect(
                "/releases/search?query=&i-am-feeling-lucky=1",
                &format!("/some_random_crate/{V1}/some_random_crate/"),
            )
            .await?;
            Ok(())
        })
    }

    #[test]
    fn search_coloncolon_path_redirects_to_crate_docs() {
        async_wrapper(|env| async move {
            let web = env.web_app().await;
            env.fake_release()
                .await
                .name("some_random_crate")
                .create()
                .await?;
            env.fake_release()
                .await
                .name("some_other_crate")
                .create()
                .await?;

            web.assert_redirect(
                "/releases/search?query=some_random_crate::somepath",
                "/some_random_crate/latest/some_random_crate/?search=somepath",
            )
            .await?;
            web.assert_redirect(
                "/releases/search?query=some_random_crate::some::path",
                "/some_random_crate/latest/some_random_crate/?search=some%3A%3Apath",
            )
            .await?;
            Ok(())
        })
    }

    #[test]
    fn search_coloncolon_path_redirects_to_crate_docs_and_keeps_query() {
        async_wrapper(|env| async move {
            let web = env.web_app().await;
            env.fake_release()
                .await
                .name("some_random_crate")
                .create()
                .await?;

            web.assert_redirect(
                "/releases/search?query=some_random_crate::somepath&go_to_first=true",
                "/some_random_crate/latest/some_random_crate/?go_to_first=true&search=somepath",
            )
            .await?;
            Ok(())
        })
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn search_result_can_retrieve_sort_by_from_pagination() -> Result<()> {
        let env = TestEnvironment::new().await?;

        let web = env.web_app().await;
        env.fake_release()
            .await
            .name("some_random_crate")
            .create()
            .await?;

        let cursor = registry_api::SearchCursor::builder()
            .query("some_random_crate")
            .per_page(30)
            .page(2)
            .sort_by(registry_api::SearchSort::RecentUpdates)
            .build();

        let next_page_cursor = cursor.clone().adapt().page(2).build();
        let prev_page_cursor = cursor.clone().adapt().page(1).build();

        env.test_registry()
            .mock_search(cursor.clone())
            .crate_names(["some_random_crate"])
            .next_page(next_page_cursor.clone())
            .prev_page(prev_page_cursor)
            .create()
            .await;

        // click the "Next Page" Button, the "Sort by" SelectBox should keep the same option.
        let next_page_url = format!(
            "/releases/search?paginate={}",
            b64.encode(next_page_cursor.as_params()),
        );
        let response = web.get(&next_page_url).await?;
        assert!(response.status().is_success());

        let page = kuchikiki::parse_html().one(response.text().await?);
        let is_target_option_selected = page
            .select("#nav-sort > option")
            .expect("missing option")
            .any(|el| {
                let attributes = el.attributes.borrow();
                attributes.get("selected").is_some()
                    && attributes.get("value").unwrap() == "recent-updates"
            });
        assert!(is_target_option_selected);

        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn search_result_passes_cratesio_pagination_links() -> Result<()> {
        let env = TestEnvironment::new().await?;

        let web = env.web_app().await;
        env.fake_release()
            .await
            .name("some_random_crate")
            .create()
            .await?;

        let search_cursor = registry_api::SearchCursor::builder()
            .query("some_random_crate")
            .per_page(30)
            .build();
        let next_page = registry_api::SearchCursor::builder()
            .custom_arg("some", "parameters")
            .custom_arg("that", "cratesio")
            .custom_arg("might", "return")
            .build();

        let prev_page = registry_api::SearchCursor::builder()
            .custom_arg("and", "the")
            .custom_arg("parameters", "for")
            .custom_arg("the", "previouspage")
            .build();

        env.test_registry()
            .mock_search(search_cursor)
            .crate_names(["some_random_crate"])
            .next_page(next_page.clone())
            .prev_page(prev_page.clone())
            .create()
            .await;

        let response = web.get("/releases/search?query=some_random_crate").await?;
        assert!(response.status().is_success());

        let page = kuchikiki::parse_html().one(response.text().await?);

        let other_search_links: Vec<_> = page
            .select("a")
            .expect("missing link")
            .map(|el| {
                let attributes = el.attributes.borrow();
                attributes.get("href").unwrap().to_string()
            })
            .filter(|url| url.starts_with("/releases/search?"))
            .collect();

        assert_eq!(other_search_links.len(), 2);
        assert_eq!(
            other_search_links[0],
            format!(
                "/releases/search?paginate={}",
                b64.encode(prev_page.as_params()),
            )
        );
        assert_eq!(
            other_search_links[1],
            format!(
                "/releases/search?paginate={}",
                b64.encode(next_page.as_params()),
            )
        );

        Ok(())
    }

    #[test]
    fn search_invalid_paginate_doesnt_request_cratesio() {
        async_wrapper(|env| async move {
            let response = env
                .web_app()
                .await
                .get(&format!(
                    "/releases/search?paginate={}",
                    b64.encode("something_that_doesnt_start_with_?")
                ))
                .await?;
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
            Ok(())
        })
    }

    #[test_case(StatusCode::NOT_FOUND)]
    #[test_case(StatusCode::INTERNAL_SERVER_ERROR)]
    #[test_case(StatusCode::BAD_GATEWAY)]
    #[tokio::test(flavor = "multi_thread")]
    async fn crates_io_errors_are_correctly_returned_and_we_dont_try_parsing(
        status: StatusCode,
    ) -> Result<()> {
        let env = TestEnvironment::new().await?;

        let query = registry_api::SearchQuery::builder("doesnt_matter_here")
            .per_page(30)
            .build();

        if status.is_client_error() {
            env.test_registry()
                .mock_search_error(query)
                .client_error(status)
                .api_error_messages(["error 1", "error 2"])
                .create()
                .await;
        } else if status.is_server_error() {
            env.test_registry()
                .mock_search_error(query)
                .server_error(status)
                .error_text("some server error")
                .create()
                .await;
        } else {
            panic!("not an error");
        }

        let response = env
            .web_app()
            .await
            .get("/releases/search?query=doesnt_matter_here")
            .await?;

        assert_eq!(response.status(), status);

        assert!(response.text().await?.contains(&format!("{status}")));
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn search_encoded_pagination_passed_to_cratesio() -> Result<()> {
        let env = TestEnvironment::new().await?;

        let web = env.web_app().await;
        env.fake_release()
            .await
            .name("some_random_crate")
            .create()
            .await?;

        let search_cursor = registry_api::SearchCursor::builder()
            .custom_arg("some", "dummy")
            .custom_arg("pagination", "parameters")
            .build();

        env.test_registry()
            .mock_search(search_cursor.clone())
            .crate_names(["some_random_crate"])
            .create()
            .await;

        let links = get_release_links(
            &format!(
                "/releases/search?paginate={}",
                b64.encode(search_cursor.as_params())
            ),
            &web,
        )
        .await?;

        assert_eq!(links.len(), 1);
        assert_eq!(links[0], "/some_random_crate/latest/some_random_crate/",);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn search_lucky_with_unknown_crate() -> Result<()> {
        let env = TestEnvironment::new().await?;

        let web = env.web_app().await;
        env.fake_release()
            .await
            .name("some_random_crate")
            .create()
            .await?;

        env.test_registry()
            .mock_search(
                registry_api::SearchCursor::builder()
                    .query("some_random_")
                    .per_page(30)
                    .build(),
            )
            .crate_names(["some_random_crate", "some_other_crate"])
            .create()
            .await;

        // when clicking "I'm feeling lucky" and the query doesn't match any crate,
        // just fallback to the normal search results.
        let links = get_release_links(
            "/releases/search?query=some_random_&i-am-feeling-lucky=1",
            &web,
        )
        .await?;

        assert_eq!(links.len(), 1);
        assert_eq!(links[0], "/some_random_crate/latest/some_random_crate/");
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn search() -> Result<()> {
        let env = TestEnvironment::new().await?;

        let web = env.web_app().await;
        env.fake_release()
            .await
            .name("some_random_crate")
            .version("2.0.0")
            .create()
            .await?;
        env.fake_release()
            .await
            .name("some_random_crate")
            .version("1.0.0")
            .create()
            .await?;

        env.fake_release()
            .await
            .name("and_another_one")
            .version("0.0.1")
            .create()
            .await?;

        env.fake_release()
            .await
            .name("yet_another_crate")
            .version("0.1.0")
            .yanked(true)
            .create()
            .await?;

        // release with only in-progress build (= in progress release) will not be shown
        env.fake_release()
            .await
            .name("in_progress")
            .version("0.1.0")
            .builds(vec![
                FakeBuild::default()
                    .build_status(BuildStatus::InProgress)
                    .rustc_version_date(2022, 1, 1)
                    .docsrs_version("docs.rs 4.0.0"),
            ])
            .create()
            .await?;

        // release that failed in the fetch-step, will miss some details
        let mut conn = env.async_conn().await?;
        fake_release_that_failed_before_build(
            &mut conn,
            "failed_hard",
            "0.1.0",
            SimpleBuildError("some random error".into()),
        )
        .await?;

        env.test_registry()
            .mock_search(registry_api::SearchQuery::from("some_random_crate"))
            .crate_names([
                "some_random_crate",
                "some_other_crate",
                "and_another_one",
                "yet_another_crate",
                "in_progress",
                "failed_hard",
            ])
            .create()
            .await;

        let links = get_release_links("/releases/search?query=some_random_crate", &web).await?;

        // `some_other_crate` won't be shown since we don't have it yet.
        // `yet_another_crate` only has a yanked release, so it has no canonical "latest"
        // and renders as "Documentation not available on docs.rs" (no anchor).
        assert_eq!(links.len(), 3);
        // * `max_version` from the crates.io search result will be ignored since we
        //   might not have it yet, or the doc-build might be in progress.
        // * ranking/order from crates.io result is preserved
        // * version used is the highest semver following our own "latest version" logic
        assert_eq!(links[0], "/some_random_crate/latest/some_random_crate/");
        assert_eq!(links[1], "/and_another_one/latest/and_another_one/");
        assert_eq!(links[2], "/crate/failed_hard/0.1.0");
        Ok(())
    }

    async fn get_release_links(
        path: &str,
        web: &impl AxumRouterTestExt,
    ) -> Result<Vec<String>, Error> {
        let response = web.get(path).await?;
        assert!(response.status().is_success());

        let page = kuchikiki::parse_html().one(response.text().await?);

        Ok(page
            .select("a.release")
            .expect("missing heading")
            .map(|el| {
                let attributes = el.attributes.borrow();
                attributes.get("href").unwrap().to_string()
            })
            .collect())
    }

    #[test]
    fn releases_by_stars() {
        async_wrapper(|env| async move {
            env.fake_release()
                .await
                .name("crate_that_succeeded_with_github")
                .version("0.1.0")
                .github_stats("some/repo", 66, 22, 11)
                .release_time(timestamp(2020, 4, 16, 4, 33, 50))
                .create()
                .await?;

            env.fake_release()
                .await
                .name("crate_that_succeeded_with_github")
                .version("0.2.0")
                .github_stats("some/repo", 66, 22, 11)
                .release_time(timestamp(2020, 4, 20, 4, 33, 50))
                .create()
                .await?;

            env.fake_release()
                .await
                .name("crate_that_succeeded_without_github")
                .release_time(timestamp(2020, 5, 16, 4, 33, 50))
                .version("0.2.0")
                .create()
                .await?;

            env.fake_release()
                .await
                .name("crate_that_failed_with_github")
                .version("0.1.0")
                .github_stats("some/repo", 33, 22, 11)
                .release_time(timestamp(2020, 6, 16, 4, 33, 50))
                .build_result_failed()
                .create()
                .await?;

            let links = get_release_links("/releases/stars", &env.web_app().await).await?;

            // output is sorted by stars, not release-time
            assert_eq!(links.len(), 2);
            assert_eq!(
                links[0],
                "/crate_that_succeeded_with_github/0.2.0/crate_that_succeeded_with_github/"
            );
            assert_eq!(links[1], "/crate/crate_that_failed_with_github/0.1.0");

            Ok(())
        })
    }

    #[test]
    fn failures_by_stars() {
        async_wrapper(|env| async move {
            env.fake_release()
                .await
                .name("crate_that_succeeded_with_github")
                .version("0.1.0")
                .github_stats("some/repo", 66, 22, 11)
                .release_time(timestamp(2020, 4, 16, 4, 33, 50))
                .create()
                .await?;

            env.fake_release()
                .await
                .name("crate_that_succeeded_with_github")
                .version("0.2.0")
                .github_stats("some/repo", 66, 22, 11)
                .release_time(timestamp(2020, 4, 20, 4, 33, 50))
                .create()
                .await?;

            env.fake_release()
                .await
                .name("crate_that_succeeded_without_github")
                .release_time(timestamp(2020, 5, 16, 4, 33, 50))
                .version("0.2.0")
                .create()
                .await?;

            env.fake_release()
                .await
                .name("crate_that_failed_with_github")
                .version("0.1.0")
                .github_stats("some/repo", 33, 22, 11)
                .release_time(timestamp(2020, 6, 16, 4, 33, 50))
                .build_result_failed()
                .create()
                .await?;

            let links = get_release_links("/releases/failures", &env.web_app().await).await?;

            // output is sorted by stars, not release-time
            assert_eq!(links.len(), 1);
            assert_eq!(links[0], "/crate/crate_that_failed_with_github/0.1.0");

            Ok(())
        })
    }

    #[test]
    fn releases_failed_by_time() {
        async_wrapper(|env| async move {
            env.fake_release()
                .await
                .name("crate_that_succeeded_with_github")
                .version("0.1.0")
                .github_stats("some/repo", 33, 22, 11)
                .release_time(timestamp(2020, 4, 16, 4, 33, 50))
                .create()
                .await?;
            // make sure that crates get at most one release shown, so they don't crowd the page
            env.fake_release()
                .await
                .name("crate_that_succeeded_with_github")
                .github_stats("some/repo", 33, 22, 11)
                .release_time(timestamp(2020, 5, 16, 4, 33, 50))
                .version("0.2.0")
                .create()
                .await?;
            env.fake_release()
                .await
                .name("crate_that_failed")
                .version("0.1.0")
                .release_time(timestamp(2020, 6, 16, 4, 33, 50))
                .build_result_failed()
                .create()
                .await?;

            let links =
                get_release_links("/releases/recent-failures", &env.web_app().await).await?;

            assert_eq!(links.len(), 1);
            assert_eq!(links[0], "/crate/crate_that_failed/0.1.0");

            Ok(())
        })
    }

    #[test]
    fn releases_homepage_and_recent() {
        async_wrapper(|env| async move {
            env.fake_release()
                .await
                .name("crate_that_succeeded_with_github")
                .version("0.1.0")
                .github_stats("some/repo", 33, 22, 11)
                .release_time(timestamp(2020, 4, 16, 4, 33, 50))
                .create()
                .await?;
            env.fake_release()
                .await
                .name("crate_that_succeeded_with_github")
                .version("0.2.0-rc")
                .github_stats("some/repo", 33, 22, 11)
                .release_time(timestamp(2020, 4, 16, 8, 33, 50))
                .build_result_failed()
                .create()
                .await?;
            env.fake_release()
                .await
                .name("crate_that_succeeded_with_github")
                .github_stats("some/repo", 33, 22, 11)
                .release_time(timestamp(2020, 5, 16, 4, 33, 50))
                .version("0.2.0")
                .create()
                .await?;
            env.fake_release()
                .await
                .name("crate_that_failed")
                .version("0.1.0")
                .release_time(timestamp(2020, 6, 16, 4, 33, 50))
                .build_result_failed()
                .create()
                .await?;

            // make sure that crates get at most one release shown, so they don't crowd the homepage
            assert_eq!(
                get_release_links("/", &env.web_app().await).await?,
                [
                    "/crate/crate_that_failed/0.1.0",
                    "/crate_that_succeeded_with_github/0.2.0/crate_that_succeeded_with_github/",
                ]
            );

            // but on the main release list they all show, including prerelease
            assert_eq!(
                get_release_links("/releases", &env.web_app().await).await?,
                [
                    "/crate/crate_that_failed/0.1.0",
                    "/crate_that_succeeded_with_github/0.2.0/crate_that_succeeded_with_github/",
                    "/crate/crate_that_succeeded_with_github/0.2.0-rc",
                    "/crate_that_succeeded_with_github/0.1.0/crate_that_succeeded_with_github/",
                ]
            );

            Ok(())
        })
    }

    #[test]
    fn release_activity() {
        async_wrapper(|env| async move {
            let web = env.web_app().await;

            let empty_data = format!("data: [{}]", vec!["0"; 30].join(", "));

            // no data / only zeros without releases
            let response = web.get("/releases/activity").await?;
            assert!(response.status().is_success());
            let text = response.text().await?;
            assert_eq!(text.matches(&empty_data).count(), 2);

            env.fake_release()
                .await
                .name("some_random_crate")
                .create()
                .await?;
            env.fake_release()
                .await
                .name("some_random_crate_that_failed")
                .build_result_failed()
                .create()
                .await?;

            // same when the release is on the current day, since we ignore today.
            let response = web.get("/releases/activity").await?;
            assert!(response.status().is_success());
            assert_eq!(response.text().await?.matches(&empty_data).count(), 2);

            env.fake_release()
                .await
                .name("some_random_crate_yesterday")
                .release_time(Timestamp::now() - SignedDuration::from_hours(24))
                .create()
                .await?;
            env.fake_release()
                .await
                .name("some_random_crate_that_failed_yesterday")
                .build_result_failed()
                .release_time(Timestamp::now() - SignedDuration::from_hours(24))
                .create()
                .await?;

            // with releases yesterday we get the data we want
            let response = web.get("/releases/activity").await?;
            assert!(response.status().is_success());
            let text = response.text().await?;
            // counts contain both releases
            assert!(text.contains(&format!("data: [{}, 2]", vec!["0"; 29].join(", "))));
            // failures only one
            assert!(text.contains(&format!("data: [{}, 1]", vec!["0"; 29].join(", "))));

            Ok(())
        })
    }

    #[test]
    fn release_feed() {
        async_wrapper(|env| async move {
            let web = env.web_app().await;
            web.assert_success("/releases/feed").await?;

            env.fake_release()
                .await
                .name("some_random_crate")
                .create()
                .await?;
            env.fake_release()
                .await
                .name("some_random_crate_that_failed")
                .build_result_failed()
                .create()
                .await?;
            web.assert_success("/releases/feed").await?;
            Ok(())
        })
    }

    #[test]
    fn test_releases_queue() {
        async_wrapper(|env| async move {
            let web = env.web_app().await;

            let empty =
                kuchikiki::parse_html().one(web.get("/releases/queue").await?.text().await?);
            assert!(
                empty
                    .select(".queue-list > strong")
                    .expect("missing heading")
                    .any(|el| el.text_contents().contains("nothing"))
            );
            assert!(
                empty
                    .select("h3")
                    .expect("missing heading")
                    .any(|el| el.text_contents() == "Build Queue")
            );

            assert!(
                !empty
                    .select("h3, h4")
                    .expect("missing heading")
                    .any(|el| el.text_contents().contains("active CDN deployments"))
            );
            assert_eq!(empty.select(".warning").unwrap().count(), 0);

            let queue = env.build_queue()?;
            queue.add_crate(&FOO, &V1, 0.into()).await?;
            queue.add_crate(&BAR, &V2, 10.into()).await?;
            queue.add_crate(&BAZ, &V3, 10.into()).await?;

            let full = kuchikiki::parse_html().one(web.get("/releases/queue").await?.text().await?);
            let items = full
                .select(".queue-list > li")
                .expect("missing list items")
                .collect::<Vec<_>>();

            assert_eq!(items.len(), 3);
            let headings: Vec<_> = full
                .select(".queue-priority > h4")
                .unwrap()
                .map(|node| node.text_contents().trim().to_string())
                .collect();
            assert_eq!(headings, ["high priority", "repair rebuilds (-10)"]);
            let descriptions: Vec<_> = full
                .select(".queue-priority .about > p")
                .unwrap()
                .map(|node| node.text_contents())
                .collect();
            assert_eq!(
                descriptions,
                [Priority::BROKEN_RUSTDOC.description().unwrap()]
            );
            // numbering continues across the priority sections
            let starts: Vec<_> = full
                .select("ol.queue-list")
                .unwrap()
                .map(|node| node.attributes.borrow().get("start").unwrap().to_string())
                .collect();
            assert_eq!(starts, ["1", "2"]);

            let expected = [("foo", V1), ("bar", V2), ("baz", V3)];
            for (li, expected) in items.iter().zip(&expected) {
                let a = li.as_node().select_first("a").expect("missing link");
                assert!(a.text_contents().contains(expected.0));
                assert!(a.text_contents().contains(&expected.1.to_string()));
                assert_eq!(
                    a.attributes.borrow().get("href"),
                    Some(
                        format!("https://crates.io/crates/{}/{}", expected.0, expected.1).as_str()
                    )
                );
            }

            Ok(())
        });
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_releases_queue_shows_length_warning_when_threshold_is_exceeded() -> Result<()> {
        let env = TestEnvironment::new().await?;
        let web = env.web_app().await;
        let queue = env.build_queue()?;

        for idx in 0..1001 {
            let name = KrateName::from_str(&format!("queued-crate-{idx}"))?;
            queue.add_crate(&name, &V1, 0.into()).await?;
        }

        let page = kuchikiki::parse_html().one(web.get("/releases/queue").await?.text().await?);
        let warning = page
            .select(".warning")
            .expect("missing warning container")
            .next()
            .expect("missing queue warning");

        assert!(warning.text_contents().contains("build queue is too long"));
        assert!(warning.text_contents().contains("The team is notified"));

        Ok(())
    }

    #[test]
    fn test_releases_queue_in_progress() {
        async_wrapper(|env| async move {
            let web = env.web_app().await;

            // we have two queued releases, where the build for one is already in progress
            let queue = env.build_queue()?;
            queue.add_crate(&FOO, &V1, 0.into()).await?;
            queue.add_crate(&BAR, &V2, 0.into()).await?;

            env.fake_release()
                .await
                .name("foo")
                .version(V1)
                .builds(vec![
                    FakeBuild::default()
                        .build_status(BuildStatus::InProgress)
                        .rustc_version_date(2022, 1, 1)
                        .docsrs_version("docs.rs 4.0.0"),
                ])
                .create()
                .await?;

            let full = kuchikiki::parse_html().one(web.get("/releases/queue").await?.text().await?);

            let in_progress_items: Vec<_> = full
                .select("table tbody tr td:first-child > a")
                .expect("missing in progress build rows")
                .map(|node| node.text_contents().trim().to_string())
                .collect();
            assert_eq!(in_progress_items, vec![format!("foo {V1}")]);

            let queued_items: Vec<_> = full
                .select(".queue-list > li > a")
                .expect("missing queued list items")
                .map(|node| node.text_contents().trim().to_string())
                .collect();
            assert_eq!(queued_items, vec![format!("bar {V2}")]);

            let runtime_columns: Vec<_> = full
                .select("table tbody tr td:nth-child(2), table tbody tr td:nth-child(3)")
                .expect("missing duration columns")
                .map(|node| node.text_contents().trim().to_string())
                .collect();
            assert_eq!(runtime_columns.len(), 2);
            assert!(runtime_columns.into_iter().all(|value| !value.is_empty()));

            Ok(())
        });
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_releases_queue_links_existing_releases_to_builds_page() -> Result<()> {
        let env = TestEnvironment::new().await?;
        let web = env.web_app().await;

        env.fake_release()
            .await
            .name(FOO)
            .version(V1)
            .create()
            .await?;

        let queue = env.build_queue()?;
        queue.add_crate(&FOO, &V1, 0.into()).await?;
        // known crate, but unknown version
        queue.add_crate(&FOO, &V2, 0.into()).await?;
        queue.add_crate(&FOO, &V3, Priority::CONTINUOUS).await?;
        env.fake_release()
            .await
            .name(FOO)
            .version(V3)
            .create()
            .await?;

        let page =
            kuchikiki::parse_html().one(web.get("/releases/queue?expand=1").await?.text().await?);
        let links: Vec<_> = page
            .select(".queue-list > li > a, .rebuild-queue-list > li > a")
            .unwrap()
            .map(|a| a.attributes.borrow().get("href").unwrap().to_string())
            .collect();
        assert_eq!(
            links,
            [
                format!("/crate/{FOO}/{V1}/builds"),
                format!("https://crates.io/crates/{FOO}/{V2}"),
                format!("/crate/{FOO}/{V3}/builds"),
            ]
        );
        web.assert_success(&links[0]).await?;

        Ok(())
    }

    #[test]
    fn test_releases_rebuild_queue_empty() {
        async_wrapper(|env| async move {
            let web = env.web_app().await;

            let empty =
                kuchikiki::parse_html().one(web.get("/releases/queue").await?.text().await?);

            assert!(
                empty
                    .select(".about > p")
                    .expect("missing heading")
                    .any(|el| el.text_contents().contains("We continuously rebuild"))
            );

            assert!(
                empty
                    .select(".about > p")
                    .expect("missing heading")
                    .any(|el| el.text_contents().contains("crates in the rebuild queue"))
            );

            Ok(())
        });
    }

    #[test]
    fn test_releases_rebuild_queue_with_crates() {
        async_wrapper(|env| async move {
            let web = env.web_app().await;
            let queue = env.build_queue()?;
            queue.add_crate(&FOO, &V1, Priority::CONTINUOUS).await?;
            queue.add_crate(&BAR, &V2, 21.into()).await?;
            queue.add_crate(&BAZ, &V3, 19.into()).await?;

            let full = kuchikiki::parse_html().one(web.get("/releases/queue").await?.text().await?);
            let items = full
                .select(".rebuild-queue-list > li")
                .expect("missing list items")
                .collect::<Vec<_>>();

            // empty because expand_rebuild_queue is not set
            assert_eq!(items.len(), 0);
            let headings: Vec<_> = full
                .select("h3, h4")
                .unwrap()
                .map(|node| node.text_contents().trim().to_string())
                .collect();
            assert_eq!(
                headings,
                [
                    "Currently being built",
                    "Build Queue",
                    "custom priority (-19)",
                    "automated rebuilds (-20)"
                ]
            );
            assert!(
                full.select(".about > p")
                    .expect("missing heading")
                    .any(|el| el
                        .text_contents()
                        .contains("There are currently 2 crates in the rebuild queue"))
            );

            let full = kuchikiki::parse_html()
                .one(web.get("/releases/queue?expand=1").await?.text().await?);
            let build_queue_list = full
                .select(".queue-list > li")
                .expect("missing list items")
                .collect::<Vec<_>>();
            let rebuild_queue_list = full
                .select(".rebuild-queue-list > li")
                .expect("missing list items")
                .collect::<Vec<_>>();

            assert_eq!(build_queue_list.len(), 1);
            assert_eq!(rebuild_queue_list.len(), 2);
            let starts: Vec<_> = full
                .select("ol.queue-list, ol.rebuild-queue-list")
                .unwrap()
                .map(|node| node.attributes.borrow().get("start").unwrap().to_string())
                .collect();
            assert_eq!(starts, ["1", "2"]);
            for li in build_queue_list.iter().chain(&rebuild_queue_list) {
                let a = li.as_node().select_first("a").expect("missing link");
                let text = a.text_contents();
                let mut parts = text.split_whitespace();
                let name = parts.next().expect("missing crate name");
                let version = parts.next().expect("missing crate version");
                assert_eq!(
                    a.attributes.borrow().get("href"),
                    Some(format!("https://crates.io/crates/{name}/{version}").as_str())
                );
            }
            assert!(
                rebuild_queue_list
                    .iter()
                    .any(|li| li.text_contents().contains("foo"))
            );
            assert!(
                rebuild_queue_list
                    .iter()
                    .any(|li| li.text_contents().contains("bar"))
            );
            assert!(
                build_queue_list
                    .iter()
                    .any(|li| li.text_contents().contains("baz"))
            );
            assert!(
                !rebuild_queue_list
                    .iter()
                    .any(|li| li.text_contents().contains("baz"))
            );

            Ok(())
        });
    }

    #[test]
    fn home_page_description_title_escapes_quotes() {
        let description = r#"A "quoted" crate description"#;
        let mut page = HomePage {
            documentation_statistics: None,
            recent_releases: vec![Release {
                name: FOO,
                version: V1,
                description: Some(description.into()),
                target_name: None,
                rustdoc_status: true,
                build_time: None,
                release_time: None,
                stars: 0,
                has_unyanked_releases: Some(true),
            }],
        };

        let html = kuchikiki::parse_html().one(
            page.render_with_request_context("test-nonce".into(), RequestedHost::test(APEX_HOST))
                .unwrap(),
        );
        let description_element = html
            .select_first(".recent-releases-container .description")
            .expect("missing release description");

        assert_eq!(
            description_element.attributes.borrow().get("title"),
            Some(description),
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn home_page_shows_cached_documentation_statistics() -> Result<()> {
        let env = TestEnvironment::new().await?;
        let mut conn = env.async_conn().await?;
        set_config(
            &mut conn,
            ConfigName::DocumentationStatistics,
            DocumentationStatistics::new_at(1_234_567_890, timestamp(2020, 1, 2, 3, 4, 5)),
        )
        .await?;
        drop(conn);

        let response = env.web_app().await.assert_success("/").await?;
        let html = kuchikiki::parse_html().one(response.text().await?);
        let statistics = html.select_first(".documentation-statistics").unwrap();
        assert_eq!(
            statistics.attributes.borrow().get("title"),
            Some("Last updated: Jan 02, 2020"),
        );
        assert_eq!(
            statistics
                .as_node()
                .select_first(".documentation-file-count")
                .unwrap()
                .text_contents(),
            "1,234,567,890",
        );
        assert_eq!(
            statistics
                .as_node()
                .select_first(".documentation-statistics-label")
                .unwrap()
                .text_contents(),
            "Documentation files hosted",
        );
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn home_page_without_documentation_statistics() -> Result<()> {
        let env = TestEnvironment::new().await?;
        let response = env.web_app().await.assert_success("/").await?;
        let html = kuchikiki::parse_html().one(response.text().await?);
        assert!(html.select_first(".documentation-statistics").is_err());
        assert!(html.select_first(".landing-search-form").is_ok());
        Ok(())
    }

    #[test]
    fn home_page_links() {
        async_wrapper(|env| async move {
            let web = env.web_app().await;
            env.fake_release()
                .await
                .name("some_random_crate")
                .add_owner(CrateOwner {
                    login: "foobar".into(),
                    avatar: "https://example.org/foobar".into(),
                    kind: OwnerKind::User,
                })
                .create()
                .await?;

            let mut urls = vec![];
            let mut seen = HashSet::new();
            seen.insert("".to_owned());

            let resp = web.get("/").await?;
            resp.assert_cache_control(CachePolicy::ShortInCdnAndBrowser, env.config());

            assert!(resp.status().is_success());

            let html = kuchikiki::parse_html().one(resp.text().await?);
            for link in html.select("a").unwrap() {
                let link = link.as_node().as_element().unwrap();

                urls.push(link.attributes.borrow().get("href").unwrap().to_owned());
            }

            while let Some(url) = urls.pop() {
                // Skip urls we've already checked
                if !seen.insert(url.clone()) {
                    continue;
                }

                let resp =
                    if url.starts_with("http://") || url.starts_with("https://") || url == "#" {
                        // Skip external links
                        continue;
                    } else {
                        web.get(&url).await?
                    };
                let status = resp.status();
                assert!(
                    status.is_success(),
                    "failed to GET {url}: {status}, {:?}",
                    resp.headers().get("Location"),
                );
            }

            Ok(())
        });
    }

    #[test]
    fn check_releases_page_content() {
        // NOTE: this is a little fragile and may have to be updated if the HTML layout changes
        let sel = ".pure-menu-horizontal>.pure-menu-list>.pure-menu-item>.pure-menu-link>.title";
        async_wrapper(|env| async move {
            for url in &[
                "/releases",
                "/releases/stars",
                "/releases/recent-failures",
                "/releases/failures",
                "/releases/activity",
                "/releases/queue",
            ] {
                let page = kuchikiki::parse_html()
                    .one(env.web_app().await.get(url).await.unwrap().text().await?);
                assert_eq!(page.select("#crate-title").unwrap().count(), 1);
                let not_matching = page
                    .select(sel)
                    .unwrap()
                    .map(|node| node.text_contents())
                    .zip(
                        [
                            "Recent",
                            "Stars",
                            "Recent Failures",
                            "Failures By Stars",
                            "Activity",
                            "Queue",
                        ]
                        .iter(),
                    )
                    .filter(|(a, b)| a.as_str() != **b)
                    .collect::<Vec<_>>();
                if !not_matching.is_empty() {
                    let not_found = not_matching.iter().map(|(_, b)| b).collect::<Vec<_>>();
                    let found = not_matching.iter().map(|(a, _)| a).collect::<Vec<_>>();
                    assert!(
                        not_matching.is_empty(),
                        "Titles did not match for URL `{url}`: not found: {not_found:?}, found: {found:?}",
                    );
                }
            }

            Ok(())
        });
    }

    #[test]
    fn check_owner_releases_redirect() {
        async_wrapper(|env| async move {
            let web = env.web_app().await;

            web.assert_redirect_unchecked("/releases/someone", "https://crates.io/users/someone")
                .await?;
            Ok(())
        });
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn crates_not_on_docsrs() -> Result<()> {
        let env = TestEnvironment::new().await?;

        let web = env.web_app().await;
        env.fake_release()
            .await
            .name("some_random_crate")
            .create()
            .await?;

        env.test_registry()
            .mock_search(registry_api::SearchQuery::from("some_random_crate"))
            .crate_names([
                "some_random_crate",
                "some_random_crate2",
                "some_random_crate3",
            ])
            .create()
            .await;

        let response = web.get("/releases/search?query=some_random_crate").await?;
        assert!(response.status().is_success());

        let page = kuchikiki::parse_html().one(response.text().await?);

        assert_eq!(page.select("div.name.not-available").unwrap().count(), 2);
        assert_eq!(
            page.select("div.name:not(.not-available)").unwrap().count(),
            1
        );

        Ok(())
    }

    #[test]
    fn recent_failures_correct_pagination_links() {
        async_wrapper(|env| async move {
            for i in 0..RELEASES_IN_RELEASES + 1 {
                env.fake_release()
                    .await
                    .name("failed")
                    .version(format!("0.0.{i}"))
                    .build_result_failed()
                    .create()
                    .await?;
            }

            let web = env.web_app().await;

            let response = web.get("/releases/recent-failures").await?;
            assert!(response.status().is_success());

            let page = kuchikiki::parse_html().one(response.text().await?);
            assert_eq!(
                page.select("div.description")
                    .unwrap()
                    .next()
                    .unwrap()
                    .text_contents(),
                "Recent crates failed to build"
            );

            let next_page_link = page.select("div.pagination > a").unwrap().next().unwrap();
            assert_eq!(next_page_link.text_contents().trim(), "Next Page");

            let next_page_url = next_page_link
                .attributes
                .borrow()
                .get("href")
                .unwrap()
                .to_owned();
            assert_eq!(next_page_url, "/releases/recent-failures/2");

            let response = web.get(&next_page_url).await?;
            assert!(response.status().is_success());

            let page = kuchikiki::parse_html().one(response.text().await?);
            assert_eq!(
                page.select("div.description")
                    .unwrap()
                    .next()
                    .unwrap()
                    .text_contents(),
                "Recent crates failed to build"
            );
            assert_eq!(
                page.select(".recent-releases-container > ul > li .name")
                    .unwrap()
                    .next()
                    .unwrap()
                    .text_contents()
                    .trim(),
                "failed-0.0.0"
            );

            Ok(())
        });
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn release_lists_respect_configured_page_limit() -> Result<()> {
        let config = Config::builder()
            .test_config()?
            .release_lists_max_page(1)
            .build();
        let env = TestEnvironment::builder().config(config).build().await?;

        for i in 0..RELEASES_IN_RELEASES {
            env.fake_release()
                .await
                .name("paginated")
                .version(format!("0.0.{i}"))
                .create()
                .await?;
        }

        let web = env.web_app().await;
        let page = kuchikiki::parse_html().one(
            web.assert_success("/releases/recent/1")
                .await?
                .text()
                .await?,
        );
        assert_eq!(
            page.select(".recent-releases-container > ul > li")
                .unwrap()
                .count(),
            RELEASES_IN_RELEASES as usize
        );
        assert_eq!(page.select("div.pagination > a").unwrap().count(), 0);

        for path in [
            "/releases/recent/2",
            "/releases/stars/2",
            "/releases/recent-failures/2",
            "/releases/failures/2",
            "/releases/recent/0",
            "/releases/recent/9223372036854775807",
        ] {
            web.assert_not_found(path).await?;
        }

        Ok(())
    }

    #[test]
    fn test_search_std() {
        async_wrapper(|env| async move {
            let web = env.web_app().await;
            let registry = env.test_registry();

            async fn inner(
                registry: &TestRegistry,
                web: &impl AxumRouterTestExt,
                krate: &str,
            ) -> Result<(), anyhow::Error> {
                registry
                    .mock_search(SearchQuery::from(krate))
                    .crate_names(["other"])
                    .create()
                    .await;

                let full = kuchikiki::parse_html().one(
                    web.assert_success(&format!("/releases/search?query={krate}"))
                        .await?
                        .text()
                        .await?,
                );
                let items = full
                    .select("ul a.release")
                    .expect("missing list items")
                    .collect::<Vec<_>>();

                // empty because expand_rebuild_queue is not set
                let item_element = items.first().unwrap();
                let item = item_element.as_node();
                assert_eq!(
                    item.select(".name")
                        .unwrap()
                        .next()
                        .unwrap()
                        .text_contents(),
                    "std"
                );
                assert_eq!(
                    item.select(".description")
                        .unwrap()
                        .next()
                        .unwrap()
                        .text_contents(),
                    "Rust standard library",
                );
                assert_eq!(
                    item_element.attributes.borrow().get("href").unwrap(),
                    "https://doc.rust-lang.org/stable/std/"
                );

                Ok(())
            }

            inner(registry, &web, "std").await?;
            inner(registry, &web, "libstd").await?;

            Ok(())
        });
    }
}
