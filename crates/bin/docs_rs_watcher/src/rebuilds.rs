use crate::Config;
use anyhow::Result;
use docs_rs_build_queue::AsyncBuildQueue;
use docs_rs_types::{KrateName, Priority, Version};
use tracing::{info, instrument};

/// Queue continuous rebuilds for
/// * the latest release of each crate, and
/// * all other releases.
///
/// The queue holds up to `max_queued_latest_rebuilds + max_queued_old_rebuilds`
/// rebuilds. Free slots are split between the two in proportion to their limits.
///
/// Only releases that previously built documentation and aren't queued already are
/// considered, longest-unbuilt first.
///
/// The queries are shaped so Postgres walks `release_build_status_last_build_time_idx`
/// backwards and stops at the limit; `ASC` (= `NULLS LAST`) is needed for that.
#[instrument(skip_all)]
pub async fn queue_rebuilds(
    conn: &mut sqlx::PgConnection,
    config: &Config,
    queue: &AsyncBuildQueue,
) -> Result<()> {
    let queued: i64 = queue
        .pending_count_by_priority()
        .await?
        .iter()
        .filter_map(|(priority, count)| {
            (*priority >= Priority::CONTINUOUS).then_some(*count as i64)
        })
        .sum();

    let (latest_to_queue, old_to_queue) = rebuild_slots(
        config.max_queued_latest_rebuilds.unwrap_or(0).into(),
        config.max_queued_old_rebuilds.unwrap_or(0).into(),
        queued,
    );
    if latest_to_queue == 0 && old_to_queue == 0 {
        info!("not queueing rebuilds; queue limit reached");
        return Ok(());
    }

    if latest_to_queue > 0 {
        let releases = sqlx::query!(
            r#"SELECT
                   c.name as "name: KrateName",
                   r.version as "version: Version"
               FROM release_build_status AS rbs
               INNER JOIN releases AS r ON r.id = rbs.rid
               INNER JOIN crates AS c ON c.latest_version_id = r.id
               WHERE
                   r.rustdoc_status = TRUE
                   AND NOT EXISTS (
                       SELECT 1 FROM queue AS q
                       WHERE q.name = c.name AND q.version = r.version
                   )
               ORDER BY rbs.last_build_time ASC
               LIMIT $1"#,
            latest_to_queue,
        )
        .fetch_all(&mut *conn)
        .await?;

        queue_rebuilds_for(queue, releases.into_iter().map(|r| (r.name, r.version))).await?;
    }

    if old_to_queue > 0 {
        let releases = sqlx::query!(
            r#"SELECT
                   c.name as "name: KrateName",
                   r.version as "version: Version"
               FROM release_build_status AS rbs
               INNER JOIN releases AS r ON r.id = rbs.rid
               INNER JOIN crates AS c ON c.id = r.crate_id
               WHERE
                   r.rustdoc_status = TRUE AND
                   r.id IS DISTINCT FROM c.latest_version_id
                   AND NOT EXISTS (
                       SELECT 1 FROM queue AS q
                       WHERE q.name = c.name AND q.version = r.version
                   )
               ORDER BY rbs.last_build_time ASC
               LIMIT $1"#,
            old_to_queue,
        )
        .fetch_all(&mut *conn)
        .await?;

        queue_rebuilds_for(queue, releases.into_iter().map(|r| (r.name, r.version))).await?;
    }

    Ok(())
}

/// Split the free rebuild slots into `(latest, old)`, in proportion to their limits.
///
/// latest & old rebuilds share a priority, so we can't count them separately in the queue.
fn rebuild_slots(max_latest: i64, max_old: i64, queued: i64) -> (i64, i64) {
    let max_total = max_latest + max_old;
    let free = max_total - queued;
    if free <= 0 {
        return (0, 0);
    }

    let mut old = (free * max_old + max_total / 2) / max_total;
    // otherwise rounding starves the smaller side when only a few slots are free each run.
    if free >= 2 && max_old > 0 && max_latest > 0 {
        old = old.clamp(1, free - 1);
    }
    (free - old, old)
}

async fn queue_rebuilds_for(
    queue: &AsyncBuildQueue,
    releases: impl IntoIterator<Item = (KrateName, Version)>,
) -> Result<()> {
    for (name, version) in releases {
        info!("queueing rebuild for {} {}...", &name, &version);
        queue
            .add_crate(&name, &version, Priority::CONTINUOUS)
            .await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TestEnvironment;
    use docs_rs_config::AppConfig as _;
    use docs_rs_database::release_build_status::ReleaseBuildStatus;
    use docs_rs_types::{
        ReleaseId,
        testing::{BAR, BAZ, FOO, V0_1, V1, V2},
        timestamp,
    };
    use pretty_assertions::assert_eq;
    use test_case::test_case;

    async fn env_with_rebuild_limits(
        latest: Option<u16>,
        old: Option<u16>,
    ) -> Result<TestEnvironment> {
        let mut config = Config::test_config()?;
        config.max_queued_latest_rebuilds = latest;
        config.max_queued_old_rebuilds = old;
        TestEnvironment::builder().config(config).build().await
    }

    async fn create_releases(
        env: &TestEnvironment,
        name: &KrateName,
        versions: &[Version],
    ) -> Result<Vec<ReleaseId>> {
        let mut ids = Vec::new();
        for version in versions {
            ids.push(
                env.fake_release()
                    .await
                    .name(name)
                    .version(version.clone())
                    .create()
                    .await?,
            );
        }
        Ok(ids)
    }

    async fn queued_releases(env: &TestEnvironment) -> Result<Vec<(KrateName, Version)>> {
        let mut queued: Vec<_> = env
            .build_queue()?
            .queued_crates()
            .await?
            .into_iter()
            .map(|c| (c.name, c.version))
            .collect();
        queued.sort_unstable();
        Ok(queued)
    }

    async fn run_queue_rebuilds(env: &TestEnvironment) -> Result<()> {
        let mut conn = env.async_conn().await?;
        queue_rebuilds(&mut conn, env.config(), env.build_queue()?).await
    }

    #[test_case(0, 0, 0, (0, 0); "nothing configured")]
    #[test_case(10, 0, 0, (10, 0); "only latest")]
    #[test_case(0, 10, 0, (0, 10); "only old")]
    #[test_case(10, 10, 20, (0, 0); "full")]
    #[test_case(10, 10, 25, (0, 0); "over full")]
    #[test_case(1, 3, 0, (1, 3); "empty queue, split by limits")]
    #[test_case(2, 2, 2, (1, 1); "partially full queue")]
    #[test_case(10, 1, 8, (2, 1); "old would round to 0")]
    #[test_case(1, 10, 8, (1, 2); "latest would round to 0")]
    #[test_case(10, 10, 19, (0, 1); "single free slot is rounded")]
    fn test_rebuild_slots(max_latest: i64, max_old: i64, queued: i64, expected: (i64, i64)) {
        assert_eq!(rebuild_slots(max_latest, max_old, queued), expected);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_rebuilds_use_continuous_priority() -> Result<()> {
        let env = env_with_rebuild_limits(Some(100), None).await?;
        create_releases(&env, &FOO, &[V1]).await?;

        run_queue_rebuilds(&env).await?;

        assert_eq!(queued_releases(&env).await?, vec![(FOO, V1)]);
        assert_eq!(
            env.build_queue()?.queued_crates().await?[0].priority,
            Priority::CONTINUOUS
        );

        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_dont_rebuild_when_full() -> Result<()> {
        let env = env_with_rebuild_limits(Some(1), None).await?;

        let build_queue = env.build_queue()?;
        build_queue
            .add_crate(&FOO, &V1, Priority::CONTINUOUS)
            .await?;
        build_queue
            .add_crate(&BAR, &V1, Priority::CONTINUOUS)
            .await?;

        create_releases(&env, &BAZ, &[V1]).await?;

        run_queue_rebuilds(&env).await?;

        assert_eq!(queued_releases(&env).await?, vec![(BAR, V1), (FOO, V1)]);

        Ok(())
    }

    #[test_case(Some(10), Some(10), vec![(FOO, V1), (FOO, V2)]; "latest and old")]
    #[test_case(Some(10), None, vec![(FOO, V2)]; "only latest")]
    #[test_case(None, Some(10), vec![(FOO, V1)]; "only old")]
    #[tokio::test(flavor = "multi_thread")]
    async fn test_rebuild_limits(
        latest: Option<u16>,
        old: Option<u16>,
        expected: Vec<(KrateName, Version)>,
    ) -> Result<()> {
        let env = env_with_rebuild_limits(latest, old).await?;
        create_releases(&env, &FOO, &[V1, V2]).await?;

        run_queue_rebuilds(&env).await?;

        assert_eq!(queued_releases(&env).await?, expected);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_old_rebuilds_oldest_build_first() -> Result<()> {
        let env = env_with_rebuild_limits(None, Some(1)).await?;
        let ids = create_releases(&env, &FOO, &[V0_1, V1, V2]).await?;

        let older = timestamp(2020, 1, 1, 0, 0, 0);
        let newer = timestamp(2020, 1, 2, 0, 0, 0);
        let mut conn = env.async_conn().await?;
        for (release_id, time) in [(ids[0], newer), (ids[1], older)] {
            ReleaseBuildStatus::get(&mut conn, release_id)
                .await?
                .unwrap()
                .with_last_build_time(time)
                .save(&mut conn)
                .await?;
        }

        run_queue_rebuilds(&env).await?;

        assert_eq!(queued_releases(&env).await?, vec![(FOO, V1)]);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_skip_old_releases_without_docs() -> Result<()> {
        let env = env_with_rebuild_limits(None, Some(10)).await?;
        env.fake_release()
            .await
            .name(&FOO)
            .version(V0_1)
            .binary(true)
            .create()
            .await?;
        create_releases(&env, &FOO, &[V1, V2]).await?;

        run_queue_rebuilds(&env).await?;

        assert_eq!(queued_releases(&env).await?, vec![(FOO, V1)]);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_fully_yanked_crate_is_rebuilt_as_old_release() -> Result<()> {
        let env = env_with_rebuild_limits(None, Some(10)).await?;
        env.fake_release()
            .await
            .name(&FOO)
            .version(V1)
            .yanked(true)
            .create()
            .await?;

        run_queue_rebuilds(&env).await?;

        assert_eq!(queued_releases(&env).await?, vec![(FOO, V1)]);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_already_queued_releases_dont_use_up_the_limit() -> Result<()> {
        let env = env_with_rebuild_limits(Some(1), None).await?;
        let foo = create_releases(&env, &FOO, &[V1]).await?[0];
        let bar = create_releases(&env, &BAR, &[V1]).await?[0];

        let older = timestamp(2020, 1, 1, 0, 0, 0);
        let newer = timestamp(2020, 1, 2, 0, 0, 0);
        let mut conn = env.async_conn().await?;
        for (release_id, time) in [(foo, older), (bar, newer)] {
            ReleaseBuildStatus::get(&mut conn, release_id)
                .await?
                .unwrap()
                .with_last_build_time(time)
                .save(&mut conn)
                .await?;
        }

        // oldest build, but already queued for another reason
        env.build_queue()?
            .add_crate(&FOO, &V1, Priority::DEFAULT)
            .await?;

        run_queue_rebuilds(&env).await?;

        let queued: Vec<_> = env
            .build_queue()?
            .queued_crates()
            .await?
            .into_iter()
            .map(|c| (c.name, c.priority))
            .collect();
        assert_eq!(queued.len(), 2);
        assert!(queued.contains(&(FOO, Priority::DEFAULT)));
        assert!(queued.contains(&(BAR, Priority::CONTINUOUS)));
        Ok(())
    }
}
