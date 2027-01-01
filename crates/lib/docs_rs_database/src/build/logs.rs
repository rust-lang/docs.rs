use docs_rs_types::BuildId;
use futures_util::{StreamExt as _, stream};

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

pub(super) fn build_log_storage_path(build_id: BuildId, filename: &str) -> String {
    format!("build-logs/{build_id}/{filename}")
}

pub(super) async fn collect_log_uploads<F: std::future::Future>(
    uploads: impl IntoIterator<Item = F>,
) -> Vec<F::Output> {
    stream::iter(uploads).buffer_unordered(8).collect().await
}

/// A target log to upload and register as part of a batch.
#[derive(bon::Builder)]
pub struct NewBuildLog {
    #[builder(into)]
    pub(super) target: String,
    #[builder(default)]
    pub(super) kind: BuildLogKind,
    #[builder(into)]
    pub(super) log: String,
    pub(super) successful: bool,
}

impl NewBuildLog {
    pub(super) fn filename(&self) -> String {
        build_log_filename(&self.target, self.kind)
    }

    pub(super) fn storage_path(&self, build_id: BuildId) -> String {
        build_log_storage_path(build_id, &build_log_filename(&self.target, self.kind))
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct BuildLog {
    pub(super) filename: String,
    pub(super) successful: Option<bool>,
}

impl BuildLog {
    pub fn filename(&self) -> &str {
        &self.filename
    }

    /// Unknown for older logs that have no registration record.
    pub fn successful(&self) -> Option<bool> {
        self.successful
    }
}

pub(super) type LogRows = Option<Vec<(String, Option<bool>)>>;

pub(super) fn logs_from_rows(rows: LogRows) -> Vec<BuildLog> {
    rows.unwrap_or_default()
        .into_iter()
        .map(|(filename, successful)| BuildLog {
            filename,
            successful,
        })
        .collect()
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::{
        Config,
        build::{Build, BuildState, Finished, InProgress},
        releases::{initialize_crate, initialize_release},
        testing::TestDatabase,
    };
    use anyhow::Result;
    use docs_rs_config::AppConfig as _;
    use docs_rs_opentelemetry::testing::TestMetrics;
    use docs_rs_storage::{PathNotFoundError, StorageKind, testing::TestStorage};
    use docs_rs_types::testing::{KRATE, V0_1};

    pub(in crate::build) fn log(filename: &str, successful: Option<bool>) -> BuildLog {
        BuildLog {
            filename: filename.into(),
            successful,
        }
    }

    #[tokio::test]
    async fn log_uploads_run_concurrently_with_a_limit_of_eight() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let (started, mut starts) = tokio::sync::mpsc::unbounded_channel();
        let uploads = (0..17)
            .map(|index| {
                let (active, peak, gate, started) =
                    (active.clone(), peak.clone(), gate.clone(), started.clone());
                async move {
                    let count = active.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(count, Ordering::SeqCst);
                    started.send(index).unwrap();
                    gate.acquire().await.unwrap().forget();
                    active.fetch_sub(1, Ordering::SeqCst);
                    index
                }
            })
            .collect::<Vec<_>>();
        let task = tokio::spawn(collect_log_uploads(uploads));
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            for _ in 0..8 {
                starts.recv().await.unwrap();
            }
            assert!(starts.try_recv().is_err());
            assert_eq!(active.load(Ordering::SeqCst), 8);
            gate.add_permits(17);
            let mut results = task.await.unwrap();
            results.sort_unstable();
            assert_eq!(results, (0..17).collect::<Vec<_>>());
            assert_eq!(peak.load(Ordering::SeqCst), 8);
            assert_eq!(active.load(Ordering::SeqCst), 0);
        })
        .await
        .expect("uploads must make progress concurrently");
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
        let mut build = Build::start(&mut conn, release_id, None).await?;
        sqlx::query("CREATE FUNCTION reject_test_log() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'injected registration failure'; END $$").execute(&mut *conn).await?;
        sqlx::query("CREATE TRIGGER reject_test_log BEFORE INSERT ON builds_logs FOR EACH ROW EXECUTE FUNCTION reject_test_log()").execute(&mut *conn).await?;
        let error = build
            .upload_logs(&mut conn, &storage, [new_log("target", "log", true)])
            .await
            .unwrap_err();
        assert!(error.to_string().contains("injected registration failure"));
        assert!(build.logs().is_empty());
        assert_eq!(
            build.stored_logs(&storage).await?,
            [log("target.txt", None)]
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
        let build = Build::start(&mut conn, release_id, None).await?;
        for filename in ["b.txt", "a.txt"] {
            storage
                .store_one(
                    format!("build-logs/{}/{filename}", build.id()),
                    filename.to_owned(),
                )
                .await?;
        }
        assert_eq!(
            build.stored_logs(&storage).await?,
            [log("a.txt", None), log("b.txt", None)]
        );
        assert_eq!(
            build.fetch_log(&storage, "a.txt").await?.content,
            &b"a.txt"[..]
        );
        let error = build.fetch_log(&storage, "missing.txt").await.unwrap_err();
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
    async fn successful_uploads_are_registered_when_others_fail() -> Result<()> {
        let metrics = TestMetrics::new();
        let storage = TestStorage::from_kind(StorageKind::Memory, metrics.provider()).await?;
        storage.reject_uploads_for_testing(Some(|path| path.ends_with("rejected.txt")));
        let db = TestDatabase::new(&Config::test_config()?, metrics.provider()).await?;
        let mut conn = db.async_conn().await?;
        let crate_id = initialize_crate(&mut conn, &KRATE).await?;
        let release_id = initialize_release(&mut conn, crate_id, &V0_1).await?;
        let mut build = Build::start(&mut conn, release_id, None).await?;
        let logs = [
            new_log("rejected", "log", false),
            new_log("target", "html", true),
            NewBuildLog::builder()
                .target("target")
                .kind(BuildLogKind::Json)
                .log("json")
                .successful(false)
                .build(),
        ];
        assert!(build.upload_logs(&mut conn, &storage, logs).await.is_err());
        let expected = [
            log("target.txt", Some(true)),
            log("target_json.txt", Some(false)),
        ];
        assert_eq!(build.logs(), expected);
        assert_eq!(Build::open(&mut conn, build.id()).await?.logs(), expected);
        assert_eq!(
            build.fetch_log(&storage, "target.txt").await?.content,
            &b"html"[..]
        );
        assert_eq!(
            build.fetch_log(&storage, "target_json.txt").await?.content,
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
        let mut build = Build::start(&mut conn, release_id, None).await?;
        let expected = [log("target.txt", Some(true))];
        build
            .upload_logs(&mut conn, &storage, [new_log("target", "log", true)])
            .await?;
        let build = finish(build, &mut conn).await?;
        assert_eq!(build.logs(), expected);
        assert_eq!(Build::open(&mut conn, build.id()).await?.logs(), expected);

        let mut build = Build::start(&mut conn, release_id, None).await?;
        build
            .upload_logs(&mut conn, &storage, [new_log("target", "log", true)])
            .await?;
        let build = build.fail_early().save(&mut conn).await?;
        assert_eq!(build.logs(), expected);
        let reopened = Build::open(&mut conn, build.id()).await?;
        assert!(matches!(reopened.state(), BuildState::EarlyFailure(_)));
        assert_eq!(reopened.logs(), expected);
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
        let mut build = Build::start(&mut conn, release_id, None).await?;
        for (content, successful) in [("failed", false), ("succeeded", true)] {
            build
                .upload_logs(
                    &mut conn,
                    &storage,
                    [new_log("target", content, successful)],
                )
                .await?;
        }
        let expected = [log("target.txt", Some(true))];
        assert_eq!(build.logs(), expected);
        assert_eq!(Build::open(&mut conn, build.id()).await?.logs(), expected);
        assert_eq!(
            build.fetch_log(&storage, "target.txt").await?.content,
            &b"succeeded"[..]
        );
        Ok(())
    }
}
