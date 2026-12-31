use anyhow::{Result, anyhow, bail};
use docs_rs_types::{KrateName, Priority};
use sqlx::Acquire as _;
use std::collections::{HashMap, HashSet};

/// update the crate-count on each repository.
///
/// Assuming we can find workspaces by finding crates with the same
/// repository, we could
pub async fn update_repository_stats(
    conn: &mut sqlx::PgConnection,
    repository_id: i32,
) -> Result<()> {
    sqlx::query!(
        r#"
        UPDATE repositories as repo
        SET crate_count = (
            select count(*)
            from releases AS r
            inner join crates as c on c.latest_version_id = r.id
            where r.repository_id = repo.id
        )
        WHERE id = $1
        "#,
        repository_id
    )
    .execute(conn)
    .await?;
    Ok(())
}

/// rewrite the crate-count on each repository.
///
/// At the time of writing (2026-02-08, 100k repositories), takes ~10s
pub async fn rewrite_repository_stats(conn: &mut sqlx::PgConnection) -> Result<()> {
    let mut transaction = conn.begin().await?;

    sqlx::query!("UPDATE repositories SET crate_count = 0")
        .execute(&mut *transaction)
        .await?;

    sqlx::query!(
        r#"
        WITH counts AS (
            SELECT r.repository_id, count(*) AS crate_count
            FROM releases AS r
            JOIN crates AS c ON c.latest_version_id = r.id
            WHERE r.repository_id IS NOT NULL
            GROUP BY r.repository_id
        )

        UPDATE repositories AS repo
        SET crate_count = coalesce(counts.crate_count, 0)
        FROM counts
        WHERE
            repo.id = counts.repository_id
            AND repo.crate_count IS DISTINCT FROM counts.crate_count
        "#
    )
    .execute(&mut *transaction)
    .await?;

    transaction.commit().await?;

    Ok(())
}

/// get all crate names where the workspace crate count is greater than the given value
pub async fn get_crate_names_from_big_workspaces(
    conn: &mut sqlx::PgConnection,
    min_workspace_size: u16,
) -> Result<HashSet<KrateName>> {
    Ok(sqlx::query!(
        r#"
        SELECT
            c.name as "name: KrateName"

        FROM
            crates AS c
            INNER JOIN releases AS r ON c.latest_version_id = r.id
            INNER JOIN repositories AS repo ON r.repository_id = repo.id

        WHERE
            repo.crate_count >= $1
        "#,
        min_workspace_size as i32,
    )
    .fetch_all(&mut *conn)
    .await?
    .into_iter()
    .map(|row| row.name)
    .collect())
}

/// get all crate names where the build priority is overridden on a workspace level
pub async fn get_crate_names_for_repository_build_priorities(
    conn: &mut sqlx::PgConnection,
) -> Result<HashMap<KrateName, Priority>> {
    Ok(sqlx::query!(
        r#"
        SELECT
            c.name as "name: KrateName",
            repo.override_build_priority as "priority!: Priority"

        FROM
            crates AS c
            INNER JOIN releases AS r ON c.latest_version_id = r.id
            INNER JOIN repositories AS repo ON r.repository_id = repo.id

        WHERE
            repo.override_build_priority IS NOT NULL
        "#,
    )
    .fetch_all(&mut *conn)
    .await?
    .into_iter()
    .map(|row| (row.name, row.priority))
    .collect())
}

pub async fn get_repository_build_priority(
    conn: &mut sqlx::PgConnection,
    repository_name: &str,
) -> Result<Option<Priority>> {
    sqlx::query_scalar!(
        r#"SELECT override_build_priority as "prio: Priority" FROM repositories WHERE name = $1"#,
        repository_name
    )
    .fetch_optional(&mut *conn)
    .await?
    .ok_or_else(|| anyhow!("repository '{repository_name}' not found"))
}

pub async fn list_repository_build_priorities(
    conn: &mut sqlx::PgConnection,
) -> Result<HashMap<String, Priority>> {
    Ok(sqlx::query!(
        r#"
        SELECT name, override_build_priority as "priority!: Priority"
        FROM repositories
        WHERE override_build_priority IS NOT NULL
        ORDER BY name
        "#
    )
    .fetch_all(&mut *conn)
    .await?
    .into_iter()
    .map(|row| (row.name, row.priority))
    .collect())
}

pub async fn set_repository_build_priority(
    conn: &mut sqlx::PgConnection,
    repository_name: &str,
    priority: Priority,
) -> Result<()> {
    let updated = sqlx::query!(
        "UPDATE repositories SET override_build_priority = $2 WHERE name = $1",
        repository_name,
        priority as _
    )
    .execute(&mut *conn)
    .await?
    .rows_affected();

    if updated == 0 {
        bail!("repository '{repository_name}' not found");
    }

    Ok(())
}

pub async fn remove_repository_build_priority(
    conn: &mut sqlx::PgConnection,
    repository_name: &str,
) -> Result<()> {
    let updated = sqlx::query!(
        "UPDATE repositories SET override_build_priority = NULL WHERE name = $1",
        repository_name
    )
    .execute(&mut *conn)
    .await?
    .rows_affected();

    if updated == 0 {
        bail!("repository '{repository_name}' not found");
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use docs_rs_config::AppConfig as _;
    use docs_rs_database::testing::TestDatabase;
    use docs_rs_opentelemetry::testing::TestMetrics;
    use docs_rs_storage::testing::TestStorage;
    use docs_rs_test_fakes::{FakeGithubStats, FakeRelease};
    use docs_rs_types::testing::{BAR, BAZ, FOO};
    use pretty_assertions::assert_eq;

    const REPO: &str = "owner1/repo1";
    const REPO2: &str = "owner2/repo2";
    const REPO3: &str = "owner3/repo3";

    struct TestEnv {
        db: TestDatabase,
        storage: TestStorage,
    }

    impl TestEnv {
        async fn fake_release(&self) -> FakeRelease<'_> {
            FakeRelease::new(self.db.pool().clone(), self.storage.storage().clone())
        }
    }

    async fn test_env() -> Result<TestEnv> {
        let test_metrics = TestMetrics::new();
        let db = TestDatabase::new(
            &docs_rs_database::Config::test_config()?,
            test_metrics.provider(),
        )
        .await?;

        let storage = TestStorage::from_config(
            docs_rs_storage::Config::test_config()?.into(),
            test_metrics.provider(),
        )
        .await?;

        Ok(TestEnv { db, storage })
    }

    async fn fetch_stats(conn: &mut sqlx::PgConnection) -> Result<Vec<(String, i32)>> {
        Ok(
            sqlx::query!("SELECT name, crate_count FROM repositories ORDER BY name")
                .fetch_all(&mut *conn)
                .await?
                .into_iter()
                .map(|row| (row.name, row.crate_count))
                .collect::<Vec<_>>(),
        )
    }

    async fn fetch_repo_id(conn: &mut sqlx::PgConnection, name: &str) -> Result<i32> {
        Ok(
            sqlx::query_scalar!("SELECT id FROM repositories WHERE name = $1", name)
                .fetch_one(&mut *conn)
                .await?,
        )
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_update_repository_stats_single() -> Result<()> {
        let env = test_env().await?;

        env.fake_release()
            .await
            .name(&FOO)
            .github_stats(REPO, 0, 0, 0)
            .create()
            .await?;

        env.fake_release()
            .await
            .name(&BAR)
            .github_stats(REPO2, 0, 0, 0)
            .create()
            .await?;

        let mut conn = env.db.async_conn().await?;

        // initial result, zero everything, because neither the full rewrite or the single-repo
        // update was called
        assert_eq!(
            fetch_stats(&mut conn).await?,
            vec![(REPO.into(), 0), (REPO2.into(), 0)]
        );

        rewrite_repository_stats(&mut conn).await?;

        // after the full rewrite, the count is correct
        assert_eq!(
            fetch_stats(&mut conn).await?,
            vec![(REPO.into(), 1), (REPO2.into(), 1)]
        );

        env.fake_release()
            .await
            .name(&BAZ)
            .github_stats(REPO3, 0, 0, 0)
            .create()
            .await?;

        // after adding a release, the count is still 1 for old repos, the new is zero,
        // because neither the full rewrite or the single-repo update was called
        assert_eq!(
            fetch_stats(&mut conn).await?,
            vec![(REPO.into(), 1), (REPO2.into(), 1), (REPO3.into(), 0),]
        );

        let repo3_id = fetch_repo_id(&mut conn, REPO3).await?;

        update_repository_stats(&mut conn, repo3_id).await?;

        // after calling the single-repo update, the count for repo3 is correct,
        // and the old repos are unchanged
        assert_eq!(
            fetch_stats(&mut conn).await?,
            vec![(REPO.into(), 1), (REPO2.into(), 1), (REPO3.into(), 1),]
        );

        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_update_repository_stats_multi() -> Result<()> {
        let env = test_env().await?;
        let mut conn = env.db.async_conn().await?;

        let repo_id = FakeGithubStats::builder()
            .repo(REPO)
            .create(&mut conn)
            .await?;

        for name in &[FOO, BAR] {
            env.fake_release()
                .await
                .name(name)
                .github_stats_id(repo_id)
                .create()
                .await?;
        }

        // the stats should be 0, because neither the full rewrite or the single-repo update was
        // called
        assert_eq!(fetch_stats(&mut conn).await?, vec![(REPO.into(), 0)]);

        rewrite_repository_stats(&mut conn).await?;

        // after the full rewrite, the count is correct
        assert_eq!(fetch_stats(&mut conn).await?, vec![(REPO.into(), 2)]);

        env.fake_release()
            .await
            .name(&BAZ)
            .github_stats_id(repo_id)
            .create()
            .await?;

        // after adding a release, the count is still 2,
        // because neither the full rewrite or the single-repo update was called
        assert_eq!(fetch_stats(&mut conn).await?, vec![(REPO.into(), 2)]);

        update_repository_stats(&mut conn, repo_id).await?;

        // here we expect the count to be 3, because we called the single-repo update
        assert_eq!(fetch_stats(&mut conn).await?, vec![(REPO.into(), 3),]);

        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_get_overridden_build_priorities() -> Result<()> {
        let env = test_env().await?;
        let mut conn = env.db.async_conn().await?;

        env.fake_release()
            .await
            .name(&FOO)
            .github_stats_id(
                FakeGithubStats::builder()
                    .repo(REPO)
                    .override_build_priority(5)
                    .create(&mut conn)
                    .await?,
            )
            .create()
            .await?;

        env.fake_release()
            .await
            .name(&BAR)
            .github_stats(REPO2, 0, 0, 0)
            .create()
            .await?;

        assert_eq!(
            get_crate_names_for_repository_build_priorities(&mut conn).await?,
            HashMap::from_iter([(FOO, 5.into())])
        );

        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_repository_build_priority_lifecycle() -> Result<()> {
        let env = test_env().await?;
        let mut conn = env.db.async_conn().await?;

        FakeGithubStats::builder()
            .repo(REPO)
            .create(&mut conn)
            .await?;

        assert_eq!(get_repository_build_priority(&mut conn, REPO).await?, None);

        set_repository_build_priority(&mut conn, REPO, 7.into()).await?;

        assert_eq!(
            get_repository_build_priority(&mut conn, REPO).await?,
            Some(7.into())
        );

        remove_repository_build_priority(&mut conn, REPO).await?;

        assert_eq!(get_repository_build_priority(&mut conn, REPO).await?, None);

        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_repository_build_priority_get_missing() -> Result<()> {
        let env = test_env().await?;
        let mut conn = env.db.async_conn().await?;

        let get_err = get_repository_build_priority(&mut conn, "missing/repo")
            .await
            .unwrap_err();
        assert_eq!(get_err.to_string(), "repository 'missing/repo' not found");

        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_repository_build_priority_set_missing() -> Result<()> {
        let env = test_env().await?;
        let mut conn = env.db.async_conn().await?;

        let set_err = set_repository_build_priority(&mut conn, "missing/repo", 3.into())
            .await
            .unwrap_err();
        assert_eq!(set_err.to_string(), "repository 'missing/repo' not found");

        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_repository_build_priority_remove_missing() -> Result<()> {
        let env = test_env().await?;
        let mut conn = env.db.async_conn().await?;

        let remove_err = remove_repository_build_priority(&mut conn, "missing/repo")
            .await
            .unwrap_err();
        assert_eq!(
            remove_err.to_string(),
            "repository 'missing/repo' not found"
        );

        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_list_repository_build_priorities() -> Result<()> {
        let env = test_env().await?;
        let mut conn = env.db.async_conn().await?;

        FakeGithubStats::builder()
            .repo(REPO)
            .override_build_priority(5)
            .create(&mut conn)
            .await?;

        FakeGithubStats::builder()
            .repo(REPO2)
            .create(&mut conn)
            .await?;

        assert_eq!(
            list_repository_build_priorities(&mut conn).await?,
            HashMap::from_iter([(REPO.into(), 5.into())])
        );

        Ok(())
    }
}
