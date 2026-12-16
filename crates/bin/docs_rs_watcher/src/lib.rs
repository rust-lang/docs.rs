mod config;
pub mod consistency;
mod db;
mod index;
pub mod index_watcher;
mod metrics;
mod rebuilds;
mod service_metrics;
mod statistics;
mod subscriber;
#[cfg(test)]
mod testing;

pub use config::Config;
pub use db::{delete_crate, delete_version};
pub use index::Index;
pub use rebuilds::queue_rebuilds;

use crate::{
    index_watcher::get_new_crates,
    metrics::{EventSource, WatcherMetrics},
    service_metrics::OtelServiceMetrics,
};
use anyhow::Result;
use docs_rs_context::Context;
use docs_rs_utils::start_async_cron;
use std::{sync::Arc, time::Duration};
use tokio::time::{self, Instant};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, trace, warn};

/// main index-watcher / subscriber loop.
/// mostly wraps either the git index watcher loop, or the sqs subscriber loop.
/// Only here so unexpected errors lead to a sentry report & restart instead of
/// the daemon / watcher just stopping.
pub async fn watch(config: &Config, context: &Context, shutdown_token: &CancellationToken) {
    let metrics = WatcherMetrics::new(context.meter_provider());

    while !shutdown_token.is_cancelled() {
        if config.crates_io_events_active() {
            if let Err(err) =
                subscriber::run_sqs_subscriber(config, context, &metrics, shutdown_token).await
            {
                error!(?err, "unexpected error watching SQS, will retry");
                sleep_unless_cancelled(Duration::from_secs(10), shutdown_token).await;
            }
        } else {
            // intermediate mode:
            // - still fetch from git for events
            // - listen so SQS, and log the events so we can test SQS connection, and compare events
            //
            // We don't retry on unespected SQS errors yet.

            let registry_watcher = watch_registry(config, context, &metrics, shutdown_token);
            tokio::pin!(registry_watcher);

            let registry_result = tokio::select! {
                result = &mut registry_watcher => result,
                sqs_result = subscriber::run_sqs_subscriber(config, context, &metrics, shutdown_token) => {
                    // Unexpected SQS errors stop the test subscriber, but the registry watcher
                    // remains the authoritative source and must keep running.
                    if let Err(err) = sqs_result {
                        error!(?err, "error setting up SQS test subscriber");
                    }
                    registry_watcher.await
                }
            };

            if let Err(err) = registry_result {
                // unexpected index watcher errors lead to a report & retry.
                error!(?err, "unexpected error watching registry, will retry");
                sleep_unless_cancelled(Duration::from_secs(10), shutdown_token).await;
            }
        }
    }
}

async fn sleep_unless_cancelled(duration: Duration, shutdown_token: &CancellationToken) {
    tokio::select! {
        _ = shutdown_token.cancelled() => {},
        _ = time::sleep(duration) => {},
    }
}

/// Run the registry watcher
/// Registry polling and consistency checks share a database lock.
///
/// Stops polling when `shutdown_token` is cancelled, letting an in-flight
/// fetch finish (including committing the last seen reference) first.
async fn watch_registry(
    config: &Config,
    context: &Context,
    metrics: &WatcherMetrics,
    shutdown_token: &CancellationToken,
) -> Result<()> {
    let mut last_gc = Instant::now();
    let queue = context.build_queue()?;

    let mut fetch_from_registry = async || -> anyhow::Result<()> {
        if queue.is_locked().await? {
            debug!("Queue is locked, skipping checking new crates");
        } else {
            debug!("Checking new crates");
            let mut conn = context.pool()?.get_async().await?;
            let mut index = Index::from_config(config, &mut conn).await?;

            let (added, new_reference) =
                get_new_crates(context, &mut index, config, metrics).await?;
            debug!("{} crates added to queue", added);

            if last_gc.elapsed() >= *config.registry_gc_interval {
                debug!("running `git gc`");

                index.run_git_gc().await;
                last_gc = Instant::now();
            }
            index.set_last_seen_reference(new_reference).await?;
            index.commit().await?;
        }

        Ok(())
    };

    while !shutdown_token.is_cancelled() {
        if let Err(err) = fetch_from_registry().await {
            metrics.record_poll_error(EventSource::Git);
            // usually a transient GitHub timeout, fixed by the next poll.
            // Longer outages are caught by the "no releases queued" monitor.
            warn!(?err, "Failed to get new crates");
        }
        tokio::select! {
            _ = shutdown_token.cancelled() => {},
            _ = time::sleep(*config.delay_between_registry_fetches) => {},
        }
    }

    info!("Registry watcher stopped");
    Ok(())
}

pub async fn start_background_service_metric_collector(context: &Context) -> Result<()> {
    let build_queue = context.build_queue()?.clone();
    let service_metrics = Arc::new(OtelServiceMetrics::new(&context.meter_provider));

    start_async_cron(
        "background service metric collector",
        // old prometheus scrape interval seems to have been ~5s, but IMO that's far too frequent
        // for these service metrics.
        Duration::from_secs(30),
        move || {
            let build_queue = build_queue.clone();
            let service_metrics = service_metrics.clone();
            async move {
                trace!("collecting service metrics");
                service_metrics.gather(&build_queue).await
            }
        },
    );
    Ok(())
}

pub async fn start_background_statistics_collector(
    config: Arc<Config>,
    context: &Context,
) -> Result<()> {
    let pool = context.pool()?.clone();

    start_async_cron("statistics collector", Duration::from_mins(5), move || {
        let pool = pool.clone();
        let config = config.clone();
        async move {
            let mut conn = pool.get_async().await?;
            statistics::gather_documentation_statistics(&mut conn, &config).await
        }
    });

    Ok(())
}

pub async fn start_background_queue_rebuild(config: Arc<Config>, context: &Context) -> Result<()> {
    let pool = context.pool()?.clone();
    let build_queue = context.build_queue()?.clone();

    if config.max_queued_latest_rebuilds.is_none() && config.max_queued_old_rebuilds.is_none() {
        info!("rebuild config incomplete, skipping rebuild queueing");
        return Ok(());
    }

    start_async_cron(
        "background queue rebuilder",
        Duration::from_hours(1),
        move || {
            let pool = pool.clone();
            let build_queue = build_queue.clone();
            let config = config.clone();
            async move {
                let mut conn = pool.get_async().await?;
                queue_rebuilds(&mut conn, &config, &build_queue).await?;
                Ok(())
            }
        },
    );
    Ok(())
}

pub async fn start_background_repository_stats_updater(context: &Context) -> Result<()> {
    // This call will still skip github repositories updates and continue if no token is provided
    // (gitlab doesn't require to have a token). The only time this can return an error is when
    // creating a pool or if config fails, which shouldn't happen here because this is run right at
    // startup.
    let updater = context.repository_stats()?.clone();
    start_async_cron(
        "repository stats updater",
        Duration::from_hours(1),
        move || {
            let updater = updater.clone();
            async move {
                updater.update_all_crates().await?;
                Ok(())
            }
        },
    );
    Ok(())
}
