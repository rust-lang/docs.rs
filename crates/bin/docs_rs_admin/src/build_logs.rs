use anyhow::Result;
use docs_rs_database::Pool;
use docs_rs_storage::AsyncStorage;
use docs_rs_types::BuildId;
use futures_util::{Stream, StreamExt as _, TryStreamExt as _};
use sqlx::Acquire as _;
use tracing::{error, info, instrument};

/// Bring the build logs of one build into the `builds_logs` table.
///
/// 1. a legacy log in `builds.output` is uploaded to S3 as `{default_target}.txt`,
///    and `builds.output` is cleared once the `builds_logs` row is written.
/// 2. builds without any `builds_logs` entry get one per file found in S3.
///
/// `success` stays NULL for all of them, we don't know it.
/// Builds that already have `builds_logs` entries are left alone.
#[instrument(skip_all, fields(build_id=%build_id))]
pub(crate) async fn migrate_build_logs(
    conn: &mut sqlx::PgConnection,
    storage: &AsyncStorage,
    build_id: BuildId,
    output: Option<String>,
    default_target: Option<String>,
) -> Result<()> {
    let prefix = format!("build-logs/{build_id}/");

    let mut filenames = Vec::new();
    let mut uploaded_legacy = false;

    if let (Some(output), Some(default_target)) = (output, default_target) {
        let filename = format!("{default_target}.txt");
        info!(filename, "uploading legacy build log");
        storage
            .store_one(format!("{prefix}{filename}"), output)
            .await?;
        filenames.push(filename);
        uploaded_legacy = true;
    } else {
        let listed: Vec<String> = storage
            .list_prefix(&prefix)
            .await
            .map_ok(|path| {
                path.strip_prefix(&prefix)
                    .expect("we query for the prefix, so it is always there")
                    .to_owned()
            })
            .try_collect()
            .await?;
        filenames = listed;
    }

    if filenames.is_empty() {
        return Ok(());
    }

    info!(count = filenames.len(), "adding builds_logs entries");
    // the caller only hands us builds without entries, so no conflict handling needed.
    // Clearing `output` happens in the same transaction, after the rows are written.
    let mut transaction = conn.begin().await?;
    sqlx::query!(
        "INSERT INTO builds_logs(build_id, log_filename, success)
         SELECT $1, filename, NULL FROM UNNEST($2::text[]) AS filename",
        build_id as _,
        &filenames as &[String],
    )
    .execute(&mut *transaction)
    .await?;

    if uploaded_legacy {
        sqlx::query!(
            "UPDATE builds SET output = NULL WHERE id = $1",
            build_id as _
        )
        .execute(&mut *transaction)
        .await?;
    }
    transaction.commit().await?;

    Ok(())
}

/// migrate the logs of all builds without `builds_logs` entries.
///
/// Resumable: finished builds have entries and are skipped on the next run.
/// On Ctrl+C the builds in progress finish, no new ones are started.
/// A failed build is logged and stays without entries, so the next run retries it.
pub(crate) async fn migrate_all(
    pool: &Pool,
    storage: &AsyncStorage,
    limit: Option<u32>,
    concurrency: usize,
) -> Result<()> {
    let mut list_conn = pool.get_async().await?;

    builds_without_logs(&mut list_conn, limit)
        .take_until(tokio::signal::ctrl_c())
        .err_into::<anyhow::Error>()
        .try_for_each_concurrent(concurrency, |(id, output, default_target)| async move {
            let mut conn = pool.get_async().await?;
            if let Err(err) =
                migrate_build_logs(&mut conn, storage, id, output, default_target).await
            {
                error!(?err, %id, "failed to migrate build logs");
            }
            Ok(())
        })
        .await
}

/// builds that have no `builds_logs` entries yet.
pub(crate) fn builds_without_logs<'a>(
    conn: &'a mut sqlx::PgConnection,
    limit: Option<u32>,
) -> impl Stream<Item = Result<(BuildId, Option<String>, Option<String>), sqlx::Error>> + 'a {
    sqlx::query!(
        r#"SELECT
               builds.id as "id: BuildId",
               builds.output,
               releases.default_target
           FROM builds
           INNER JOIN releases ON releases.id = builds.rid
           WHERE NOT EXISTS (SELECT 1 FROM builds_logs WHERE builds_logs.build_id = builds.id)
           ORDER BY builds.id
           LIMIT $1"#,
        limit.unwrap_or(u32::MAX) as i64,
    )
    .fetch(conn)
    .map_ok(|r| (r.id, r.output, r.default_target))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TestEnvironment;
    use docs_rs_test_fakes::FakeBuild;
    use docs_rs_types::testing::{KRATE, V1};
    use pretty_assertions::assert_eq;

    async fn logs(conn: &mut sqlx::PgConnection) -> Result<Vec<(String, Option<bool>)>> {
        Ok(
            sqlx::query!("SELECT log_filename, success FROM builds_logs ORDER BY log_filename")
                .fetch_all(conn)
                .await?
                .into_iter()
                .map(|r| (r.log_filename.unwrap(), r.success))
                .collect(),
        )
    }

    async fn migrate(env: &TestEnvironment) -> Result<()> {
        migrate_all(env.context().pool()?, env.storage()?, None, 4).await
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn legacy_output_is_uploaded() -> Result<()> {
        let env = TestEnvironment::new().await?;
        env.fake_release()
            .await
            .name(&KRATE)
            .version(V1)
            .builds(vec![
                FakeBuild::default()
                    .no_s3_build_log()
                    .db_build_log("legacy log"),
            ])
            .create()
            .await?;

        migrate(&env).await?;

        let mut conn = env.async_conn().await?;
        let target = "x86_64-unknown-linux-gnu.txt";
        assert_eq!(logs(&mut conn).await?, vec![(target.into(), None)]);

        let build_id = sqlx::query_scalar!("SELECT id FROM builds")
            .fetch_one(&mut *conn)
            .await?;
        let blob = env
            .storage()?
            .get(&format!("build-logs/{build_id}/{target}"))
            .await?;
        assert_eq!(&blob.content[..], b"legacy log");

        let output = sqlx::query_scalar!("SELECT output FROM builds")
            .fetch_one(&mut *conn)
            .await?;
        assert_eq!(output, None);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn s3_files_without_entries_get_records() -> Result<()> {
        let env = TestEnvironment::new().await?;
        env.fake_release()
            .await
            .name(&KRATE)
            .version(V1)
            .builds(vec![
                FakeBuild::default()
                    .legacy_build_logs(true)
                    .s3_build_log("log", true)
                    .build_log_for_other_target("other", "other log", true),
            ])
            .create()
            .await?;

        let mut conn = env.async_conn().await?;
        assert!(logs(&mut conn).await?.is_empty());

        migrate(&env).await?;

        assert_eq!(
            logs(&mut conn).await?,
            vec![
                ("other.txt".into(), None),
                ("x86_64-unknown-linux-gnu.txt".into(), None),
            ]
        );

        // a second run changes nothing.
        migrate(&env).await?;
        assert_eq!(logs(&mut conn).await?.len(), 2);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn builds_with_entries_are_untouched() -> Result<()> {
        let env = TestEnvironment::new().await?;
        env.fake_release()
            .await
            .name(&KRATE)
            .version(V1)
            .builds(vec![FakeBuild::default().s3_build_log("log", true)])
            .create()
            .await?;

        migrate(&env).await?;

        let mut conn = env.async_conn().await?;
        assert_eq!(
            logs(&mut conn).await?,
            vec![("x86_64-unknown-linux-gnu.txt".into(), Some(true))]
        );
        Ok(())
    }
}
