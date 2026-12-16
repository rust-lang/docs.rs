use anyhow::Result;
use docs_rs_config::AppConfig;
use docs_rs_env_vars::{env, maybe_env, require_env};
use docs_rs_types::Duration;
use std::path::PathBuf;
use url::Url;

const SQS_QUEUE_URL: &str = "DOCSRS_SQS_QUEUE_URL";
const SQS_QUEUE_REGION: &str = "DOCSRS_SQS_QUEUE_REGION";

#[derive(Debug)]
pub struct SqsConfig {
    pub queue_url: Url,
    pub region: String,
    pub endpoint_url: Option<Url>,
    pub max_retries: u32,
    /// temporary, to switch between the sources for the index (git index vs SQS).
    /// true = only use SQS, don't even fetch git
    /// false = fetch both sqs & git, use git, just log sqs.
    pub active: bool,
}

impl SqsConfig {
    pub(crate) fn if_configured() -> Result<Option<Self>> {
        if maybe_env::<String>(SQS_QUEUE_URL)?.is_some()
            && maybe_env::<String>(SQS_QUEUE_REGION)?.is_some()
        {
            SqsConfig::from_environment().map(Some)
        } else {
            Ok(None)
        }
    }
}

impl AppConfig for SqsConfig {
    fn from_environment() -> Result<Self> {
        Ok(Self {
            queue_url: require_env(SQS_QUEUE_URL)?,
            region: require_env(SQS_QUEUE_REGION)?,
            endpoint_url: maybe_env("DOCSRS_SQS_ENDPOINT_URL")?,
            active: env("DOCSRS_SQS_ACTIVE", false)?,
            max_retries: env("DOCSRS_SQS_MAX_RETRIES", 6u32)?,
        })
    }
}

#[derive(Debug)]
pub struct Config {
    /// registry watching config. Also used for database-synchronize
    pub registry_index_path: PathBuf,
    pub registry_url: Option<String>,

    /// Only ingest registry changes for crates already present in the database.
    pub only_existing_crates: bool,

    /// How long to wait between registry checks
    pub delay_between_registry_fetches: Duration,
    // Time between 'git gc --auto' calls in seconds
    pub registry_gc_interval: Duration,

    // automatic rebuild configuration (latest releases, all other releases)
    pub max_queued_latest_rebuilds: Option<u16>,
    pub max_queued_old_rebuilds: Option<u16>,

    /// Maximum time to wait for queue row locks when deleting crates/releases.
    pub delete_lock_timeout: Duration,

    /// Statement timeout for the documentation statistics query.
    pub statistics_statement_timeout: Duration,

    pub crates_io_events: Option<SqsConfig>,

    pub repository: docs_rs_repository_stats::Config,
}

impl Config {
    pub fn crates_io_events_active(&self) -> bool {
        self.crates_io_events
            .as_ref()
            .map(|config| config.active)
            .unwrap_or(false)
    }
}

impl AppConfig for Config {
    fn from_environment() -> Result<Self> {
        let prefix: PathBuf = require_env("DOCSRS_PREFIX")?;
        Ok(Self {
            registry_index_path: env("REGISTRY_INDEX_PATH", prefix.join("crates.io-index"))?,
            registry_url: maybe_env("REGISTRY_URL")?,

            crates_io_events: SqsConfig::if_configured()?,

            only_existing_crates: env("DOCSRS_ONLY_EXISTING_CRATES", false)?,

            delay_between_registry_fetches: env(
                "DOCSRS_DELAY_BETWEEN_REGISTRY_FETCHES",
                Duration::from_mins(1),
            )?,
            registry_gc_interval: env("DOCSRS_REGISTRY_GC_INTERVAL", Duration::from_hours(1))?,
            max_queued_latest_rebuilds: maybe_env("DOCSRS_MAX_QUEUED_LATEST_REBUILDS")?
                .or(maybe_env("DOCSRS_MAX_QUEUED_REBUILDS")?),
            max_queued_old_rebuilds: maybe_env("DOCSRS_MAX_QUEUED_OLD_REBUILDS")?,
            delete_lock_timeout: env(
                "DOCSRS_DELETE_LOCK_TIMEOUT_SECONDS",
                Duration::from_mins(20),
            )?,
            statistics_statement_timeout: env(
                "DOCSRS_STATISTICS_STATEMENT_TIMEOUT",
                Duration::from_secs(15),
            )?,
            repository: docs_rs_repository_stats::Config::from_environment()?,
        })
    }

    #[cfg(test)]
    fn test_config() -> Result<Self> {
        let mut config = Self::from_environment()?;
        if let Some(sqs_config) = &mut config.crates_io_events {
            sqs_config.active = false;
        }
        Ok(config)
    }
}
