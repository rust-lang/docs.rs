//! Typed build handles and lifecycle transitions.
//!
//! A transition consumes its in-progress handle.

mod logs;
mod read;
mod transitions;

pub use logs::{BuildLog, BuildLogKind, NewBuildLog};

use self::logs::build_log_filename;
use docs_rs_types::{BuildError, BuildId, BuildStatus, ByteSize, Duration, RustcVersion};
use jiff::{Timestamp, civil::Date};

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
    error: Option<StoredError>,
    /// Historical builds may lack completion metadata.
    finished_at: Option<Timestamp>,
    rustc_version: Option<RustcVersion>,
    docsrs_version: Option<String>,
    memory_peak: Option<ByteSize>,
    documentation_size: Option<ByteSize>,
    documentation_file_count: Option<u64>,
}

impl Finished {
    pub fn rustc_version(&self) -> Option<&RustcVersion> {
        self.rustc_version.as_ref()
    }

    pub fn docsrs_version(&self) -> Option<&str> {
        self.docsrs_version.as_deref()
    }

    pub fn memory_peak(&self) -> Option<ByteSize> {
        self.memory_peak
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct EarlyFailure {
    /// Historical early failures may lack a completion timestamp.
    finished_at: Option<Timestamp>,
    error: Option<StoredError>,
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
    build_server: Option<String>,
    logs: Vec<BuildLog>,
    state: State,
}

impl Build {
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
        if self.status == BuildStatus::Success && self.logs.iter().any(failed_target) {
            BuildStatus::PartialFailure
        } else {
            self.status
        }
    }

    pub fn finished(&self) -> Option<&Finished> {
        match &self.state {
            BuildState::Finished(state) => Some(state),
            BuildState::InProgress | BuildState::EarlyFailure(_) => None,
        }
    }

    /// Also stored in its own column, only for filtering in SQL.
    pub fn rustc_nightly_date(&self) -> Option<Date> {
        Some(self.finished()?.rustc_version()?.date())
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

    pub fn build_server(&self) -> Option<&str> {
        self.build_server.as_deref()
    }

    pub fn logs(&self) -> &[BuildLog] {
        &self.logs
    }

    pub fn log(&self, filename: &str) -> Option<&BuildLog> {
        self.logs.iter().find(|log| log.filename() == filename)
    }

    pub fn target_log(&self, target: &str, kind: BuildLogKind) -> Option<&BuildLog> {
        self.log(&build_log_filename(target, kind))
    }

    pub fn state(&self) -> &State {
        &self.state
    }
}

#[cfg(test)]
mod tests {
    use super::{logs::tests::log, *};
    use crate::{
        AsyncPoolClient, Config,
        releases::{initialize_crate, initialize_release},
        testing::TestDatabase,
    };
    use anyhow::Result;
    use docs_rs_config::AppConfig as _;
    use docs_rs_opentelemetry::testing::TestMetrics;
    use docs_rs_storage::{StorageKind, testing::TestStorage};
    use docs_rs_types::{
        ReleaseId,
        testing::{KRATE, V0_1},
    };
    use test_case::test_case;

    pub(super) const RUSTC_VERSION: &str = "rustc 1.84.0-nightly (e7c0d2750 2024-10-15)";

    fn seconds(second: i64) -> Timestamp {
        Timestamp::from_second(second).unwrap()
    }

    fn build(status: BuildStatus, started_at: Option<i64>, state: BuildState) -> Build {
        Build {
            id: BuildId(1),
            status,
            started_at: started_at.map(seconds),
            build_server: None,
            logs: Vec::new(),
            state,
        }
    }

    fn finished(finished_at: Option<i64>) -> BuildState {
        BuildState::Finished(Finished {
            error: None,
            finished_at: finished_at.map(seconds),
            rustc_version: None,
            docsrs_version: None,
            memory_peak: None,
            documentation_size: None,
            documentation_file_count: None,
        })
    }

    fn early_failure(finished_at: Option<i64>) -> BuildState {
        BuildState::EarlyFailure(EarlyFailure {
            finished_at: finished_at.map(seconds),
            error: None,
        })
    }

    pub(super) async fn test_storage() -> Result<TestStorage> {
        TestStorage::from_kind(StorageKind::Memory, TestMetrics::new().provider()).await
    }

    /// A release of `KRATE` 0.1.0 without builds. Keep the database until the test ends.
    pub(super) async fn test_release() -> Result<(TestDatabase, AsyncPoolClient, ReleaseId)> {
        let db = TestDatabase::new(&Config::test_config()?, TestMetrics::new().provider()).await?;
        let mut conn = db.async_conn().await?;
        let crate_id = initialize_crate(&mut conn, &KRATE).await?;
        let release_id = initialize_release(&mut conn, crate_id, &V0_1).await?;
        Ok((db, conn, release_id))
    }

    pub(super) async fn finish(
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

    // completed builds ignore `now`
    #[test_case(finished(Some(1_042)), Some(1_000), 0, Some(42); "finished")]
    #[test_case(finished(Some(1_042)), None, 0, None; "finished without start")]
    #[test_case(finished(None), Some(1_000), 0, None; "finished without end")]
    #[test_case(finished(Some(999)), Some(1_000), 0, None; "finished before start")]
    #[test_case(early_failure(Some(1_042)), Some(1_000), 0, Some(42); "early failure")]
    #[test_case(early_failure(None), Some(1_000), 0, None; "early failure without end")]
    #[test_case(BuildState::InProgress, Some(1_000), 1_042, Some(42); "in progress")]
    #[test_case(BuildState::InProgress, Some(1_000), 1_000, Some(0); "just started")]
    #[test_case(BuildState::InProgress, Some(1_000), 999, None; "started in the future")]
    #[test_case(BuildState::InProgress, None, 1_042, None; "in progress without start")]
    fn duration(state: BuildState, started_at: Option<i64>, now: i64, expected: Option<u64>) {
        // the duration doesn't depend on the status
        let build = build(BuildStatus::Failure, started_at, state);
        assert_eq!(
            build.duration_at(seconds(now)),
            expected.map(|secs| std::time::Duration::from_secs(secs).into())
        );
    }

    #[test_case(finished(Some(1_042)), 1_042; "finished")]
    #[test_case(early_failure(Some(1_042)), 1_042; "early failure")]
    #[test_case(finished(None), 1_000; "finished without end")]
    #[test_case(BuildState::InProgress, 1_000; "in progress")]
    fn build_time(state: BuildState, expected: i64) {
        let build = build(BuildStatus::Failure, Some(1_000), state);
        assert_eq!(build.build_time(), Some(seconds(expected)));
    }

    #[test_case(BuildStatus::Success, &[] => BuildStatus::Success; "success without logs")]
    #[test_case(BuildStatus::Success, &[Some(true), None] => BuildStatus::Success; "success with unknown target")]
    #[test_case(BuildStatus::Success, &[Some(true), Some(false)] => BuildStatus::PartialFailure; "success with failed target")]
    #[test_case(BuildStatus::Failure, &[Some(true), Some(false)] => BuildStatus::Failure; "failure")]
    #[test_case(BuildStatus::PartialFailure, &[Some(true)] => BuildStatus::PartialFailure; "partial failure")]
    #[test_case(BuildStatus::InProgress, &[Some(false)] => BuildStatus::InProgress; "in progress")]
    fn display_status(status: BuildStatus, targets: &[Option<bool>]) -> BuildStatus {
        // the display status doesn't depend on the state
        let mut build = build(status, None, finished(None));
        build.logs = targets
            .iter()
            .enumerate()
            .map(|(i, successful)| log(build.id, &format!("{i}.txt"), *successful))
            .collect();
        build.display_status()
    }
}
