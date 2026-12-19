//! Browser tests, run against an in-process docs.rs web server.
//!
//! These replace the `gui-tests/*.goml` suite. The server uses the regular
//! environment configuration (`DOCSRS_DATABASE_URL`, storage, ...), and expects
//! the fixtures prepared by `just prepare-gui-tests` to exist there.
//!
//! `DOCSRS_STORAGE_BACKEND` has to be set explicitly (`s3`): these tests are built with the
//! `testing` features, which would otherwise default to an empty in-memory storage.

use docs_rs_config::AppConfig as _;
use docs_rs_integration_tests::start_web_server;
use docs_rs_web::{Config, build_context};
use ferridriver_test::prelude::*;
use std::sync::Arc;

mod support;

mod alert;
mod basic;
mod builds;
mod clipboard;
mod crate_dropdown;
mod crate_sizes;
mod crate_warnings;
mod license_text;
mod links_color;
mod long_text;
mod not_found;
mod permalink;
mod sidebar;
mod source_viewer;
mod tabs;
mod theme;
mod topbar_crate_name;
mod topbar_resize;

/// Start the web server with the regular environment configuration.
async fn start_server() -> anyhow::Result<reqwest::Url> {
    anyhow::ensure!(
        std::env::var_os("DOCSRS_STORAGE_BACKEND").is_some(),
        "DOCSRS_STORAGE_BACKEND must be set (to `s3`), otherwise the server would use an empty in-memory storage"
    );
    let config = Arc::new(Config::from_environment()?);
    let context = build_context().await?;
    start_web_server(config, context).await
}

ferridriver_test::main!(|harness| async move {
    let base_url = start_server()
        .await
        .map_err(|err| TestFailure::msg(format!("{err:#}")))?;

    Ok::<_, TestFailure>(harness.base_url(base_url.as_str()).run().await)
});
