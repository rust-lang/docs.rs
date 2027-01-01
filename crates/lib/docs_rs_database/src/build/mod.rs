//! Typed build handles and lifecycle transitions.
//!
//! A transition consumes its in-progress handle.

mod logs;

pub use logs::{BuildLog, BuildLogKind, NewBuildLog};
use sqlx::{Acquire as _, QueryBuilder};

use self::logs::{LogRows, build_log_filename};
use crate::releases::update_build_status;
use anyhow::{Context as _, Result};
use docs_rs_storage::AsyncStorage;
use docs_rs_types::{
    BuildError, BuildId, BuildStatus, ByteSize, Duration, KrateName, NullableTimestamp, ReleaseId,
    RustcVersion, Version,
};
use jiff::Timestamp;
use jiff_sqlx::ToSqlx as _;
use tracing::debug;

#[derive(Debug)]
pub struct InProgress;

/// Message and kind of a [`BuildError`], as stored in the database.
#[derive(Debug, Clone, PartialEq)]
pub struct StoredError {
    message: Option<String>,
    /// Missing for aborted builds, and for builds older than the column.
    kind: Option<String>,
}

impl StoredError {
    pub fn message(&self) -> Option<&str> {
        self.message.as_deref()
    }

    pub fn kind(&self) -> Option<&str> {
        self.kind.as_deref()
    }
}

impl<E: BuildError> From<&E> for StoredError {
    fn from(error: &E) -> Self {
        Self {
            message: Some(error.to_string()),
            kind: Some(error.kind().to_owned()),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Finished {
    pub error: Option<StoredError>,
    /// Historical builds may lack completion metadata.
    pub finished_at: Option<Timestamp>,
    pub rustc_version: Option<RustcVersion>,
    pub docsrs_version: Option<String>,
    pub memory_peak: Option<ByteSize>,
    pub documentation_size: Option<ByteSize>,
    /// Old builds stored their output in the database, see [`Build::fetch_legacy_output`].
    pub has_legacy_output: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct EarlyFailure {
    /// Historical early failures may lack a completion timestamp.
    pub finished_at: Option<Timestamp>,
    pub error: Option<StoredError>,
}

/// State of a build loaded from the database, only known at runtime.
#[derive(Debug, Clone, PartialEq)]
pub enum BuildState {
    InProgress,
    Finished(Finished),
    EarlyFailure(EarlyFailure),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Build<State = BuildState> {
    id: BuildId,
    status: BuildStatus,
    started_at: Option<Timestamp>,
    /// `None` when older logs could still be found in the storage.
    logs: Option<Vec<BuildLog>>,
    state: State,
}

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
            SELECT array_agg(
                row(builds_logs.log_filename, builds_logs.success)
                ORDER BY builds_logs.log_filename
            )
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

    pub fn error(&self) -> Option<&StoredError> {
        match &self.state {
            BuildState::InProgress => None,
            BuildState::Finished(state) => state.error.as_ref(),
            BuildState::EarlyFailure(state) => state.error.as_ref(),
        }
    }

    /// Target failures only downgrade a successful build, never an existing failure.
    pub fn display_status(&self) -> BuildStatus {
        let failed_target = |log: &BuildLog| log.successful() == Some(false);
        if self.status == BuildStatus::Success && self.logs.iter().flatten().any(failed_target) {
            BuildStatus::PartialFailure
        } else {
            self.status
        }
    }

    fn finished(&self) -> Option<&Finished> {
        match &self.state {
            BuildState::Finished(state) => Some(state),
            BuildState::InProgress | BuildState::EarlyFailure(_) => None,
        }
    }

    pub fn rustc_version(&self) -> Option<&RustcVersion> {
        self.finished()?.rustc_version.as_ref()
    }

    pub fn docsrs_version(&self) -> Option<&str> {
        self.finished()?.docsrs_version.as_deref()
    }

    pub fn memory_peak(&self) -> Option<ByteSize> {
        self.finished()?.memory_peak
    }

    pub fn has_legacy_output(&self) -> bool {
        self.finished().is_some_and(|state| state.has_legacy_output)
    }

    pub fn finished_at(&self) -> Option<Timestamp> {
        match &self.state {
            BuildState::InProgress => None,
            BuildState::Finished(state) => state.finished_at,
            BuildState::EarlyFailure(state) => state.finished_at,
        }
    }

    pub fn build_time(&self) -> Option<Timestamp> {
        self.finished_at().or(self.started_at)
    }

    pub fn duration(&self) -> Option<Duration> {
        self.duration_at(Timestamp::now())
    }

    /// Compute elapsed time at a supplied instant for in-progress builds.
    fn duration_at(&self, now: Timestamp) -> Option<Duration> {
        let end = match &self.state {
            BuildState::InProgress => now,
            _ => self.finished_at()?,
        };
        end.duration_since(self.started_at?).try_into().ok()
    }
}

impl<State> Build<State> {
    pub fn id(&self) -> BuildId {
        self.id
    }

    pub fn status(&self) -> BuildStatus {
        self.status
    }

    /// An error when no logs are registered and [`Self::load_stored_logs`] wasn't called.
    pub fn logs(&self) -> Result<&[BuildLog]> {
        self.logs
            .as_deref()
            .context("build has no registered logs, call `load_stored_logs` first")
    }

    /// Fails like [`Self::logs`], `None` for an unknown filename.
    pub fn log(&self, filename: &str) -> Result<Option<&BuildLog>> {
        Ok(self.logs()?.iter().find(|log| log.filename() == filename))
    }

    pub fn target_log(&self, target: &str, kind: BuildLogKind) -> Result<Option<&BuildLog>> {
        self.log(&build_log_filename(target, kind))
    }

    /// Older builds have no logs registered in the database, look for them in the storage.
    pub async fn load_stored_logs(&mut self, storage: &AsyncStorage) -> Result<()> {
        if self.logs.is_none() {
            self.logs = Some(BuildLog::list_stored(storage, self.id).await?);
        }
        Ok(())
    }

    pub fn state(&self) -> &State {
        &self.state
    }

    /// Not part of the loaded build, since it can be large.
    pub async fn fetch_legacy_output(
        &self,
        conn: &mut sqlx::PgConnection,
    ) -> Result<Option<String>> {
        Ok(
            sqlx::query_scalar!("SELECT output FROM builds WHERE id = $1", self.id as _)
                .fetch_optional(conn)
                .await?
                .flatten(),
        )
    }
}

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
            logs: Some(Vec::new()),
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
        docsrs_version: &str,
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
    use super::{logs::tests::log, *};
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
    use jiff::{SignedDuration, civil::date};

    const RUSTC_VERSION: &str = "rustc 1.84.0-nightly (e7c0d2750 2024-10-15)";

    fn seconds(second: i64) -> Timestamp {
        Timestamp::from_second(second).unwrap()
    }

    fn snapshot(status: BuildStatus, state: BuildState) -> Build {
        Build {
            id: BuildId(1),
            status,
            started_at: Some(seconds(1_000)),
            logs: None,
            state,
        }
    }

    fn finished_state() -> Finished {
        Finished {
            error: None,
            finished_at: Some(seconds(1_042)),
            rustc_version: None,
            docsrs_version: None,
            memory_peak: None,
            documentation_size: None,
            has_legacy_output: false,
        }
    }

    fn new_log(target: &str, log: &str, successful: bool) -> NewBuildLog {
        NewBuildLog::builder()
            .target(target)
            .log(log)
            .successful(successful)
            .build()
    }

    async fn finish(
        build: Build<InProgress>,
        conn: &mut sqlx::PgConnection,
    ) -> Result<Build<Finished>> {
        build
            .finish()
            .rustc_version(&RUSTC_VERSION.parse()?)
            .docsrs_version("docs.rs test")
            .successful(true)
            .save(conn)
            .await
    }

    #[test]
    fn finished_duration_uses_completion_not_now() {
        let now = seconds(0);
        let finished_at = |finished_at| {
            snapshot(
                BuildStatus::Success,
                BuildState::Finished(Finished {
                    finished_at,
                    ..finished_state()
                }),
            )
        };
        let mut build = finished_at(Some(seconds(1_042)));
        assert_eq!(
            build.duration_at(now),
            Some(std::time::Duration::from_secs(42).into())
        );
        build.started_at = None;
        assert_eq!(build.duration_at(now), None);
        assert_eq!(finished_at(None).duration_at(now), None);
        assert_eq!(finished_at(Some(seconds(999))).duration_at(now), None);
        let early = snapshot(
            BuildStatus::Failure,
            BuildState::EarlyFailure(EarlyFailure {
                finished_at: None,
                error: None,
            }),
        );
        assert_eq!(early.duration_at(now), None);
    }

    #[test]
    fn early_failure_duration_uses_completion_time() {
        let finished_at = Some(seconds(1_042));
        let build = snapshot(
            BuildStatus::Failure,
            BuildState::EarlyFailure(EarlyFailure {
                finished_at,
                error: None,
            }),
        );
        assert_eq!(build.build_time(), finished_at);
        assert_eq!(
            build.duration_at(seconds(0)),
            Some(std::time::Duration::from_secs(42).into())
        );
    }

    #[test]
    fn display_status_only_downgrades_success() {
        for (logs, has_failed_targets) in [
            (vec![], false),
            (
                vec![log(BuildId(1), "a", Some(true)), log(BuildId(1), "b", None)],
                false,
            ),
            (
                vec![
                    log(BuildId(1), "a", Some(true)),
                    log(BuildId(1), "b", Some(false)),
                ],
                true,
            ),
        ] {
            for status in [
                BuildStatus::Success,
                BuildStatus::Failure,
                BuildStatus::PartialFailure,
            ] {
                let mut build = snapshot(status, BuildState::Finished(finished_state()));
                build.logs = Some(logs.clone());
                let expected = if status == BuildStatus::Success && has_failed_targets {
                    BuildStatus::PartialFailure
                } else {
                    status
                };
                assert_eq!(build.display_status(), expected);
            }
        }
        assert_eq!(
            snapshot(BuildStatus::InProgress, BuildState::InProgress).display_status(),
            BuildStatus::InProgress
        );
        assert_eq!(
            snapshot(
                BuildStatus::Failure,
                BuildState::EarlyFailure(EarlyFailure {
                    finished_at: None,
                    error: None,
                })
            )
            .display_status(),
            BuildStatus::Failure
        );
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

    #[test]
    fn in_progress_duration_at() {
        let started_at = seconds(1_000);
        let mut build = snapshot(BuildStatus::InProgress, BuildState::InProgress);
        assert_eq!(
            build.duration_at(started_at + SignedDuration::from_secs(42)),
            Some(std::time::Duration::from_secs(42).into())
        );
        assert_eq!(
            build.duration_at(started_at),
            Some(std::time::Duration::ZERO.into())
        );
        assert_eq!(
            build.duration_at(started_at - SignedDuration::from_secs(1)),
            None
        );
        build.started_at = None;
        assert_eq!(build.duration_at(started_at), None);
    }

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
            .docsrs_version("docs.rs test")
            .successful(true)
            .memory_peak(ByteSize::mib(12))
            .save(&mut conn)
            .await?;
        assert_eq!(
            finished.state().docsrs_version.as_deref(),
            Some("docs.rs test")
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
        assert!(detail.has_legacy_output());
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
        assert!(build.logs()?.is_empty());
        assert_eq!(
            BuildLog::list_stored(&storage, build.id()).await?,
            [log(build.id(), "target.txt", None)]
        );
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn unregistered_logs_have_to_be_loaded() -> Result<()> {
        let metrics = TestMetrics::new();
        let storage = TestStorage::from_kind(StorageKind::Memory, metrics.provider()).await?;
        let db = TestDatabase::new(&Config::test_config()?, metrics.provider()).await?;
        let mut conn = db.async_conn().await?;
        let crate_id = initialize_crate(&mut conn, &KRATE).await?;
        let release_id = initialize_release(&mut conn, crate_id, &V0_1).await?;
        let started = Build::start(release_id).save(&mut conn).await?;
        assert!(started.logs()?.is_empty());

        let mut build = Build::open(&mut conn, started.id()).await?;
        assert!(build.logs().is_err());
        assert!(build.log("target.txt").is_err());

        // nothing found is a valid result
        build.load_stored_logs(&storage).await?;
        assert!(build.logs()?.is_empty());
        assert!(build.log("target.txt")?.is_none());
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
    async fn legacy_output_is_fetched_on_demand() -> Result<()> {
        let metrics = TestMetrics::new();
        let db = TestDatabase::new(&Config::test_config()?, metrics.provider()).await?;
        let mut conn = db.async_conn().await?;
        let crate_id = initialize_crate(&mut conn, &KRATE).await?;
        let release_id = initialize_release(&mut conn, crate_id, &V0_1).await?;
        let build = Build::start(release_id).save(&mut conn).await?;
        sqlx::query("UPDATE builds SET output = 'legacy log' WHERE id = $1")
            .bind(build.id().0)
            .execute(&mut *conn)
            .await?;
        let legacy = Build::open(&mut conn, build.id()).await?;
        assert_eq!(
            legacy.fetch_legacy_output(&mut conn).await?.unwrap(),
            "legacy log"
        );
        // Content is read at fetch time, not carried by the build snapshot.
        sqlx::query("UPDATE builds SET output = 'updated log' WHERE id = $1")
            .bind(build.id().0)
            .execute(&mut *conn)
            .await?;
        assert_eq!(
            legacy.fetch_legacy_output(&mut conn).await?.unwrap(),
            "updated log"
        );
        sqlx::query("UPDATE builds SET output = NULL WHERE id = $1")
            .bind(build.id().0)
            .execute(&mut *conn)
            .await?;
        assert!(legacy.fetch_legacy_output(&mut conn).await?.is_none());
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
