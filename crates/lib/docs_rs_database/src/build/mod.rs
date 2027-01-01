//! Typed build handles and lifecycle transitions.
//!
//! A transition consumes its in-progress handle.

mod logs;
mod read;
mod transitions;

pub use logs::{BuildLog, BuildLogKind, NewBuildLog};

use self::logs::build_log_filename;
use anyhow::{Context as _, Result};
use docs_rs_storage::AsyncStorage;
use docs_rs_types::{BuildError, BuildId, BuildStatus, ByteSize, Duration, RustcVersion};
use jiff::Timestamp;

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
    /// Old builds stored their output in the database, see [`Build::fetch_legacy_output`].
    has_legacy_output: bool,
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

    pub fn has_legacy_output(&self) -> bool {
        self.has_legacy_output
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
    /// `None` without registered logs, older builds can still have some in the storage.
    logs: Option<Vec<BuildLog>>,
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
        if self.status == BuildStatus::Success && self.logs.iter().flatten().any(failed_target) {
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
    use docs_rs_types::testing::{KRATE, V0_1};
    use jiff::SignedDuration;

    pub(super) const RUSTC_VERSION: &str = "rustc 1.84.0-nightly (e7c0d2750 2024-10-15)";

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
    async fn unregistered_logs_have_to_be_loaded() -> Result<()> {
        let metrics = TestMetrics::new();
        let storage = TestStorage::from_kind(StorageKind::Memory, metrics.provider()).await?;
        let db = TestDatabase::new(&Config::test_config()?, metrics.provider()).await?;
        let mut conn = db.async_conn().await?;
        let crate_id = initialize_crate(&mut conn, &KRATE).await?;
        let release_id = initialize_release(&mut conn, crate_id, &V0_1).await?;
        let started = Build::start(release_id).save(&mut conn).await?;
        assert!(started.logs().is_err());

        let mut build = Build::open(&mut conn, started.id()).await?;
        assert_eq!(build.logs, started.logs);
        assert!(build.logs().is_err());
        assert!(build.log("target.txt").is_err());

        // nothing found is a valid result
        build.load_stored_logs(&storage).await?;
        assert!(build.logs()?.is_empty());
        assert!(build.log("target.txt")?.is_none());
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
}
