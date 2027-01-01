mod build_logs;
mod rebuilds;
mod repackage;
#[cfg(test)]
pub(crate) mod testing;

use anyhow::{Context as _, Result, bail};
use clap::{Parser, Subcommand};
use docs_rs_build_limits::{Overrides, blacklist};
use docs_rs_build_queue::priority::{
    get_crate_pattern_and_priority, list_crate_priorities, remove_crate_priority,
    set_crate_priority,
};
use docs_rs_context::Context;
use docs_rs_database::{
    crate_details,
    service_config::{Abnormality, Alert, ConfigName, remove_config, set_config},
};
use docs_rs_fastly::CdnBehaviour as _;
use docs_rs_headers::SurrogateKey;
use docs_rs_repository_stats::workspaces;
use docs_rs_types::{
    ByteSize, CompressionAlgorithm, CrateId, Duration, KrateName, Priority, ReleaseId, Version,
};
use docs_rs_uri::EscapedURI;
use futures_util::{StreamExt, TryStreamExt as _};
use jiff::{Timestamp, civil::Date};
use rebuilds::queue_rebuilds_faulty_rustdoc;
use std::iter;

#[tokio::main]
async fn main() -> Result<()> {
    let _guard = docs_rs_logging::init_from_environment()
        .await
        .context("error initializing logging")?;

    if let Err(err) = CommandLine::parse().handle_args().await {
        eprintln!("error running admin CLI: {:?}", err);
        drop(_guard);
        std::process::exit(1);
    }

    Ok(())
}

#[derive(Debug, Clone, PartialEq, Parser)]
#[command(
    about = env!("CARGO_PKG_DESCRIPTION"),
    version = docs_rs_utils::BUILD_VERSION,
    rename_all = "kebab-case",
)]
enum CommandLine {
    Build {
        #[command(subcommand)]
        subcommand: BuildSubcommand,
    },

    /// Database operations
    Database {
        #[command(subcommand)]
        subcommand: DatabaseSubcommand,
    },

    /// Interactions with the build queue
    Queue {
        #[command(subcommand)]
        subcommand: QueueSubcommand,
    },

    Cdn {
        #[command(subcommand)]
        subcommand: CdnSubcommand,
    },
}

impl CommandLine {
    async fn handle_args(self) -> Result<()> {
        let ctx = Context::builder()
            .with_runtime()
            .await?
            .with_meter_provider()
            .await?
            .with_pool()
            .await?
            .with_storage()
            .await?
            .with_build_queue()?
            .with_repository_stats()?
            .with_registry_api()
            .await?
            .with_maybe_cdn()?
            .build()?;

        match self {
            Self::Build { subcommand } => subcommand.handle_args(ctx).await?,
            Self::Database { subcommand } => subcommand.handle_args(ctx).await?,
            Self::Queue { subcommand } => subcommand.handle_args(ctx).await?,
            Self::Cdn { subcommand } => subcommand.handle_args(ctx).await?,
        }

        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Subcommand)]
enum QueueSubcommand {
    /// Pause registry polling for new crates
    Lock,

    /// Resume registry polling for new crates
    Unlock,

    /// Add a crate to the build queue
    Add {
        /// Name of crate to build
        #[arg(name = "CRATE_NAME")]
        crate_name: KrateName,
        /// Version of crate to build
        #[arg(name = "CRATE_VERSION")]
        crate_version: Version,
        /// Priority of build (new crate builds get priority 0)
        #[arg(
            name = "BUILD_PRIORITY",
            short = 'p',
            long = "priority",
            default_value_t = Priority::MANUAL_FROM_CRATES_IO,
        )]
        build_priority: Priority,
    },

    /// Interactions with build queue priorities
    DefaultPriority {
        #[command(subcommand)]
        subcommand: PrioritySubcommand,
    },

    /// Interactions with repository-specific build priorities
    RepositoryPriority {
        #[command(subcommand)]
        subcommand: RepositoryPrioritySubcommand,
    },

    /// Queue rebuilds for broken nightly versions of rustdoc, either for a single date (start) or a range (start inclusive, end exclusive)
    RebuildBrokenNightly {
        /// Start date of nightly builds to rebuild (inclusive)
        #[arg(name = "START", short = 's', long = "start")]
        start_nightly_date: Date,

        /// End date of nightly builds to rebuild (exclusive, optional)
        #[arg(name = "END", short = 'e', long = "end")]
        end_nightly_date: Option<Date>,
    },
}

impl QueueSubcommand {
    async fn handle_args(self, ctx: Context) -> Result<()> {
        match self {
            Self::Lock => ctx
                .build_queue()?
                .lock()
                .await
                .context("Failed to lock queue")?,
            Self::Unlock => ctx
                .build_queue()?
                .unlock()
                .await
                .context("Failed to unlock queue")?,

            Self::Add {
                crate_name,
                crate_version,
                build_priority,
            } => {
                ctx.build_queue()?
                    .add_crate(&crate_name, &crate_version, build_priority)
                    .await?
            }

            Self::DefaultPriority { subcommand } => subcommand.handle_args(ctx).await?,

            Self::RepositoryPriority { subcommand } => subcommand.handle_args(ctx).await?,

            Self::RebuildBrokenNightly {
                start_nightly_date,
                end_nightly_date,
            } => {
                let mut conn = ctx.pool()?.get_async().await?;
                let queued_rebuilds_amount = queue_rebuilds_faulty_rustdoc(
                    &mut conn,
                    ctx.build_queue()?,
                    start_nightly_date,
                    end_nightly_date,
                )
                .await?;
                println!(
                    "Queued {queued_rebuilds_amount} rebuilds for broken nightly versions of rustdoc"
                );
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Subcommand)]
enum RepositoryPrioritySubcommand {
    /// Get build priority override for a repository
    Get {
        #[arg(name = "REPOSITORY")]
        repository_name: String,
    },

    /// List build priority overrides for all repositories
    List,

    /// Set build priority override for a repository
    Set {
        #[arg(name = "REPOSITORY")]
        repository_name: String,
        priority: Priority,
    },

    /// Remove build priority override for a repository
    Remove {
        #[arg(name = "REPOSITORY")]
        repository_name: String,
    },
}

impl RepositoryPrioritySubcommand {
    async fn handle_args(self, ctx: Context) -> Result<()> {
        let mut conn = ctx.pool()?.get_async().await?;
        match self {
            Self::Get { repository_name } => {
                let priority =
                    workspaces::get_repository_build_priority(&mut conn, &repository_name).await?;

                match priority {
                    Some(priority) => println!("{repository_name} : {priority}"),
                    None => println!("No priority override found for {repository_name}"),
                }
            }

            Self::List => {
                for (name, prio) in workspaces::list_repository_build_priorities(&mut conn).await? {
                    println!("{:>20} : {:>3}", name, prio);
                }
            }

            Self::Set {
                repository_name,
                priority,
            } => {
                workspaces::set_repository_build_priority(&mut conn, &repository_name, priority)
                    .await?;

                println!("Set repository '{repository_name}' to priority {priority}");
            }

            Self::Remove { repository_name } => {
                workspaces::remove_repository_build_priority(&mut conn, &repository_name).await?;
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Subcommand)]
enum PrioritySubcommand {
    /// Get priority for a crate
    ///
    /// (returns only the first matching pattern, there may be other matching patterns)
    Get { crate_name: KrateName },

    /// List priorities for all patterns
    List,

    /// Set all crates matching a pattern to a priority level
    Set {
        /// See https://www.postgresql.org/docs/current/functions-matching.html for pattern syntax
        #[arg(name = "PATTERN")]
        pattern: String,
        /// The priority to give crates matching the given `PATTERN`
        priority: Priority,
    },

    /// Remove the prioritization of crates for a pattern
    Remove {
        /// See https://www.postgresql.org/docs/current/functions-matching.html for pattern syntax
        #[arg(name = "PATTERN")]
        pattern: String,
    },
}

impl PrioritySubcommand {
    async fn handle_args(self, ctx: Context) -> Result<()> {
        let mut conn = ctx.pool()?.get_async().await?;
        match self {
            Self::List => {
                for (pattern, priority) in list_crate_priorities(&mut conn).await? {
                    println!("{pattern:>20} : {priority:>3}");
                }
            }

            Self::Get { crate_name } => {
                if let Some((pattern, priority)) =
                    get_crate_pattern_and_priority(&mut conn, &crate_name).await?
                {
                    println!("{pattern} : {priority}");
                } else {
                    println!("No priority found for {crate_name}");
                }
            }

            Self::Set { pattern, priority } => {
                set_crate_priority(&mut conn, &pattern, priority)
                    .await
                    .context("Could not set pattern's priority")?;
                println!("Set pattern '{pattern}' to priority {priority}");
            }

            Self::Remove { pattern } => {
                if let Some(priority) = remove_crate_priority(&mut conn, &pattern)
                    .await
                    .context("Could not remove pattern's priority")?
                {
                    println!("Removed pattern '{pattern}' with priority {priority}");
                } else {
                    println!("Pattern '{pattern}' did not exist and so was not removed");
                }
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Subcommand)]
enum BuildSubcommand {
    SetToolchain {
        toolchain_name: String,
    },

    /// Prevent builders from starting new builds
    Lock,

    /// Allow builders to start new builds
    Unlock,
}

impl BuildSubcommand {
    async fn handle_args(self, ctx: Context) -> Result<()> {
        match self {
            Self::SetToolchain { toolchain_name } => {
                let mut conn = ctx
                    .pool()?
                    .get_async()
                    .await
                    .context("failed to get a database connection")?;
                set_config(&mut conn, ConfigName::Toolchain, toolchain_name)
                    .await
                    .context("failed to set toolchain in database")?;
            }

            Self::Lock => ctx
                .build_queue()?
                .lock_builds()
                .await
                .context("Failed to lock builds")?,
            Self::Unlock => ctx
                .build_queue()?
                .unlock_builds()
                .await
                .context("Failed to unlock builds")?,
        }

        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Subcommand)]
enum DatabaseSubcommand {
    /// Run database migration
    Migrate {
        /// The database version to migrate to
        #[arg(name = "VERSION")]
        version: Option<i64>,
    },

    /// Manage the alert popup shown to the users.
    Alert {
        #[command(subcommand)]
        command: AlertSubcommand,
    },

    /// Manage the abnormality shown in the site header
    Abnormality {
        #[command(subcommand)]
        command: AbnormalitySubcommand,
    },

    /// temporary command to repackage bzip2 archives with deflate.
    /// starts at the earliest release and works forwards.
    RepackageBzip2 {
        /// process at most this amount of releases
        #[arg(long)]
        limit: Option<u32>,
        /// how many releases to repackage in parallel
        #[arg(long, default_value_t = 1)]
        concurrency: usize,
    },

    /// temporary command to move legacy build logs to S3 and create missing
    /// `builds_logs` entries (with unknown `success`).
    MigrateBuildLogs {
        /// process at most this amount of builds
        #[arg(long)]
        limit: Option<u32>,
        /// how many builds to migrate in parallel
        #[arg(long, default_value_t = 4)]
        concurrency: usize,
    },

    /// temporary command to update the `crates.latest_version_id` field
    UpdateLatestVersionId,

    /// Updates GitHub/GitLab stats for crates.
    UpdateRepositoryFields,

    /// Backfill GitHub/GitLab stats for crates.
    BackfillRepositoryStats,

    /// Updates info for a crate from the registry's API
    UpdateCrateRegistryFields {
        #[arg(name = "CRATE")]
        name: KrateName,
    },

    /// Blacklist operations
    Blacklist {
        #[command(subcommand)]
        command: BlacklistSubcommand,
    },

    /// Limit overrides operations
    Limits {
        #[command(subcommand)]
        command: LimitsSubcommand,
    },
}

impl DatabaseSubcommand {
    async fn handle_args(self, ctx: Context) -> Result<()> {
        match self {
            Self::Migrate { version } => {
                let mut conn = ctx.pool()?.get_async().await?;
                docs_rs_database::migrate(&mut conn, version).await
            }
            .context("Failed to run database migrations")?,

            Self::Abnormality { command } => command.handle_args(ctx).await?,

            Self::Alert { command } => command.handle_args(ctx).await?,

            Self::RepackageBzip2 { limit, concurrency } => {
                let pool = ctx.pool()?;
                let storage = ctx.storage()?;
                let mut list_conn = pool.get_async().await?;

                let stream = sqlx::query!(
                    r#"SELECT
                           r.id as "rid: ReleaseId",
                           c.name as "name: KrateName",
                           r.version as "version: Version"
                       FROM
                            crates as c
                            INNER JOIN releases as r ON c.id = r.crate_id
                       WHERE EXISTS (
                            SELECT 1 FROM compression_rels as cr
                            WHERE cr.release = r.id AND cr.algorithm = $1
                       )
                       ORDER BY r.id
                       LIMIT $2
                    "#,
                    CompressionAlgorithm::Bzip2 as i32,
                    limit.unwrap_or(u32::MAX) as i64,
                )
                .fetch(&mut *list_conn);

                stream
                    // on Ctrl+C, finish the releases in progress but don't start new ones.
                    .take_until(tokio::signal::ctrl_c())
                    .err_into::<anyhow::Error>()
                    .try_for_each_concurrent(concurrency, |row| async move {
                        let mut conn = pool.get_async().await?;
                        // keep going, a failed release keeps its bzip2 rel and is retried next run.
                        if let Err(err) = repackage::repackage_bzip2(
                            &mut conn,
                            storage,
                            row.rid,
                            &row.name,
                            &row.version,
                        )
                        .await
                        {
                            tracing::error!(?err, name=%row.name, version=%row.version, "failed to repackage release");
                        }
                        Ok(())
                    })
                    .await
            }
            .context("Failed to repackage bzip2 archives")?,

            Self::MigrateBuildLogs { limit, concurrency } => {
                build_logs::migrate_all(ctx.pool()?, ctx.storage()?, limit, concurrency)
                    .await
                    .context("Failed to migrate build logs")?
            }

            Self::UpdateLatestVersionId => {
                let pool = ctx.pool()?;
                let mut list_conn = pool.get_async().await?;
                let mut update_conn = pool.get_async().await?;

                let mut result_stream =
                    sqlx::query!(r#"SELECT id as "id: CrateId", name FROM crates ORDER BY name"#)
                        .fetch(&mut *list_conn);

                while let Some(row) = result_stream.next().await {
                    let row = row?;

                    println!("handling crate {}", row.name);

                    crate_details::update_latest_version_id(&mut update_conn, row.id).await?;
                }

                Ok::<(), anyhow::Error>(())
            }
            .context("Failed to update latest version id")?,

            Self::UpdateRepositoryFields => {
                println!("rewrite crate count per repository...");
                let mut conn = ctx.pool()?.get_async().await?;
                workspaces::rewrite_repository_stats(&mut conn).await?;

                println!("update repository stats where outdated...");
                ctx.repository_stats()?.update_all_crates().await?;
            }

            Self::BackfillRepositoryStats => {
                println!("backfill repositories...");
                ctx.repository_stats()?.backfill_repositories().await?;

                println!("rewrite crate count per repository...");
                let mut conn = ctx.pool()?.get_async().await?;
                workspaces::rewrite_repository_stats(&mut conn).await?;
            }

            Self::UpdateCrateRegistryFields { name } => {
                let mut conn = ctx.pool()?.get_async().await?;
                let registry_data = ctx.registry_api()?.get_crate_data(&name).await?;
                docs_rs_database::releases::update_crate_data_in_database(
                    &mut conn,
                    &name,
                    &registry_data,
                )
                .await?;

                if let Some(cdn) = ctx.cdn() {
                    cdn.queue_crate_invalidation(&name).await?
                }
            }

            Self::Blacklist { command } => command.handle_args(ctx).await?,

            Self::Limits { command } => command.handle_args(ctx).await?,
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Subcommand)]
enum AlertSubcommand {
    /// Set the alert shown to users as popup.
    Set {
        /// Identifier used to remember dismissals; defaults to the current Unix timestamp.
        #[arg(long, default_value_t = Timestamp::now().as_second() as usize)]
        alert_id: usize,
        /// HTML text that will be shown as popup to the users.
        text: String,
    },

    /// Remove the alert popup.
    Remove,
}

impl AlertSubcommand {
    async fn handle_args(self, ctx: Context) -> Result<()> {
        let mut conn = ctx
            .pool()?
            .get_async()
            .await
            .context("failed to get a database connection")?;

        match self {
            Self::Set { alert_id, text } => {
                set_config(&mut conn, ConfigName::Alert, Alert { alert_id, text })
                    .await
                    .context("failed to set alert in database")?;
            }
            Self::Remove => {
                remove_config(&mut conn, ConfigName::Alert)
                    .await
                    .context("failed to remove alert from database")?;
            }
        }

        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Subcommand)]
enum AbnormalitySubcommand {
    /// Set the abnormality shown in the site header
    Set {
        #[arg(long)]
        url: EscapedURI,
        #[arg(long)]
        text: String,
        /// explanation to be shown on the status page, can be HTML
        #[arg(long)]
        explanation: Option<String>,
    },

    /// Remove the abnormality shown in the site header
    Remove,
}

impl AbnormalitySubcommand {
    async fn handle_args(self, ctx: Context) -> Result<()> {
        let mut conn = ctx
            .pool()?
            .get_async()
            .await
            .context("failed to get a database connection")?;

        match self {
            Self::Set {
                url,
                text,
                explanation,
            } => {
                set_config(
                    &mut conn,
                    ConfigName::Abnormality,
                    Abnormality {
                        url,
                        text,
                        explanation,
                    },
                )
                .await
                .context("failed to set abnormality in database")?;
            }
            Self::Remove => {
                remove_config(&mut conn, ConfigName::Abnormality)
                    .await
                    .context("failed to remove abnormality from database")?;
            }
        }

        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Subcommand)]
enum LimitsSubcommand {
    /// Get sandbox limit overrides for a crate
    Get { crate_name: KrateName },

    /// List sandbox limit overrides for all crates
    List,

    /// Set sandbox limits overrides for a crate
    Set {
        crate_name: KrateName,
        #[arg(long)]
        memory: Option<ByteSize>,
        #[arg(long)]
        targets: Option<usize>,
        #[arg(long)]
        timeout: Option<Duration>,
    },

    /// Remove sandbox limits overrides for a crate
    Remove { crate_name: KrateName },
}

impl LimitsSubcommand {
    async fn handle_args(self, ctx: Context) -> Result<()> {
        let mut conn = ctx.pool()?.get_async().await?;

        match self {
            Self::Get { crate_name } => {
                let overrides = Overrides::for_crate(&mut conn, &crate_name).await?;
                println!("sandbox limit overrides for {crate_name} = {overrides:?}");
            }

            Self::List => {
                for (crate_name, overrides) in Overrides::all(&mut conn).await? {
                    println!("sandbox limit overrides for {crate_name} = {overrides:?}");
                }
            }

            Self::Set {
                crate_name,
                memory,
                targets,
                timeout,
            } => {
                let overrides = Overrides::for_crate(&mut conn, &crate_name).await?;
                println!("previous sandbox limit overrides for {crate_name} = {overrides:?}");
                let overrides = Overrides {
                    memory,
                    targets,
                    timeout,
                };
                Overrides::save(&mut conn, &crate_name, overrides).await?;
                let overrides = Overrides::for_crate(&mut conn, &crate_name).await?;
                println!("new sandbox limit overrides for {crate_name} = {overrides:?}");
            }

            Self::Remove { crate_name } => {
                let overrides = Overrides::for_crate(&mut conn, &crate_name).await?;
                println!("previous overrides for {crate_name} = {overrides:?}");
                Overrides::remove(&mut conn, &crate_name).await?;
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Subcommand)]
enum BlacklistSubcommand {
    /// List all crates on the blacklist
    List,

    /// Add a crate to the blacklist
    Add {
        /// Crate name
        #[arg(name = "CRATE_NAME")]
        crate_name: KrateName,
    },

    /// Remove a crate from the blacklist
    Remove {
        /// Crate name
        #[arg(name = "CRATE_NAME")]
        crate_name: KrateName,
    },
}

impl BlacklistSubcommand {
    async fn handle_args(self, ctx: Context) -> Result<()> {
        let mut conn = ctx.pool()?.get_async().await?;
        match self {
            Self::List => {
                let crates: Vec<_> = blacklist::list_crates(&mut conn)
                    .await
                    .context("failed to list crates on blacklist")?
                    .into_iter()
                    .map(|k| k.to_string())
                    .collect();

                println!("{}", crates.join("\n"));
            }

            Self::Add { crate_name } => blacklist::add_crate(&mut conn, &crate_name)
                .await
                .context("failed to add crate to blacklist")?,

            Self::Remove { crate_name } => blacklist::remove_crate(&mut conn, &crate_name)
                .await
                .context("failed to remove crate from blacklist")?,
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Subcommand)]
enum CdnSubcommand {
    /// purge pages with a surrogate key from the CDN
    Purge {
        /// Name of crate to build
        #[arg(name = "SURROGATE_KEY")]
        surrogate_key: SurrogateKey,
    },
}

impl CdnSubcommand {
    async fn handle_args(self, ctx: Context) -> Result<()> {
        match self {
            Self::Purge { surrogate_key } => {
                if let Some(cdn) = ctx.cdn() {
                    cdn.purge_surrogate_keys(iter::once(surrogate_key))
                        .await
                        .context("failed to purge CDN by surrogate key")?;
                } else {
                    bail!("CDN is not configured, cannot purge");
                }
            }
        }
        Ok(())
    }
}
