use crate::LogFormat;
use docs_rs_config::AppConfig;
use docs_rs_env_vars::maybe_env;
use std::str::FromStr;
use tracing_subscriber::{EnvFilter, filter::Directive};

#[derive(Debug)]
pub struct SentryConfig {
    pub dsn: sentry::types::Dsn,
}

#[derive(Debug)]
pub struct Config {
    pub format: LogFormat,
    pub filter: EnvFilter,
    pub sentry: Option<SentryConfig>,
}

impl Config {
    fn filter_from_env(default_directive: &str) -> anyhow::Result<EnvFilter> {
        Ok(EnvFilter::builder()
            .with_default_directive(Directive::from_str(default_directive)?)
            .with_env_var("DOCSRS_LOG")
            .from_env_lossy())
    }
}

impl AppConfig for Config {
    fn from_environment() -> anyhow::Result<Self> {
        Ok(Self {
            format: maybe_env("DOCSRS_LOG_FORMAT")?.unwrap_or_default(),
            filter: Self::filter_from_env("info")?,
            sentry: maybe_env("SENTRY_DSN")?.map(|dsn| SentryConfig { dsn }),
        })
    }

    #[cfg(any(test, feature = "testing"))]
    fn test_config() -> anyhow::Result<Self> {
        Ok(Self {
            format: LogFormat::Pretty,
            filter: Self::filter_from_env("trace")?,
            sentry: None,
        })
    }
}
