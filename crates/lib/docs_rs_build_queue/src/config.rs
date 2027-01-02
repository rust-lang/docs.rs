use anyhow::Result;
use docs_rs_config::AppConfig;
use docs_rs_env_vars::maybe_env;
use docs_rs_types::{Duration, Priority};

#[derive(Debug)]
pub struct Config {
    /// Only process jobs with a numerically equal or lower priority.
    /// When unset, all priorities are eligible.
    pub max_process_priority: Option<Priority>,
    pub build_attempts: u16,
    pub deprioritize_workspace_size: u16,
    pub delay_between_build_attempts: Duration,
    pub length_warning_threshold: usize,

    // other module configs
    pub build_limits: docs_rs_build_limits::Config,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            max_process_priority: None,
            build_attempts: 5,
            deprioritize_workspace_size: 20,
            delay_between_build_attempts: Duration::from_mins(1),
            length_warning_threshold: 1000,
            build_limits: Default::default(),
        }
    }
}

impl AppConfig for Config {
    fn from_environment() -> Result<Self> {
        let mut config = Self {
            max_process_priority: maybe_env("DOCSRS_MAX_PROCESS_PRIORITY")?,
            build_limits: docs_rs_build_limits::Config::from_environment()?,
            ..Default::default()
        };

        if let Some(attempts) = maybe_env::<u16>("DOCSRS_BUILD_ATTEMPTS")? {
            config.build_attempts = attempts;
        }

        if let Some(delay) = maybe_env::<Duration>("DOCSRS_DELAY_BETWEEN_BUILD_ATTEMPTS")? {
            config.delay_between_build_attempts = delay;
        }

        if let Some(size) = maybe_env::<u16>("DOCSRS_DEPRIORITIZE_WORKSPACE_SIZE")? {
            config.deprioritize_workspace_size = size;
        }

        if let Some(length) = maybe_env::<usize>("DOCSRS_QUEUE_LENGTH_WARNING_THRESHOLD")? {
            config.length_warning_threshold = length;
        }

        Ok(config)
    }
}
