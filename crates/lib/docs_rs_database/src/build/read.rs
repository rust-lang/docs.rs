use super::{Build, BuildLog, BuildState, EarlyFailure, Finished, StoredError, logs::LogRows};
use anyhow::Result;
use docs_rs_types::{
    BuildId, BuildStatus, ByteSize, KrateName, NullableTimestamp, RustcVersion, Version,
};
use jiff::Timestamp;
use sqlx::QueryBuilder;

#[derive(sqlx::FromRow)]
struct BuildRow {
    id: BuildId,
    build_status: BuildStatus,
    #[sqlx(try_from = "NullableTimestamp")]
    build_started: Option<Timestamp>,
    #[sqlx(try_from = "NullableTimestamp")]
    build_finished: Option<Timestamp>,
    rustc_version: Option<RustcVersion>,
    docsrs_version: Option<String>,
    memory_peak: Option<ByteSize>,
    documentation_size: Option<ByteSize>,
    errors: Option<String>,
    error_kind: Option<String>,
    has_legacy_output: bool,
    logs: LogRows,
}

/// Without a `WHERE`, callers add their own.
const SELECT_BUILDS: &str = r#"
    SELECT
        builds.id,
        builds.build_status,
        builds.build_started,
        builds.build_finished,
        builds.rustc_version,
        builds.docsrs_version,
        builds.memory_peak,
        builds.documentation_size,
        builds.errors,
        builds.error_kind,
        builds.output IS NOT NULL AS has_legacy_output,
        (
            SELECT array_agg(row(builds_logs.log_filename, builds_logs.success))
            FROM builds_logs
            WHERE builds_logs.build_id = builds.id
        ) AS logs
    FROM builds
    INNER JOIN releases ON releases.id = builds.rid
    INNER JOIN crates ON crates.id = releases.crate_id
"#;

impl BuildRow {
    fn into_build(self) -> Build {
        // Compiler metadata distinguishes completed compilation from early failure;
        // completion timestamps describe when either kind of attempt ended.
        let early_failure = self.rustc_version.is_none() && self.docsrs_version.is_none();
        let error = (self.errors.is_some() || self.error_kind.is_some()).then_some(StoredError {
            message: self.errors,
            kind: self.error_kind,
        });
        let state = match (self.build_status, early_failure) {
            (BuildStatus::InProgress, _) => BuildState::InProgress,
            (BuildStatus::Failure, true) => BuildState::EarlyFailure(EarlyFailure {
                finished_at: self.build_finished,
                error,
            }),
            _ => BuildState::Finished(Finished {
                error,
                finished_at: self.build_finished,
                rustc_version: self.rustc_version,
                docsrs_version: self.docsrs_version,
                memory_peak: self.memory_peak,
                documentation_size: self.documentation_size,
                has_legacy_output: self.has_legacy_output,
            }),
        };
        Build {
            id: self.id,
            status: self.build_status,
            started_at: self.build_started,
            logs: Some(BuildLog::from_rows(self.id, self.logs)).filter(|logs| !logs.is_empty()),
            state,
        }
    }
}

impl Build {
    /// Open an existing attempt without creating a new one or changing its state.
    pub async fn open(conn: &mut sqlx::PgConnection, id: BuildId) -> Result<Self> {
        Ok(QueryBuilder::new(SELECT_BUILDS)
            .push("WHERE builds.id = ")
            .push_bind(id)
            .build_query_as::<BuildRow>()
            .fetch_one(conn)
            .await?
            .into_build())
    }

    /// Load all attempts in one query, newest first.
    pub async fn for_release(
        conn: &mut sqlx::PgConnection,
        name: &KrateName,
        version: &Version,
    ) -> Result<Vec<Self>> {
        Ok(QueryBuilder::new(SELECT_BUILDS)
            .push("WHERE crates.name = ")
            .push_bind(name)
            .push(" AND releases.version = ")
            .push_bind(version)
            .push(" ORDER BY builds.id DESC")
            .build_query_as::<BuildRow>()
            .fetch_all(conn)
            .await?
            .into_iter()
            .map(BuildRow::into_build)
            .collect())
    }

    /// Load an attempt only if it belongs to the requested crate and version.
    pub async fn find_for_release(
        conn: &mut sqlx::PgConnection,
        name: &KrateName,
        version: &Version,
        id: BuildId,
    ) -> Result<Option<Self>> {
        Ok(QueryBuilder::new(SELECT_BUILDS)
            .push("WHERE builds.id = ")
            .push_bind(id)
            .push(" AND crates.name = ")
            .push_bind(name)
            .push(" AND releases.version = ")
            .push_bind(version)
            .build_query_as::<BuildRow>()
            .fetch_optional(conn)
            .await?
            .map(BuildRow::into_build))
    }
}

#[cfg(test)]
mod tests {
    use super::super::{logs::tests::log, tests::*, *};
    use crate::{
        Config,
        releases::{initialize_crate, initialize_release},
        testing::TestDatabase,
    };
    use docs_rs_config::AppConfig as _;
    use docs_rs_opentelemetry::testing::TestMetrics;
    use docs_rs_types::testing::{KRATE, V0_1};
    use docs_rs_utils::BUILD_VERSION;

    #[tokio::test(flavor = "multi_thread")]
    async fn typed_reads_preserve_metadata_scope_and_legacy_builds() -> Result<()> {
        let metrics = TestMetrics::new();
        let db = TestDatabase::new(&Config::test_config()?, metrics.provider()).await?;
        let mut conn = db.async_conn().await?;
        let crate_id = initialize_crate(&mut conn, &KRATE).await?;
        let release_id = initialize_release(&mut conn, crate_id, &V0_1).await?;
        let finished = Build::start(release_id)
            .save(&mut conn)
            .await?
            .finish()
            .rustc_version(&RUSTC_VERSION.parse()?)
            .successful(true)
            .memory_peak(ByteSize::mib(12))
            .save(&mut conn)
            .await?;
        assert_eq!(
            finished.state().docsrs_version(),
            Some(format!("docsrs {BUILD_VERSION}").as_str())
        );
        assert!(finished.state().finished_at.is_some());
        assert!(finished.started_at.is_some());
        let id = finished.id();
        sqlx::query("INSERT INTO builds_logs (build_id, log_filename, success) VALUES ($1, 'target.txt', false)")
            .bind(id.0).execute(&mut *conn).await?;
        sqlx::query("UPDATE builds SET output = 'legacy log' WHERE id = $1")
            .bind(id.0)
            .execute(&mut *conn)
            .await?;

        let detail = Build::find_for_release(&mut conn, &KRATE, &V0_1, id)
            .await?
            .unwrap();
        assert_eq!(detail.status(), BuildStatus::Success);
        assert_eq!(detail.display_status(), BuildStatus::PartialFailure);
        assert_eq!(
            detail.logs()?,
            [log(detail.id(), "target.txt", Some(false))]
        );
        assert!(detail.finished().is_some_and(Finished::has_legacy_output));
        assert!(
            Build::find_for_release(&mut conn, &KRATE, &docs_rs_types::testing::V1, id)
                .await?
                .is_none()
        );

        let in_progress = Build::start(release_id).save(&mut conn).await?;
        let builds = Build::for_release(&mut conn, &KRATE, &V0_1).await?;
        assert_eq!(
            builds.iter().map(Build::id).collect::<Vec<_>>(),
            vec![in_progress.id(), id]
        );
        assert!(builds[0].fetch_legacy_output(&mut conn).await?.is_none());
        assert_eq!(
            builds[1].fetch_legacy_output(&mut conn).await?.unwrap(),
            "legacy log"
        );
        assert!(matches!(builds[0].state(), BuildState::InProgress));
        assert!(builds[0].duration().is_some());

        // Successful historical rows need not have either lifecycle timestamp.
        sqlx::query("UPDATE builds SET build_started = NULL, build_finished = NULL, rustc_version = NULL WHERE id = $1")
            .bind(id.0).execute(&mut *conn).await?;
        let legacy = Build::open(&mut conn, id).await?;
        assert!(matches!(legacy.state(), BuildState::Finished(_)));
        assert!(legacy.build_time().is_none());
        assert!(legacy.duration().is_none());
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn inconsistent_rows_are_loaded() -> Result<()> {
        let metrics = TestMetrics::new();
        let db = TestDatabase::new(&Config::test_config()?, metrics.provider()).await?;
        let mut conn = db.async_conn().await?;
        let crate_id = initialize_crate(&mut conn, &KRATE).await?;
        let release_id = initialize_release(&mut conn, crate_id, &V0_1).await?;
        let build = Build::start(release_id).save(&mut conn).await?;

        sqlx::query("UPDATE builds SET build_finished = NOW() WHERE id = $1")
            .bind(build.id().0)
            .execute(&mut *conn)
            .await?;
        let reopened = Build::open(&mut conn, build.id()).await?;
        assert!(matches!(reopened.state(), BuildState::InProgress));

        sqlx::query(
            "UPDATE builds SET build_status = 'failure', error_kind = 'SomeKind' WHERE id = $1",
        )
        .bind(build.id().0)
        .execute(&mut *conn)
        .await?;
        let error = Build::open(&mut conn, build.id()).await?.error().cloned();
        assert_eq!(
            error,
            Some(StoredError {
                message: None,
                kind: Some("SomeKind".into()),
            })
        );
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn open_distinguishes_early_and_finished_failures() -> Result<()> {
        let metrics = TestMetrics::new();
        let db = TestDatabase::new(&Config::test_config()?, metrics.provider()).await?;
        let mut conn = db.async_conn().await?;
        let crate_id = initialize_crate(&mut conn, &KRATE).await?;
        let release_id = initialize_release(&mut conn, crate_id, &V0_1).await?;
        let early = Build::start(release_id)
            .save(&mut conn)
            .await?
            .fail_early()
            .save(&mut conn)
            .await?;
        assert!(early.state().finished_at.is_some());
        let reopened = Build::open(&mut conn, early.id()).await?;
        assert!(reopened.duration().is_some());
        assert!(matches!(
            Build::open(&mut conn, early.id()).await?.state(),
            BuildState::EarlyFailure(_)
        ));
        // Historical failures remain early even without a known end time.
        sqlx::query("UPDATE builds SET build_finished = NULL WHERE id = $1")
            .bind(early.id().0)
            .execute(&mut *conn)
            .await?;
        let historical = Build::open(&mut conn, early.id()).await?;
        assert!(matches!(historical.state(), BuildState::EarlyFailure(_)));
        assert!(historical.duration().is_none());
        let finished = Build::start(release_id)
            .save(&mut conn)
            .await?
            .finish()
            .rustc_version(&RUSTC_VERSION.parse()?)
            .docsrs_version("docs.rs test")
            .successful(false)
            .save(&mut conn)
            .await?;
        assert!(matches!(
            Build::open(&mut conn, finished.id()).await?.state(),
            BuildState::Finished(_)
        ));
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn logs_with_unknown_result_can_be_loaded() -> Result<()> {
        let metrics = TestMetrics::new();
        let db = TestDatabase::new(&Config::test_config()?, metrics.provider()).await?;
        let mut conn = db.async_conn().await?;
        let crate_id = initialize_crate(&mut conn, &KRATE).await?;
        let release_id = initialize_release(&mut conn, crate_id, &V0_1).await?;
        let build = Build::start(release_id).save(&mut conn).await?;
        sqlx::query("INSERT INTO builds_logs (build_id, log_filename) VALUES ($1, 'target.txt')")
            .bind(build.id())
            .execute(&mut *conn)
            .await?;
        let build = finish(build, &mut conn).await?;
        let reopened = Build::open(&mut conn, build.id()).await?;
        assert_eq!(reopened.logs()?, [log(build.id(), "target.txt", None)]);
        assert_eq!(reopened.display_status(), BuildStatus::Success);
        Ok(())
    }
}
