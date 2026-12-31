use crate::{
    common::{DOCS_RS, download, download_to_temp_file},
    rustdoc::{
        download_css_assets, download_static_files, find_static_paths,
        find_successful_build_targets,
    },
    rustdoc_status::fetch_rustdoc_status,
};
use anyhow::{Result, anyhow, bail};
use docs_rs_cargo_metadata::CargoMetadata;
use docs_rs_database::{
    build::{AnyBuild, Build, InProgress, NewBuildLog},
    releases::{
        finish_release, initialize_crate, initialize_release, update_crate_data_in_database,
    },
};
use docs_rs_registry_api::RegistryApi;
use docs_rs_repository_stats::RepositoryStatsUpdater;
use docs_rs_rustdoc_json::{
    RUSTDOC_JSON_COMPRESSION_ALGORITHMS, RustdocJsonFormatVersion,
    read_format_version_from_rustdoc_json,
};
use docs_rs_storage::{ArchiveStatistics, AsyncStorage, rustdoc_archive_path, source_archive_path};
use docs_rs_storage::{compress, decompress, rustdoc_json_path};
use docs_rs_types::{CrateId, KrateName, ReleaseId, ReqVersion, SimpleBuildError, Version};
use docs_rs_utils::{BUILD_VERSION, spawn_blocking};
use docsrs_metadata::Metadata;
use std::collections::HashSet;
use tracing::{info, instrument};

const DEFAULT_TARGET: &str = "x86_64-unknown-linux-gnu";

/// import an existing crate release build from docs.rs into the
/// local database & storage.
///
/// CAVEATS:
/// * is currently only tested for newer releases, since there are some hacks in place.
/// * to find the needed rustdoc-static files, we have to scan all the HTML files for certain paths.
///   For bigger releases this might take some time.
/// * we assume when the normal target build is successful, we also have a valid rustdoc json file,
///   and we'll ignore any rustdoc JSON files related to failed targets.
/// * build logs are fake, but are created.
///
/// SECURITY:
/// we execute `cargo metadata` on the downloaded source code, so
/// this function MUST NOT be used with untrusted crate names/versions.
pub(crate) async fn import_test_release(
    conn: &mut sqlx::PgConnection,
    storage: &AsyncStorage,
    registry_api: &RegistryApi,
    repository_stats: &RepositoryStatsUpdater,
    name: &KrateName,
    version: &ReqVersion,
) -> Result<()> {
    let status = fetch_rustdoc_status(name, version).await?;
    if !status.doc_status {
        bail!("No rustdoc available for {name} {version}");
    }
    let name = &status.name;
    let version = status.version;

    let crate_id = initialize_crate(&mut *conn, name).await?;
    let release_id = initialize_release(&mut *conn, crate_id, &version).await?;
    let mut build = AnyBuild::start(conn, release_id, None).await?;

    let result = import_test_release_inner(
        &mut *conn,
        storage,
        registry_api,
        repository_stats,
        name,
        &version,
        crate_id,
        release_id,
        &mut build,
    )
    .await;

    match result {
        Ok(doc_stats) => {
            build
                .finish()
                .rustc_version(&"rustc 1.95.0-nightly (873d4682c 2026-01-25)".parse()?)
                .docsrs_version(BUILD_VERSION)
                .successful(true)
                .documentation_size(doc_stats.original_size)
                .documentation_file_count(doc_stats.file_count)
                .save(conn)
                .await?;
            Ok(())
        }
        Err(err) => {
            build
                .fail_early()
                .error(&SimpleBuildError(format!("{err:?}")))
                .save(conn)
                .await?;
            Err(err)
        }
    }
}

#[allow(clippy::too_many_arguments)]
#[instrument(skip_all, fields(name=%name, version=%version))]
async fn import_test_release_inner(
    conn: &mut sqlx::PgConnection,
    storage: &AsyncStorage,
    registry_api: &RegistryApi,
    repository_stats: &RepositoryStatsUpdater,
    name: &KrateName,
    version: &Version,
    crate_id: CrateId,
    release_id: ReleaseId,
    build: &mut Build<InProgress>,
) -> Result<ArchiveStatistics> {
    info!("download & inspect source from crates.io...");
    let source_dir = registry_api
        .download_and_extract_source(name, version)
        .await?;

    let cargo_metadata = spawn_blocking({
        let source_dir = source_dir.path().to_owned();
        move || CargoMetadata::load_from_host_path(&source_dir)
    })
    .await?;
    let docsrs_metadata = spawn_blocking({
        let source_dir = source_dir.path().to_owned();
        move || Ok(Metadata::from_crate_root(&source_dir)?)
    })
    .await?;

    let mut algs = HashSet::new();
    let source_stats = {
        info!("writing source files to storage...");
        let stats = storage
            .store_all_in_archive(&source_archive_path(name, version), &source_dir)
            .await?;

        algs.insert(stats.alg);
        stats
    };

    let registry_data = registry_api
        .get_release_data(name, version)
        .await?
        .ok_or_else(|| anyhow!("release not found in registry"))?;

    let rustdoc_dir = {
        info!("download & extract rustdoc archive...");
        let rustdoc_archive =
            download_to_temp_file(format!("{DOCS_RS}/crate/{name}/{version}/download"))
                .await?
                .into_std()
                .await;

        spawn_blocking(|| {
            let mut zip = zip::ZipArchive::new(rustdoc_archive)?;

            let temp_dir = tempfile::tempdir()?;
            zip.extract(&temp_dir)?;
            Ok(temp_dir)
        })
        .await?
    };

    info!("find successful build targets...");
    let (default_target, all_targets) = {
        let build_targets = docsrs_metadata.targets_for_host(true, DEFAULT_TARGET);
        (
            build_targets.default_target,
            find_successful_build_targets(
                &rustdoc_dir,
                build_targets.default_target,
                build_targets.other_targets,
            )
            .await?,
        )
    };

    info!("uploading fake build logs");
    build
        .publish_build_logs(
            &mut *conn,
            storage,
            all_targets.iter().map(|target| {
                NewBuildLog::builder()
                    .target(target)
                    .log(format!("fake build output\nbuild target: {}", target))
                    .successful(true)
                    .build()
            }),
        )
        .await?;

    info!("finding used rustdoc static files in HTML...");
    {
        let static_files = find_static_paths(&rustdoc_dir).await?;
        download_static_files(
            storage,
            static_files.required.iter().map(AsRef::as_ref),
            true,
        )
        .await?;
        download_css_assets(
            storage,
            static_files
                .required
                .iter()
                .filter(|path| path.ends_with(".css"))
                .map(AsRef::as_ref),
        )
        .await?;
        download_static_files(
            storage,
            static_files.optional.iter().map(AsRef::as_ref),
            false,
        )
        .await?;
    }

    info!("writing rustdoc files to storage...");
    let doc_stats = storage
        .store_all_in_archive(&rustdoc_archive_path(name, version), &rustdoc_dir)
        .await?;
    algs.insert(doc_stats.alg);

    info!("loading repository stats...");
    let repository_id = repository_stats
        .load_repository(cargo_metadata.root())
        .await?;

    for target in &all_targets {
        info!("copying rustdoc json for target {target}...");

        let json_compression = RUSTDOC_JSON_COMPRESSION_ALGORITHMS[0];
        // old releases have no rustdoc json
        let Some(compressed) = download(format!(
            "{DOCS_RS}/crate/{name}/{version}/{target}/json.{}",
            json_compression.file_extension()
        ))
        .await?
        else {
            info!("no rustdoc json for target {target}, skipping");
            continue;
        };
        let rustdoc_json = decompress(&*compressed, json_compression, usize::MAX)?;
        if rustdoc_json.is_empty() || rustdoc_json[0] != b'{' {
            bail!("invalid rustdoc json for {name} {version} {target}");
        }

        let format_version = spawn_blocking({
            let rustdoc_json = rustdoc_json.clone();
            move || read_format_version_from_rustdoc_json(&*rustdoc_json)
        })
        .await?;

        for alg in RUSTDOC_JSON_COMPRESSION_ALGORITHMS {
            let compressed_json = compress(&*rustdoc_json, *alg)?;

            for format_version in [format_version, RustdocJsonFormatVersion::Latest] {
                let path = rustdoc_json_path(name, version, target, format_version, Some(*alg));
                storage
                    .store_one_uncompressed(&path, compressed_json.clone())
                    .await?;
            }
        }
    }

    info!("finish release");
    finish_release(
        &mut *conn,
        crate_id,
        release_id,
        cargo_metadata.root(),
        &source_dir,
        default_target,
        all_targets,
        &registry_data,
        true,
        false, // FIXME: real has_examples?
        algs,
        repository_id,
        source_stats.original_size,
        source_stats.file_count,
    )
    .await?;

    info!("updating crate owners...");
    let crate_data = registry_api.get_crate_data(name).await?;
    update_crate_data_in_database(&mut *conn, name, &crate_data).await?;

    Ok(doc_stats)
}
