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
}
