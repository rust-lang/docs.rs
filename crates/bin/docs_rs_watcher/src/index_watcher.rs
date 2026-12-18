use crate::{
    Config,
    db::{delete_crate, delete_version},
    index::Index,
    metrics::{EventSource, WatcherMetrics},
};
use anyhow::{Context as _, Result};
use crates_index_diff::Change;
use docs_rs_build_queue::PRIORITY_MANUAL_FROM_CRATES_IO;
use docs_rs_context::Context;
use docs_rs_crates_io::events::ChangeKind;
use docs_rs_database::crate_details::update_latest_version_id;
use docs_rs_fastly::{Cdn, CdnBehaviour as _};
use docs_rs_types::{CrateId, Duration, KrateName, Version};
use jiff::Timestamp;
use std::{collections::HashSet, time::Instant};
use tracing::{debug, error, info, instrument};

trait ChangeExt {
    fn name(&self) -> &str;
    fn version(&self) -> Option<&str>;
    fn kind(&self) -> ChangeKind;
    fn first_crate_version(&self) -> &crates_index_diff::CrateVersion;
}

impl ChangeExt for Change {
    fn first_crate_version(&self) -> &crates_index_diff::CrateVersion {
        self.versions().first().expect("always exists")
    }

    fn name(&self) -> &str {
        self.first_crate_version().name.as_str()
    }

    fn version(&self) -> Option<&str> {
        if let Change::CrateDeleted { .. } = self {
            None
        } else {
            Some(self.first_crate_version().version.as_str())
        }
    }

    fn kind(&self) -> ChangeKind {
        match *self {
            Change::Added(_) => ChangeKind::Added,
            Change::Yanked(_) => ChangeKind::Yanked,
            Change::CrateDeleted { .. } => ChangeKind::CrateDeleted,
            Change::VersionDeleted(_) => ChangeKind::VersionDeleted,
            Change::Unyanked(_) => ChangeKind::Unyanked,
            Change::AddedAndYanked(_) => ChangeKind::AddedAndYanked,
        }
    }
}

#[derive(Debug)]
pub(crate) struct CrateVersion {
    pub name: KrateName,
    pub version: Version,
    pub publish_time: Option<Timestamp>,
}

#[cfg(test)]
impl Default for CrateVersion {
    fn default() -> Self {
        Self {
            name: docs_rs_types::testing::KRATE,
            version: docs_rs_types::testing::V1,
            publish_time: None,
        }
    }
}

impl TryFrom<crates_index_diff::CrateVersion> for CrateVersion {
    type Error = anyhow::Error;

    fn try_from(value: crates_index_diff::CrateVersion) -> Result<Self, Self::Error> {
        Ok(Self {
            name: value.name.parse()?,
            version: value.version.parse()?,
            publish_time: value
                .publish_time
                .and_then(|publish_time| publish_time.parse::<Timestamp>().ok()),
        })
    }
}

impl TryFrom<&docs_rs_crates_io::events::CrateVersion> for CrateVersion {
    type Error = anyhow::Error;

    fn try_from(value: &docs_rs_crates_io::events::CrateVersion) -> Result<Self, Self::Error> {
        Ok(Self {
            name: value.name.parse()?,
            version: value.version.parse()?,
            publish_time: None,
        })
    }
}

#[cfg(test)]
impl From<CrateVersion> for crates_index_diff::CrateVersion {
    fn from(value: CrateVersion) -> Self {
        Self {
            name: value.name.to_string().into(),
            version: value.version.to_string().into(),
            publish_time: value.publish_time.map(|time| time.to_string().into()),
            ..Default::default()
        }
    }
}

async fn queue_crate_invalidation(krate: &KrateName, cdn: Option<&Cdn>) {
    let Some(cdn) = &cdn else {
        info!(%krate, "no CDN configured, skipping crate invalidation");
        return;
    };

    if let Err(err) = cdn.queue_crate_invalidation(krate).await {
        error!(?krate, %err, "failed to queue crate invalidation");
    }
}

/// Updates registry index repository and adds new crates into build queue.
///
/// Returns the number of crates added and the reference processed. The caller
/// must save that reference through the index before releasing it.
///
/// The caller must keep the index alive until this operation completes.
pub(crate) async fn get_new_crates(
    context: &Context,
    index: &mut Index<'_>,
    config: &Config,
    metrics: &WatcherMetrics,
) -> Result<(usize, crates_index_diff::gix::ObjectId)> {
    let (changes, new_reference) = index.peek_changes_ordered().await?;
    debug!(%new_reference, "queueing changes");

    metrics.record_events_received(EventSource::Git, changes.len());

    let existing_crates: Option<HashSet<_>> = if config.only_existing_crates {
        let mut conn = context.pool()?.get_async().await?;
        Some(
            sqlx::query_scalar!("SELECT name FROM crates")
                .fetch_all(&mut *conn)
                .await?
                .into_iter()
                .collect(),
        )
    } else {
        None
    };

    // NOTE: `Box::pin` to type-erase this future, otherwise we'll run into `recursion_limit`
    // errors.
    let crates_added = Box::pin(process_changes(
        context,
        &changes,
        existing_crates.as_ref(),
        config,
        metrics,
    ))
    .await;

    if let Err(err) = context.build_queue()?.reevaluate_priorities().await {
        error!(?err, "error reevaluating queued release priorities");
    }

    Ok((crates_added, new_reference))
}

async fn process_changes(
    context: &Context,
    changes: impl IntoIterator<Item = &Change>,
    existing_crates: Option<&HashSet<String>>,
    config: &Config,
    metrics: &WatcherMetrics,
) -> usize {
    let mut crates_added = 0;

    for change in changes
        .into_iter()
        .filter(|change| existing_crates.is_none_or(|existing| existing.contains(change.name())))
    {
        let start = Instant::now();
        let crate_name = change.name();
        let crate_version = change.version();
        let change_type = change.kind();

        // Start temporarily logging all changes, as preparation for the SQS event migration.
        debug!(
            target: "docs_rs_watcher::index_event",
            source = %EventSource::Git,
            %change_type,
            crate_name,
            crate_version,
            "crates.io index event"
        );

        if config.crates_io_events_active() {
            // just to be safe.
            // Generally we don't even start the git-index-watcher when
            // SQS is active.
            // Will be removed with the git index watcher code when SQS is stable.
            continue;
        }

        let success = match process_change(context, change, config, metrics).await {
            Ok(added) => {
                metrics.record_change_applied(EventSource::Git, change_type);
                if added {
                    crates_added += 1;
                }
                true
            }
            Err(err) => {
                error!(?change, ?err, "failed to process change");
                false
            }
        };
        metrics.record_event_processing_time(
            EventSource::Git,
            Some(change_type),
            success,
            start.elapsed().into(),
        );
    }
    crates_added
}

/// Process a crate change, returning whether the change was a crate addition or not.
#[instrument(skip_all, fields(name, version))]
async fn process_change(
    context: &Context,
    change: &Change,
    config: &Config,
    metrics: &WatcherMetrics,
) -> Result<bool> {
    // 1: use the `CrateVersion` from `crates-index-diff`.
    let crate_version = change.first_crate_version();

    // record name & version on the tracing span for performance instrumentation.
    tracing::Span::current()
        .record("name", crate_version.name.as_str())
        .record("version", crate_version.version.as_str());

    // 2: now, convert to our own internal `CrateVersion.`
    let crate_version: CrateVersion = crate_version.clone().try_into()?;

    match change {
        Change::Added(_release) => process_version_added(context, &crate_version, metrics).await?,
        Change::AddedAndYanked(_release) => {
            process_version_added(context, &crate_version, metrics).await?;
            process_version_yank_status(context, &crate_version, true).await?;
        }
        Change::Unyanked(_release) => {
            process_version_yank_status(context, &crate_version, false).await?
        }
        Change::Yanked(_release) => {
            process_version_yank_status(context, &crate_version, true).await?
        }
        Change::CrateDeleted { name, .. } => {
            let name: KrateName = name.parse()?;
            process_crate_deleted(context, config, &name).await?
        }
        Change::VersionDeleted(_release) => {
            process_version_deleted(context, config, &crate_version).await?
        }
    };
    Ok(change.added().is_some())
}

/// Processes crate changes, whether they got yanked or unyanked.
#[instrument(skip_all)]
pub(crate) async fn process_version_yank_status(
    context: &Context,
    release: &CrateVersion,
    yanked: bool,
) -> Result<()> {
    // FIXME: delay yanks of crates that have not yet finished building
    // https://github.com/rust-lang/docs.rs/issues/1934
    set_yanked(context, &release.name, &release.version, yanked).await?;
    queue_crate_invalidation(&release.name, context.cdn.as_deref()).await;
    Ok(())
}

#[instrument(skip_all)]
pub(crate) async fn process_version_added(
    context: &Context,
    release: &CrateVersion,
    metrics: &WatcherMetrics,
) -> Result<()> {
    let build_queue = context.build_queue()?;

    let priority = build_queue.find_priority(&release.name).await?;

    build_queue
        .add_crate(&release.name, &release.version, priority)
        .await
        .with_context(|| {
            format!(
                "failed adding {}-{} into build queue",
                release.name, release.version
            )
        })?;

    let enqueued_at = Timestamp::now();

    if let Some(publish_time) = release.publish_time
        && let Ok(elapsed) = Duration::try_from(enqueued_at.duration_since(publish_time))
    {
        metrics.record_release_enqueue_latency(elapsed);
    }

    debug!(
        name=%release.name,
        version=%release.version,
        "added into build queue",
    );
    context
        .build_queue()?
        .deprioritize_other_releases(
            &release.name,
            &release.version,
            PRIORITY_MANUAL_FROM_CRATES_IO,
        )
        .await
        .unwrap_or_else(|err| error!(?err, "error deprioritizing older releases"));

    Ok(())
}

#[instrument(skip_all)]
pub(crate) async fn process_version_deleted(
    context: &Context,
    config: &Config,
    release: &CrateVersion,
) -> Result<()> {
    let mut conn = context.pool()?.get_async().await?;

    delete_version(
        &mut conn,
        context.storage()?,
        config,
        &release.name,
        &release.version,
    )
    .await
    .with_context(|| {
        format!(
            "failed to delete version {}-{}",
            release.name, release.version
        )
    })?;
    info!(
        name=%release.name,
        version=%release.version,
        "release was deleted from the index and the database",
    );
    queue_crate_invalidation(&release.name, context.cdn.as_deref()).await;
    context
        .build_queue()?
        .remove_version_from_queue(&release.name, &release.version)
        .await?;
    Ok(())
}

#[instrument(skip_all)]
pub(crate) async fn process_crate_deleted(
    context: &Context,
    config: &Config,
    krate: &KrateName,
) -> Result<()> {
    let mut conn = context.pool()?.get_async().await?;

    delete_crate(&mut conn, context.storage()?, config, krate)
        .await
        .with_context(|| format!("failed to delete crate {krate}"))?;
    info!(
        name=%krate,
        "crate deleted from the index and the database",
    );
    queue_crate_invalidation(krate, context.cdn.as_deref()).await;

    context.build_queue()?.remove_crate_from_queue(krate).await
}

#[instrument(skip_all, fields(name=%name, version=%version, yanked=%yanked))]
pub(crate) async fn set_yanked(
    context: &Context,
    name: &KrateName,
    version: &Version,
    yanked: bool,
) -> Result<()> {
    let mut conn = context.pool()?.get_async().await?;

    let activity = if yanked { "yanked" } else { "unyanked" };

    if let Some(crate_id) = sqlx::query_scalar!(
        r#"UPDATE releases
         SET yanked = $3
         FROM crates
         WHERE crates.id = releases.crate_id
             AND name = $1
             AND version = $2
        RETURNING crates.id as "id: CrateId"
        "#,
        name as _,
        version as _,
        yanked,
    )
    .fetch_optional(&mut *conn)
    .await?
    {
        debug!(
            %name,
            %version,
            %activity,
            "updating latest version id"
        );
        update_latest_version_id(&mut conn, crate_id).await?;
    } else {
        match context.build_queue()?.has_build_queued(name, version).await {
            Ok(false) => {
                error!(
                    %name,
                    %version,
                    "tried to yank or unyank non-existing release",
                );
            }
            Ok(true) => {
                // the rustwide builder will fetch the current yank state from
                // crates.io, so and missed update here will be fixed after the
                // build is finished.
            }
            Err(err) => {
                error!(?err, "error trying to fetch build queue");
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TestEnvironment;
    use docs_rs_build_queue::PRIORITY_DEFAULT;
    use docs_rs_types::testing::{KRATE, V1, V2};
    use pretty_assertions::assert_eq;
    use test_case::test_case;

    #[test_case(None, true; "default mode")]
    #[test_case(Some(false), false; "empty allowlist")]
    #[test_case(Some(true), true; "known crate")]
    #[tokio::test(flavor = "multi_thread")]
    async fn registry_changes_for_unknown_crates(
        known_crate: Option<bool>,
        should_queue: bool,
    ) -> Result<()> {
        let env = TestEnvironment::new().await?;
        let metrics = WatcherMetrics::new(env.meter_provider());
        let existing_crates = known_crate.map(|known| {
            if known {
                HashSet::from([KRATE.to_string()])
            } else {
                HashSet::new()
            }
        });
        let changes = [Change::Added(CrateVersion::default().into())];

        assert_eq!(
            process_changes(
                &env,
                &changes,
                existing_crates.as_ref(),
                env.config(),
                &metrics
            )
            .await,
            usize::from(should_queue)
        );
        assert_eq!(
            env.build_queue()?.has_build_queued(&KRATE, &V1).await?,
            should_queue
        );
        Ok(())
    }

    #[test_case::test_case(Some(-600), false; "new release")]
    #[test_case::test_case(Some(-600), true; "existing queue entry")]
    #[test_case::test_case(None, false; "missing publication time")]
    #[test_case::test_case(Some(86400), false; "future publication time")]
    #[tokio::test(flavor = "multi_thread")]
    async fn release_enqueue_latency_uses_index_pubtime(
        publish_offset_seconds: Option<i64>,
        already_queued: bool,
    ) -> Result<()> {
        let env = TestEnvironment::new().await?;
        let publish_time = publish_offset_seconds
            .map(|offset| Timestamp::now() + jiff::SignedDuration::from_secs(offset));
        let index_release = crates_index_diff::CrateVersion {
            name: KRATE.to_string().into(),
            version: V1.to_string().into(),
            publish_time: publish_time.map(|time| time.to_string().into()),
            ..Default::default()
        };
        if already_queued {
            env.build_queue()?
                .add_crate(&KRATE, &V1, PRIORITY_DEFAULT)
                .await?;
        }
        let metrics = WatcherMetrics::new(env.meter_provider());
        let change = Change::Added(index_release);
        // Repeated registry events still contribute latency observations.
        for _ in 0..2 {
            assert!(process_change(&env, &change, env.config(), &metrics).await?);
        }
        assert!(env.build_queue()?.has_build_queued(&KRATE, &V1).await?);
        let collected = env.collected_metrics();
        let metric = collected.get_metric("watcher", "docsrs.watcher.release_enqueue_latency");
        if publish_offset_seconds == Some(-600) {
            let metric = metric?;
            let point = metric.get_f64_histogram();
            assert_eq!(point.count(), 2);
            assert!(point.sum() >= 1200. && point.sum() < 1320.);
        } else {
            assert!(metric.is_err());
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_process_version_added() -> Result<()> {
        let env = TestEnvironment::new().await?;
        let build_queue = env.build_queue()?;
        let metrics = WatcherMetrics::new(env.meter_provider());

        let krate = CrateVersion {
            name: KRATE,
            version: V1,
            ..Default::default()
        };

        process_version_added(&env, &krate, &metrics).await?;
        let queue = build_queue.queued_crates().await?;
        assert_eq!(queue.len(), 1);
        assert_eq!(queue[0].priority, PRIORITY_DEFAULT);

        let krate = CrateVersion {
            name: "krate".parse()?,
            version: V2.to_string().parse()?,
            ..Default::default()
        };

        process_version_added(&env, &krate, &metrics).await?;
        let queue = build_queue.queued_crates().await?;
        assert_eq!(queue.len(), 2);
        // The other queued version should be deprioritized
        assert_eq!(queue[0].version, V2);
        assert_eq!(queue[0].priority, PRIORITY_DEFAULT);
        assert_eq!(queue[1].version, V1);
        assert_eq!(queue[1].priority, PRIORITY_MANUAL_FROM_CRATES_IO);

        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_process_version_yank_status() -> Result<()> {
        let env = TestEnvironment::new().await?;
        let mut conn = env.async_conn().await?;

        // Given a release that is yanked
        let id = env
            .fake_release()
            .await
            .name("krate")
            .version(V1)
            .create()
            .await?;

        // Simulate a yank change
        let krate = CrateVersion {
            name: KRATE,
            version: V1,
            ..Default::default()
        };
        process_version_yank_status(&env, &krate, true).await?;

        // And verify it's actually marked as yanked
        let row = sqlx::query!(
            "SELECT yanked
             FROM releases
             WHERE id = $1",
            id.0
        )
        .fetch_one(&mut *conn)
        .await?;
        assert_eq!(row.yanked, Some(true));

        // Verify whether we can unyank it too
        let krate = CrateVersion {
            name: KRATE,
            version: V1,
            ..Default::default()
        };
        process_version_yank_status(&env, &krate, false).await?;

        let row = sqlx::query!(
            "SELECT yanked
             FROM releases
             WHERE id = $1",
            id.0
        )
        .fetch_one(&mut *conn)
        .await?;
        assert_eq!(row.yanked, Some(false));

        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_process_crate_deleted() -> Result<()> {
        let env = TestEnvironment::new().await?;
        let mut conn = env.async_conn().await?;

        env.fake_release()
            .await
            .name("krate")
            .version(V1)
            .create()
            .await?;

        process_crate_deleted(&env, env.config(), &KRATE).await?;

        let row = sqlx::query!(
            "SELECT id
             FROM crates
             WHERE name = $1",
            "krate"
        )
        .fetch_optional(&mut *conn)
        .await?;
        assert!(row.is_none());
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_process_version_deleted() -> Result<()> {
        let env = TestEnvironment::new().await?;
        let mut conn = env.async_conn().await?;

        let rid_1 = env
            .fake_release()
            .await
            .name("krate")
            .version(V1)
            .create()
            .await?;
        env.fake_release()
            .await
            .name("krate")
            .version(V2)
            .create()
            .await?;

        let krate = CrateVersion {
            name: KRATE,
            version: V2,
            ..Default::default()
        };
        process_version_deleted(&env, env.config(), &krate).await?;

        let row = sqlx::query!(
            "SELECT id
             FROM releases",
        )
        .fetch_all(&mut *conn)
        .await?;
        assert_eq!(row.len(), 1);
        assert_eq!(row[0].id, rid_1.0);
        Ok(())
    }

    /// Ensure changes can be processed with graceful error handling and proper tracking of added versions
    #[tokio::test(flavor = "multi_thread")]
    async fn test_process_changes() -> Result<()> {
        let env = TestEnvironment::new().await?;

        env.fake_release()
            .await
            .name("krate_already_present")
            .version(V1)
            .create()
            .await?;

        let krate1 = CrateVersion {
            name: KRATE,
            version: V1,
            ..Default::default()
        };
        let krate2 = CrateVersion {
            name: "krate2".parse()?,
            version: V1,
            ..Default::default()
        };
        let krate_already_present = CrateVersion {
            name: "krate_already_present".parse()?,
            version: V1,
            ..Default::default()
        };
        let non_existing_version = CrateVersion {
            name: "krate_already_present".parse()?,
            version: V2,
            ..Default::default()
        };
        let metrics = WatcherMetrics::new(&env.context().meter_provider);
        let added = process_changes(
            &env,
            &vec![
                // Should be added correctly
                Change::Added(krate1.into()),
                // Should be added correctly
                Change::Added(krate2.into()),
                // Should be deleted correctly, without affecting the returned counter
                Change::VersionDeleted(krate_already_present.into()),
                // Should error out, but the error should be handled gracefully
                Change::VersionDeleted(non_existing_version.into()),
            ],
            None,
            env.config(),
            &metrics,
        )
        .await;

        assert_eq!(added, 2);
        Ok(())
    }
}
