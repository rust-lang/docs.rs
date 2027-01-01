use anyhow::Result;
use docs_rs_storage::{AsyncStorage, Blob};
use docs_rs_types::BuildId;
use futures_util::TryStreamExt as _;
use std::cmp::Ordering;

#[derive(Debug, Copy, Clone, Default)]
pub enum BuildLogKind {
    #[default]
    Html,
    Json,
}

impl BuildLogKind {
    fn suffix(&self) -> &'static str {
        match self {
            Self::Html => "",
            Self::Json => "_json",
        }
    }
    fn ext(&self) -> &'static str {
        return "txt";
    }
}

pub fn build_log_filename(target: &str, kind: BuildLogKind) -> String {
    format!("{target}{}.{}", kind.suffix(), kind.ext())
}

fn build_log_storage_path(build_id: BuildId, filename: &str) -> String {
    format!("build-logs/{build_id}/{filename}")
}

/// A target log to upload and register.
#[derive(bon::Builder)]
pub struct NewBuildLog {
    #[builder(into)]
    target: String,
    #[builder(default)]
    kind: BuildLogKind,
    #[builder(into)]
    log: String,
    successful: bool,
}

impl NewBuildLog {
    fn filename(&self) -> String {
        build_log_filename(&self.target, self.kind)
    }

    fn storage_path(&self, build_id: BuildId) -> String {
        build_log_storage_path(build_id, &self.filename())
    }

    /// Store the log file, then register it in the database.
    pub(super) async fn upload(
        self,
        conn: &mut sqlx::PgConnection,
        storage: &AsyncStorage,
        build_id: BuildId,
    ) -> Result<BuildLog> {
        let uploaded = BuildLog {
            build_id,
            filename: self.filename(),
            successful: Some(self.successful),
        };
        storage
            .store_one(self.storage_path(build_id), self.log)
            .await?;

        sqlx::query!(
            "INSERT INTO builds_logs(build_id, log_filename, success)
             VALUES ($1, $2, $3)
             ON CONFLICT (build_id, log_filename) DO UPDATE SET success = EXCLUDED.success",
            build_id.0,
            uploaded.filename,
            uploaded.successful,
        )
        .execute(conn)
        .await?;

        Ok(uploaded)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildLog {
    build_id: BuildId,
    filename: String,
    successful: Option<bool>,
}

impl Ord for BuildLog {
    fn cmp(&self, other: &Self) -> Ordering {
        self.filename
            .cmp(&other.filename)
            .then_with(|| self.build_id.0.cmp(&other.build_id.0))
            // only to agree with `Eq`
            .then_with(|| self.successful.cmp(&other.successful))
    }
}

impl PartialOrd for BuildLog {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl BuildLog {
    pub(super) fn from_rows(build_id: BuildId, rows: LogRows) -> Vec<Self> {
        rows.unwrap_or_default()
            .into_iter()
            .map(|(filename, successful)| Self {
                build_id,
                filename,
                successful,
            })
            .collect()
    }

    /// Find the logs of older builds, which aren't registered in the database.
    pub async fn list_stored(storage: &AsyncStorage, build_id: BuildId) -> Result<Vec<Self>> {
        let prefix = build_log_storage_path(build_id, "");
        storage
            .list_prefix(&prefix)
            .await
            .map_ok(|path| Self {
                build_id,
                filename: path
                    .strip_prefix(&prefix)
                    .expect("storage lists only keys under the requested prefix")
                    .into(),
                successful: None,
            })
            .try_collect()
            .await
    }

    pub async fn fetch(&self, storage: &AsyncStorage) -> Result<Blob> {
        storage
            .get(&build_log_storage_path(self.build_id, &self.filename))
            .await
    }

    pub fn filename(&self) -> &str {
        &self.filename
    }

    /// Unknown for older logs that have no registration record.
    pub fn successful(&self) -> Option<bool> {
        self.successful
    }
}

pub(super) type LogRows = Option<Vec<(String, Option<bool>)>>;

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::{
        Config,
        build::{Build, BuildState, Finished, InProgress},
        releases::{initialize_crate, initialize_release},
        testing::TestDatabase,
    };
    use docs_rs_config::AppConfig as _;
    use docs_rs_opentelemetry::testing::TestMetrics;
    use docs_rs_storage::{PathNotFoundError, StorageKind, testing::TestStorage};
    use docs_rs_types::testing::{KRATE, V0_1};

    pub(in crate::build) fn log(
        build_id: BuildId,
        filename: &str,
        successful: Option<bool>,
    ) -> BuildLog {
        BuildLog {
            build_id,
            filename: filename.into(),
            successful,
        }
    }

    #[test]
    fn published_log_filenames_match_default_and_json_formats() {
        let target = "x86_64-unknown-linux-gnu";
        for (kind, expected) in [
            (BuildLogKind::Html, "x86_64-unknown-linux-gnu.txt"),
            (BuildLogKind::Json, "x86_64-unknown-linux-gnu_json.txt"),
        ] {
            let log = NewBuildLog::builder()
                .target(target)
                .kind(kind)
                .log("output")
                .successful(true)
                .build();
            assert_eq!(log.filename(), expected);
            assert_eq!(
                log.storage_path(BuildId(1)),
                format!("build-logs/1/{expected}")
            );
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
            .rustc_version(&"rustc 1.84.0-nightly (e7c0d2750 2024-10-15)".parse()?)
            .docsrs_version("docs.rs test")
            .successful(true)
            .save(conn)
            .await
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
        assert!(build.logs().is_empty());
        assert_eq!(
            BuildLog::list_stored(&storage, build.id()).await?,
            [log(build.id(), "target.txt", None)]
        );
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn log_reads_support_storage_fallback_and_legacy_output() -> Result<()> {
        let metrics = TestMetrics::new();
        let storage = TestStorage::from_kind(StorageKind::Memory, metrics.provider()).await?;
        let db = TestDatabase::new(&Config::test_config()?, metrics.provider()).await?;
        let mut conn = db.async_conn().await?;
        let crate_id = initialize_crate(&mut conn, &KRATE).await?;
        let release_id = initialize_release(&mut conn, crate_id, &V0_1).await?;
        let build = Build::start(release_id).save(&mut conn).await?;
        for filename in ["b.txt", "a.txt"] {
            storage
                .store_one(
                    format!("build-logs/{}/{filename}", build.id()),
                    filename.to_owned(),
                )
                .await?;
        }
        assert_eq!(
            BuildLog::list_stored(&storage, build.id()).await?,
            [
                log(build.id(), "a.txt", None),
                log(build.id(), "b.txt", None)
            ]
        );
        assert_eq!(
            log(build.id(), "a.txt", None)
                .fetch(&storage)
                .await?
                .content,
            &b"a.txt"[..]
        );
        let error = log(build.id(), "missing.txt", None)
            .fetch(&storage)
            .await
            .unwrap_err();
        assert!(error.is::<PathNotFoundError>());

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
        assert_eq!(build.logs(), expected);
        assert_eq!(Build::open(&mut conn, build.id()).await?.logs(), expected);
        assert_eq!(build.logs()[0].fetch(&storage).await?.content, &b"html"[..]);
        assert_eq!(build.logs()[1].fetch(&storage).await?.content, &b"json"[..]);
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
        assert_eq!(build.logs(), expected(build.id()));
        assert_eq!(
            Build::open(&mut conn, build.id()).await?.logs(),
            expected(build.id())
        );

        let mut build = Build::start(release_id).save(&mut conn).await?;
        build
            .upload_log(&mut conn, &storage, new_log("target", "log", true))
            .await?;
        let build = build.fail_early().save(&mut conn).await?;
        assert_eq!(build.logs(), expected(build.id()));
        let reopened = Build::open(&mut conn, build.id()).await?;
        assert!(matches!(reopened.state(), BuildState::EarlyFailure(_)));
        assert_eq!(reopened.logs(), expected(build.id()));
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
        assert_eq!(build.logs(), expected);
        assert_eq!(Build::open(&mut conn, build.id()).await?.logs(), expected);
        assert_eq!(
            build.logs()[0].fetch(&storage).await?.content,
            &b"succeeded"[..]
        );
        Ok(())
    }
}
