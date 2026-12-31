use crate::{Config, QueuedCrate, metrics, priority::PrioritiesCache};
use anyhow::{Context as _, Result};
use docs_rs_database::{
    Pool,
    service_config::{Abnormality, ConfigName, get_config, set_config},
};
use docs_rs_opentelemetry::AnyMeterProvider;
use docs_rs_types::{KrateName, NullableTimestamp, Priority, ReleaseId, Version};
use docs_rs_uri::EscapedURI;
use futures_util::TryStreamExt as _;
use std::{collections::HashMap, sync::Arc};

#[derive(Debug)]
pub struct AsyncBuildQueue {
    pub(super) config: Arc<Config>,
    pub(super) db: Pool,
    pub(super) queue_metrics: metrics::BuildQueueMetrics,
    pub(super) priorities_cache: PrioritiesCache,
}

impl AsyncBuildQueue {
    pub fn new(db: Pool, config: Arc<Config>, otel_meter_provider: &AnyMeterProvider) -> Self {
        AsyncBuildQueue {
            priorities_cache: PrioritiesCache::new(db.clone(), config.deprioritize_workspace_size),
            config,
            db,
            queue_metrics: metrics::BuildQueueMetrics::new(otel_meter_provider),
        }
    }

    pub async fn find_priority(&self, name: &KrateName) -> Result<Priority> {
        self.priorities_cache.get(name).await
    }

    /// Reevaluate priorities in build queue.
    ///
    /// Applies eventually updated priority configuration to already queued releases.
    /// Non-default priorities are deliberately left unchanged.
    pub async fn reevaluate_priorities(&self) -> Result<()> {
        let mut conn = self.db.get_async().await?;
        let names = sqlx::query_scalar!(
            r#"
            SELECT DISTINCT name AS "name: KrateName"
            FROM queue
            WHERE priority = $1
            "#,
            Priority::DEFAULT as _
        )
        .fetch_all(&mut *conn)
        .await?;

        let mut changed_names = Vec::new();
        let mut changed_priorities = Vec::new();

        for name in names {
            let priority = self.find_priority(&name).await?;
            if !priority.is_default() {
                changed_names.push(name.to_string());
                changed_priorities.push(priority);
            }
        }

        if changed_names.is_empty() || changed_priorities.is_empty() {
            return Ok(());
        }

        sqlx::query!(
            r#"
            UPDATE queue
            SET priority = updates.priority
            FROM UNNEST($1::text[], $2::int[]) AS updates(name, priority)
            WHERE
                queue.name = updates.name
                AND queue.priority = $3
            "#,
            &changed_names,
            &changed_priorities as _,
            Priority::DEFAULT as _,
        )
        .execute(&mut *conn)
        .await?;

        Ok(())
    }

    /// Enqueue a build.
    /// Duplicate requests preserve the original enqueue time.
    pub async fn add_crate(
        &self,
        name: &KrateName,
        version: &Version,
        priority: Priority,
    ) -> Result<()> {
        let mut conn = self.db.get_async().await?;

        sqlx::query!(
            "INSERT INTO queue (name, version, priority)
             VALUES ($1, $2, $3)
             ON CONFLICT (name, version) DO UPDATE
                SET priority = EXCLUDED.priority,
                    attempt = 0,
                    last_attempt = NULL",
            name as _,
            version as _,
            priority as _,
        )
        .execute(&mut *conn)
        .await?;

        self.queue_metrics.queued_builds.add(1, &[]);

        Ok(())
    }

    /// Count jobs matching the priority and memory limits whose retry cooldown has elapsed.
    pub async fn processable_count(&self) -> Result<usize> {
        let mut conn = self.db.get_async().await?;
        let eligible = sqlx::query_scalar!(
            r#"SELECT COUNT(*) as "count!"
               FROM queue
               WHERE
                   (last_attempt IS NULL OR last_attempt < NOW() - $1::interval)
                   AND priority <= $2
                   AND NOT EXISTS (
                       -- without a limit ($3 is NULL) this never matches
                       SELECT 1
                       FROM sandbox_overrides
                       WHERE
                           crate_name = queue.name
                           AND max_memory_bytes > $3
                   )
            "#,
            self.config.delay_between_build_attempts as _,
            self.config.max_process_priority.unwrap_or(Priority::MAX) as _,
            self.config.build_limits.max_build_memory as _,
        )
        .fetch_one(&mut *conn)
        .await?;
        Ok(usize::try_from(eligible)?)
    }

    pub async fn pending_count(&self) -> Result<usize> {
        Ok(self
            .pending_count_by_priority()
            .await?
            .values()
            .sum::<usize>())
    }

    pub async fn prioritized_count(&self) -> Result<usize> {
        Ok(self
            .pending_count_by_priority()
            .await?
            .iter()
            .filter(|&(&priority, _)| priority.is_default())
            .map(|(_, count)| count)
            .sum::<usize>())
    }

    pub async fn pending_count_by_priority(&self) -> Result<HashMap<Priority, usize>> {
        let mut conn = self.db.get_async().await?;

        Ok(sqlx::query!(
            r#"
            SELECT
                priority as "priority: Priority",
                COUNT(*) as "count!"
            FROM queue
            GROUP BY priority"#,
        )
        .fetch(&mut *conn)
        .map_ok(|row| (row.priority, row.count as usize))
        .try_collect()
        .await?)
    }

    pub async fn queued_crates(&self) -> Result<Vec<QueuedCrate>> {
        let mut conn = self.db.get_async().await?;

        Ok(sqlx::query_as!(
            QueuedCrate,
            r#"SELECT
                id,
                name as "name: KrateName",
                version as "version: Version",
                priority as "priority: Priority",
                attempt,
                enqueued_at as "enqueued_at!: NullableTimestamp",
                (
                    SELECT releases.id
                    FROM releases
                    INNER JOIN crates ON crates.id = releases.crate_id
                    WHERE crates.name = queue.name AND releases.version = queue.version
                ) AS "release_id?: ReleaseId"
             FROM queue
             ORDER BY priority ASC, attempt ASC, id ASC"#,
        )
        .fetch_all(&mut *conn)
        .await?)
    }

    pub async fn has_build_queued(&self, name: &KrateName, version: &Version) -> Result<bool> {
        let mut conn = self.db.get_async().await?;
        Ok(sqlx::query_scalar!(
            "SELECT id
             FROM queue
             WHERE
                name = $1 AND
                version = $2
             ",
            name as _,
            version as _,
        )
        .fetch_optional(&mut *conn)
        .await?
        .is_some())
    }

    pub async fn remove_crate_from_queue(&self, name: &KrateName) -> Result<()> {
        let mut conn = self.db.get_async().await?;
        sqlx::query!(
            "DELETE
             FROM queue
             WHERE name = $1
             ",
            name as _
        )
        .execute(&mut *conn)
        .await?;

        Ok(())
    }

    pub async fn remove_version_from_queue(
        &self,
        name: &KrateName,
        version: &Version,
    ) -> Result<()> {
        let mut conn = self.db.get_async().await?;
        sqlx::query!(
            "DELETE
             FROM queue
             WHERE
                name = $1 AND
                version = $2
             ",
            name as _,
            version as _,
        )
        .execute(&mut *conn)
        .await?;

        Ok(())
    }

    /// Decreases the priority of all releases currently present in the queue not matching the version passed to *at least* new_priority.
    pub async fn deprioritize_other_releases(
        &self,
        name: &KrateName,
        latest_version: &Version,
        new_priority: Priority,
    ) -> Result<()> {
        let mut conn = self.db.get_async().await?;
        sqlx::query!(
            "UPDATE queue
             SET priority = GREATEST(priority, $1)
             WHERE
                name = $2
                AND version != $3
             ",
            new_priority as _,
            name as _,
            latest_version as _,
        )
        .execute(&mut *conn)
        .await?;

        Ok(())
    }

    pub fn build_queue_is_too_long<'a>(
        &self,
        queued_crates: impl Iterator<Item = &'a QueuedCrate>,
    ) -> bool {
        queued_crates
            .filter(|qc| qc.priority < Priority::MANUAL_FROM_CRATES_IO)
            .count()
            > self.config.length_warning_threshold
    }

    /// fetch the current queue alerts
    pub async fn gather_alerts(&self) -> Result<Vec<Abnormality>> {
        let queue_pending_count = self
            .pending_count_by_priority()
            .await
            .context("failed to fetch queue length for alerts")?
            .into_iter()
            .filter_map(|(prio, amount)| (prio < Priority::MANUAL_FROM_CRATES_IO).then_some(amount))
            .sum::<usize>();

        let mut alerts = Vec::with_capacity(1);

        if queue_pending_count > self.config.length_warning_threshold {
            alerts.push(Abnormality {
                url: EscapedURI::from_path("/releases/queue"),
                text: "long build queue".into(),
                explanation: Some(
                    format!(
                        "The build queue currently contains more than {} crates, so it might take a while before new published crates get documented.",
                        self.config.length_warning_threshold,
                    )
                ),
            });
        }

        Ok(alerts)
    }
}

/// Locking functions.
impl AsyncBuildQueue {
    /// Whether registry polling is paused. Missing configuration defaults to unlocked.
    pub async fn is_locked(&self) -> Result<bool> {
        let mut conn = self.db.get_async().await?;

        Ok(get_config::<bool>(&mut conn, ConfigName::QueueLocked)
            .await?
            .unwrap_or(false))
    }

    /// Pause registry polling for new crates.
    pub async fn lock(&self) -> Result<()> {
        let mut conn = self.db.get_async().await?;
        set_config(&mut conn, ConfigName::QueueLocked, true).await
    }

    /// Resume registry polling for new crates.
    pub async fn unlock(&self) -> Result<()> {
        let mut conn = self.db.get_async().await?;
        set_config(&mut conn, ConfigName::QueueLocked, false).await
    }

    /// Whether builders are paused. Missing configuration defaults to unlocked.
    pub async fn builds_locked(&self) -> Result<bool> {
        let mut conn = self.db.get_async().await?;
        Ok(get_config::<bool>(&mut conn, ConfigName::BuildsLocked)
            .await?
            .unwrap_or(false))
    }

    /// Prevent builders from starting new builds. Running builds can finish.
    pub async fn lock_builds(&self) -> Result<()> {
        let mut conn = self.db.get_async().await?;
        set_config(&mut conn, ConfigName::BuildsLocked, true).await
    }

    /// Allow builders to start new builds.
    pub async fn unlock_builds(&self) -> Result<()> {
        let mut conn = self.db.get_async().await?;
        set_config(&mut conn, ConfigName::BuildsLocked, false).await
    }
}

#[cfg(test)]
mod tests {
    use crate::testing::test_env::TestEnv;

    use super::*;
    use docs_rs_config::AppConfig as _;
    use docs_rs_repository_stats::workspaces::{
        rewrite_repository_stats, set_repository_build_priority,
    };
    use docs_rs_test_fakes::FakeGithubStats;
    use docs_rs_types::testing::{BAR, BAZ, FOO, KRATE, V1, V2};
    use pretty_assertions::assert_eq;

    const FAILED_KRATE: KrateName = KrateName::from_static("failed_crate");
    const REPO: &str = "owner1/repo1";

    #[tokio::test(flavor = "multi_thread")]
    async fn queued_crates_reads_null_enqueued_at() -> Result<()> {
        let env = TestEnv::new().await?;
        let queue = env.queue();
        queue.add_crate(&KRATE, &V1, 0.into()).await?;
        sqlx::query("UPDATE queue SET enqueued_at = NULL")
            .execute(&mut *env.db.async_conn().await?)
            .await?;

        assert!(queue.queued_crates().await?[0].enqueued_at.is_none());
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn duplicate_enqueue_preserves_timestamp() -> Result<()> {
        let env = TestEnv::new().await?;
        let queue = env.queue();
        queue.add_crate(&KRATE, &V1, 0.into()).await?;
        let enqueued_at = queue.queued_crates().await?[0].enqueued_at;
        assert!(enqueued_at.is_some());
        queue.add_crate(&KRATE, &V1, 9.into()).await?;
        let rows = queue.queued_crates().await?;
        assert_eq!(rows[0].enqueued_at, enqueued_at);
        assert_eq!(rows[0].priority, 9.into());
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_add_duplicate_doesnt_fail_last_priority_wins() -> Result<()> {
        let env = TestEnv::new().await?;
        let queue = env.queue();

        queue.add_crate(&KRATE, &V1, 0.into()).await?;
        queue.add_crate(&KRATE, &V1, 9.into()).await?;

        let queued_crates = queue.queued_crates().await?;
        assert_eq!(queued_crates.len(), 1);
        assert_eq!(queued_crates[0].priority, 9.into());

        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_add_duplicate_resets_attempts_and_priority() -> Result<()> {
        let env = TestEnv::new().await?;
        let queue = env.queue();

        assert_eq!(queue.pending_count().await?, 0);

        let mut conn = env.db.async_conn().await?;
        sqlx::query!(
            "INSERT INTO queue (name, version, priority, attempt, last_attempt )
             VALUES ($1, $2, 0, 5, NOW())",
            FAILED_KRATE as _,
            V1 as _
        )
        .execute(&mut *conn)
        .await?;

        assert_eq!(queue.pending_count().await?, 1);

        queue.add_crate(&FAILED_KRATE, &V1, 9.into()).await?;

        assert_eq!(queue.pending_count().await?, 1);

        let row = sqlx::query!(
            "SELECT priority, attempt, last_attempt
             FROM queue
             WHERE name = $1 AND version = $2",
            FAILED_KRATE as _,
            V1 as _
        )
        .fetch_one(&mut *conn)
        .await?;

        assert_eq!(row.priority, 9);
        assert_eq!(row.attempt, 0);
        assert!(row.last_attempt.is_none());
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_reevaluate_priorities_deprioritizes_queued_workspace() -> Result<()> {
        let mut config = Config::from_environment()?;
        config.deprioritize_workspace_size = 1;
        let env = TestEnv::new().await?;
        let queue = env.queue_with_config(config);
        let mut conn = env.db.async_conn().await?;

        let repo_id = FakeGithubStats::builder()
            .repo(REPO)
            .create(&mut conn)
            .await?;

        for name in [FOO, BAR] {
            env.fake_release()
                .await
                .name(&name)
                .version(V1)
                .github_stats_id(repo_id)
                .create()
                .await?;
        }

        for name in [FOO, BAR, BAZ] {
            queue.add_crate(&name, &V1, Priority::DEFAULT).await?;
        }

        rewrite_repository_stats(&mut conn).await?;
        queue.priorities_cache.reload().await?;
        queue.reevaluate_priorities().await?;

        assert_eq!(
            queue
                .queued_crates()
                .await?
                .into_iter()
                .map(|queued| (queued.name, queued.priority))
                .collect::<Vec<_>>(),
            vec![
                (BAZ, Priority::DEFAULT),
                (FOO, Priority::DEPRIORITIZED),
                (BAR, Priority::DEPRIORITIZED),
            ]
        );

        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_reevaluate_priorities_applies_repository_override() -> Result<()> {
        let env = TestEnv::new().await?;
        let queue = env.queue();
        let mut conn = env.db.async_conn().await?;

        env.fake_release()
            .await
            .name(&FOO)
            .version(V1)
            .github_stats(REPO, 0, 0, 0)
            .create()
            .await?;

        queue.add_crate(&FOO, &V1, Priority::DEFAULT).await?;
        queue
            .add_crate(&BAR, &V1, Priority::MANUAL_FROM_CRATES_IO)
            .await?;

        set_repository_build_priority(&mut conn, REPO, 10.into()).await?;
        queue.priorities_cache.reload().await?;
        queue.reevaluate_priorities().await?;

        assert_eq!(
            queue
                .queued_crates()
                .await?
                .into_iter()
                .map(|queued| (queued.name, queued.priority))
                .collect::<Vec<_>>(),
            vec![(BAR, Priority::MANUAL_FROM_CRATES_IO), (FOO, 10.into())]
        );

        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_has_build_queued() -> Result<()> {
        let env = TestEnv::new().await?;
        let queue = env.queue();

        queue.add_crate(&KRATE, &V1, 0.into()).await?;

        let mut conn = env.db.async_conn().await?;
        assert!(queue.has_build_queued(&KRATE, &V1).await.unwrap());

        sqlx::query!("DELETE FROM queue")
            .execute(&mut *conn)
            .await
            .unwrap();

        assert!(!queue.has_build_queued(&KRATE, &V1).await.unwrap());

        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_delete_version_from_queue() -> Result<()> {
        let env = TestEnv::new().await?;
        let queue = env.queue();

        assert_eq!(queue.pending_count().await?, 0);

        queue.add_crate(&KRATE, &V1, 0.into()).await?;
        queue.add_crate(&KRATE, &V2, 0.into()).await?;

        assert_eq!(queue.pending_count().await?, 2);
        queue.remove_version_from_queue(&KRATE, &V1).await?;

        assert_eq!(queue.pending_count().await?, 1);

        // only v2 remains
        if let [k] = queue.queued_crates().await?.as_slice() {
            assert_eq!(k.name, KRATE);
            assert_eq!(k.version, V2);
        } else {
            panic!("expected only one queued crate");
        }

        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_delete_crate_from_queue() -> Result<()> {
        let env = TestEnv::new().await?;
        let queue = env.queue();

        assert_eq!(queue.pending_count().await?, 0);

        queue.add_crate(&KRATE, &V1, 0.into()).await?;
        queue.add_crate(&KRATE, &V2, 0.into()).await?;

        assert_eq!(queue.pending_count().await?, 2);
        queue.remove_crate_from_queue(&KRATE).await?;

        assert_eq!(queue.pending_count().await?, 0);

        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_length_warning_threshold_boundary() -> Result<()> {
        let mut config = Config::from_environment()?;
        config.length_warning_threshold = 1;
        let env = TestEnv::new().await?;
        let queue = env.queue_with_config(config);

        queue.add_crate(&FOO, &V1, 0.into()).await?;

        assert!(!queue.build_queue_is_too_long(queue.queued_crates().await?.iter()));
        assert!(queue.gather_alerts().await?.is_empty());

        queue.add_crate(&BAR, &V1, 0.into()).await?;

        assert!(queue.build_queue_is_too_long(queue.queued_crates().await?.iter()));
        assert_eq!(
            queue.gather_alerts().await?,
            vec![Abnormality {
                url: EscapedURI::from_path("/releases/queue"),
                text: "long build queue".into(),
                explanation: Some("The build queue currently contains more than 1 crates, so it might take a while before new published crates get documented.".into()),
            }]
        );

        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_public_alert_ignores_manual_crates() -> Result<()> {
        let mut config = Config::from_environment()?;
        config.length_warning_threshold = 0;
        let env = TestEnv::new().await?;
        let queue = env.queue_with_config(config);

        queue
            .add_crate(&FOO, &V1, Priority::MANUAL_FROM_CRATES_IO)
            .await?;

        assert!(!queue.build_queue_is_too_long(queue.queued_crates().await?.iter()));
        assert!(queue.gather_alerts().await?.is_empty());

        Ok(())
    }
}
