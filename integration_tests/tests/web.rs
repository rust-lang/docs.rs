use anyhow::Result;
use docs_rs_config::AppConfig;
use docs_rs_integration_tests::start_web_server;
use docs_rs_web::{Config, build_context};
use std::sync::Arc;

fn web_config() -> Result<Arc<Config>> {
    Ok(Arc::new(Config::test_config()?))
}

#[tokio::test(flavor = "multi_thread")]
async fn test_static_files_from_repo_root() -> Result<()> {
    let config = web_config()?;
    let context = build_context().await?;
    let base_url = start_web_server(config, context).await?;

    assert!(
        reqwest::get(base_url.join("/-/static/menu.js")?)
            .await?
            .error_for_status()?
            .text()
            .await?
            .contains("updateMenuPositionForSubMenu")
    );

    Ok(())
}
