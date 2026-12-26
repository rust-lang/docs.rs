//! Entry points for benches, which only see the public API.

use docs_rs_types::{KrateName, ReqVersion, Version};

pub async fn match_version(
    conn: &mut sqlx::PgConnection,
    name: &KrateName,
    version: &ReqVersion,
) -> anyhow::Result<Version> {
    Ok(crate::match_release::match_version(conn, name, version)
        .await
        .map_err(|err| anyhow::anyhow!("{err:?}"))?
        .into_version())
}

pub async fn web_app(
    config: std::sync::Arc<crate::Config>,
    context: std::sync::Arc<docs_rs_context::Context>,
) -> anyhow::Result<
    impl tower::Service<
        axum::extract::Request,
        Response = axum::response::Response,
        Error = std::convert::Infallible,
        Future: Send,
    > + Clone
    + Send
    + 'static,
> {
    let template_data = std::sync::Arc::new(crate::page::TemplateData::new(1)?);
    crate::handlers::build_axum_app(config, context, template_data).await
}
