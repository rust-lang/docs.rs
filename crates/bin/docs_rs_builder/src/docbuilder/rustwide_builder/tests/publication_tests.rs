use super::*;
use docs_rs_config::AppConfig as _;
use docs_rs_database::{
    build::BuildState,
    crate_details::{Release, release_and_latest},
};
use docs_rs_types::RustcVersion;
use pretty_assertions::assert_eq;

fn environment() -> Result<TestEnvironment> {
    let mut config = Config::test_config()?;
    config.include_default_targets = false;
    TestEnvironment::builder().config(config).build()
}

/// The newest build of a release, and the release itself.
pub(super) fn fetch_build_result(
    env: &TestEnvironment,
    name: &KrateName,
    version: &Version,
) -> Result<(Build, Release)> {
    env.runtime().block_on(async {
        let mut conn = env.pool()?.get_async().await?;
        let build = Build::for_release(&mut conn, name, version)
            .await?
            .into_iter()
            .next()
            .context("missing build")?;
        let (_, release, _) = release_and_latest(&mut conn, name, Some(version))
            .await?
            .context("missing crate")?;
        Ok((build, release.context("missing release")?))
    })
}

// Exercise publication and its production error-to-reattempt mapping after a test
// has inspected or modified the completed build's artifacts.
fn publish_release(
    env: &TestEnvironment,
    builder: &RustwideBuilder,
    name: &KrateName,
    release: BuiltRelease,
) -> Result<BuildPackageSummary> {
    let (crate_id, release_id, build) = env.runtime().block_on(async {
        let mut conn = env.pool()?.get_async().await?;
        let crate_id = initialize_crate(&mut conn, name).await?;
        let release_id = initialize_release(&mut conn, crate_id, &V0_1).await?;
        let build = Build::start(release_id).save(&mut conn).await?;
        Ok::<_, Error>((crate_id, release_id, build))
    })?;
    let (finished, summary) =
        builder.publish_release(name, &V0_1, crate_id, release_id, build, release)?;
    assert_eq!(
        finished.status(),
        if summary.successful {
            BuildStatus::Success
        } else {
            BuildStatus::Failure
        }
    );
    Ok(summary)
}

#[test]
#[ignore]
fn documentation_symlink_to_host_file_is_rejected() -> Result<()> {
    let env = environment()?;
    let name = KrateName::from_static("documentation-symlink");
    let host = tempfile::tempdir()?;
    let secret = host.path().canonicalize()?.join("host-only-secret");
    let canary = b"docs.rs host-only symlink regression canary\n";
    fs::write(&secret, canary)?;

    let build_script = format!(
        r#"
fn main() {{
    let secret = std::path::Path::new({secret:?});
    assert!(!secret.exists(), "the host-only file must not be mounted in the sandbox");

    // OUT_DIR is target/<triple>/<profile>/build/<package>/out.
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());

    let doc = out
        .ancestors()
        .find(|p| {{
            p.parent()
                .expect("can't find parent")
                .file_name()
                .expect("missing filename")
                == "target"
        }})
        .expect("missing target")
        .join("doc");

    std::fs::create_dir_all(&doc).unwrap();
    let link = doc.join("host-secret.txt");
    if std::fs::symlink_metadata(&link).is_err() {{
        std::os::unix::fs::symlink(secret, link).unwrap();
    }}
}}
"#
    );
    mock_package_with_manifest(
        &env,
        &name,
        &V0_1,
        Some("lib.rs"),
        "pub fn example() {}",
        "",
        true,
        &[("build.rs", &build_script)],
    )?;

    let mut builder = env.build_builder()?;
    let release = builder.build_release(&name, &V0_1)?;
    // the symlink is rejected when the output is collected, as a failure of this target's step
    let step_error = release
        .result
        .default_target()
        .documentation()
        .as_inner()
        .expect_err("HTML output containing a symlink must be rejected");
    assert!(
        format!("{step_error:#}").contains("refusing to use untrusted build output"),
        "unexpected step error: {step_error:#}"
    );

    let summary = publish_release(&env, &builder, &name, release)?;
    assert!(!summary.successful);
    // the build would fail the same way again
    assert!(!summary.should_reattempt);
    let archive_path = rustdoc_archive_path(&name, &V0_1);
    assert!(
        !env.runtime().block_on(env.storage()?.exists_in_archive(
            &archive_path,
            None,
            "host-secret.txt"
        ))?
    );
    let (build, release) = fetch_build_result(&env, &name, &V0_1)?;
    assert_eq!(build.status(), BuildStatus::Failure);
    // the release is finished as a normal failed build, without documentation
    assert_eq!(release.rustdoc_status, Some(false));
    // the public error explains the failure, without host paths
    assert_eq!(
        build.error().map(|err| err.message.as_str()),
        Some("refusing to use build output: symlink or special file")
    );
    Ok(())
}

#[test]
#[ignore]
fn invalid_json_format_is_nonfatal() -> Result<()> {
    let env = environment()?;
    let blocking_storage = env.blocking_storage()?;
    let name = KrateName::from_static("invalid-json-format");
    mock_package(&env, &name, &V0_1, Some("lib.rs"), "pub fn example() {}")?;
    let mut builder = env.build_builder()?;
    let release = builder.build_release(&name, &V0_1)?;
    fs::write(
        release
            .result
            .default_target()
            .rustdoc_json()
            .as_inner()
            .expect("JSON build must succeed before corrupting its output")
            .path(),
        b"{}",
    )?;

    let summary = publish_release(&env, &builder, &name, release)?;
    assert!(summary.successful);
    assert!(!summary.should_reattempt);
    let (build, release) = fetch_build_result(&env, &name, &V0_1)?;
    assert_eq!(build.status(), BuildStatus::Success);
    assert_eq!(release.rustdoc_status, Some(true));
    assert!(blocking_storage.exists_in_archive(
        &rustdoc_archive_path(&name, &V0_1),
        None,
        "invalid_json_format/index.html"
    )?);
    assert_eq!(
        build
            .logs()?
            .iter()
            .filter(|log| log.kind() == Some(BuildLogKind::Json))
            .count(),
        1
    );
    for log in build.logs()? {
        assert!(blocking_storage.exists(&format!(
            "build-logs/{}/{}",
            build.id(),
            log.filename()
        ))?);
    }
    assert!(
        blocking_storage
            .list_prefix(&format!("rustdoc-json/{name}/"))
            .next()
            .is_none()
    );
    Ok(())
}

#[test_case::test_case(
    |p| p.starts_with("rustdoc-json/"), false;
    "json_upload_failure_is_nonfatal"
)]
#[test_case::test_case(
    |p| p.starts_with("build-logs/") && p.ends_with("_json.txt"), true;
    "json_log_upload_failure_requests_reattempt"
)]
#[test_case::test_case(
    |p| p.starts_with("rustdoc/"), true;
    "html_upload_failure_requests_reattempt"
)]
#[test_case::test_case(
    |p| p.starts_with("build-logs/") && !p.ends_with("_json.txt"), true;
    "html_log_upload_failure_requests_reattempt"
)]
#[ignore]
fn upload_failure(reject: fn(&str) -> bool, fatal: bool) -> Result<()> {
    let env = environment()?;
    let storage = env.storage()?;
    let blocking_storage = env.blocking_storage()?;
    let name = KrateName::from_static("publication-failure");
    mock_package(&env, &name, &V0_1, Some("lib.rs"), "pub fn example() {}")?;
    let mut builder = env.build_builder()?;
    storage.reject_uploads_for_testing(Some(reject));
    let summary = builder.build_package(&name, &V0_1)?;
    assert_eq!(summary.successful, !fatal);
    assert_eq!(summary.should_reattempt, fatal);
    let (build, release) = fetch_build_result(&env, &name, &V0_1)?;
    assert_eq!(
        build.status(),
        if fatal {
            BuildStatus::Failure
        } else {
            BuildStatus::Success
        }
    );
    if fatal {
        assert!(
            build
                .error()
                .unwrap()
                .message
                .contains("injected upload failure")
        );
        // Source upload fails during fetch, whereas documentation/log upload
        // fails after compilation. Both end the attempt; only the latter
        // has compiler metadata.
        let compiled = !reject(&source_archive_path(&name, &V0_1));
        let finished_at = match build.state() {
            BuildState::Finished(finished) if compiled => finished.finished_at,
            BuildState::EarlyFailure(failure) if !compiled => failure.finished_at,
            state => panic!("unexpected state: {state:?}"),
        };
        assert!(finished_at.is_some());
    } else {
        assert_eq!(release.rustdoc_status, Some(true));
        assert!(blocking_storage.exists_in_archive(
            &rustdoc_archive_path(&name, &V0_1),
            None,
            "publication_failure/index.html"
        )?);
        assert_eq!(
            build
                .logs()?
                .iter()
                .filter(|log| log.kind() == Some(BuildLogKind::Json))
                .count(),
            1
        );
        for log in build.logs()? {
            assert!(blocking_storage.exists(&format!(
                "build-logs/{}/{}",
                build.id(),
                log.filename()
            ))?);
        }
        assert!(
            blocking_storage
                .list_prefix(&format!("rustdoc-json/{name}/"))
                .next()
                .is_none()
        );
    }
    storage.reject_uploads_for_testing(None);
    Ok(())
}

#[test]
#[ignore]
fn failed_additional_target_is_excluded_from_publication() -> Result<()> {
    let env = environment()?;
    let blocking_storage = env.blocking_storage()?;
    let name = KrateName::from_static("partial-targets");
    mock_package_with_manifest(
        &env,
        &name,
        &V0_1,
        Some("lib.rs"),
        "pub fn example() {}",
        "[package.metadata.docs.rs]\ntargets = [\"x86_64-unknown-linux-gnu\", \"docsrs-invalid-target\"]\n",
        true,
        &[],
    )?;
    let summary = env.build_builder()?.build_package(&name, &V0_1)?;
    assert!(summary.successful);
    assert!(!summary.should_reattempt);
    let (build, release) = fetch_build_result(&env, &name, &V0_1)?;
    assert_eq!(
        release.doc_targets().unwrap(),
        vec!["x86_64-unknown-linux-gnu".to_string()]
    );
    assert_eq!(
        build
            .target_log("docsrs-invalid-target", BuildLogKind::Html)?
            .unwrap()
            .successful(),
        Some(false)
    );
    assert!(blocking_storage.exists(&format!(
        "build-logs/{}/docsrs-invalid-target.txt",
        build.id()
    ))?);
    assert!(blocking_storage.exists_in_archive(
        &rustdoc_archive_path(&name, &V0_1),
        None,
        "partial_targets/index.html"
    )?);
    Ok(())
}

#[test]
#[ignore]
fn command_failure_is_recorded_without_queue_reattempt() -> Result<()> {
    let env = environment()?;
    let runtime = env.runtime();
    let storage = env.storage()?;
    let name = KrateName::from_static("command-failure");
    mock_package(
        &env,
        &name,
        &V0_1,
        Some("lib.rs"),
        "compile_error!(\"intentional compile failure\");",
    )?;
    let summary = env.build_builder()?.build_package(&name, &V0_1)?;
    assert!(!summary.successful);
    assert!(!summary.should_reattempt);
    let (build, _) = fetch_build_result(&env, &name, &V0_1)?;
    assert_eq!(build.status(), BuildStatus::Failure);
    assert!(build.error().is_some());
    assert!(!build.logs()?.is_empty());
    for log in build.logs()? {
        assert_eq!(log.successful(), Some(false));
        let blob = runtime.block_on(log.fetch(storage))?;
        assert!(String::from_utf8(blob.content.into())?.contains("intentional compile failure"));
    }
    Ok(())
}

#[test]
#[ignore]
fn registry_metadata_errors_are_nonfatal() -> Result<()> {
    let env = environment()?;
    let name = KrateName::from_static("missing-registry-metadata");
    // No sparse release record and no crate/owners API mocks: all return errors.
    mock_package_with_manifest(
        &env,
        &name,
        &V0_1,
        Some("lib.rs"),
        "pub fn example() {}",
        "",
        false,
        &[],
    )?;
    let summary = env.build_builder()?.build_package(&name, &V0_1)?;
    assert!(summary.successful);
    assert!(!summary.should_reattempt);
    assert_eq!(
        fetch_build_result(&env, &name, &V0_1)?.1.rustdoc_status,
        Some(true)
    );
    assert!(
        env.blocking_storage()?
            .exists(&rustdoc_archive_path(&name, &V0_1))?
    );
    Ok(())
}

#[test]
#[ignore]
fn blacklisted_crate_is_skipped_without_reattempt() -> Result<()> {
    let env = environment()?;
    let blocking_storage = env.blocking_storage()?;
    let name = KrateName::from_static("blacklisted-package");
    env.runtime().block_on(async {
        let mut conn = env.pool()?.get_async().await?;
        docs_rs_build_limits::blacklist::add_crate(&mut conn, &name).await?;
        Ok::<_, Error>(())
    })?;
    let summary = env.build_builder()?.build_package(&name, &V0_1)?;
    assert!(!summary.successful);
    assert!(!summary.should_reattempt);
    assert!(!blocking_storage.exists(&source_archive_path(&name, &V0_1))?);
    assert!(!blocking_storage.exists(&rustdoc_archive_path(&name, &V0_1))?);
    let crates: i64 = env.runtime().block_on(async {
        let mut conn = env.pool()?.get_async().await?;
        Ok::<_, Error>(
            sqlx::query_scalar("SELECT COUNT(*) FROM crates WHERE name = $1")
                .bind(&name)
                .fetch_one(&mut *conn)
                .await?,
        )
    })?;
    assert_eq!(crates, 0, "no crate, release or build should be created");
    Ok(())
}

#[test]
#[ignore]
fn essential_files_are_published_only_when_needed() -> Result<()> {
    let env = environment()?;
    let runtime = env.runtime();
    let pool = env.pool()?;
    let storage = env.storage()?;
    let mut builder = env.build_builder()?;
    let published = || -> Result<Vec<RustcVersion>> {
        runtime.block_on(async {
            let mut conn = pool.get_async().await?;
            Ok(
                sqlx::query_scalar!(
                    r#"SELECT rustc_version as "rustc_version: RustcVersion" FROM essential_files ORDER BY 1"#
                )
                    .fetch_all(&mut *conn)
                    .await?,
            )
        })
    };

    assert!(published()?.is_empty());
    storage.reject_uploads_for_testing(Some(|p| p.starts_with(RUSTDOC_STATIC_STORAGE_PREFIX)));
    assert!(builder.publish_essential_files_if_needed(false).is_err());
    assert!(published()?.is_empty());
    storage.reject_uploads_for_testing(None);
    builder.publish_essential_files_if_needed(false)?;
    let version = builder.environment.rustc_version()?;
    assert_eq!(published()?, vec![version.clone()]);
    assert!(
        env.blocking_storage()?
            .list_prefix(RUSTDOC_STATIC_STORAGE_PREFIX)
            .next()
            .is_some()
    );

    storage.reject_uploads_for_testing(Some(|p| p.starts_with(RUSTDOC_STATIC_STORAGE_PREFIX)));
    // A published version must skip uploading; an update must still publish.
    builder.publish_essential_files_if_needed(false)?;
    assert!(builder.publish_essential_files_if_needed(true).is_err());
    // Another builder publishing a different version must not trigger a republish here.
    runtime.block_on(async {
        let mut conn = pool.get_async().await?;
        sqlx::query("INSERT INTO essential_files (rustc_version) VALUES ('other builder')")
            .execute(&mut *conn)
            .await?;
        anyhow::Ok(())
    })?;
    builder.publish_essential_files_if_needed(false)?;
    // An unpublished version must be published.
    runtime.block_on(async {
        let mut conn = pool.get_async().await?;
        sqlx::query!("DELETE FROM essential_files")
            .execute(&mut *conn)
            .await?;
        anyhow::Ok(())
    })?;
    assert!(builder.publish_essential_files_if_needed(false).is_err());
    storage.reject_uploads_for_testing(None);
    builder.publish_essential_files_if_needed(false)?;
    assert_eq!(published()?, vec![version]);
    Ok(())
}

#[test]
#[ignore]
fn regeneration_failure_does_not_request_queue_reattempt() -> Result<()> {
    let env = environment()?;
    let runtime = env.runtime();
    let storage = env.storage()?;
    let name = KrateName::from_static("regeneration-failure");
    mock_package(&env, &name, &V0_1, Some("lib.rs"), "pub fn example() {}")?;
    let mut builder = env.build_builder()?;
    let builds = env.config().rustwide_workspace.join("builds");
    let limits = builder.get_limits(&name)?;
    let krate = Crate::sparse_registry(
        builder.registry_config.sparse_index_host.clone(),
        name.as_str(),
        &V0_1.to_string(),
    )?;
    fs::create_dir_all(&builder.config.temp_dir)?;
    let source_dir = tempfile::tempdir_in(&builder.config.temp_dir)?;
    let fetched = builder
        .environment
        .release(&krate)
        .directory_label(format!("{name}-{V0_1}"))
        .limits(limits)
        .fetch()?;
    fetched.copy_source_to(source_dir.path())?;
    let source_stats = runtime
        .block_on(storage.store_all_in_archive(&source_archive_path(&name, &V0_1), &source_dir))?;
    let full_build_result = fetched.run(|build| {
        // The callback runs after initial metadata/fetch have succeeded.
        // The exclusive workspace contains exactly one active release build.
        let sources: Vec<_> = fs::read_dir(&builds)?
            .map(|entry| entry.map(|entry| entry.path().join("source")))
            .collect::<std::io::Result<Vec<_>>>()?
            .into_iter()
            .filter(|path| path.is_dir())
            .collect();
        assert_eq!(sources.len(), 1);
        assert!(sources[0].join("Cargo.lock").exists());
        fs::write(sources[0].join("Cargo.toml"), "[")?;
        Ok(build.build_docs())
    })?;
    let release = BuiltRelease {
        rustc_version: builder.environment.rustc_version()?,
        statistics: full_build_result.statistics().clone(),
        result: full_build_result.into_inner(),
        source_dir,
        source_stats,
    };
    let target = release.result.default_target();
    assert!(target.documentation().is_err());
    let failure = target
        .regenerate_lockfile()
        .expect("regeneration must be attempted")
        .as_ref()
        .expect_err("regeneration must actually fail");
    assert!(failure.log().unwrap().contains("Cargo.toml"));
    let summary = publish_release(&env, &builder, &name, release)?;
    assert!(!summary.successful);
    assert!(!summary.should_reattempt);
    let (build, _) = fetch_build_result(&env, &name, &V0_1)?;
    assert_eq!(build.status(), BuildStatus::Failure);
    assert!(build.error().is_some());
    assert!(!build.logs()?.is_empty());
    for log in build.logs()? {
        assert_eq!(log.successful(), Some(false));
        let blob = runtime.block_on(log.fetch(storage))?;
        assert!(String::from_utf8(blob.content.into())?.contains("Cargo.toml"));
    }
    Ok(())
}
