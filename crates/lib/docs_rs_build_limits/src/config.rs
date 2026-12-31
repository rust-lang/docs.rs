use anyhow::Result;
use docs_rs_config::AppConfig;
use docs_rs_env_vars::maybe_env;
use docs_rs_types::ByteSize;

#[derive(Debug, Default)]
pub struct Config {
    pub build_default_memory_limit: Option<ByteSize>,
    /// The most memory this builder can give to a build.
    /// Caps the default memory limit, and crates with a bigger override stay in the
    /// queue for a bigger builder.
    pub max_build_memory: Option<ByteSize>,
}

impl AppConfig for Config {
    fn from_environment() -> Result<Self> {
        Ok(Self {
            build_default_memory_limit: maybe_env("DOCSRS_BUILD_DEFAULT_MEMORY_LIMIT")?,
            max_build_memory: maybe_env("DOCSRS_BUILD_MAX_MEMORY")?,
        })
    }
}
