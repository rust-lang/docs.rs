use anyhow::Result;
use docs_rs_build_queue::AsyncBuildQueue;
use docs_rs_types::{KrateName, Priority, Version};
use futures_util::StreamExt;
use jiff::civil::Date;
use jiff_sqlx::ToSqlx as _;
use tracing::{info, instrument};

/// Queue rebuilds for failed crates due to a faulty version of rustdoc
///
/// It is assumed that the version of rustdoc matches the one of rustc, which is persisted in the DB.
/// The priority of the resulting rebuild requests will be lower than previously failed builds.
/// If a crate is already queued to be rebuilt, it will not be requeued.
/// Start date is inclusive, end date is exclusive.
#[instrument(skip_all)]
pub(crate) async fn queue_rebuilds_faulty_rustdoc(
    conn: &mut sqlx::PgConnection,
    queue: &AsyncBuildQueue,
    start_nightly_date: Date,
    end_nightly_date: Option<Date>,
) -> Result<i32> {
    let end_nightly_date =
        end_nightly_date.unwrap_or_else(|| start_nightly_date.tomorrow().unwrap());
    let mut results = sqlx::query!(
        r#"
        SELECT
            c.name AS "name: KrateName",
            r.version AS "version: Version"
        FROM crates AS c
        JOIN releases AS r
            ON c.id = r.crate_id
        JOIN release_build_status AS rbs
            ON rbs.rid = r.id
        JOIN builds AS b
            ON b.rid = r.id
            AND b.build_finished = rbs.last_build_time
            AND b.rustc_nightly_date >= $1
            AND b.rustc_nightly_date < $2
        "#,
        start_nightly_date.to_sqlx(),
        end_nightly_date.to_sqlx()
    )
    .fetch(&mut *conn);

    let mut results_count = 0;
    while let Some(row) = results.next().await {
        let row = row?;

        if !queue.has_build_queued(&row.name, &row.version).await? {
            results_count += 1;
            info!(
                name=%row.name,
                version=%row.version,
                priority=%Priority::BROKEN_RUSTDOC,
               "queueing rebuild"
            );
            queue
                .add_crate(&row.name, &row.version, Priority::BROKEN_RUSTDOC)
                .await?;
        }
    }

    Ok(results_count)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TestEnvironment;
    use docs_rs_test_fakes::FakeBuild;
    use docs_rs_types::testing::{BAR, FOO, V1, V2};
    use jiff::civil::date;
    use pretty_assertions::assert_eq;

    /// Verifies whether a rebuild is queued for all releases with the latest build performed with a specific nightly version of rustdoc
    #[tokio::test(flavor = "multi_thread")]
    async fn test_rebuild_broken_rustdoc_specific_date_simple() -> Result<()> {
        let env = TestEnvironment::new().await?;

        // Matrix of test builds (crate name, nightly date (y, m, d), version)
        let build_matrix = [
            // Should be skipped since this is not the latest build for this release
            (FOO, (2020, 10, 1), V1),
            // All those should match
            (FOO, (2020, 10, 2), V1),
            (FOO, (2020, 10, 2), V2),
            (BAR, (2020, 10, 2), V1),
            // Should be skipped since the nightly doesn't match
            (BAR, (2020, 10, 3), V2),
        ];
        for (crate_name, (year, month, day), version) in build_matrix {
            env.fake_release()
                .await
                .name(&crate_name)
                .version(version)
                .builds(vec![
                    FakeBuild::finished()
                        .rustc_version_date(year, month, day)
                        .successful(false)
                        .build(),
                ])
                .create()
                .await?;
        }

        let build_queue = env.build_queue()?;
        assert!(build_queue.queued_crates().await?.is_empty());

        let mut conn = env.async_conn().await?;
        queue_rebuilds_faulty_rustdoc(&mut conn, build_queue, date(2020, 10, 2), None).await?;

        let queue = build_queue.queued_crates().await?;
        assert_eq!(queue.len(), 3);
        assert_eq!(queue[0].name, FOO);
        assert_eq!(queue[0].version, V1);
        assert_eq!(queue[0].priority, Priority::BROKEN_RUSTDOC);
        assert_eq!(queue[1].name, FOO);
        assert_eq!(queue[1].version, V2);
        assert_eq!(queue[1].priority, Priority::BROKEN_RUSTDOC);
        assert_eq!(queue[2].name, BAR);
        assert_eq!(queue[2].version, V1);
        assert_eq!(queue[2].priority, Priority::BROKEN_RUSTDOC);

        Ok(())
    }

    /// Verifies whether a rebuild is NOT queued for any crate if the nightly specified doesn't match any latest build of any release
    #[tokio::test(flavor = "multi_thread")]
    async fn test_rebuild_broken_rustdoc_specific_date_skipped() -> Result<()> {
        let env = TestEnvironment::new().await?;

        // Matrix of test builds (crate name, nightly date (y, m, d), version)
        let build_matrix = [
            // Should be skipped since this is not the latest build for this release even if the nightly matches
            (FOO, (2020, 10, 3), V1),
            // Should be skipped since the nightly doesn't match
            (FOO, (2020, 10, 2), V1),
            // Should be skipped since the nightly doesn't match
            (BAR, (2020, 10, 4), V1),
        ];
        for (crate_name, (year, month, day), version) in build_matrix {
            env.fake_release()
                .await
                .name(&crate_name)
                .version(version)
                .builds(vec![
                    FakeBuild::finished()
                        .rustc_version_date(year, month, day)
                        .successful(false)
                        .build(),
                ])
                .create()
                .await?;
        }

        let build_queue = env.build_queue()?;
        assert!(build_queue.queued_crates().await?.is_empty());

        let mut conn = env.async_conn().await?;
        queue_rebuilds_faulty_rustdoc(&mut conn, build_queue, date(2020, 10, 3), None).await?;

        let queue = build_queue.queued_crates().await?;
        assert_eq!(queue.len(), 0);

        Ok(())
    }

    /// Verifies whether a rebuild is queued for all releases with the latest build performed with a nightly version between two dates
    #[tokio::test(flavor = "multi_thread")]
    async fn test_rebuild_broken_rustdoc_date_range() -> Result<()> {
        let env = TestEnvironment::new().await?;

        // Matrix of test builds (crate name, nightly date (y, m, d), version)
        let build_matrix = [
            // Should be skipped since this is not the latest build for this release
            (FOO, (2020, 10, 1), V1),
            // All those should match
            (FOO, (2020, 10, 2), V1),
            (FOO, (2020, 10, 3), V2),
            (BAR, (2020, 10, 4), V1),
            // Should be skipped since the nightly doesn't match (end date is exclusive)
            (BAR, (2020, 10, 5), V2),
        ];
        for (crate_name, (year, month, day), version) in build_matrix {
            env.fake_release()
                .await
                .name(&crate_name)
                .version(version)
                .builds(vec![
                    FakeBuild::finished()
                        .rustc_version_date(year, month, day)
                        .successful(false)
                        .build(),
                ])
                .create()
                .await?;
        }

        let build_queue = env.build_queue()?;
        assert!(build_queue.queued_crates().await?.is_empty());

        let mut conn = env.async_conn().await?;
        queue_rebuilds_faulty_rustdoc(
            &mut conn,
            build_queue,
            date(2020, 10, 2),
            Some(date(2020, 10, 5)),
        )
        .await?;

        let queue = build_queue.queued_crates().await?;
        assert_eq!(queue.len(), 3);
        assert_eq!(queue[0].name, FOO);
        assert_eq!(queue[0].version, V1);
        assert_eq!(queue[0].priority, Priority::BROKEN_RUSTDOC);
        assert_eq!(queue[1].name, FOO);
        assert_eq!(queue[1].version, V2);
        assert_eq!(queue[1].priority, Priority::BROKEN_RUSTDOC);
        assert_eq!(queue[2].name, BAR);
        assert_eq!(queue[2].version, V1);
        assert_eq!(queue[2].priority, Priority::BROKEN_RUSTDOC);

        Ok(())
    }
}
