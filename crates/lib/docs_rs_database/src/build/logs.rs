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
        build::Build,
        releases::{initialize_crate, initialize_release},
        testing::TestDatabase,
    };
    use anyhow::Result;
    use docs_rs_config::AppConfig as _;
    use docs_rs_opentelemetry::testing::TestMetrics;
    use docs_rs_storage::{PathNotFoundError, StorageKind, testing::TestStorage};
    use docs_rs_types::testing::{KRATE, V0_1};

    async fn registered_logs(conn: &mut sqlx::PgConnection, id: BuildId) -> Result<Vec<BuildLog>> {
        let rows = sqlx::query_as(
            "SELECT log_filename, success FROM builds_logs WHERE build_id = $1 ORDER BY log_filename",
        )
        .bind(id.0)
        .fetch_all(conn)
        .await?;
        Ok(logs_from_rows(Some(rows)))
    }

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

    #[tokio::test(flavor = "multi_thread")]
    async fn batch_registration_failure_keeps_logs_and_empty_batch_is_noop() -> Result<()> {
        let metrics = TestMetrics::new();
        let storage = TestStorage::from_kind(StorageKind::Memory, metrics.provider()).await?;
        let db = TestDatabase::new(&Config::test_config()?, metrics.provider()).await?;
        let mut conn = db.async_conn().await?;
        let crate_id = initialize_crate(&mut conn, &KRATE).await?;
        let release_id = initialize_release(&mut conn, crate_id, &V0_1).await?;
        let build = Build::start(&mut conn, release_id, None).await?;
        build
            .publish_build_log()
            .target("existing")
            .log("old")
            .successful(false)
            .save(&mut conn, &storage)
            .await?;
        let previous = [log("existing.txt", Some(false))];
        build.publish_build_logs(&mut conn, &storage, []).await?;
        // A transaction-local trigger rejects SQL without preventing uploads.
        let mut tx = sqlx::Connection::begin(&mut *conn).await?;
        sqlx::query("CREATE FUNCTION reject_test_log() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'injected registration failure'; END $$").execute(&mut *tx).await?;
        sqlx::query("CREATE TRIGGER reject_test_log BEFORE INSERT ON builds_logs FOR EACH ROW EXECUTE FUNCTION reject_test_log()").execute(&mut *tx).await?;
        let result = build
            .publish_build_logs(
                &mut tx,
                &storage,
                [
                    NewBuildLog::builder()
                        .target("existing")
                        .log("new")
                        .successful(true)
                        .build(),
                    NewBuildLog::builder()
                        .target("new")
                        .log("new")
                        .successful(true)
                        .build(),
                ],
            )
            .await;
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("injected registration failure")
        );
        tx.rollback().await?;
        assert_eq!(registered_logs(&mut conn, build.id()).await?, previous);
        assert!(
            storage
                .exists(&format!("build-logs/{}/new.txt", build.id()))
                .await?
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
    async fn batch_logs_register_successful_uploads_with_one_connection() -> Result<()> {
        let metrics = TestMetrics::new();
        let storage = TestStorage::from_kind(StorageKind::Memory, metrics.provider()).await?;
        storage.reject_uploads_for_testing(Some(|path| path.ends_with("rejected.txt")));
        let mut config = Config::test_config()?;
        config.max_pool_size = 1;
        let db = TestDatabase::new(&config, metrics.provider()).await?;
        let mut conn = db.async_conn().await?;
        let crate_id = initialize_crate(&mut conn, &KRATE).await?;
        let release_id = initialize_release(&mut conn, crate_id, &V0_1).await?;
        let build = Build::start(&mut conn, release_id, None).await?;

        // Failed uploads are omitted even when using a single connection.
        let rejected = || {
            NewBuildLog::builder()
                .target("rejected")
                .log("log")
                .successful(false)
                .build()
        };
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_secs(2),
                build.publish_build_logs(&mut conn, &storage, [rejected()]),
            )
            .await?
            .is_err()
        );

        let logs = [
            rejected(),
            NewBuildLog::builder()
                .target("target")
                .log("html")
                .successful(true)
                .build(),
            NewBuildLog::builder()
                .target("target")
                .kind(BuildLogKind::Json)
                .log("json")
                .successful(false)
                .build(),
        ];
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_secs(2),
                build.publish_build_logs(&mut conn, &storage, logs),
            )
            .await?
            .is_err()
        );
        let logs = registered_logs(&mut conn, build.id()).await?;
        assert_eq!(
            logs,
            [
                log("target.txt", Some(true)),
                log("target_json.txt", Some(false))
            ]
        );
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
    async fn build_log_registration_is_idempotent() -> Result<()> {
        let metrics = TestMetrics::new();
        let storage = docs_rs_storage::testing::TestStorage::from_kind(
            docs_rs_storage::StorageKind::Memory,
            metrics.provider(),
        )
        .await?;
        let db = TestDatabase::new(&Config::test_config()?, metrics.provider()).await?;
        let mut conn = db.async_conn().await?;
        let crate_id = initialize_crate(&mut conn, &KRATE).await?;
        let release_id = initialize_release(&mut conn, crate_id, &V0_1).await?;
        let build = Build::start(&mut conn, release_id, None).await?;
        build
            .publish_build_log()
            .target("target")
            .log("failed")
            .successful(false)
            .save(&mut conn, &storage)
            .await?;
        build
            .publish_build_log()
            .target("target")
            .log("succeeded")
            .successful(true)
            .save(&mut conn, &storage)
            .await?;
        assert_eq!(
            registered_logs(&mut conn, build.id()).await?,
            [log("target.txt", Some(true))]
        );
        Ok(())
    }
}
