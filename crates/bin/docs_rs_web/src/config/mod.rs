use anyhow::Result;
use docs_rs_config::AppConfig;
use docs_rs_env_vars::maybe_env;
use docs_rs_types::{ByteSize, Duration};
use tracing::warn;
use url::Url;

mod via;
pub use via::Via;

#[derive(Debug, Eq, PartialEq, bon::Builder)]
#[builder(on(_, overwritable))]
pub struct Config {
    // Access token for APIs for crates.io
    // (careful: use constant_time_eq for comparisons!)
    pub(crate) cratesio_token: Option<String>,

    // request timeout in seconds
    pub(crate) request_timeout: Option<Duration>,
    #[builder(default)]
    pub(crate) report_request_timeouts: bool,

    // The most memory that can be used to parse an HTML file
    // LOL HTML only uses as much memory as the size of the start tag!
    // https://github.com/rust-lang/docs.rs/pull/930#issuecomment-667729380
    #[builder(default = ByteSize::mib(5))]
    pub(crate) max_parse_memory: ByteSize,

    /// amount of threads for CPU intensive rendering
    #[builder(default = num_cpus::get())]
    pub(crate) render_threads: usize,

    // random crate search generates a number of random IDs to
    // efficiently find a random crate with > 100 GH stars.
    // The amount depends on the ratio of crates with >100 stars
    // to the count of all crates.
    // At the time of creating this setting, it is set to
    // `500` for a ratio of 7249 over 54k crates.
    // For unit-tests the number has to be higher.
    #[builder(default = 500u32)]
    pub(crate) random_crate_search_view_size: u32,

    /// Last accessible page of each release list.
    #[builder(default = 200i64)]
    pub(crate) release_lists_max_page: i64,

    // Content Security Policy
    #[builder(default)]
    pub(crate) csp_report_only: bool,

    /// Graph embed URLs, displayed in order. An empty list hides the metrics column.
    #[builder(default, with=FromIterator::from_iter)]
    pub(crate) build_queue_graph_urls: Vec<Url>,

    // Cache-Control header, for versioned URLs.
    // If both are absent, don't generate the header. If only one is present,
    // generate just that directive.
    pub(crate) cache_control_stale_while_revalidate: Option<Duration>,

    // Activate full page caching.
    // When disabled, we still cache static assets.
    // This only affects pages that depend on invalidations to work.
    #[builder(default = true)]
    pub(crate) cache_invalidatable_responses: bool,

    /// define the mode in which we want to primarily serve rustdoc content,
    ///
    /// via subdomain, or via apex domain.
    ///
    /// Temporary setting for the transition phase.
    #[builder(default)]
    pub(crate) rustdoc_url_mode: Via,

    /// Only hosts directly below this domain are treated as crate subdomains,
    /// so internal hostnames (health checks, `www.`) keep hitting the main router.
    #[builder(default = crate::extractors::DEFAULT_APEX_DOMAIN.to_string())]
    pub(crate) apex_domain: String,
}

use config_builder::State;

impl<S: State> ConfigBuilder<S> {
    pub(crate) fn load_environment(self) -> Result<ConfigBuilder<S>> {
        Ok(self
            .build_queue_graph_urls(
                maybe_env::<String>("DOCSRS_BUILD_QUEUE_GRAPH_URLS")?
                    .unwrap_or_default()
                    .split_whitespace()
                    .filter_map(|value| {
                        Url::parse(value)
                            .inspect_err(|err| {
                                warn!(value, ?err, "ignoring invalid build queue graph url")
                            })
                            .ok()
                    }),
            )
            .maybe_cratesio_token(maybe_env("DOCSRS_CRATESIO_TOKEN")?)
            .maybe_max_parse_memory(maybe_env("DOCSRS_MAX_PARSE_MEMORY")?)
            .maybe_render_threads(maybe_env("DOCSRS_RENDER_THREADS")?)
            .maybe_request_timeout(maybe_env("DOCSRS_REQUEST_TIMEOUT")?)
            .maybe_report_request_timeouts(maybe_env("DOCSRS_REPORT_REQUEST_TIMEOUTS")?)
            .maybe_random_crate_search_view_size(maybe_env("DOCSRS_RANDOM_CRATE_SEARCH_VIEW_SIZE")?)
            .maybe_release_lists_max_page(maybe_env("DOCSRS_RELEASE_LISTS_MAX_PAGE")?)
            .maybe_csp_report_only(maybe_env("DOCSRS_CSP_REPORT_ONLY")?)
            .maybe_cache_control_stale_while_revalidate(maybe_env(
                "CACHE_CONTROL_STALE_WHILE_REVALIDATE",
            )?)
            .maybe_cache_invalidatable_responses(maybe_env(
                "DOCSRS_CACHE_INVALIDATEABLE_RESPONSES",
            )?)
            .maybe_rustdoc_url_mode(maybe_env("DOCSRS_WEB_MODE")?)
            .maybe_apex_domain(maybe_env("DOCSRS_APEX_DOMAIN")?))
    }

    #[cfg(test)]
    #[allow(clippy::type_complexity)]
    pub(crate) fn test_config(self) -> Result<ConfigBuilder<S>> {
        Ok(self
            .load_environment()?
            // set stale content serving so Cache::ForeverInCdn and Cache::ForeverInCdnAndStaleInBrowser
            // are actually different.
            .cache_control_stale_while_revalidate(Duration::from_days(1)))
    }
}

impl AppConfig for Config {
    fn from_environment() -> Result<Self> {
        Ok(Self::builder().load_environment()?.build())
    }

    #[cfg(test)]
    fn test_config() -> Result<Self> {
        Ok(Self::builder().test_config()?.build())
    }
}
