mod config;
pub mod log_format;
#[cfg(feature = "testing")]
pub mod testing;

pub use config::Config;
pub use log_format::LogFormat;

use docs_rs_config::AppConfig as _;
use opentelemetry::trace::TracerProvider as _;
use sentry::{integrations::panic as sentry_panic, integrations::tracing as sentry_tracing};
use tracing::Level;
use tracing_subscriber::filter::{LevelFilter, filter_fn};
use tracing_subscriber::prelude::*;

pub struct Guard {
    #[allow(dead_code)]
    sentry_guard: Option<sentry::ClientInitGuard>,
    #[allow(dead_code)]
    trace_guard: Option<docs_rs_opentelemetry::TraceGuard>,
}

pub async fn init_from_environment() -> anyhow::Result<Guard> {
    init_with_config(
        &Config::from_environment()?,
        &docs_rs_opentelemetry::Config::from_environment()?,
    )
    .await
}

pub async fn init_with_config(
    config: &Config,
    opentelemetry_config: &docs_rs_opentelemetry::Config,
) -> anyhow::Result<Guard> {
    let log_formatter = match config.format {
        LogFormat::Full => tracing_subscriber::fmt::layer().boxed(),
        LogFormat::Compact => tracing_subscriber::fmt::layer().compact().boxed(),
        LogFormat::Pretty => tracing_subscriber::fmt::layer().pretty().boxed(),
        LogFormat::Json => tracing_subscriber::fmt::layer().json().boxed(),
    };

    let trace_guard = docs_rs_opentelemetry::get_tracer_provider(opentelemetry_config).await?;
    let otel_layer = trace_guard.as_ref().map(|guard| {
        tracing_opentelemetry::layer()
            .with_tracer(guard.provider().tracer("docs_rs"))
            .with_filter(LevelFilter::INFO)
    });

    let tracing_registry = tracing_subscriber::registry()
        .with(otel_layer)
        .with(log_formatter)
        .with(config.filter.clone());

    let sentry_guard = if let Some(sentry_config) = &config.sentry {
        tracing::subscriber::set_global_default(
            tracing_registry
                .with(
                    sentry_tracing::BreadcrumbLayer::new().with_filter(filter_fn(|md| {
                        matches!(*md.level(), Level::WARN | Level::INFO)
                    })),
                )
                .with(
                    sentry_tracing::ErrorLayer::new()
                        // Include HTTP trace-span fields (route, path, and response status) on child
                        // error events, making failures reported by tower-http actionable in Sentry.
                        .enable_span_attributes()
                        // Accept parent spans at every level so their attributes remain available.
                        .with_filter(filter_fn(|md| {
                            md.is_span()
                                || (*md.level() == Level::ERROR
                                    && md.fields().field("reported_to_sentry").is_none())
                        })),
                ),
        )?;

        Some(sentry::init((
            sentry_config.dsn.clone(),
            sentry::ClientOptions::new()
                .release(docs_rs_utils::BUILD_VERSION)
                .attach_stacktrace(true)
                .add_integration(sentry_panic::PanicIntegration::default()),
        )))
    } else {
        tracing::subscriber::set_global_default(tracing_registry)?;
        None
    };

    Ok(Guard {
        sentry_guard,
        trace_guard,
    })
}
