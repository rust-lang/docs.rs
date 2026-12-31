use crate::{AsyncBuildQueue, QueuedCrate, types::BuildPackageSummary};
use anyhow::Result;
use docs_rs_types::{Duration, KrateName, NullableTimestamp, Priority, ReleaseId, Version};
use docs_rs_utils::Handle;
use jiff::Timestamp;
use sqlx::Connection as _;
#[cfg(test)]
use std::collections::HashMap;
use std::sync::Arc;
use tokio::runtime;
use tracing::error;

#[derive(Debug)]
pub struct BuildQueue {
    pub(crate) runtime: Handle,
    pub(crate) inner: Arc<AsyncBuildQueue>,
}

/// sync versions of async methods
impl BuildQueue {
    pub fn add_crate(&self, name: &KrateName, version: &Version, priority: Priority) -> Result<()> {
        self.runtime
            .block_on(self.inner.add_crate(name, version, priority))
    }

    pub fn is_locked(&self) -> Result<bool> {
        self.runtime.block_on(self.inner.is_locked())
    }
    pub fn lock(&self) -> Result<()> {
        self.runtime.block_on(self.inner.lock())
    }
    pub fn unlock(&self) -> Result<()> {
        self.runtime.block_on(self.inner.unlock())
    }

    /// Count jobs matching the priority and memory limits whose retry cooldown has elapsed.
    pub fn processable_count(&self) -> Result<usize> {
        self.runtime.block_on(self.inner.processable_count())
    }

    pub fn builds_locked(&self) -> Result<bool> {
        self.runtime.block_on(self.inner.builds_locked())
    }
    pub fn lock_builds(&self) -> Result<()> {
        self.runtime.block_on(self.inner.lock_builds())
    }
    pub fn unlock_builds(&self) -> Result<()> {
        self.runtime.block_on(self.inner.unlock_builds())
    }

    #[cfg(test)]
    pub(crate) fn pending_count(&self) -> Result<usize> {
        self.runtime.block_on(self.inner.pending_count())
    }
    #[cfg(test)]
    pub(crate) fn prioritized_count(&self) -> Result<usize> {
        self.runtime.block_on(self.inner.prioritized_count())
    }
    #[cfg(test)]
    pub(crate) fn pending_count_by_priority(&self) -> Result<HashMap<Priority, usize>> {
        self.runtime
            .block_on(self.inner.pending_count_by_priority())
    }
    #[cfg(test)]
    pub(crate) fn queued_crates(&self) -> Result<Vec<QueuedCrate>> {
        self.runtime.block_on(self.inner.queued_crates())
    }
}

impl BuildQueue {
    pub fn new(runtime: runtime::Handle, inner: Arc<AsyncBuildQueue>) -> Self {
        Self {
            runtime: runtime.into(),
            inner,
        }
    }

    pub fn process_next_crate(
        &self,
        f: impl FnOnce(&QueuedCrate) -> Result<BuildPackageSummary>,
    ) -> Result<Option<i32>> {
        let max_priority = self
            .inner
            .config
            .max_process_priority
            .unwrap_or(Priority::MAX);
        let mut conn = self.runtime.block_on(self.inner.db.get_async())?;
        let mut transaction = self.runtime.block_on(conn.begin())?;

        // fetch the next available crate from the queue table.
        // We are using `SELECT FOR UPDATE` inside a transaction so
        // the QueuedCrate is locked until we are finished with it.
        // `SKIP LOCKED` here will enable another build-server to just
        // skip over taken (=locked) rows and start building the first
        // available one.
        let to_process = match self.runtime.block_on(
            sqlx::query_as!(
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
                 ORDER BY priority ASC, attempt ASC, id ASC
                 LIMIT 1
                 FOR UPDATE SKIP LOCKED"#,
                self.inner.config.delay_between_build_attempts as _,
                max_priority as _,
                self.inner.config.build_limits.max_build_memory as _,
            )
            .fetch_optional(&mut *transaction),
        )? {
            Some(krate) => krate,
            None => return Ok(None),
        };

        if to_process.attempt == 0
            && let Some(enqueued_at) = to_process.enqueued_at
            && let Ok(elapsed) = Duration::try_from(Timestamp::now().duration_since(enqueued_at))
        {
            self.inner
                .queue_metrics
                .record_queue_time(elapsed, to_process.priority);
        }

        let res = f(&to_process);

        let delete_from_queue = |conn: &mut sqlx::PgConnection| -> Result<()> {
            self.runtime.block_on(
                sqlx::query!("DELETE FROM queue WHERE id = $1;", to_process.id).execute(conn),
            )?;
            Ok(())
        };

        let increase_attempt_or_delete_from_queue =
            |conn: &mut sqlx::PgConnection| -> Result<Option<i32>> {
                let potential_next_attempt = self.runtime.block_on(
                    sqlx::query_scalar!(
                        "UPDATE queue
                         SET
                            attempt = attempt + 1,
                            last_attempt = NOW()
                         WHERE id = $1
                         RETURNING attempt;",
                        to_process.id,
                    )
                    .fetch_one(&mut *conn),
                )?;

                if potential_next_attempt >= self.inner.config.build_attempts.into() {
                    self.inner.queue_metrics.failed_crates_count.add(1, &[]);
                    // exceeded max attempts, remove from queue
                    delete_from_queue(&mut *conn)?;
                    Ok(None)
                } else {
                    // keep in queue for re-attempt
                    Ok(Some(potential_next_attempt))
                }
            };

        let next_attempt: Option<i32>;

        match res {
            Ok(BuildPackageSummary {
                should_reattempt: false,
                successful: _,
            }) => {
                delete_from_queue(&mut transaction)?;
                next_attempt = None;
            }
            Ok(BuildPackageSummary {
                should_reattempt: true,
                successful: _,
            }) => {
                next_attempt = increase_attempt_or_delete_from_queue(&mut transaction)?;
            }
            Err(e) => {
                next_attempt = increase_attempt_or_delete_from_queue(&mut transaction)?;

                error!(
                    ?e,
                    name = %to_process.name,
                    version = %to_process.version,
                    "Failed to build package"
                );
            }
        }

        self.runtime.block_on(transaction.commit())?;
        Ok(next_attempt)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Config, testing::test_env::BlockingTestEnv};
    use docs_rs_build_limits::Overrides;
    use docs_rs_types::{
        ByteSize,
        testing::{BAR, BAZ, FOO, KRATE, V1, V2},
    };
    use jiff::{SignedDuration, Timestamp};
    use jiff_sqlx::ToSqlx as _;
    use pretty_assertions::assert_eq;
    use std::time::Duration;

    #[test_case::test_case(None, &[FOO, BAR, BAZ, KRATE]; "unrestricted")]
    #[test_case::test_case(Some(ByteSize::gib(6)), &[BAR, BAZ, KRATE]; "skips bigger override")]
    fn max_build_memory(limit: Option<ByteSize>, expected: &[KrateName]) -> Result<()> {
        let env = BlockingTestEnv::new()?;
        let queue = env.queue_with_config(Config {
            build_limits: docs_rs_build_limits::Config {
                max_build_memory: limit,
                ..Default::default()
            },
            ..Default::default()
        });
        for name in [FOO, BAR, BAZ, KRATE] {
            queue.add_crate(&name, &V1, 0.into())?;
        }
        // KRATE has no override at all, BAZ has one without a memory limit.
        env.block_on_async_with_conn(async |conn| {
            for (name, memory) in [
                (FOO, Some(ByteSize::gib(7))),
                (BAR, Some(ByteSize::gib(6))),
                (BAZ, None),
            ] {
                Overrides::save(
                    &mut *conn,
                    &name,
                    Overrides {
                        memory,
                        ..Default::default()
                    },
                )
                .await?;
            }
            Ok(())
        })?;

        assert_eq!(queue.processable_count()?, expected.len());
        let mut built = Vec::new();
        for _ in 0..4 {
            queue.process_next_crate(|krate| {
                built.push(krate.name.clone());
                Ok(BuildPackageSummary::default())
            })?;
        }
        assert_eq!(built, expected);

        // skipped crates stay queued, without using up attempts
        let skipped = queue.queued_crates()?;
        assert_eq!(skipped.len(), 4 - expected.len());
        assert!(skipped.iter().all(|krate| krate.attempt == 0));
        Ok(())
    }

    #[test]
    fn processable_count_excludes_deferred_retries() -> Result<()> {
        let env = BlockingTestEnv::new()?;
        let queue = env.queue();
        queue.add_crate(&FOO, &V1, 0.into())?;
        queue.process_next_crate(|_| anyhow::bail!("retry later"))?;
        queue.add_crate(&BAR, &V1, 0.into())?;

        assert_eq!(queue.pending_count()?, 2);
        assert_eq!(queue.processable_count()?, 1);
        queue.process_next_crate(|krate| {
            assert_eq!(krate.name, BAR);
            Ok(BuildPackageSummary::default())
        })?;
        assert_eq!(queue.processable_count()?, 0);
        Ok(())
    }

    #[test]
    fn queue_time_is_recorded_before_build_and_excludes_retries() -> Result<()> {
        let env = BlockingTestEnv::new()?;
        let queue = env.queue_with_config(Config {
            delay_between_build_attempts: Duration::ZERO.into(),
            ..Default::default()
        });
        queue.add_crate(&KRATE, &V1, 5.into())?;
        env.block_on_async_with_conn(async |conn| {
            sqlx::query("UPDATE queue SET enqueued_at = clock_timestamp() - INTERVAL '10 minutes'")
                .execute(conn)
                .await?;
            Ok(())
        })?;
        queue.process_next_crate(|_| {
            let metrics = env.collected_metrics();
            let metric = metrics.get_metric("build_queue", "docsrs.build_queue.queue_time")?;
            let point = metric.get_f64_histogram();
            assert_eq!(point.count(), 1);
            assert!(point.sum() >= 600. && point.sum() < 660.);
            assert!(
                point
                    .attributes()
                    .any(|kv| kv == &opentelemetry::KeyValue::new("priority", "5"))
            );
            anyhow::bail!("retry this build");
        })?;
        queue.process_next_crate(|_| Ok(BuildPackageSummary::default()))?;
        let metrics = env.collected_metrics();
        let metric = metrics.get_metric("build_queue", "docsrs.build_queue.queue_time")?;
        assert_eq!(metric.get_f64_histogram().count(), 1);
        Ok(())
    }

    #[test]
    fn test_wait_between_build_attempts() -> Result<()> {
        let env = BlockingTestEnv::new()?;
        let queue = env.queue_with_config(Config {
            build_attempts: 99,
            delay_between_build_attempts: Duration::from_secs(1).into(),
            ..Default::default()
        });

        queue.add_crate(&KRATE, &V1, 0.into())?;

        // first let it fail
        queue.process_next_crate(|krate| {
            assert_eq!(krate.name, KRATE);
            anyhow::bail!("simulate a failure");
        })?;

        queue.process_next_crate(|_| {
            // this can't happen since we didn't wait between attempts
            unreachable!();
        })?;

        env.block_on_async_with_conn(async |conn| {
            // fake the build-attempt timestamp so it's older
            sqlx::query!(
                "UPDATE queue SET last_attempt = $1",
                (Timestamp::now() - SignedDuration::from_secs(60)).to_sqlx()
            )
            .execute(&mut *conn)
            .await?;

            Ok(())
        })?;

        let mut handled = false;
        // now we can process it again
        queue.process_next_crate(|krate| {
            assert_eq!(krate.name, KRATE);
            handled = true;
            Ok(BuildPackageSummary::default())
        })?;

        assert!(handled);

        Ok(())
    }

    #[test]
    fn test_add_and_process_crates() -> Result<()> {
        const MAX_ATTEMPTS: u16 = 3;
        let env = BlockingTestEnv::new()?;
        let queue = env.queue_with_config(Config {
            build_attempts: MAX_ATTEMPTS,
            delay_between_build_attempts: Duration::ZERO.into(),
            ..Default::default()
        });

        const LOW_PRIORITY: KrateName = KrateName::from_static("low-priority");
        const HIGH_PRIORITY_FOO: KrateName = KrateName::from_static("high-priority-foo");
        const MEDIUM_PRIORITY: KrateName = KrateName::from_static("medium-priority");
        const HIGH_PRIORITY_BAR: KrateName = KrateName::from_static("high-priority-bar");
        const STANDARD_PRIORITY: KrateName = KrateName::from_static("standard-priority");
        const HIGH_PRIORITY_BAZ: KrateName = KrateName::from_static("high-priority-baz");

        let test_crates = [
            (LOW_PRIORITY, 1000),
            (HIGH_PRIORITY_FOO, 0),
            (MEDIUM_PRIORITY, 10),
            (HIGH_PRIORITY_BAR, 0),
            (STANDARD_PRIORITY, 15),
            (HIGH_PRIORITY_BAZ, 0),
        ];
        for krate in &test_crates {
            queue.add_crate(&krate.0, &V1, krate.1.into())?;
        }

        let assert_next = |name| -> Result<()> {
            queue.process_next_crate(|krate| {
                assert_eq!(name, krate.name);
                Ok(BuildPackageSummary::default())
            })?;
            Ok(())
        };
        let assert_next_and_fail = |name| -> Result<()> {
            queue.process_next_crate(|krate| {
                assert_eq!(name, krate.name);
                anyhow::bail!("simulate a failure");
            })?;
            Ok(())
        };

        // The first processed item is the one with the highest priority added first.
        assert_next(HIGH_PRIORITY_FOO)?;

        // Simulate a failure in high-priority-bar.
        assert_next_and_fail(HIGH_PRIORITY_BAR)?;

        // Continue with the next high priority crate.
        assert_next(HIGH_PRIORITY_BAZ)?;

        // After all the crates with the max priority are processed, before starting to process
        // crates with a lower priority the failed crates with the max priority will be tried
        // again.
        assert_next(HIGH_PRIORITY_BAR)?;

        // Continue processing according to the priority.
        assert_next(MEDIUM_PRIORITY)?;
        assert_next(STANDARD_PRIORITY)?;

        // Simulate the crate failing many times.
        for _ in 0..MAX_ATTEMPTS {
            assert_next_and_fail(LOW_PRIORITY)?;
        }

        // Since low-priority failed many times it will be removed from the queue. Because of
        // that the queue should now be empty.
        let mut called = false;
        queue.process_next_crate(|_| {
            called = true;
            Ok(BuildPackageSummary::default())
        })?;
        assert!(!called, "there were still items in the queue");

        assert_eq!(env.queued_builds()?, test_crates.len() as u64);

        Ok(())
    }

    #[test]
    fn test_pending_count() -> Result<()> {
        let env = BlockingTestEnv::new()?;
        let queue = env.queue();
        assert_eq!(queue.pending_count()?, 0);
        queue.add_crate(&FOO, &V1, 0.into())?;
        assert_eq!(queue.pending_count()?, 1);
        queue.add_crate(&BAR, &V1, 0.into())?;
        assert_eq!(queue.pending_count()?, 2);

        queue.process_next_crate(|krate| {
            assert_eq!(FOO, krate.name);
            Ok(BuildPackageSummary::default())
        })?;
        assert_eq!(queue.pending_count()?, 1);

        Ok(())
    }

    #[test]
    fn test_prioritized_count() -> Result<()> {
        let env = BlockingTestEnv::new()?;
        let queue = env.queue();

        assert_eq!(queue.prioritized_count()?, 0);
        queue.add_crate(&FOO, &V1, 0.into())?;
        assert_eq!(queue.prioritized_count()?, 1);
        queue.add_crate(&BAR, &V1, 0.into())?;
        assert_eq!(queue.prioritized_count()?, 2);
        queue.add_crate(&BAZ, &V1, 100.into())?;
        assert_eq!(queue.prioritized_count()?, 2);

        queue.process_next_crate(|krate| {
            assert_eq!(FOO, krate.name);
            Ok(BuildPackageSummary::default())
        })?;
        assert_eq!(queue.prioritized_count()?, 1);

        Ok(())
    }

    #[test]
    fn test_count_by_priority() -> Result<()> {
        let env = BlockingTestEnv::new()?;
        let queue = env.queue();

        assert!(queue.pending_count_by_priority()?.is_empty());

        queue.add_crate(&FOO, &V1, 1.into())?;
        queue.add_crate(&BAR, &V2, 2.into())?;
        queue.add_crate(&BAZ, &V2, 2.into())?;

        assert_eq!(
            queue.pending_count_by_priority()?,
            HashMap::from_iter([(1.into(), 1), (2.into(), 2)])
        );

        while queue.pending_count()? > 0 {
            queue.process_next_crate(|_| Ok(BuildPackageSummary::default()))?;
        }
        assert!(queue.pending_count_by_priority()?.is_empty());

        Ok(())
    }

    #[test]
    fn test_failed_count_for_reattempts() -> Result<()> {
        const MAX_ATTEMPTS: u16 = 3;

        let env = BlockingTestEnv::new()?;
        let queue = env.queue_with_config(Config {
            build_attempts: MAX_ATTEMPTS,
            delay_between_build_attempts: Duration::ZERO.into(),
            ..Default::default()
        });

        assert_eq!(env.failed_count(), 0);
        queue.add_crate(&FOO, &V1, 0.into())?;
        assert_eq!(env.failed_count(), 0);
        queue.add_crate(&BAR, &V1, 10.into())?;

        for _ in 0..MAX_ATTEMPTS {
            assert_eq!(env.failed_count(), 0);
            queue.process_next_crate(|krate| {
                assert_eq!(FOO, krate.name);
                Ok(BuildPackageSummary {
                    should_reattempt: true,
                    ..Default::default()
                })
            })?;
        }
        assert_eq!(env.failed_count(), 1);

        queue.process_next_crate(|krate| {
            assert_eq!(BAR, krate.name);
            Ok(BuildPackageSummary::default())
        })?;
        assert_eq!(env.failed_count(), 1);

        Ok(())
    }

    #[test]
    fn test_failed_count_after_error() -> Result<()> {
        const MAX_ATTEMPTS: u16 = 3;

        let env = BlockingTestEnv::new()?;
        let queue = env.queue_with_config(Config {
            build_attempts: MAX_ATTEMPTS,
            delay_between_build_attempts: Duration::ZERO.into(),
            ..Default::default()
        });

        assert_eq!(env.failed_count(), 0);
        queue.add_crate(&FOO, &V1, 0.into())?;
        assert_eq!(env.failed_count(), 0);
        queue.add_crate(&BAR, &V1, 10.into())?;

        for _ in 0..MAX_ATTEMPTS {
            assert_eq!(env.failed_count(), 0);
            queue.process_next_crate(|krate| {
                assert_eq!(FOO, krate.name);
                anyhow::bail!("this failed");
            })?;
        }
        assert_eq!(env.failed_count(), 1);

        queue.process_next_crate(|krate| {
            assert_eq!(BAR, krate.name);
            Ok(BuildPackageSummary::default())
        })?;
        assert_eq!(env.failed_count(), 1);

        Ok(())
    }

    #[test]
    fn test_queued_crates() -> Result<()> {
        let env = BlockingTestEnv::new()?;
        let queue = env.queue();

        let test_crates = [(BAR, 10), (FOO, 0), (BAZ, 20)];
        for krate in &test_crates {
            queue.add_crate(&krate.0, &V1, krate.1.into())?;
        }

        assert_eq!(
            vec![
                (FOO, V1, 0.into()),
                (BAR, V1, 10.into()),
                (BAZ, V1, 20.into()),
            ],
            queue
                .queued_crates()?
                .into_iter()
                .map(|c| (c.name.clone(), c.version, c.priority))
                .collect::<Vec<_>>()
        );

        Ok(())
    }

    #[test]
    fn test_queue_and_build_locks_are_independent() -> Result<()> {
        let env = BlockingTestEnv::new()?;
        let queue = env.queue();

        // unlocked without config
        assert!(!queue.is_locked()?);
        assert!(!queue.builds_locked()?);

        queue.lock()?;
        assert!(queue.is_locked()?);
        assert!(!queue.builds_locked()?);

        queue.lock_builds()?;
        assert!(queue.is_locked()?);
        assert!(queue.builds_locked()?);

        queue.unlock()?;
        assert!(!queue.is_locked()?);
        assert!(queue.builds_locked()?);

        queue.lock()?;
        queue.unlock_builds()?;
        assert!(queue.is_locked()?);
        assert!(!queue.builds_locked()?);

        queue.unlock()?;
        assert!(!queue.is_locked()?);
        assert!(!queue.builds_locked()?);

        Ok(())
    }

    #[test]
    fn test_add_long_name() -> Result<()> {
        let env = BlockingTestEnv::new()?;
        let queue = env.queue();

        let name: KrateName = "krate".repeat(100)[..64].parse().unwrap();

        queue.add_crate(&name, &V1, 0.into())?;

        queue.process_next_crate(|krate| {
            assert_eq!(name, krate.name);
            Ok(BuildPackageSummary::default())
        })?;

        Ok(())
    }

    #[test]
    fn test_add_long_version() -> Result<()> {
        let env = BlockingTestEnv::new()?;
        let queue = env.queue();

        let long_version = Version::parse(&format!(
            "1.2.3-{}+{}",
            "prerelease".repeat(100),
            "build".repeat(100)
        ))?;

        queue.add_crate(&KRATE, &long_version, 0.into())?;

        queue.process_next_crate(|krate| {
            assert_eq!(long_version, krate.version);
            Ok(BuildPackageSummary::default())
        })?;

        Ok(())
    }
}
