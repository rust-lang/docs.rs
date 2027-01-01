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
    build_server: Option<String>,
    rustc_version: Option<RustcVersion>,
    docsrs_version: Option<String>,
    memory_peak: Option<ByteSize>,
    documentation_size: Option<ByteSize>,
    documentation_file_count: Option<i64>,
    errors: Option<String>,
    error_kind: Option<String>,
    logs: LogRows,
}

/// Without a `WHERE`, callers add their own.
const SELECT_BUILDS: &str = r#"
    SELECT
        builds.id,
        builds.build_status,
        builds.build_started,
        builds.build_finished,
        builds.build_server,
        builds.rustc_version,
        builds.docsrs_version,
        builds.memory_peak,
        builds.documentation_size,
        builds.documentation_file_count,
        builds.errors,
        builds.error_kind,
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
                documentation_file_count: self
                    .documentation_file_count
                    .and_then(|count| count.try_into().ok()),
            }),
        };
        Build {
            id: self.id,
            status: self.build_status,
            started_at: self.build_started,
            build_server: self.build_server,
            logs: BuildLog::from_rows(self.id, self.logs),
            state,
        }
    }
}

impl Build {
    #[cfg(test)]
    pub(super) async fn open(conn: &mut sqlx::PgConnection, id: BuildId) -> Result<Self> {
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
    use super::{
        super::{logs::tests::log, tests::*, *},
        *,
    };
    use docs_rs_types::testing::{KRATE, V0_1};
    use docs_rs_utils::BUILD_VERSION;
    use test_case::test_case;

    #[tokio::test(flavor = "multi_thread")]
    async fn typed_reads_preserve_metadata_and_scope() -> Result<()> {
        let storage = test_storage().await?;
        let (_db, mut conn, release_id) = test_release().await?;
        let mut build = Build::start(release_id).save(&mut conn).await?;
        let failed_log = NewBuildLog::builder()
            .target("target")
            .content("log")
            .successful(false)
            .build();
        build.upload_log(&mut conn, &storage, failed_log).await?;
        let finished = build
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

        let detail = Build::find_for_release(&mut conn, &KRATE, &V0_1, id)
            .await?
            .unwrap();
        assert_eq!(detail.status(), BuildStatus::Success);
        assert_eq!(detail.display_status(), BuildStatus::PartialFailure);
        assert_eq!(detail.logs(), [log(detail.id(), "target.txt", Some(false))]);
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

    fn row(build_status: BuildStatus) -> BuildRow {
        BuildRow {
            id: BuildId(1),
            build_status,
            build_started: None,
            build_finished: None,
            build_server: None,
            rustc_version: None,
            docsrs_version: None,
            memory_peak: None,
            documentation_size: None,
            documentation_file_count: None,
            errors: None,
            error_kind: None,
            logs: LogRows::default(),
        }
    }

    // rows can have versions or a finish time that don't fit their status
    #[test_case(BuildStatus::InProgress, false, false => "in progress")]
    #[test_case(BuildStatus::InProgress, true, true => "in progress")]
    #[test_case(BuildStatus::Failure, false, false => "early failure")]
    #[test_case(BuildStatus::Failure, true, false => "finished")]
    #[test_case(BuildStatus::Failure, false, true => "finished")]
    #[test_case(BuildStatus::Failure, true, true => "finished")]
    #[test_case(BuildStatus::Success, false, false => "finished")]
    #[test_case(BuildStatus::Success, true, true => "finished")]
    fn state_from_row(status: BuildStatus, rustc: bool, docsrs: bool) -> &'static str {
        let states = [None, Some(Timestamp::UNIX_EPOCH)].map(|build_finished| {
            let build = BuildRow {
                build_finished,
                rustc_version: rustc.then(|| RUSTC_VERSION.parse().unwrap()),
                docsrs_version: docsrs.then(|| "docsrs".into()),
                ..row(status)
            }
            .into_build();
            assert_eq!(build.status(), status);
            match build.state() {
                BuildState::InProgress => "in progress",
                BuildState::EarlyFailure(_) => "early failure",
                BuildState::Finished(_) => "finished",
            }
        });
        assert_eq!(states[0], states[1], "the finish time doesn't matter");
        states[0]
    }

    #[test_case(None, None, false; "no error")]
    #[test_case(Some("message"), None, true; "only message")]
    #[test_case(None, Some("kind"), true; "only kind")]
    #[test_case(Some("message"), Some("kind"), true; "both")]
    fn error_from_row(message: Option<&str>, kind: Option<&str>, has_error: bool) {
        let build = BuildRow {
            errors: message.map(Into::into),
            error_kind: kind.map(Into::into),
            ..row(BuildStatus::Failure)
        }
        .into_build();
        assert_eq!(build.error().is_some(), has_error);
        assert_eq!(build.error().and_then(StoredError::message), message);
        assert_eq!(build.error().and_then(StoredError::kind), kind);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn logs_with_unknown_result_can_be_loaded() -> Result<()> {
        let (_db, mut conn, release_id) = test_release().await?;
        let build = Build::start(release_id).save(&mut conn).await?;
        sqlx::query("INSERT INTO builds_logs (build_id, log_filename) VALUES ($1, 'target.txt')")
            .bind(build.id())
            .execute(&mut *conn)
            .await?;
        let build = finish(build, &mut conn).await?;
        let reopened = Build::open(&mut conn, build.id()).await?;
        assert_eq!(reopened.logs(), [log(build.id(), "target.txt", None)]);
        assert_eq!(reopened.display_status(), BuildStatus::Success);
        Ok(())
    }
}
