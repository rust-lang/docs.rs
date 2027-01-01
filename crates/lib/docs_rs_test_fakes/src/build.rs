use anyhow::{Result, bail};
use docs_rs_database::build::{Build, NewBuildLog, StoredError};
use docs_rs_storage::AsyncStorage;
use docs_rs_types::{ByteSize, ReleaseId, RustcVersion, Version};
use jiff::civil::{Date, date};
use std::collections::HashMap;

/// A build described before its release exists, `FakeRelease` creates it.
pub enum FakeBuild {
    InProgress,
    Finished(Box<FinishedBuild>),
}

#[derive(bon::Builder)]
#[builder(
    start_fn(vis = "pub(crate)"),
    finish_fn(name = build_finished, vis = "")
)]
pub struct FinishedBuild {
    /// log content & success by target, without the default target.
    #[builder(field)]
    other_build_logs: HashMap<String, (String, bool)>,
    #[builder(field = Some(("It works!".into(), true)))]
    s3_build_log: Option<(String, bool)>,
    /// `None` simulates a build row without rustc version / nightly date.
    #[builder(field = Some(fake_rustc_version(date(1970, 1, 1))))]
    rustc_version: Option<RustcVersion>,

    #[builder(into)]
    db_build_log: Option<String>,

    #[builder(into, default = "docs.rs 1.0.0 (000000000 1970-01-01)")]
    docsrs_version: String,

    #[builder(default = true)]
    successful: bool,

    #[builder(with = |error: impl docs_rs_types::BuildError| StoredError::from(&error))]
    error: Option<StoredError>,

    #[builder(into, default = ByteSize::b(23))]
    memory_peak: ByteSize,

    #[builder(default = ByteSize::b(42))]
    documentation_size: ByteSize,

    #[builder(required, default = Some(33))]
    documentation_file_count: Option<u64>,
}

impl FakeBuild {
    pub fn finished() -> FinishedBuildBuilder {
        FinishedBuild::builder()
    }

    pub fn in_progress() -> Self {
        Self::InProgress
    }

    pub(crate) async fn create(
        self,
        conn: &mut sqlx::PgConnection,
        storage: &AsyncStorage,
        release_id: ReleaseId,
        default_target: &str,
    ) -> Result<()> {
        let mut build = Build::start(release_id).save(conn).await?;
        let Self::Finished(fake) = self else {
            return Ok(());
        };
        let build_id = build.id();

        let mut logs = fake.other_build_logs;
        if let Some(log) = fake.s3_build_log
            && logs.insert(default_target.to_owned(), log).is_some()
        {
            bail!("build log for default target has to be set via `s3_build_log`");
        }
        for (target, (log, successful)) in &logs {
            let log = NewBuildLog::builder()
                .target(target)
                .log(log.as_str())
                .successful(*successful)
                .build();
            build.upload_log(&mut *conn, storage, log).await?;
        }

        build
            .finish()
            .rustc_version(
                &fake
                    .rustc_version
                    .clone()
                    .unwrap_or_else(|| fake_rustc_version(date(1970, 1, 1))),
            )
            .docsrs_version(&fake.docsrs_version)
            .successful(fake.successful)
            .documentation_size(fake.documentation_size)
            .maybe_documentation_file_count(fake.documentation_file_count)
            .memory_peak(fake.memory_peak)
            .maybe_error(fake.error)
            .save(conn)
            .await?;

        // Historical rows, which can't be created through `Build`.
        if let Some(db_build_log) = fake.db_build_log {
            sqlx::query!(
                "UPDATE builds SET output = $2 WHERE id = $1",
                build_id.0,
                db_build_log
            )
            .execute(&mut *conn)
            .await?;
        }
        if fake.rustc_version.is_none() {
            sqlx::query!(
                "UPDATE builds SET rustc_version = NULL, rustc_nightly_date = NULL WHERE id = $1",
                build_id.0
            )
            .execute(&mut *conn)
            .await?;
        }

        Ok(())
    }
}

impl Default for FakeBuild {
    fn default() -> Self {
        Self::finished().build()
    }
}

impl<S: finished_build_builder::State> FinishedBuildBuilder<S> {
    pub fn build(self) -> FakeBuild
    where
        S: finished_build_builder::IsComplete,
    {
        FakeBuild::Finished(Box::new(self.build_finished()))
    }

    pub fn s3_build_log(mut self, build_log: impl Into<String>, successful: bool) -> Self {
        self.s3_build_log = Some((build_log.into(), successful));
        self
    }

    pub fn no_s3_build_log(mut self) -> Self {
        self.s3_build_log = None;
        self
    }

    pub fn build_log_for_other_target(
        mut self,
        target: impl Into<String>,
        build_log: impl Into<String>,
        successful: bool,
    ) -> Self {
        self.other_build_logs
            .insert(target.into(), (build_log.into(), successful));
        self
    }

    pub fn rustc_version_date(mut self, year: i16, month: i8, day: i8) -> Self {
        self.rustc_version = Some(fake_rustc_version(date(year, month, day)));
        self
    }

    /// Store the build without `rustc_version` & `rustc_nightly_date`.
    pub fn without_rustc_version(mut self) -> Self {
        self.rustc_version = None;
        self
    }
}

fn fake_rustc_version(date: Date) -> RustcVersion {
    RustcVersion::new(
        Version::parse("2.0.0-nightly").expect("valid semver"),
        "000000000",
        date,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use docs_rs_config::AppConfig as _;
    use docs_rs_database::{
        Config,
        build::BuildState,
        releases::{initialize_crate, initialize_release},
        testing::TestDatabase,
    };
    use docs_rs_opentelemetry::testing::TestMetrics;
    use docs_rs_storage::{StorageKind, testing::TestStorage};
    use docs_rs_types::testing::{FOO, V0_1};

    #[tokio::test(flavor = "multi_thread")]
    async fn fake_builds_are_created_in_their_state() -> Result<()> {
        let metrics = TestMetrics::new();
        let db = TestDatabase::new(&Config::test_config()?, metrics.provider()).await?;
        let storage = TestStorage::from_kind(StorageKind::Memory, metrics.provider()).await?;
        let mut conn = db.async_conn().await?;
        let crate_id = initialize_crate(&mut conn, &FOO).await?;
        let release_id = initialize_release(&mut conn, crate_id, &V0_1).await?;

        for fake in [FakeBuild::default(), FakeBuild::in_progress()] {
            fake.create(&mut conn, &storage, release_id, "x86_64-unknown-linux-gnu")
                .await?;
        }

        // newest first
        let builds = Build::for_release(&mut conn, &FOO, &V0_1).await?;
        assert_eq!(builds.len(), 2);
        assert!(matches!(builds[0].state(), BuildState::InProgress));
        assert!(matches!(builds[1].state(), BuildState::Finished(_)));
        assert_eq!(builds[1].logs()?.len(), 1);
        Ok(())
    }
}
