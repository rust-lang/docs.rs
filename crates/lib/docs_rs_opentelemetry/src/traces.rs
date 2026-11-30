use crate::{Config, resource};
use anyhow::Result;
use opentelemetry_otlp::{Protocol, WithExportConfig as _};
use opentelemetry_sdk::trace::SdkTracerProvider;
use std::time::Duration;

/// Flush queued spans while the application runtime is still alive.
pub struct TraceGuard {
    provider: SdkTracerProvider,
}

impl TraceGuard {
    pub fn provider(&self) -> &SdkTracerProvider {
        &self.provider
    }
}

impl Drop for TraceGuard {
    fn drop(&mut self) {
        if let Err(err) = self.provider.shutdown() {
            eprintln!("failed to shut down OpenTelemetry traces: {err}");
        }
    }
}

/// Export traces when the shared OpenTelemetry endpoint is configured.
/// Async only to require a Tokio runtime, which the tonic exporter needs.
pub async fn get_tracer_provider(config: &Config) -> Result<Option<TraceGuard>> {
    let Some(endpoint) = &config.endpoint else {
        return Ok(None);
    };

    let exporter = opentelemetry_otlp::SpanExporter::builder()
        .with_tonic()
        .with_endpoint(endpoint.to_string())
        .with_protocol(Protocol::Grpc)
        .with_timeout(Duration::from_secs(3))
        .build()?;

    let provider = SdkTracerProvider::builder()
        .with_batch_exporter(exporter)
        // The SDK honors OTEL_TRACES_SAMPLER[_ARG] through its defaults.
        .with_resource(resource())
        .build();

    Ok(Some(TraceGuard { provider }))
}
