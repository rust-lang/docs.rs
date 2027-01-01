use crate::crate_details::update_latest_version_id;
use anyhow::{Context as _, Result};
use docs_rs_types::{BuildStatus, CrateId, NullableTimestamp, ReleaseId};
use jiff::Timestamp;

/// Combined status of all builds of a release.
#[derive(Debug, Clone, PartialEq)]
pub struct ReleaseBuildStatus {
    pub release_id: ReleaseId,
    /// `None` until a build was completed.
    pub last_build_time: Option<Timestamp>,
    pub build_status: BuildStatus,
}

impl ReleaseBuildStatus {
    /// `None` for an unknown release.
    pub async fn get(conn: &mut sqlx::PgConnection, release_id: ReleaseId) -> Result<Option<Self>> {
        Ok(sqlx::query_as!(
            Self,
            r#"SELECT
                 rid as "release_id: ReleaseId",
                 last_build_time as "last_build_time!: NullableTimestamp",
                 build_status as "build_status: BuildStatus"
             FROM release_build_status
             WHERE rid = $1"#,
            release_id as _,
        )
        .fetch_optional(&mut *conn)
        .await?)
    }

    /// Recalculate the status from the builds of the release.
    ///
    /// Also updates the latest version of the crate, which skips releases that are still
    /// in progress.
    pub async fn update(conn: &mut sqlx::PgConnection, release_id: ReleaseId) -> Result<Self> {
        let row = sqlx::query!(
            r#"INSERT INTO release_build_status(rid, last_build_time, build_status)
             SELECT
             summary.id,
             summary.last_build_time,
             CASE
               WHEN summary.success_count > 0 THEN 'success'::build_status
               WHEN summary.failure_count > 0 THEN 'failure'::build_status
               ELSE 'in_progress'::build_status
             END as build_status

             FROM (
                 SELECT
                   r.id,
                   MAX(b.build_finished) as last_build_time,
                   SUM(CASE WHEN b.build_status = 'success' THEN 1 ELSE 0 END) as success_count,
                   SUM(CASE WHEN b.build_status = 'failure' THEN 1 ELSE 0 END) as failure_count
                 FROM
                   releases as r
                   LEFT OUTER JOIN builds AS b on b.rid = r.id
                 WHERE
                   r.id = $1
                 GROUP BY r.id
             ) as summary

             ON CONFLICT (rid) DO UPDATE
             SET
                 last_build_time = EXCLUDED.last_build_time,
                 build_status = EXCLUDED.build_status
             RETURNING
                 rid as "release_id: ReleaseId",
                 last_build_time,
                 build_status as "build_status: BuildStatus",
                 (
                     SELECT releases.crate_id
                     FROM releases
                     WHERE releases.id = release_build_status.rid
                 ) as "crate_id!: CrateId""#,
            release_id as _,
        )
        .fetch_one(&mut *conn)
        .await?;

        update_latest_version_id(&mut *conn, row.crate_id)
            .await
            .context("couldn't update latest version id")?;

        Ok(Self {
            release_id: row.release_id,
            last_build_time: row.last_build_time.map(|time| time.to_jiff()),
            build_status: row.build_status,
        })
    }

    #[cfg(any(test, feature = "testing"))]
    pub fn with_last_build_time(mut self, last_build_time: Timestamp) -> Self {
        self.last_build_time = Some(last_build_time);
        self
    }

    /// Overwritten by the next [`Self::update`].
    #[cfg(any(test, feature = "testing"))]
    pub async fn save(&self, conn: &mut sqlx::PgConnection) -> Result<()> {
        use jiff_sqlx::ToSqlx as _;

        sqlx::query!(
            "UPDATE release_build_status
             SET last_build_time = $2, build_status = $3
             WHERE rid = $1",
            self.release_id as _,
            self.last_build_time.map(|time| time.to_sqlx()),
            self.build_status as _,
        )
        .execute(&mut *conn)
        .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        AsyncPoolClient, Config,
        crate_details::release_and_latest,
        releases::{initialize_crate, initialize_release},
        testing::TestDatabase,
    };
    use docs_rs_config::AppConfig as _;
    use docs_rs_opentelemetry::testing::TestMetrics;
    use docs_rs_types::{
        BuildStatus::{Failure, InProgress, Success},
        testing::{KRATE, V0_1},
    };
    use test_case::test_case;

    const UNKNOWN_RELEASE: ReleaseId = ReleaseId(i32::MAX);

    /// Keep the database until the test ends.
    async fn test_release() -> Result<(TestDatabase, AsyncPoolClient, ReleaseId)> {
        let db = TestDatabase::new(&Config::test_config()?, TestMetrics::new().provider()).await?;
        let mut conn = db.async_conn().await?;
        let crate_id = initialize_crate(&mut conn, &KRATE).await?;
        let release_id = initialize_release(&mut conn, crate_id, &V0_1).await?;
        Ok((db, conn, release_id))
    }

    // completed builds finish at second 1, 2, ... in the given order
    #[test_case(&[], InProgress, None; "no builds")]
    #[test_case(&[InProgress], InProgress, None; "only in progress")]
    #[test_case(&[Failure], Failure, Some(1); "only failure")]
    #[test_case(&[Failure, InProgress], Failure, Some(1); "rebuild after failure")]
    #[test_case(&[Success, InProgress], Success, Some(1); "rebuild after success")]
    #[test_case(&[Failure, Success], Success, Some(2); "success after failure")]
    #[test_case(&[Success, Failure], Success, Some(2); "failure after success")]
    #[tokio::test(flavor = "multi_thread")]
    async fn update_combines_all_builds(
        builds: &[BuildStatus],
        build_status: BuildStatus,
        last_build_time: Option<i64>,
    ) -> Result<()> {
        let (_db, mut conn, release_id) = test_release().await?;
        for (second, status) in (1i32..).zip(builds) {
            sqlx::query(
                "INSERT INTO builds (rid, build_status, build_finished)
                 VALUES ($1, $2, to_timestamp($3))",
            )
            .bind(release_id)
            .bind(*status)
            .bind((*status != InProgress).then_some(f64::from(second)))
            .execute(&mut *conn)
            .await?;
        }

        let expected = ReleaseBuildStatus {
            release_id,
            last_build_time: last_build_time.map(Timestamp::from_second).transpose()?,
            build_status,
        };
        assert_eq!(
            ReleaseBuildStatus::update(&mut conn, release_id).await?,
            expected
        );
        assert_eq!(
            ReleaseBuildStatus::get(&mut conn, release_id).await?,
            Some(expected)
        );

        // releases in progress can't be the latest version
        let (_, _, latest) = release_and_latest(&mut conn, &KRATE, Some(&V0_1))
            .await?
            .unwrap();
        assert_eq!(
            latest.map(|release| release.id),
            (build_status != InProgress).then_some(release_id)
        );

        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn unknown_release() -> Result<()> {
        let (_db, mut conn, _) = test_release().await?;

        assert_eq!(
            ReleaseBuildStatus::get(&mut conn, UNKNOWN_RELEASE).await?,
            None
        );
        assert!(
            ReleaseBuildStatus::update(&mut conn, UNKNOWN_RELEASE)
                .await
                .is_err()
        );

        Ok(())
    }
}
