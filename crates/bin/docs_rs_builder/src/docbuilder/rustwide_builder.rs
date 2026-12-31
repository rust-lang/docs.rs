use crate::{Config, docbuilder::build_error::RustwideBuildError, metrics::BuilderMetrics};
use anyhow::{Context as _, Error, Result, bail};
use bytes::Bytes;
use docs_rs_build_limits::{Limits, blacklist::is_blacklisted};
use docs_rs_build_queue::BuildPackageSummary;
use docs_rs_cargo_metadata::MetadataPackage;
use docs_rs_context::Context;
use docs_rs_database::{
    Pool,
    build::{AnyBuild, Build, BuildLogKind, CompletionError, Finished, InProgress, NewBuildLog},
    build_servers::BuildServerReport,
    releases::{
        add_doc_coverage, finish_release, initialize_crate, initialize_release,
        update_crate_data_in_database,
    },
    service_config::{ConfigName, get_config},
};
use docs_rs_registry_api::RegistryApi;
use docs_rs_registry_api::ReleaseData;
use docs_rs_repository_stats::{RepositoryStatsUpdater, workspaces};
use docs_rs_rustdoc_json::{RUSTDOC_JSON_COMPRESSION_ALGORITHMS, RustdocJsonFormatVersion};
use docs_rs_rustwide::{
    BUILDER_VERSION, BuildEnvironment, ReleaseBuildResult, StepResultExt as _, TargetBuildResult,
    ToolchainExt as _, utils::copy_dir_all,
};
use docs_rs_storage::{
    ArchiveStatistics, AsyncStorage, Storage, compress, rustdoc_archive_path, rustdoc_json_path,
    source_archive_path,
};
use docs_rs_types::{
    BuildStatus, ByteSize, CompressionAlgorithm, CrateId, KrateName, ReleaseId, Version,
};
use docs_rs_utils::{Handle, RUSTDOC_STATIC_STORAGE_PREFIX, spawn_blocking};
use futures_util::future::try_join_all;
use regex::Regex;
use rustwide::{Crate, SandboxStatistics, Toolchain};
use std::{
    collections::HashSet,
    fs::{self, File},
    io::BufReader,
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::task::AbortHandle;
use tracing::{debug, error, info, info_span, instrument, warn};

async fn get_configured_toolchain(conn: &mut sqlx::PgConnection) -> Result<Toolchain> {
    let Some(name) = get_config::<String>(conn, ConfigName::Toolchain).await? else {
        return Ok(Toolchain::default());
    };

    // If the toolchain is all hex, assume it references an artifact from
    // CI, for instance an `@bors try` build.
    let re = Regex::new(r"^[a-fA-F0-9]+$").unwrap();
    if re.is_match(&name) {
        debug!("using CI build {}", &name);
        Ok(Toolchain::ci(&name, false))
    } else {
        debug!("using toolchain {}", &name);
        Ok(Toolchain::dist(&name))
    }
}

/// Keep `last_ping` of a build server's row fresh while the builder lives.
///
/// The row stays after shutdown, so a stale `last_ping` marks a stopped server.
///
/// A missing row is logged on every ping; restarting the build server recreates it.
async fn ping_build_server(pool: Pool, name: String) {
    let mut interval = tokio::time::interval(std::time::Duration::from_secs(60));
    loop {
        interval.tick().await;
        let result = async {
            let mut conn = pool.get_async().await?;
            BuildServerReport::ping(&mut conn, &name).await
        }
        .await;
        match result {
            Ok(true) => {}
            Ok(false) => warn!(name, "build server row is missing, ping has no effect"),
            Err(err) => error!(?err, "could not update build server ping"),
        }
    }
}

pub struct RustwideBuilder {
    environment: BuildEnvironment,
    runtime: Handle,
    config: Arc<Config>,
    db: Pool,
    blocking_storage: Arc<Storage>,
    storage: Arc<AsyncStorage>,
    registry_api: Arc<RegistryApi>,
    registry_config: Arc<docs_rs_registry_api::Config>,
    repository_stats: Arc<RepositoryStatsUpdater>,
    /// Background tasks that live as long as the builder, aborted on drop.
    background_tasks: Vec<AbortHandle>,
    pub(crate) builder_metrics: Arc<BuilderMetrics>,
}

impl Drop for RustwideBuilder {
    fn drop(&mut self) {
        for task in &self.background_tasks {
            task.abort();
        }
    }
}

/// Completed build and source data needed to publish a release.
/// Publish before another build cleans up the environment's artifact directory.
struct BuiltRelease {
    result: ReleaseBuildResult,
    statistics: SandboxStatistics,
    source_dir: tempfile::TempDir,
    source_stats: ArchiveStatistics,
}

impl RustwideBuilder {
    pub fn init(config: Arc<Config>, context: &Context) -> Result<Self> {
        let runtime: Handle = context.runtime().clone().into();

        let toolchain = runtime.block_on(async {
            let mut conn = context.pool()?.get_async().await?;
            get_configured_toolchain(&mut conn).await
        })?;

        let environment = BuildEnvironment::builder(config.rustwide_workspace.as_path())
            .toolchain(toolchain)
            .running_inside_docker(config.inside_docker)
            .sandbox_image(config.docker_image.clone().unwrap_or_default())
            .wait_for_workspace_lock(cfg!(test))
            .fast_init(cfg!(test))
            .workspace_reinitialization_interval(config.build_workspace_reinitialization_interval)
            .toolchain_update_interval(config.build_toolchain_update_interval)
            .maybe_cpu_limit(config.build_cpu_limit.clone())
            .docker_runtime(config.docker_runtime)
            .include_default_targets(config.include_default_targets)
            .validate_host_resources(!config.disable_memory_limit)
            .maybe_compiler_metrics_collection_path(config.compiler_metrics_collection_path.clone())
            .default_limits(Limits::from_config(&config.build_limits))
            .build()?;

        let mut builder = RustwideBuilder {
            environment,
            config: config.clone(),
            db: context.pool()?.clone(),
            runtime,
            blocking_storage: context.blocking_storage()?.clone(),
            storage: context.storage()?.clone(),
            registry_api: context.registry_api()?.clone(),
            registry_config: context.config().registry_api()?.clone(),
            repository_stats: context.repository_stats()?.clone(),
            background_tasks: Vec::new(),
            builder_metrics: BuilderMetrics::new(context.meter_provider()).into(),
        };
        // report initial info for the build server, and keep it alive
        if let Some(name) = &config.name {
            builder.report_build_server_info();
            let task = builder
                .runtime
                .as_handle()
                .spawn(ping_build_server(builder.db.clone(), name.clone()));
            builder.background_tasks.push(task.abort_handle());
        }
        Ok(builder)
    }

    /// Store this build server's current rustc version and sandbox image, creating its row if
    /// needed, and refresh its `last_ping`.
    ///
    /// Does nothing without a configured build server name.
    /// Call whenever the rustc version or image may have changed.
    ///
    /// This is only informational, so failures are logged and never stop the builder.
    fn report_build_server_info(&self) {
        let Some(name) = &self.config.name else {
            return;
        };
        let generate_and_send = || -> Result<()> {
            let rustc_version = self.environment.rustc_version()?;
            let image = self.environment.sandbox_image_name();

            // only informational, and new, the rest of the report is still worth sending
            let labels = self
                .environment
                .sandbox_image_labels()
                .inspect_err(|err| {
                    error!(
                        ?err,
                        name,
                        ?image,
                        "could not read the sandbox image labels"
                    )
                })
                .unwrap_or_default();

            let report = BuildServerReport::builder(name)
                .rustc_version(rustc_version)
                .maybe_sandbox_image(image)
                .maybe_sandbox_image_revision(labels.revision)
                .maybe_sandbox_image_repository(labels.repository)
                .build();
            self.runtime.block_on(async {
                let mut conn = self.db.get_async().await?;
                report.send(&mut conn).await
            })
        };

        if let Err(err) = generate_and_send() {
            error!(?err, name, "could not report build server info");
        }
    }

    /// Perform interval-based workspace and toolchain maintenance.
    ///
    /// This is the entry point used by the long-running build queue. When a
    /// compiler update is detected, its shared rustdoc files are published
    /// before another release is built.
    #[instrument(skip(self))]
    pub fn perform_maintenance(&mut self) -> Result<()> {
        let toolchain_changed = self.sync_configured_toolchain()?;
        let maintenance = self.environment.perform_maintenance()?;
        if toolchain_changed || maintenance.workspace_refreshed || maintenance.toolchain_updated {
            self.report_build_server_info();
        }
        self.publish_essential_files_if_needed(maintenance.toolchain_updated)
    }

    /// Force a toolchain update and publish new shared rustdoc files when needed.
    #[instrument(skip_all)]
    pub fn update_toolchain_and_add_essential_files(&mut self) -> Result<()> {
        let toolchain_changed = self.sync_configured_toolchain()?;
        let updated = self
            .environment
            .update_toolchain()
            .context("downloading new toolchain failed")?;
        if toolchain_changed || updated {
            self.report_build_server_info();
        }

        debug!(updated, "toolchain update check complete");
        self.publish_essential_files_if_needed(updated)
    }

    /// Returns whether the selected toolchain changed.
    fn sync_configured_toolchain(&mut self) -> Result<bool> {
        let toolchain = self.runtime.block_on(async {
            let mut conn = self.db.get_async().await?;
            get_configured_toolchain(&mut conn).await
        })?;
        let changed = self.environment.toolchain() != &toolchain;
        if changed {
            self.environment.set_toolchain(toolchain)?;
        }
        Ok(changed)
    }

    fn publish_essential_files_if_needed(&mut self, toolchain_updated: bool) -> Result<()> {
        let rustc_version = self.environment.rustc_version()?;
        let published = self.runtime.block_on(async {
            let mut conn = self.db.get_async().await?;
            sqlx::query_scalar!(
                r#"SELECT EXISTS(SELECT 1 FROM essential_files WHERE rustc_version = $1) AS "exists!""#,
                rustc_version as _,
            )
            .fetch_one(&mut *conn)
            .await
            .map_err(Error::from)
        })?;

        // A toolchain update can succeed while publishing its essential files fails.
        // The next check then reports no update, so also check whether this version was
        // recorded, which only happens after successful publication. Keyed by version
        // (not builder), so builders on different toolchains don't trigger each other.
        if toolchain_updated || !published {
            debug!(
                toolchain_updated,
                published, %rustc_version, "publishing essential files"
            );
            self.add_essential_files()
                .context("adding essential files after toolchain maintenance")?;
        }
        Ok(())
    }

    #[instrument(skip(self))]
    fn get_limits(&self, krate: &KrateName) -> Result<Limits> {
        self.runtime.block_on({
            let db = self.db.clone();
            let config = self.config.clone();
            async move {
                let mut conn = db.get_async().await?;
                Limits::for_crate(&config.build_limits, &mut conn, krate).await
            }
        })
    }

    pub fn add_essential_files(&mut self) -> Result<()> {
        let rustc_version = self.environment.rustc_version()?;
        info!("building a dummy crate to get essential files");
        let rustdoc_static_dir = self.environment.build_essential_files()?.into_inner();

        self.runtime.block_on(async {
            self.storage
                .store_all(RUSTDOC_STATIC_STORAGE_PREFIX, &rustdoc_static_dir)
                .await?;

            let mut conn = self.db.get_async().await?;
            sqlx::query!(
                "INSERT INTO essential_files (rustc_version) VALUES ($1)
                 ON CONFLICT (rustc_version) DO UPDATE SET published_at = NOW()",
                rustc_version as _,
            )
            .execute(&mut *conn)
            .await?;
            anyhow::Ok(())
        })?;
        Ok(())
    }

    #[instrument(skip(self))]
    pub fn build_package(
        &mut self,
        name: &KrateName,
        version: &Version,
    ) -> Result<BuildPackageSummary> {
        let (crate_id, release_id, build) = self.runtime.block_on(async {
            let mut conn = self.db.get_async().await?;
            let crate_id = initialize_crate(&mut conn, name).await?;
            let release_id = initialize_release(&mut conn, crate_id, version).await?;
            let build = AnyBuild::start(&mut conn, release_id, self.config.name.as_deref()).await?;
            Ok::<_, Error>((crate_id, release_id, build))
        })?;

        match self.build_release(name, version) {
            Ok(Some(release)) => self
                .publish_release(name, version, crate_id, release_id, build, release)
                .map(|(_, summary)| summary),
            Ok(None) => self.finish_uncompiled_build(build, Ok(())),
            Err(err) => self.finish_uncompiled_build(build, Err(err)),
        }
    }

    fn finish_uncompiled_build(
        &self,
        build: Build<InProgress>,
        result: Result<()>,
    ) -> Result<BuildPackageSummary> {
        self.runtime.block_on(async {
            let mut conn = self.db.get_async().await?;
            match result {
                Ok(()) => {
                    // A blacklisted release has no compiler results. Close the
                    // attempt rather than leaving it in progress indefinitely.
                    build.fail_early().save(&mut conn).await?;
                    Ok(BuildPackageSummary {
                        successful: false,
                        should_reattempt: false,
                    })
                }
                Err(err) => {
                    let error = RustwideBuildError::Other(err);
                    build.fail_early().error(&error).save(&mut conn).await?;
                    Ok(BuildPackageSummary {
                        successful: false,
                        should_reattempt: true,
                    })
                }
            }
        })
    }

    #[instrument(skip(self))]
    fn build_release(
        &mut self,
        name: &KrateName,
        version: &Version,
    ) -> Result<Option<BuiltRelease>> {
        info!("building package {} {}", name, version);

        let is_blacklisted = self.runtime.block_on(async {
            let mut conn = self.db.get_async().await?;

            let is_blacklisted = is_blacklisted(&mut conn, name).await?;

            Ok::<_, Error>(is_blacklisted)
        })?;

        if is_blacklisted {
            info!("skipping build of {}, crate has been blacklisted", name);
            return Ok(None);
        }

        let limits = self.get_limits(name)?;
        let krate = Crate::sparse_registry(
            self.registry_config.sparse_index_host.clone(),
            name.as_str(),
            &version.to_string(),
        )?;

        fs::create_dir_all(&self.config.temp_dir)?;
        let source_dir = tempfile::tempdir_in(&self.config.temp_dir)?;

        let fetched = self
            .environment
            .release(&krate)
            .directory_label(format!("{name}-{version}"))
            .limits(limits)
            .fetch()?;
        fetched.copy_source_to(source_dir.path())?;

        let source_stats = self.runtime.block_on(
            self.storage
                .store_all_in_archive(&source_archive_path(name, version), &source_dir),
        )?;

        // run the actual doc-build (coverage, json, html, for all configured targets)
        let full_build_result = fetched.run(|build| Ok(build.build_docs()))?;

        Ok(Some(BuiltRelease {
            statistics: full_build_result.statistics().clone(),
            result: full_build_result.into_inner(),
            source_dir,
            source_stats,
        }))
    }

    /// Publish completed artifacts, logs, and release metadata. Sources are already archived.
    #[instrument(skip(self, release))]
    #[allow(clippy::too_many_arguments)]
    fn publish_release(
        &self,
        name: &KrateName,
        version: &Version,
        crate_id: CrateId,
        release_id: ReleaseId,
        mut build: Build<InProgress>,
        release: BuiltRelease,
    ) -> Result<(Build<Finished>, BuildPackageSummary)> {
        let BuiltRelease {
            result: release_build_result,
            statistics: build_statistics,
            source_dir,
            source_stats,
        } = release;
        let rustc_version = match self.environment.rustc_version() {
            Ok(version) => version,
            Err(err) => {
                let error = RustwideBuildError::Other(err);
                self.runtime.block_on(async {
                    let mut conn = self.db.get_async().await?;
                    build.fail_early().error(&error).save(&mut conn).await
                })?;
                return Err(error.into());
            }
        };
        let docsrs_version = format!("docsrs {BUILDER_VERSION}");
        let build_succeeded = release_build_result.build_succeeded();
        let memory_peak = build_statistics.memory_peak_bytes().map(ByteSize::b);
        let build_error = release_build_result
            .default_target()
            .documentation()
            .as_inner()
            .err()
            .map(CompletionError::new);
        let mut documentation_stats = None;
        let result = (|| -> Result<bool> {
            let local_storage = tempfile::tempdir_in(&self.config.temp_dir)?;
            let mut algs = HashSet::from([source_stats.alg]);
            let cargo_metadata = release_build_result.cargo_metadata();

            if release_build_result
                .targets()
                .any(|t| t.regenerate_lockfile().is_some())
            {
                self.builder_metrics.lockfile_regenerated.add(1, &[]);
            }

            let build_succeeded = release_build_result.build_succeeded();
            let has_docs = release_build_result.has_docs();
            let default_target = release_build_result.default_target().target().to_string();

            let mut successful_targets = Vec::new();
            documentation_stats = if has_docs {
                copy_target_docs(release_build_result.default_target(), local_storage.path())?;
                successful_targets.push(default_target.clone());

                for target in release_build_result.other_targets() {
                    if target.documentation_succeeded() {
                        copy_target_docs(target, local_storage.path())?;
                        successful_targets.push(target.target().to_string());
                    }
                }

                let doc_stats = self.runtime.block_on(self.storage.store_all_in_archive(
                    &rustdoc_archive_path(name, version),
                    local_storage.path(),
                ))?;
                self.builder_metrics
                    .record_documentation_size(doc_stats.original_size);
                algs.insert(doc_stats.alg);
                Some(doc_stats)
            } else {
                None
            };

            info!("uploading build logs...");

            // NOTE: right now we only upload logs for the html build & the json build.
            // The new library also collects logs from all other steps, I didn't dig into
            // if these would be useful for crate developers at all, and leave them as they
            // are right now.
            let logs = release_build_result.targets().flat_map(|target| {
                [
                    (
                        BuildLogKind::Html,
                        target.documentation().log(),
                        target.documentation_succeeded(),
                    ),
                    (
                        BuildLogKind::Json,
                        target.rustdoc_json().log(),
                        target.rustdoc_json().is_ok(),
                    ),
                ]
                .into_iter()
                .filter_map(move |(kind, log, successful)| {
                    log.map(|log| {
                        NewBuildLog::builder()
                            .target(target.target())
                            .kind(kind)
                            .log(log)
                            .successful(successful)
                            .build()
                    })
                })
            });
            let mut async_conn = self.runtime.block_on(self.db.get_async())?;
            self.runtime.block_on(build.publish_build_logs(
                &mut async_conn,
                &self.storage,
                logs,
            ))?;

            self.publish_json(name, version, &release_build_result);

            if build_succeeded {
                self.builder_metrics.successful_builds.add(1, &[]);
            } else if cargo_metadata.root().is_library() {
                self.builder_metrics.failed_builds.add(1, &[]);
            } else {
                self.builder_metrics.non_library_builds.add(1, &[]);
            }

            let release_data = match self
                .runtime
                .block_on(self.registry_api.get_release_data(name, version))
            {
                Ok(data) => data,
                Err(err) => {
                    error!(%name, %version, ?err, "could not fetch releases-data");
                    None
                }
            }
            .unwrap_or_else(ReleaseData::dummy);

            let cargo_metadata = cargo_metadata.root();
            let repository = self.get_repo(cargo_metadata)?;
            let current_release_build_status = self.runtime.block_on(
                sqlx::query_scalar!(
                    r#"
                    SELECT build_status AS "build_status: BuildStatus"
                    FROM release_build_status
                    WHERE rid = $1
                    "#,
                    release_id.0,
                )
                .fetch_optional(&mut *async_conn),
            )?;

            if !build_succeeded && current_release_build_status == Some(BuildStatus::Success) {
                info!(
                    "build was unsuccessful, but the release was already successfully built in the past. Skipping release record update."
                );
                return Ok(false);
            }

            let has_examples = source_dir.path().join("examples").is_dir();
            self.runtime.block_on(finish_release(
                &mut async_conn,
                crate_id,
                release_id,
                cargo_metadata,
                source_dir.path(),
                &default_target,
                successful_targets,
                &release_data,
                has_docs,
                has_examples,
                algs,
                repository,
                source_stats.original_size,
                source_stats.file_count,
            ))?;

            if let Some(repository_id) = repository {
                self.runtime.block_on(workspaces::update_repository_stats(
                    &mut async_conn,
                    repository_id,
                ))?;
            }

            if let Ok(Some(doc_coverage)) =
                release_build_result.default_target().coverage().as_inner()
            {
                self.runtime.block_on(add_doc_coverage(
                    &mut async_conn,
                    release_id,
                    *doc_coverage,
                ))?;
            }

            match self
                .runtime
                .block_on(self.registry_api.get_crate_data(name))
            {
                Ok(crate_data) => self.runtime.block_on(update_crate_data_in_database(
                    &mut async_conn,
                    name,
                    &crate_data,
                ))?,
                Err(err) => {
                    error!(%name, %version, ?err, "could not fetch crate & owner data");
                }
            }

            if build_succeeded {
                for prefix in &["rustdoc", "sources"] {
                    let prefix = format!("{prefix}/{name}/{version}/");
                    debug!("cleaning old storage folder {}", prefix);
                    self.blocking_storage.delete_prefix(&prefix)?;
                }
            }

            self.runtime.block_on(async move {
                drop(async_conn);
            });
            local_storage.close()?;
            Ok(build_succeeded)
        })();
        let (successful, should_reattempt, error) = match result {
            Ok(successful) => (successful, false, build_error),
            Err(err) => (
                false,
                true,
                Some(CompletionError::new(&RustwideBuildError::Other(err))),
            ),
        };
        let finished = self.runtime.block_on(async {
            let mut conn = self.db.get_async().await?;
            build
                .finish()
                .rustc_version(&rustc_version)
                .docsrs_version(&docsrs_version)
                .successful(build_succeeded && !should_reattempt)
                .maybe_documentation_size(documentation_stats.as_ref().map(|s| s.original_size))
                .maybe_documentation_file_count(documentation_stats.as_ref().map(|s| s.file_count))
                .maybe_memory_peak(memory_peak)
                .maybe_error(error.as_ref())
                .save(&mut conn)
                .await
        })?;
        Ok((
            finished,
            BuildPackageSummary {
                successful,
                should_reattempt,
            },
        ))
    }

    #[instrument(skip(self, release))]
    fn publish_json(&self, name: &KrateName, version: &Version, release: &ReleaseBuildResult) {
        info!("uploading rustdoc json files...");

        for (target, json) in release.targets().filter_map(|target_result| {
            target_result
                .rustdoc_json()
                .as_ref()
                .ok()
                .map(|result| (target_result.target(), result))
        }) {
            let json = json.value();
            if let Err(err) = json.format_version().and_then(|format_version| {
                self.runtime.block_on(try_join_all(
                    RUSTDOC_JSON_COMPRESSION_ALGORITHMS.iter().map(|algorithm| {
                        self.upload_json_output(
                            name,
                            version,
                            target,
                            format_version,
                            *algorithm,
                            json.path().to_owned(),
                        )
                    }),
                ))?;
                Ok(())
            }) {
                error!(
                    target,
                    ?err,
                    "could not publish rustdoc JSON; continuing release"
                );
            }
        }
    }

    #[instrument(skip(self))]
    async fn upload_json_output(
        &self,
        name: &KrateName,
        version: &Version,
        target: &str,
        format_version: RustdocJsonFormatVersion,
        alg: CompressionAlgorithm,
        json_filename: PathBuf,
    ) -> Result<()> {
        let json_file_size = json_filename.metadata()?.len();
        let compressed_json = spawn_blocking(move || {
            let compress_span = info_span!(
                "compress_json",
                file_size = json_file_size,
                algorithm = %alg
            );
            let _span = compress_span.enter();

            let compressed = compress(BufReader::new(File::open(&json_filename)?), alg)?;
            Ok(Bytes::from(compressed))
        })
        .await?;

        try_join_all(
            [
                rustdoc_json_path(name, version, target, format_version, Some(alg)),
                rustdoc_json_path(
                    name,
                    version,
                    target,
                    RustdocJsonFormatVersion::Latest,
                    Some(alg),
                ),
            ]
            .map(|path| {
                let compressed_json = compressed_json.clone();
                async move {
                    self.storage
                        .store_one_uncompressed(&path, compressed_json)
                        .await
                }
            }),
        )
        .await?;

        Ok(())
    }

    fn get_repo(&self, metadata: &MetadataPackage) -> Result<Option<i32>> {
        self.runtime
            .block_on(self.repository_stats.load_repository(metadata))
    }
}

#[instrument(skip(result))]
fn copy_target_docs(result: &TargetBuildResult, destination: &Path) -> Result<()> {
    let Ok(source) = result.documentation().as_inner() else {
        bail!("documentation build was unsuccessful, can't copy docs");
    };

    let destination = if result.is_default() {
        destination.to_owned()
    } else {
        destination.join(result.target())
    };

    info!(
        target= %result.target(),
        is_default = %result.is_default(),
        source = %source.path().display(),
        destination = %destination.display(),
        "copying documentation"
    );
    // Only the outermost context ends up in the public build error, and the copy
    // error contains host paths.
    copy_dir_all(source, destination, |_| {}).context("couldn't copy documentation for publication")
}

#[cfg(test)]
mod tests {
    mod publication_tests;

    use super::*;
    use crate::testing::{TestEnvironment, TestEnvironmentExt as _};
    use docs_rs_database::service_config::{remove_config, set_config};
    use docs_rs_registry_api::ReleaseData;
    use docs_rs_rustwide::{DUMMY_CRATE_NAME, DUMMY_CRATE_VERSION};
    use docs_rs_types::{BuildStatus, CompressionAlgorithm, ReleaseId, Version, testing::V0_1};
    use docs_rs_utils::block_on_async_with_conn;
    use docsrs_metadata::DEFAULT_TARGETS;
    use pretty_assertions::assert_eq;
    use std::{collections::BTreeMap, iter};

    /// Serve a dependency-free package through the same registry used for release metadata.
    fn mock_package(
        env: &TestEnvironment,
        name: &KrateName,
        version: &Version,
        source_file: Option<&str>,
        source: &str,
    ) -> Result<()> {
        mock_package_with_manifest(env, name, version, source_file, source, "", true, &[])
    }

    /// `extra_files` are added to the crate as `(path relative to the crate root, content)`.
    #[allow(clippy::too_many_arguments)]
    fn mock_package_with_manifest(
        env: &TestEnvironment,
        name: &KrateName,
        version: &Version,
        source_file: Option<&str>,
        source: &str,
        manifest: &str,
        index: bool,
        extra_files: &[(&str, &str)],
    ) -> Result<()> {
        let root = tempfile::tempdir()?;
        if let Some(source_file) = source_file {
            fs::write(
                root.path().join("Cargo.toml"),
                format!(
                    "[package]\nname = \"{name}\"\nversion = \"{version}\"\nedition = \"2024\"\n{manifest}"
                ),
            )?;
            fs::create_dir(root.path().join("src"))?;
            fs::write(root.path().join("src").join(source_file), source)?;
        }
        for (path, content) in extra_files {
            let path = root.path().join(path);
            fs::create_dir_all(path.parent().expect("always has a parent"))?;
            fs::write(path, content)?;
        }
        let archive =
            docs_rs_crate_archive::testing::create_source_tarball(name, version, root.path())?;
        env.runtime().block_on(async {
            env.test_registry()
                .mock_download(name, version, archive)
                .await;
            // Fetch-stage failures never reach the release metadata lookup.
            if source_file.is_some() && index {
                env.test_registry()
                    .mock_index_response(
                        name,
                        [serde_json::json!({
                            "name": name.as_str(), "vers": version.to_string(),
                            "deps": [], "cksum": "0".repeat(64), "features": {}, "yanked": false,
                            "pubtime": "2020-01-01T00:00:00Z"
                        })],
                    )
                    .await;
            }
        });
        Ok(())
    }

    const BUILD_SERVER_NAME: &str = "test-builder";

    /// A builder registered as [`BUILD_SERVER_NAME`], `configure` can change the config first.
    fn named_builder(
        configure: impl FnOnce(&mut Config),
    ) -> Result<(TestEnvironment, RustwideBuilder)> {
        use docs_rs_config::AppConfig as _;

        let mut config = Config::test_config()?;
        config.name = Some(BUILD_SERVER_NAME.into());
        configure(&mut config);
        let env = TestEnvironment::builder().config(config).build()?;
        let builder = env.build_builder()?;
        Ok((env, builder))
    }

    #[test]
    #[ignore]
    fn build_server_info_is_reported() -> Result<()> {
        let (env, builder) = named_builder(|_| {})?;

        let fetch = || -> Result<BuildServerReport> {
            fetch_build_server(&env)?.context("missing build server row")
        };

        // init registers the row
        let report = fetch()?;
        assert_eq!(report.rustc_version, builder.environment.rustc_version()?);
        assert_eq!(
            report.sandbox_image,
            builder.environment.sandbox_image_name()
        );
        let labels = builder.environment.sandbox_image_labels()?;
        assert_eq!(report.sandbox_image_revision, labels.revision);
        assert_eq!(report.sandbox_image_repository, labels.repository);

        // reporting again repairs stale data and refreshes the ping
        let hour_ago = report.last_ping - std::time::Duration::from_secs(3600);
        block_on_async_with_conn!(env, |mut conn| async {
            let mut old = BuildServerReport::new(
                BUILD_SERVER_NAME,
                "rustc 1.0.0-nightly (abcdef123 2015-01-01)".parse()?,
                None,
            );
            old.last_ping = hour_ago;
            old.send(conn).await
        })?;
        let stale = fetch()?;
        assert_ne!(stale.rustc_version, report.rustc_version);

        builder.report_build_server_info();
        let repaired = fetch()?;
        assert_eq!(repaired.rustc_version, report.rustc_version);
        assert_eq!(repaired.sandbox_image, report.sandbox_image);
        assert_eq!(
            repaired.sandbox_image_revision,
            report.sandbox_image_revision
        );
        assert_eq!(
            repaired.sandbox_image_repository,
            report.sandbox_image_repository
        );
        assert!(repaired.last_ping > stale.last_ping);

        Ok(())
    }

    fn fetch_build_server(env: &TestEnvironment) -> Result<Option<BuildServerReport>> {
        block_on_async_with_conn!(env, |mut conn| async {
            BuildServerReport::fetch(conn, BUILD_SERVER_NAME).await
        })
    }

    fn delete_build_server_row(env: &TestEnvironment) -> Result<()> {
        block_on_async_with_conn!(env, |mut conn| async {
            BuildServerReport::delete(conn, BUILD_SERVER_NAME).await?;
            Ok(())
        })
    }

    #[test]
    #[ignore]
    fn labelled_sandbox_image_reports_its_commit() -> Result<()> {
        // published by crates-build-env#214, the first image with OCI labels
        let image = "ghcr.io/rust-lang/crates-build-env/linux-micro:sha-15458c1";
        let (env, _builder) = named_builder(|config| {
            config.docker_image =
                Some(docs_rs_rustwide::SandboxImageSource::local_or_remote(image));
        })?;

        let report = fetch_build_server(&env)?.context("missing build server row")?;
        assert_eq!(
            report.sandbox_image_revision.as_deref(),
            Some("15458c19cf5eeadd48989c35dac7cd3664360390")
        );
        assert_eq!(
            report.sandbox_image_repository.as_deref(),
            Some("https://github.com/rust-lang/crates-build-env")
        );
        assert_eq!(report.sandbox_image_revision_short(), Some("15458c1"));
        assert_eq!(
            report
                .sandbox_image_commit_url()
                .map(String::from)
                .as_deref(),
            Some(
                "https://github.com/rust-lang/crates-build-env/commit/15458c19cf5eeadd48989c35dac7cd3664360390"
            )
        );

        Ok(())
    }

    #[test]
    #[ignore]
    fn toolchain_switch_recreates_the_build_server_row() -> Result<()> {
        let (env, mut builder) = named_builder(|_| {})?;
        assert!(fetch_build_server(&env)?.is_some());

        let set_toolchain = |name: Option<&str>| {
            block_on_async_with_conn!(env, |mut conn| async {
                match name {
                    Some(name) => set_config(conn, ConfigName::Toolchain, name).await,
                    None => remove_config(conn, ConfigName::Toolchain).await,
                }
            })
        };

        set_toolchain(Some("stable"))?;
        delete_build_server_row(&env)?;
        // publishing the essential files fails on stable, after the report
        let _ = builder.perform_maintenance();
        assert!(fetch_build_server(&env)?.is_some(), "perform_maintenance");

        set_toolchain(None)?;
        delete_build_server_row(&env)?;
        builder.update_toolchain_and_add_essential_files()?;
        assert!(
            fetch_build_server(&env)?.is_some(),
            "update_toolchain_and_add_essential_files"
        );

        Ok(())
    }

    #[test]
    #[ignore]
    fn workspace_refresh_recreates_the_build_server_row() -> Result<()> {
        // every maintenance run refreshes the workspace
        let (env, mut builder) = named_builder(|config| {
            config.build_workspace_reinitialization_interval = docs_rs_types::Duration::ZERO;
        })?;

        delete_build_server_row(&env)?;
        builder.perform_maintenance()?;
        assert!(fetch_build_server(&env)?.is_some());

        Ok(())
    }

    #[test]
    #[ignore]
    fn no_build_server_name_reports_nothing() -> Result<()> {
        let (env, _builder) = named_builder(|config| config.name = None)?;

        let servers = block_on_async_with_conn!(env, |mut conn| async {
            BuildServerReport::list_active(conn).await
        })?;
        assert!(servers.is_empty());

        Ok(())
    }

    #[test]
    #[ignore]
    fn test_build_crate() -> Result<()> {
        let env = TestEnvironment::new()?;

        let crate_ = &*DUMMY_CRATE_NAME;
        let crate_path = crate_.as_str().replace('-', "_");
        let version = DUMMY_CRATE_VERSION;
        let default_target = "x86_64-unknown-linux-gnu";
        mock_package(
            &env,
            crate_,
            &version,
            Some("lib.rs"),
            "pub fn example() {}",
        )?;

        let storage = env.blocking_storage()?;
        let old_rustdoc_file = format!("rustdoc/{crate_}/{version}/some_doc_file");
        let old_source_file = format!("sources/{crate_}/{version}/some_source_file");
        storage.store_one(&old_rustdoc_file, Vec::new())?;
        storage.store_one(&old_source_file, Vec::new())?;

        let mut builder = env.build_builder()?;
        assert!(builder.build_package(crate_, &version)?.successful);

        // check release record in the db (default and other targets)
        let row = block_on_async_with_conn!(env, |mut conn| async {
            sqlx::query!(
                r#"SELECT
                        r.rustdoc_status,
                        r.default_target,
                        r.doc_targets,
                        r.source_size as "source_size!",
                        r.source_file_count as "source_file_count!",
                        cov.total_items,
                        b.id as build_id,
                        b.build_status::TEXT as build_status,
                        b.docsrs_version,
                        b.rustc_version,
                        b.documentation_size,
                        b.documentation_file_count,
                        b.memory_peak,
                        (
                            SELECT array_agg(row(bl.log_filename, bl.success))
                            FROM (
                                SELECT log_filename, success
                                FROM builds_logs
                                WHERE builds_logs.build_id = b.id
                                ORDER BY id
                            ) bl
                        ) AS "logs: Vec<(String, bool)>"
                    FROM
                        crates as c
                        INNER JOIN releases AS r ON c.id = r.crate_id
                        INNER JOIN builds as b ON r.id = b.rid
                        LEFT OUTER JOIN doc_coverage AS cov ON r.id = cov.release_id
                    WHERE
                        c.name = $1 AND
                        r.version = $2"#,
                crate_ as _,
                version as _,
            )
            .fetch_one(&mut *conn)
            .await
            .map_err(Into::into)
        })?;

        assert_eq!(row.rustdoc_status, Some(true));
        assert_eq!(row.default_target, Some(default_target.into()));
        assert!(row.total_items.is_some());
        assert!(!row.docsrs_version.unwrap().is_empty());
        assert!(!row.rustc_version.unwrap().is_empty());
        assert_eq!(row.build_status.unwrap(), "success");
        assert!(row.source_size > 0);
        assert!(row.source_file_count > 0);
        assert!(row.documentation_size.unwrap() > 0);
        assert!(row.documentation_file_count.unwrap() > 0);
        assert!(row.memory_peak.unwrap() > 10 * 1024 * 1024); // 10 MiB, in my test it was > 100 MiB
        let mut logs = row.logs.unwrap();
        logs.sort();
        let mut expected: Vec<_> = [
            "x86_64-unknown-linux-gnu",
            "i686-pc-windows-msvc",
            "aarch64-unknown-linux-gnu",
            "x86_64-pc-windows-msvc",
            "aarch64-apple-darwin",
        ]
        .into_iter()
        .flat_map(|target| {
            [
                (format!("{target}.txt"), true),
                (format!("{target}_json.txt"), true),
            ]
        })
        .collect();
        expected.sort();

        assert_eq!(logs, expected);
        for (filename, _) in &logs {
            assert!(storage.exists(&format!("build-logs/{}/{filename}", row.build_id))?);
        }

        let mut targets: Vec<String> = row
            .doc_targets
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_owned())
            .collect();
        targets.sort();

        let _runtime = env.runtime();
        // FIXME: do we want to keep these tests? how to emulate it?
        // or move this to "integration tests" on the crate level?
        // let web = runtime.block_on(env.web_app());

        // old rustdoc & source files are gone
        assert!(!storage.exists(&old_rustdoc_file)?);
        assert!(!storage.exists(&old_source_file)?);

        // doc archive exists
        let doc_archive = rustdoc_archive_path(crate_, &version);
        assert!(storage.exists(&doc_archive)?, "{}", doc_archive);

        // source archive exists
        let source_archive = source_archive_path(crate_, &version);
        assert!(storage.exists(&source_archive)?, "{}", source_archive);

        // default target was built and is accessible
        assert!(storage.exists_in_archive(
            &doc_archive,
            None,
            &format!("{crate_path}/index.html"),
        )?);
        // runtime.block_on(web.assert_success(&format!("/{crate_}/{version}/{crate_path}/")))?;

        // source is also packaged
        assert!(storage.exists_in_archive(&source_archive, None, "src/lib.rs",)?);
        // runtime.block_on(
        //     web.assert_success(&format!("/crate/{crate_}/{version}/source/src/lib.rs")),
        // )?;
        assert!(!storage.exists_in_archive(
            &doc_archive,
            None,
            &format!("{default_target}/{crate_path}/index.html"),
        )?);

        let _default_target_url = format!("/{crate_}/{version}/{default_target}/{crate_path}/");
        // runtime.block_on(web.assert_redirect(
        //     &default_target_url,
        //     &format!("/{crate_}/{version}/{crate_path}/"),
        // ))?;

        // Non-dist toolchains only have a single target, and of course
        // if include_default_targets is false we won't have this full list
        // of targets.
        if builder.environment.toolchain().as_dist().is_some()
            && env.config().include_default_targets
        {
            assert_eq!(
                targets,
                vec![
                    "aarch64-apple-darwin",
                    "aarch64-unknown-linux-gnu",
                    "i686-pc-windows-msvc",
                    "x86_64-pc-windows-msvc",
                    "x86_64-unknown-linux-gnu",
                ]
            );

            // other targets too
            for target in DEFAULT_TARGETS {
                for alg in RUSTDOC_JSON_COMPRESSION_ALGORITHMS {
                    // check if rustdoc json files exist for all targets
                    let path = rustdoc_json_path(
                        crate_,
                        &version,
                        target,
                        RustdocJsonFormatVersion::Latest,
                        Some(*alg),
                    );
                    assert!(storage.exists(&path)?);

                    let ext = alg.file_extension();

                    let json_prefix = format!("rustdoc-json/{crate_}/{version}/{target}/");
                    let mut json_files: Vec<_> = storage
                        .list_prefix(&json_prefix)
                        .filter_map(|res| res.ok())
                        .map(|f| f.strip_prefix(&json_prefix).unwrap().to_owned())
                        .collect();
                    json_files.retain(|f| f.ends_with(&format!(".json.{ext}")));
                    json_files.sort();
                    assert!(json_files[0].starts_with(&format!("empty-library_1.0.0_{target}_")));
                    assert!(json_files[0].ends_with(&format!(".json.{ext}")));
                    assert_eq!(
                        json_files[1],
                        format!("empty-library_1.0.0_{target}_latest.json.{ext}")
                    );
                    let mut contents = Vec::new();
                    for filename in &json_files {
                        let blob = env
                            .runtime()
                            .block_on(env.storage()?.get(&format!("{json_prefix}{filename}")))?;
                        let bytes =
                            docs_rs_storage::decompress(&blob.content[..], *alg, usize::MAX)?;
                        let json: serde_json::Value = serde_json::from_slice(&bytes)?;
                        assert!(json["format_version"].is_number());
                        assert!(json["index"].is_object());
                        contents.push(json);
                    }
                    assert_eq!(contents.len(), 2);
                    assert_eq!(contents[0], contents[1]);
                }

                if *target == default_target {
                    continue;
                }
                let target_docs_present = storage.exists_in_archive(
                    &doc_archive,
                    None,
                    &format!("{target}/{crate_path}/index.html"),
                )?;

                let _target_url = format!("/{crate_}/{version}/{target}/{crate_path}/index.html");

                assert!(target_docs_present);
                // runtime.block_on(web.assert_success(&target_url))?;

                assert!(
                    storage
                        .exists(&format!("build-logs/{}/{target}.txt", row.build_id))
                        .unwrap()
                );
            }
        }
        Ok(())
    }

    #[test]
    #[ignore]
    fn test_build_binary_crate() -> Result<()> {
        let env = TestEnvironment::new()?;

        // some binary crate
        let crate_ = KrateName::from_static("heater");
        let version = Version::new(0, 2, 3);
        mock_package(&env, &crate_, &version, Some("main.rs"), "fn main() {}")?;

        let storage = env.blocking_storage()?;
        let old_rustdoc_file = format!("rustdoc/{crate_}/{version}/some_doc_file");
        let old_source_file = format!("sources/{crate_}/{version}/some_source_file");
        storage.store_one(&old_rustdoc_file, Vec::new())?;
        storage.store_one(&old_source_file, Vec::new())?;

        let mut builder = env.build_builder()?;
        assert!(!builder.build_package(&crate_, &version)?.successful);

        // check release record in the db (default and other targets)
        let row = block_on_async_with_conn!(env, |mut conn| async {
            sqlx::query!(
                "SELECT
                        r.rustdoc_status,
                        r.is_library
                    FROM
                        crates as c
                        INNER JOIN releases AS r ON c.id = r.crate_id
                        LEFT OUTER JOIN doc_coverage AS cov ON r.id = cov.release_id
                    WHERE
                        c.name = $1 AND
                        r.version = $2",
                crate_ as _,
                version as _
            )
            .fetch_one(&mut *conn)
            .await
            .map_err(Into::into)
        })?;

        assert_eq!(row.rustdoc_status, Some(false));
        assert_eq!(row.is_library, Some(false));

        // doc archive exists
        let doc_archive = rustdoc_archive_path(&crate_, &version);
        assert!(!storage.exists(&doc_archive)?);

        // source archive exists
        let source_archive = source_archive_path(&crate_, &version);
        assert!(storage.exists(&source_archive)?);

        // old rustdoc & source files still exist
        assert!(storage.exists(&old_rustdoc_file)?);
        assert!(storage.exists(&old_source_file)?);

        Ok(())
    }

    #[test]
    #[ignore]
    fn test_failed_build_with_existing_successful_release() -> Result<()> {
        let env = TestEnvironment::new()?;

        // A failed rebuild must preserve previously published documentation.
        let crate_ = KrateName::from_static("rand");
        let version = Version::new(0, 8, 5);
        mock_package(
            &env,
            &crate_,
            &version,
            Some("lib.rs"),
            "compile_error!(\"build fails\");",
        )?;

        // create a successful release & build in the database
        let release_id = block_on_async_with_conn!(env, |mut conn| async {
            let crate_id = initialize_crate(&mut *conn, &crate_).await?;
            let release_id = initialize_release(&mut *conn, crate_id, &version).await?;
            let build = AnyBuild::start(&mut *conn, release_id, None).await?;
            build
                .finish()
                .rustc_version(&"rustc 1.84.0-nightly (e7c0d2750 2024-10-15)".parse()?)
                .docsrs_version("other-version")
                .successful(true)
                .save(&mut *conn)
                .await?;
            finish_release(
                &mut *conn,
                crate_id,
                release_id,
                &MetadataPackage {
                    name: crate_.as_str().into(),
                    version: version.clone(),
                    id: "".into(),
                    license: None,
                    repository: None,
                    homepage: None,
                    description: None,
                    documentation: None,
                    dependencies: vec![],
                    targets: vec![],
                    readme: None,
                    features: BTreeMap::new(),
                },
                Path::new("/unknown/"),
                "x86_64-unknown-linux-gnu",
                vec![
                    "i686-pc-windows-msvc".into(),
                    "aarch64-unknown-linux-gnu".into(),
                    "aarch64-apple-darwin".into(),
                    "x86_64-pc-windows-msvc".into(),
                    "x86_64-unknown-linux-gnu".into(),
                ],
                &ReleaseData::dummy(),
                true,
                false,
                iter::once(CompressionAlgorithm::Deflate),
                None,
                42usize.into(),
                7,
            )
            .await?;

            Ok(release_id)
        })?;

        fn check_rustdoc_status(env: &TestEnvironment, rid: ReleaseId) -> Result<()> {
            assert_eq!(
                block_on_async_with_conn!(env, |mut conn| async {
                    sqlx::query_scalar!("SELECT rustdoc_status FROM releases WHERE id = $1", rid.0)
                        .fetch_one(&mut *conn)
                        .await
                        .map_err(Into::into)
                })?,
                Some(true)
            );
            Ok(())
        }

        let storage = env.blocking_storage()?;
        let old_docs = tempfile::tempdir()?;
        fs::write(old_docs.path().join("index.html"), "previous documentation")?;
        storage.store_all_in_archive(&rustdoc_archive_path(&crate_, &version), old_docs.path())?;
        let previous_targets = block_on_async_with_conn!(env, |mut conn| async {
            Ok(
                sqlx::query_scalar::<_, Option<sqlx::types::Json<Vec<String>>>>(
                    "SELECT doc_targets FROM releases WHERE id = $1",
                )
                .bind(release_id.0)
                .fetch_one(&mut *conn)
                .await?,
            )
        })?;
        block_on_async_with_conn!(env, |mut conn| async {
            sqlx::query("INSERT INTO doc_coverage (release_id, total_items, documented_items, total_items_needing_examples, items_with_examples) VALUES ($1, 10, 7, 3, 2)")
                .bind(release_id.0).execute(&mut *conn).await?;
            Ok(())
        })?;

        check_rustdoc_status(&env, release_id)?;

        let mut builder = env.build_builder()?;
        assert!(
            // not successful build
            !builder.build_package(&crate_, &version)?.successful
        );

        let row = publication_tests::fetch_build_result(&env, &crate_)?;
        assert_eq!(row.status, BuildStatus::Failure);
        assert_eq!(row.doc_targets, previous_targets);
        assert!(!publication_tests::fetch_build_logs(&env, row.id)?.is_empty());
        assert!(storage.exists_in_archive(
            &rustdoc_archive_path(&crate_, &version),
            None,
            "index.html"
        )?);
        let coverage = block_on_async_with_conn!(env, |mut conn| async {
            Ok(sqlx::query_scalar::<_, i32>(
                "SELECT documented_items FROM doc_coverage WHERE release_id = $1",
            )
            .bind(release_id.0)
            .fetch_one(&mut *conn)
            .await?)
        })?;
        assert_eq!(coverage, 7);
        check_rustdoc_status(&env, release_id)?;
        Ok(())
    }

    #[test]
    #[ignore]
    fn test_sources_are_added_even_for_build_failures_before_build() -> Result<()> {
        let env = TestEnvironment::new()?;

        // Fetch succeeds, but sandbox preparation cannot resolve a missing path dependency.
        let crate_ = KrateName::from_static("simple-build-failure");
        let version = V0_1;
        mock_package_with_manifest(
            &env,
            &crate_,
            &version,
            Some("lib.rs"),
            "pub fn example() {}",
            "[dependencies]\nmissing-dependency = { path = \"missing\" }\n",
            false,
            &[],
        )?;

        let mut builder = env.build_builder()?;

        let summary = builder.build_package(&crate_, &version)?;

        // `Result` is `Ok`, but the build-result is `false`
        assert!(!summary.successful);

        assert!(summary.should_reattempt);

        // source archive exists
        let source_archive = source_archive_path(&crate_, &version);
        let storage = env.blocking_storage()?;

        assert!(
            storage.exists(&source_archive)?,
            "archive doesnt exist: {source_archive}"
        );
        assert!(
            storage
                .fetch_source_file(&crate_, &version, None, "src/lib.rs")
                .is_ok()
        );

        Ok(())
    }

    #[test]
    #[ignore]
    fn test_build_failures_before_build() -> Result<()> {
        let env = TestEnvironment::new()?;

        // https://github.com/rust-lang/docs.rs/issues/2491
        // package without Cargo.toml, so fails directly in the fetch stage.
        let crate_ = KrateName::from_static("emheap");
        let version = Version::new(0, 1, 0);
        mock_package(&env, &crate_, &version, None, "")?;
        let mut builder = env.build_builder()?;

        // `Result` is `Ok`, but the build-result is `false`
        let summary = builder.build_package(&crate_, &version)?;

        assert!(!summary.successful);
        assert!(summary.should_reattempt);

        let row = block_on_async_with_conn!(env, |mut conn| async {
            sqlx::query!(
                r#"SELECT
                   rustc_version,
                   docsrs_version,
                   build_status as "build_status: BuildStatus",
                   error_kind,
                   errors
                   FROM
                   crates as c
                   INNER JOIN releases as r on c.id = r.crate_id
                   INNER JOIN builds as b on b.rid = r.id
                   WHERE c.name = $1 and r.version = $2"#,
                crate_ as _,
                version as _,
            )
            .fetch_one(&mut *conn)
            .await
            .map_err(Into::into)
        })?;

        assert!(row.rustc_version.is_none());
        assert!(row.docsrs_version.is_none());
        assert_eq!(row.build_status, BuildStatus::Failure);
        assert_eq!(row.error_kind, Some("Other".into()));
        assert!(row.errors.unwrap().contains("missing Cargo.toml"));

        env.runtime().block_on(env.test_registry().assert_mocks());
        Ok(())
    }
}
