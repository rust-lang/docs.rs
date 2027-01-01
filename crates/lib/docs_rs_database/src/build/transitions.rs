use super::{Build, EarlyFailure, Finished, InProgress, NewBuildLog, StoredError};
use crate::releases::update_build_status;
use anyhow::{Context as _, Result};
use docs_rs_storage::AsyncStorage;
use docs_rs_types::{BuildId, BuildStatus, ByteSize, ReleaseId, RustcVersion};
use docs_rs_utils::BUILD_VERSION;
use jiff_sqlx::ToSqlx as _;
use sqlx::Acquire as _;
use tracing::debug;

#[bon::bon]
impl Build<InProgress> {
    /// Start a new attempt with `.save(conn).await`, marking any previous in-progress
    /// attempts aborted.
    ///
    /// ```ignore
    /// let build = Build::start(release_id).save(conn).await?;
    /// let finished = build.finish()
    ///     .rustc_version(&"rustc 1.84.0-nightly (000000000 2024-10-01)".parse()?)
    ///     .docsrs_version("docs.rs 1.0.0")
    ///     .successful(false)
    ///     .error(&error)
    ///     .save(conn)
    ///     .await?;
    /// ```
    #[builder(finish_fn = save)]
    pub async fn start(
        #[builder(start_fn)] release_id: ReleaseId,
        #[builder(finish_fn)] conn: &mut sqlx::PgConnection,
        /// Name of the build server running the build, the machine's hostname when unset.
        #[builder(into, default = hostname::get().unwrap_or_default().to_string_lossy().into_owned())]
        build_server: String,
    ) -> Result<Self> {
        let mut transaction = conn.begin().await?;

        sqlx::query!(
            r#"UPDATE builds
               SET
                   build_status = $1,
                   errors = $2,
                   build_finished = NOW()
               WHERE
                   rid = $3
                   AND build_status = $4"#,
            BuildStatus::Failure as BuildStatus,
            "build aborted: builder process restarted before completion",
            release_id as _,
            BuildStatus::InProgress as BuildStatus,
        )
        .execute(&mut *transaction)
        .await?;

        let row = sqlx::query!(
            r#"INSERT INTO builds(rid, build_status, build_server, build_started)
               VALUES ($1, $2, $3, NOW())
               RETURNING id as "id: BuildId", build_started"#,
            release_id as _,
            BuildStatus::InProgress as BuildStatus,
            build_server,
        )
        .fetch_one(&mut *transaction)
        .await?;

        update_build_status(&mut transaction, release_id).await?;

        transaction.commit().await?;

        Ok(Self {
            id: row.id,
            status: BuildStatus::InProgress,
            started_at: Some(row.build_started.expect("we just inserted it").to_jiff()),
            logs: None,
            state: InProgress,
        })
    }

    /// Upload a log, then register it in the database. A repeated upload replaces
    /// the earlier one.
    pub async fn upload_log(
        &mut self,
        conn: &mut sqlx::PgConnection,
        storage: &AsyncStorage,
        log: NewBuildLog,
    ) -> Result<()> {
        let uploaded = log.upload(conn, storage, self.id).await?;
        let logs = self.logs.get_or_insert_default();
        logs.retain(|log| log.filename() != uploaded.filename());
        logs.push(uploaded);
        logs.sort();
        Ok(())
    }

    /// Stops at the first error, logs before it stay registered.
    pub async fn upload_logs(
        &mut self,
        conn: &mut sqlx::PgConnection,
        storage: &AsyncStorage,
        logs: impl IntoIterator<Item = NewBuildLog>,
    ) -> Result<()> {
        for log in logs {
            self.upload_log(&mut *conn, storage, log).await?;
        }
        Ok(())
    }

    /// Configure completion data, then persist the transition with `.save(conn).await`.
    #[builder(finish_fn = save)]
    pub async fn finish(
        self,
        #[builder(finish_fn)] conn: &mut sqlx::PgConnection,
        rustc_version: &RustcVersion,
        #[builder(into, default = format!("docsrs {BUILD_VERSION}"))] docsrs_version: String,
        successful: bool,
        documentation_size: Option<ByteSize>,
        documentation_file_count: Option<u64>,
        memory_peak: Option<ByteSize>,
        #[builder(into)] error: Option<StoredError>,
    ) -> Result<Build<Finished>> {
        let mut transaction = conn.begin().await?;

        let status = if successful {
            BuildStatus::Success
        } else {
            BuildStatus::Failure
        };

        debug!("updating build after finishing");
        let documentation_file_count = documentation_file_count
            .map(i64::try_from)
            .transpose()
            .context("documentation file count exceeds PostgreSQL BIGINT range")?;

        let row = sqlx::query!(
            r#"UPDATE builds
               SET
                   rustc_version = $1,
                   docsrs_version = $2,
                   build_status = $3,
                   errors = $4,
                   documentation_size = $5,
                   documentation_file_count = $10,
                   rustc_nightly_date = $6,
                   build_finished = NOW(),
                   error_kind = $7,
                   memory_peak = $8
               WHERE
                  id = $9
               RETURNING
                  rid as "rid: ReleaseId",
                  build_finished"#,
            rustc_version as _,
            docsrs_version,
            status as BuildStatus,
            error.as_ref().and_then(StoredError::message),
            documentation_size as _,
            rustc_version.date().to_sqlx(),
            error.as_ref().and_then(StoredError::kind),
            memory_peak as _,
            self.id as _,
            documentation_file_count,
        )
        .fetch_one(&mut *transaction)
        .await?;

        update_build_status(&mut transaction, row.rid).await?;

        transaction.commit().await?;

        Ok(Build {
            id: self.id,
            status,
            started_at: self.started_at,
            logs: self.logs,
            state: Finished {
                error,
                finished_at: Some(row.build_finished.expect("we just filled it").to_jiff()),
                rustc_version: Some(rustc_version.clone()),
                docsrs_version: Some(docsrs_version.to_owned()),
                memory_peak,
                documentation_size,
                has_legacy_output: false,
            },
        })
    }

    /// Configure an early failure, then persist it with `.save(conn).await`.
    #[builder(finish_fn = save)]
    pub async fn fail_early(
        self,
        #[builder(finish_fn)] conn: &mut sqlx::PgConnection,
        #[builder(into)] error: Option<StoredError>,
    ) -> Result<Build<EarlyFailure>> {
        let mut transaction = conn.begin().await?;

        debug!("updating build with error");
        let row = sqlx::query!(
            r#"UPDATE builds
               SET
                   build_status = $1,
                   errors = $2,
                   error_kind = $3,
                   build_finished = NOW()
               WHERE id = $4
               RETURNING rid as "rid: ReleaseId", build_finished"#,
            BuildStatus::Failure as BuildStatus,
            error.as_ref().and_then(StoredError::message),
            error.as_ref().and_then(StoredError::kind),
            self.id as _,
        )
        .fetch_one(&mut *transaction)
        .await?;

        update_build_status(&mut transaction, row.rid).await?;

        transaction.commit().await?;

        Ok(Build {
            id: self.id,
            status: BuildStatus::Failure,
            started_at: self.started_at,
            logs: self.logs,
            state: EarlyFailure {
                finished_at: Some(row.build_finished.expect("we just set it").to_jiff()),
                error,
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{
        super::{logs::tests::log, tests::*, *},
        *,
    };
    use crate::{
        Config,
        releases::{initialize_crate, initialize_release},
        testing::TestDatabase,
    };
    use docs_rs_config::AppConfig as _;
    use docs_rs_opentelemetry::testing::TestMetrics;
    use docs_rs_storage::{StorageKind, testing::TestStorage};
    use docs_rs_types::{
        SimpleBuildError,
        testing::{KRATE, V0_1, V1},
    };
    use jiff::civil::date;

    fn new_log(target: &str, log: &str, successful: bool) -> NewBuildLog {
        NewBuildLog::builder()
            .target(target)
            .log(log)
            .successful(successful)
            .build()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn completed_snapshot_preserves_metadata() -> Result<()> {
        let metrics = TestMetrics::new();
        let storage = TestStorage::from_kind(StorageKind::Memory, metrics.provider()).await?;
        let db = TestDatabase::new(&Config::test_config()?, metrics.provider()).await?;
        let mut conn = db.async_conn().await?;
        let crate_id = initialize_crate(&mut conn, &KRATE).await?;
        let release_id = initialize_release(&mut conn, crate_id, &V0_1).await?;
        let mut build = Build::start(release_id).save(&mut conn).await?;
        build
            .upload_log(
                &mut conn,
                &storage,
                NewBuildLog::builder()
                    .target("target")
                    .log("log")
                    .successful(false)
                    .build(),
            )
            .await?;
        let error = SimpleBuildError("failure".into());
        let stored_error = StoredError {
            message: Some("build error: failure".into()),
            kind: Some("SimpleBuildError".into()),
        };
        let finished = build
            .finish()
            .rustc_version(&RUSTC_VERSION.parse()?)
            .docsrs_version("docs.rs test")
            .successful(false)
            .memory_peak(ByteSize::mib(12))
            .documentation_size(ByteSize::b(42))
            .error(&error)
            .save(&mut conn)
            .await?;
        assert_eq!(
            finished.logs()?,
            [log(finished.id(), "target.txt", Some(false))]
        );
        assert_eq!(finished.state().error, Some(stored_error.clone()));
        assert_eq!(finished.state().memory_peak, Some(ByteSize::mib(12)));
        assert_eq!(finished.state().documentation_size, Some(ByteSize::b(42)));
        let reopened = Build::open(&mut conn, finished.id()).await?;
        assert_eq!(reopened.id(), finished.id());
        assert_eq!(reopened.status(), finished.status());
        assert_eq!(reopened.started_at, finished.started_at);
        assert_eq!(reopened.logs()?, finished.logs()?);
        assert_eq!(
            reopened.state(),
            &BuildState::Finished(finished.state().clone())
        );
        let early = Build::start(release_id)
            .save(&mut conn)
            .await?
            .fail_early()
            .error(&error)
            .save(&mut conn)
            .await?;
        assert_eq!(early.state().error, Some(stored_error.clone()));
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_set_build_to_error() -> Result<()> {
        let test_metrics = TestMetrics::new();
        let db = TestDatabase::new(&Config::test_config()?, test_metrics.provider()).await?;

        let mut conn = db.async_conn().await?;
        let crate_id = initialize_crate(&mut conn, &KRATE).await?;
        let release_id = initialize_release(&mut conn, crate_id, &V0_1).await?;
        let build = Build::start(release_id).save(&mut conn).await?;
        let build_id = build.id();

        build
            .fail_early()
            .maybe_error(Some(&SimpleBuildError("error message".into())))
            .save(&mut conn)
            .await?;

        let row = sqlx::query!(
            r#"SELECT
                rustc_version,
                docsrs_version,
                build_started,
                build_finished,
                build_status as "build_status: BuildStatus",
                errors,
                error_kind
               FROM builds
               WHERE id = $1"#,
            build_id as _
        )
        .fetch_one(&mut *conn)
        .await?;

        assert!(row.rustc_version.is_none());
        assert!(row.docsrs_version.is_none());
        assert!(row.build_started.is_some());
        assert!(row.build_finished.is_some());
        assert_eq!(row.build_status, BuildStatus::Failure);
        assert_eq!(row.errors, Some("build error: error message".into()));
        assert_eq!(row.error_kind, Some("SimpleBuildError".into()));

        let last_build_time = sqlx::query_scalar!(
            "SELECT last_build_time FROM release_build_status WHERE rid = $1",
            release_id.0,
        )
        .fetch_one(&mut *conn)
        .await?;
        assert_eq!(last_build_time, row.build_finished);

        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_finish_build_success_valid_rustc_date() -> Result<()> {
        let test_metrics = TestMetrics::new();
        let db = TestDatabase::new(&Config::test_config()?, test_metrics.provider()).await?;

        let mut conn = db.async_conn().await?;
        let crate_id = initialize_crate(&mut conn, &KRATE).await?;
        let release_id = initialize_release(&mut conn, crate_id, &V0_1).await?;
        let build = Build::start(release_id).save(&mut conn).await?;
        let build_id = build.id();

        build
            .finish()
            .rustc_version(&RUSTC_VERSION.parse()?)
            .docsrs_version("docsrs_version")
            .successful(true)
            .save(&mut conn)
            .await?;

        let row = sqlx::query!(
            r#"SELECT
                rustc_version,
                docsrs_version,
                build_status as "build_status: BuildStatus",
                errors,
                error_kind,
                rustc_nightly_date
                FROM builds
                WHERE id = $1"#,
            build_id.0
        )
        .fetch_one(&mut *conn)
        .await?;

        assert_eq!(row.rustc_version, Some(RUSTC_VERSION.into()));
        assert_eq!(row.docsrs_version, Some("docsrs_version".into()));
        assert_eq!(row.build_status, BuildStatus::Success);
        assert_eq!(row.rustc_nightly_date, Some(date(2024, 10, 15).to_sqlx()));
        assert!(row.errors.is_none());
        assert!(row.error_kind.is_none());

        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_finish_build_success_with_statistics() -> Result<()> {
        let test_metrics = TestMetrics::new();
        let db = TestDatabase::new(&Config::test_config()?, test_metrics.provider()).await?;

        let mut conn = db.async_conn().await?;
        let crate_id = initialize_crate(&mut conn, &KRATE).await?;
        let release_id = initialize_release(&mut conn, crate_id, &V0_1).await?;
        let build = Build::start(release_id).save(&mut conn).await?;
        let build_id = build.id();

        build
            .finish()
            .rustc_version(&RUSTC_VERSION.parse()?)
            .docsrs_version("docsrs_version")
            .successful(true)
            .documentation_size(42u64.into())
            .documentation_file_count(7)
            .memory_peak(23u64.into())
            .save(&mut conn)
            .await?;

        let row = sqlx::query!(
            r#"SELECT
                rustc_version,
                docsrs_version,
                build_status as "build_status: BuildStatus",
                documentation_size,
                documentation_file_count,
                memory_peak,
                errors,
                error_kind,
                rustc_nightly_date
                FROM builds
                WHERE id = $1"#,
            build_id.0
        )
        .fetch_one(&mut *conn)
        .await?;

        assert_eq!(row.rustc_version, Some(RUSTC_VERSION.into()));
        assert_eq!(row.docsrs_version, Some("docsrs_version".into()));
        assert_eq!(row.build_status, BuildStatus::Success);
        assert_eq!(row.documentation_size, Some(42));
        assert_eq!(row.documentation_file_count, Some(7));
        assert_eq!(row.memory_peak, Some(23));
        assert_eq!(row.rustc_nightly_date, Some(date(2024, 10, 15).to_sqlx()));
        assert!(row.errors.is_none());
        assert!(row.error_kind.is_none());

        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_finish_build_error() -> Result<()> {
        let test_metrics = TestMetrics::new();
        let db = TestDatabase::new(&Config::test_config()?, test_metrics.provider()).await?;

        let mut conn = db.async_conn().await?;
        let crate_id = initialize_crate(&mut conn, &KRATE).await?;
        let release_id = initialize_release(&mut conn, crate_id, &V0_1).await?;
        let build = Build::start(release_id).save(&mut conn).await?;
        let build_id = build.id();

        build
            .finish()
            .rustc_version(&RUSTC_VERSION.parse()?)
            .docsrs_version("docsrs_version")
            .successful(BuildStatus::Failure == BuildStatus::Success)
            .maybe_error(Some(&SimpleBuildError("error message".into())))
            .save(&mut conn)
            .await?;

        let row = sqlx::query!(
            r#"SELECT
                rustc_version,
                docsrs_version,
                build_status as "build_status: BuildStatus",
                documentation_size,
                documentation_file_count,
                errors,
                error_kind
               FROM builds
               WHERE id = $1"#,
            build_id as _
        )
        .fetch_one(&mut *conn)
        .await?;

        assert_eq!(row.rustc_version, Some(RUSTC_VERSION.into()));
        assert_eq!(row.docsrs_version, Some("docsrs_version".into()));
        assert_eq!(row.build_status, BuildStatus::Failure);
        assert_eq!(row.errors, Some("build error: error message".into()));
        assert_eq!(row.error_kind, Some("SimpleBuildError".into()));
        assert!(row.documentation_size.is_none());
        assert!(row.documentation_file_count.is_none());

        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_initialize_build() -> Result<()> {
        let test_metrics = TestMetrics::new();
        let db = TestDatabase::new(&Config::test_config()?, test_metrics.provider()).await?;

        let mut conn = db.async_conn().await?;
        let crate_id = initialize_crate(&mut conn, &KRATE).await?;
        let release_id = initialize_release(&mut conn, crate_id, &V1).await?;

        let build = Build::start(release_id).save(&mut conn).await?;
        let build_id = build.id();

        let id = sqlx::query_scalar!(
            r#"SELECT id as "id: BuildId" FROM builds WHERE rid = $1"#,
            release_id.0
        )
        .fetch_one(&mut *conn)
        .await?;

        assert_eq!(build_id, id);

        let another_build_id = Build::start(release_id).save(&mut conn).await?.id();
        assert_ne!(build_id, another_build_id);

        let build_server = sqlx::query_scalar!(
            "SELECT build_server FROM builds WHERE id = $1",
            another_build_id.0
        )
        .fetch_one(&mut *conn)
        .await?;
        assert_eq!(build_server.as_deref(), hostname::get()?.to_str());

        // the configured name is kept when the build finishes
        let named = Build::start(release_id)
            .build_server("builder-1")
            .save(&mut conn)
            .await?
            .finish()
            .rustc_version(&RUSTC_VERSION.parse()?)
            .docsrs_version("docsrs_version")
            .successful(true)
            .save(&mut conn)
            .await?;
        let build_server = sqlx::query_scalar!(
            "SELECT build_server FROM builds WHERE id = $1",
            named.id().0
        )
        .fetch_one(&mut *conn)
        .await?;
        assert_eq!(build_server.as_deref(), Some("builder-1"));

        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_initialize_build_marks_previous_attempt_as_failure() -> Result<()> {
        let test_metrics = TestMetrics::new();
        let db = TestDatabase::new(&Config::test_config()?, test_metrics.provider()).await?;

        let mut conn = db.async_conn().await?;
        let crate_id = initialize_crate(&mut conn, &KRATE).await?;
        let release_id = initialize_release(&mut conn, crate_id, &V1).await?;

        let first_build_id = Build::start(release_id).save(&mut conn).await?.id();
        let second_build_id = Build::start(release_id).save(&mut conn).await?.id();

        assert_ne!(first_build_id, second_build_id);

        let builds = sqlx::query!(
            r#"SELECT
                id as "id: BuildId",
                build_status as "build_status: BuildStatus",
                errors,
                build_finished
               FROM builds
               WHERE rid = $1
               ORDER BY id ASC"#,
            release_id.0,
        )
        .fetch_all(&mut *conn)
        .await?;

        assert_eq!(builds.len(), 2);

        assert_eq!(builds[0].id, first_build_id);
        assert_eq!(builds[0].build_status, BuildStatus::Failure);
        assert_eq!(
            builds[0].errors,
            Some("build aborted: builder process restarted before completion".into())
        );
        assert!(builds[0].build_finished.is_some());

        assert_eq!(builds[1].id, second_build_id);
        assert_eq!(builds[1].build_status, BuildStatus::InProgress);
        assert!(builds[1].build_finished.is_none());

        let aborted = Build::open(&mut conn, first_build_id).await?;
        assert!(matches!(aborted.state(), BuildState::EarlyFailure(_)));
        assert_eq!(
            aborted.error(),
            Some(&StoredError {
                message: Some("build aborted: builder process restarted before completion".into(),),
                kind: None,
            })
        );

        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn failed_registration_is_an_error_and_keeps_no_log() -> Result<()> {
        let metrics = TestMetrics::new();
        let storage = TestStorage::from_kind(StorageKind::Memory, metrics.provider()).await?;
        let db = TestDatabase::new(&Config::test_config()?, metrics.provider()).await?;
        let mut conn = db.async_conn().await?;
        let crate_id = initialize_crate(&mut conn, &KRATE).await?;
        let release_id = initialize_release(&mut conn, crate_id, &V0_1).await?;
        let mut build = Build::start(release_id).save(&mut conn).await?;
        sqlx::query("CREATE FUNCTION reject_test_log() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'injected registration failure'; END $$").execute(&mut *conn).await?;
        sqlx::query("CREATE TRIGGER reject_test_log BEFORE INSERT ON builds_logs FOR EACH ROW EXECUTE FUNCTION reject_test_log()").execute(&mut *conn).await?;
        let error = build
            .upload_log(&mut conn, &storage, new_log("target", "log", true))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("injected registration failure"));
        assert!(build.logs().is_err());
        assert_eq!(
            BuildLog::list_stored(&storage, build.id()).await?,
            [log(build.id(), "target.txt", None)]
        );
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn logs_before_a_failed_upload_stay_registered() -> Result<()> {
        let metrics = TestMetrics::new();
        let storage = TestStorage::from_kind(StorageKind::Memory, metrics.provider()).await?;
        storage.reject_uploads_for_testing(Some(|path| path.ends_with("rejected.txt")));
        let db = TestDatabase::new(&Config::test_config()?, metrics.provider()).await?;
        let mut conn = db.async_conn().await?;
        let crate_id = initialize_crate(&mut conn, &KRATE).await?;
        let release_id = initialize_release(&mut conn, crate_id, &V0_1).await?;
        let mut build = Build::start(release_id).save(&mut conn).await?;
        let logs = [
            new_log("target", "html", true),
            NewBuildLog::builder()
                .target("target")
                .kind(BuildLogKind::Json)
                .log("json")
                .successful(false)
                .build(),
            new_log("rejected", "log", false),
        ];
        assert!(build.upload_logs(&mut conn, &storage, logs).await.is_err());
        let expected = [
            log(build.id(), "target.txt", Some(true)),
            log(build.id(), "target_json.txt", Some(false)),
        ];
        assert_eq!(build.logs()?, expected);
        assert_eq!(Build::open(&mut conn, build.id()).await?.logs()?, expected);
        assert_eq!(
            build.logs()?[0].fetch(&storage).await?.content,
            &b"html"[..]
        );
        assert_eq!(
            build.logs()?[1].fetch(&storage).await?.content,
            &b"json"[..]
        );
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn logs_are_kept_by_both_transitions() -> Result<()> {
        let metrics = TestMetrics::new();
        let storage = TestStorage::from_kind(StorageKind::Memory, metrics.provider()).await?;
        let db = TestDatabase::new(&Config::test_config()?, metrics.provider()).await?;
        let mut conn = db.async_conn().await?;
        let crate_id = initialize_crate(&mut conn, &KRATE).await?;
        let release_id = initialize_release(&mut conn, crate_id, &V0_1).await?;
        let mut build = Build::start(release_id).save(&mut conn).await?;
        let expected = |id| [log(id, "target.txt", Some(true))];
        build
            .upload_log(&mut conn, &storage, new_log("target", "log", true))
            .await?;
        let build = finish(build, &mut conn).await?;
        assert_eq!(build.logs()?, expected(build.id()));
        assert_eq!(
            Build::open(&mut conn, build.id()).await?.logs()?,
            expected(build.id())
        );

        let mut build = Build::start(release_id).save(&mut conn).await?;
        build
            .upload_log(&mut conn, &storage, new_log("target", "log", true))
            .await?;
        let build = build.fail_early().save(&mut conn).await?;
        assert_eq!(build.logs()?, expected(build.id()));
        let reopened = Build::open(&mut conn, build.id()).await?;
        assert!(matches!(reopened.state(), BuildState::EarlyFailure(_)));
        assert_eq!(reopened.logs()?, expected(build.id()));
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn repeated_upload_replaces_log() -> Result<()> {
        let metrics = TestMetrics::new();
        let storage = TestStorage::from_kind(StorageKind::Memory, metrics.provider()).await?;
        let db = TestDatabase::new(&Config::test_config()?, metrics.provider()).await?;
        let mut conn = db.async_conn().await?;
        let crate_id = initialize_crate(&mut conn, &KRATE).await?;
        let release_id = initialize_release(&mut conn, crate_id, &V0_1).await?;
        let mut build = Build::start(release_id).save(&mut conn).await?;
        for (content, successful) in [("failed", false), ("succeeded", true)] {
            build
                .upload_log(&mut conn, &storage, new_log("target", content, successful))
                .await?;
        }
        let expected = [log(build.id(), "target.txt", Some(true))];
        assert_eq!(build.logs()?, expected);
        assert_eq!(Build::open(&mut conn, build.id()).await?.logs()?, expected);
        assert_eq!(
            build.logs()?[0].fetch(&storage).await?.content,
            &b"succeeded"[..]
        );
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn logs_are_sorted_by_filename() -> Result<()> {
        let metrics = TestMetrics::new();
        let storage = TestStorage::from_kind(StorageKind::Memory, metrics.provider()).await?;
        let db = TestDatabase::new(&Config::test_config()?, metrics.provider()).await?;
        let mut conn = db.async_conn().await?;
        let crate_id = initialize_crate(&mut conn, &KRATE).await?;
        let release_id = initialize_release(&mut conn, crate_id, &V0_1).await?;
        let mut build = Build::start(release_id).save(&mut conn).await?;
        let logs = ["b", "c", "a"].map(|target| new_log(target, "log", true));
        build.upload_logs(&mut conn, &storage, logs).await?;
        let expected = ["a.txt", "b.txt", "c.txt"].map(|name| log(build.id(), name, Some(true)));
        assert_eq!(build.logs()?, expected);
        assert_eq!(Build::open(&mut conn, build.id()).await?.logs()?, expected);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn failed_release_status_update_rolls_back_transitions() -> Result<()> {
        let metrics = TestMetrics::new();
        let db = TestDatabase::new(&Config::test_config()?, metrics.provider()).await?;
        let mut conn = db.async_conn().await?;
        let crate_id = initialize_crate(&mut conn, &KRATE).await?;
        let release_id = initialize_release(&mut conn, crate_id, &V0_1).await?;
        let to_finish = Build::start(release_id).save(&mut conn).await?;
        let other_release_id = initialize_release(&mut conn, crate_id, &V1).await?;
        let to_fail = Build::start(other_release_id).save(&mut conn).await?;
        let ids = [to_finish.id(), to_fail.id()];

        sqlx::query("CREATE FUNCTION reject_test_status() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'injected status failure'; END $$").execute(&mut *conn).await?;
        sqlx::query("CREATE TRIGGER reject_test_status BEFORE INSERT OR UPDATE ON release_build_status FOR EACH ROW EXECUTE FUNCTION reject_test_status()").execute(&mut *conn).await?;

        for error in [
            finish(to_finish, &mut conn).await.unwrap_err(),
            to_fail.fail_early().save(&mut conn).await.unwrap_err(),
        ] {
            assert!(error.to_string().contains("injected status failure"));
        }
        for id in ids {
            let build = Build::open(&mut conn, id).await?;
            assert!(matches!(build.state(), BuildState::InProgress));
            assert_eq!(build.status(), BuildStatus::InProgress);
        }
        Ok(())
    }
}
