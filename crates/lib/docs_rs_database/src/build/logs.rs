use anyhow::Result;
use docs_rs_storage::{AsyncStorage, Blob};
use docs_rs_types::BuildId;
use futures_util::TryStreamExt as _;
use std::cmp::Ordering;

#[derive(Debug, Copy, Clone, Default, PartialEq, Eq)]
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
        "txt"
    }
}

pub(super) fn build_log_filename(target: &str, kind: BuildLogKind) -> String {
    format!("{target}{}.{}", kind.suffix(), kind.ext())
}

/// The reverse of [`build_log_filename`].
fn parse_build_log_filename(filename: &str) -> Option<(&str, BuildLogKind)> {
    // `Html` has an empty suffix that always matches, so it has to come last.
    [BuildLogKind::Json, BuildLogKind::Html]
        .into_iter()
        .find_map(|kind| {
            let target = filename
                .strip_suffix(kind.ext())?
                .strip_suffix('.')?
                .strip_suffix(kind.suffix())?;
            Some((target, kind))
        })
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

    /// Store the log file, then register it in the database. Overwrites an existing log
    /// with the same filename.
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
             ON CONFLICT (build_id, log_filename)
             DO UPDATE SET success = EXCLUDED.success",
            build_id as _,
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
            .then_with(|| self.build_id.cmp(&other.build_id))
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
        let mut logs: Vec<_> = rows
            .unwrap_or_default()
            .into_iter()
            .map(|(filename, successful)| Self {
                build_id,
                filename,
                successful,
            })
            .collect();
        logs.sort();
        logs
    }

    /// Find the logs of older builds, which aren't registered in the database.
    pub(super) async fn list_stored(
        storage: &AsyncStorage,
        build_id: BuildId,
    ) -> Result<Vec<Self>> {
        let prefix = build_log_storage_path(build_id, "");
        let mut logs: Vec<_> = storage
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
            .await?;
        logs.sort();
        Ok(logs)
    }

    pub async fn fetch(&self, storage: &AsyncStorage) -> Result<Blob> {
        storage.get(&self.storage_path()).await
    }

    pub fn filename(&self) -> &str {
        &self.filename
    }

    pub fn storage_path(&self) -> String {
        build_log_storage_path(self.build_id, &self.filename)
    }

    /// `None` when the filename doesn't look like a build log.
    pub fn target(&self) -> Option<&str> {
        parse_build_log_filename(&self.filename).map(|(target, _)| target)
    }

    /// `None` when the filename doesn't look like a build log.
    pub fn kind(&self) -> Option<BuildLogKind> {
        parse_build_log_filename(&self.filename).map(|(_, kind)| kind)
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
    use docs_rs_opentelemetry::testing::TestMetrics;
    use docs_rs_storage::{PathNotFoundError, StorageKind, testing::TestStorage};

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

    #[test]
    fn target_and_kind_are_parsed_from_the_filename() {
        for target in ["x86_64-unknown-linux-gnu", "thumbv8m.main-none-eabi"] {
            for kind in [BuildLogKind::Html, BuildLogKind::Json] {
                let log = log(BuildId(1), &build_log_filename(target, kind), None);
                assert_eq!(log.target(), Some(target));
                assert_eq!(log.kind(), Some(kind));
            }
        }

        let other = log(BuildId(1), "something.html", None);
        assert_eq!(other.target(), None);
        assert_eq!(other.kind(), None);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stored_logs_can_be_listed_and_fetched() -> Result<()> {
        let metrics = TestMetrics::new();
        let storage = TestStorage::from_kind(StorageKind::Memory, metrics.provider()).await?;
        let build_id = BuildId(1);
        for filename in ["b.txt", "a.txt"] {
            storage
                .store_one(
                    format!("build-logs/{}/{filename}", build_id),
                    filename.to_owned(),
                )
                .await?;
        }
        assert_eq!(
            BuildLog::list_stored(&storage, build_id).await?,
            [log(build_id, "a.txt", None), log(build_id, "b.txt", None)]
        );
        assert_eq!(
            log(build_id, "a.txt", None).fetch(&storage).await?.content,
            &b"a.txt"[..]
        );
        let error = log(build_id, "missing.txt", None)
            .fetch(&storage)
            .await
            .unwrap_err();
        assert!(error.is::<PathNotFoundError>());
        Ok(())
    }
}
