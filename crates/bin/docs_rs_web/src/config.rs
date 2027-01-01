use anyhow::{Result, ensure};
use docs_rs_config::AppConfig;
use docs_rs_env_vars::maybe_env;
use docs_rs_types::{ByteSize, Duration};
use docs_rs_uri::EscapedURI;
use std::ops::Deref;
use tracing::warn;
use url::Url;

#[derive(Debug, bon::Builder)]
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

    /// Ask search engines to stay away from the whole site, for non-production environments.
    #[builder(default)]
    pub(crate) disallow_search_engines: bool,

    // Content Security Policy
    #[builder(default)]
    pub(crate) csp_report_only: bool,

    /// Graph embed URLs, displayed in order. An empty list hides the metrics column.
    #[builder(default, with=FromIterator::from_iter)]
    pub(crate) build_queue_graph_urls: Vec<Url>,

    /// Scripts to load first in the `<head>` of all pages, including rustdoc.
    /// For example for the bot detection of our CDN.
    #[builder(default, with=FromIterator::from_iter)]
    pub(crate) head_scripts: Vec<EscapedURI>,

    // Cache-Control header, for versioned URLs.
    // If both are absent, don't generate the header. If only one is present,
    // generate just that directive.
    pub(crate) cache_control_stale_while_revalidate: Option<Duration>,

    // Activate full page caching.
    // When disabled, we still cache static assets.
    // This only affects pages that depend on invalidations to work.
    #[builder(default = true)]
    pub(crate) cache_invalidatable_responses: bool,

    /// Hosts one label below this URL's host are treated as crate subdomains (so also `www.`),
    /// all other hosts hit the main router.
    /// Unset: crate subdomains are disabled, and all links stay relative.
    pub(crate) apex_url: Option<ApexUrl>,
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
            .head_scripts(
                maybe_env::<String>("DOCSRS_HEAD_SCRIPTS")?
                    .unwrap_or_default()
                    .split_whitespace()
                    .filter_map(|value| {
                        value
                            .parse()
                            .inspect_err(|err| warn!(value, ?err, "ignoring invalid head script"))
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
            .maybe_disallow_search_engines(maybe_env("DOCSRS_DISALLOW_SEARCH_ENGINES")?)
            .maybe_csp_report_only(maybe_env("DOCSRS_CSP_REPORT_ONLY")?)
            .maybe_cache_control_stale_while_revalidate(maybe_env(
                "CACHE_CONTROL_STALE_WHILE_REVALIDATE",
            )?)
            .maybe_cache_invalidatable_responses(maybe_env(
                "DOCSRS_CACHE_INVALIDATEABLE_RESPONSES",
            )?)
            .maybe_apex_url(
                maybe_env::<Url>("DOCSRS_APEX_URL")?
                    .map(TryInto::try_into)
                    .transpose()?,
            ))
    }

    #[cfg(test)]
    #[allow(clippy::type_complexity)]
    pub(crate) fn test_config(self) -> Result<ConfigBuilder<S>> {
        Ok(self
            .load_environment()?
            // set stale content serving so Cache::ForeverInCdn and Cache::ForeverInCdnAndStaleInBrowser
            // are actually different.
            .cache_control_stale_while_revalidate(Duration::from_days(1))
            // tests expect links to the production domain, independent of the local `.env`.
            .apex_url(ApexUrl::test()))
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

/// Where the apex domain is served; crate subdomains are one label below its host.
///
/// Example: `https://docs.rs` as the apex, where we serve `https://axum.docs.rs` as subdomain.
///
/// Absolute links take scheme & port from here, never from the request:
/// behind the CDN the origin only sees plain http.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApexUrl(Url);

#[cfg(test)]
impl ApexUrl {
    /// `https://` on `docs_rs_headers::testing::APEX_HOST`.
    pub(crate) fn test() -> Self {
        let url = format!("https://{}", docs_rs_headers::testing::APEX_HOST);
        Url::parse(&url).unwrap().try_into().unwrap()
    }
}

impl TryFrom<Url> for ApexUrl {
    type Error = anyhow::Error;

    fn try_from(url: Url) -> anyhow::Result<Self> {
        ensure!(
            matches!(url.scheme(), "http" | "https"),
            "apex url needs http or https: {url}"
        );
        ensure!(
            matches!(url.host(), Some(url::Host::Domain(_))),
            "apex url needs a domain name: {url}"
        );
        ensure!(
            url.path() == "/"
                && url.query().is_none()
                && url.fragment().is_none()
                && url.username().is_empty()
                && url.password().is_none(),
            "apex url can only have scheme, host & port: {url}"
        );
        Ok(Self(url))
    }
}

impl Deref for ApexUrl {
    type Target = Url;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl ApexUrl {
    pub fn host(&self) -> &str {
        self.0.host_str().expect("validated in try_from")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use test_case::test_case;

    fn apex(url: &str) -> Result<ApexUrl> {
        Url::parse(url).unwrap().try_into()
    }

    #[test_case("https://docs.rs", "https", "docs.rs", None)]
    #[test_case("https://docs.rs/", "https", "docs.rs", None; "trailing slash")]
    #[test_case("https://docs.rs:443", "https", "docs.rs", None; "default port")]
    #[test_case("http://LOCALHOST:3000", "http", "localhost", Some(3000))]
    fn apex_url_parses(url: &str, scheme: &str, host: &str, port: Option<u16>) {
        let apex = apex(url).unwrap();
        assert_eq!(apex.0.scheme(), scheme);
        assert_eq!(apex.host(), host);
        assert_eq!(apex.0.port(), port);
    }

    #[test_case("ftp://docs.rs")]
    #[test_case("https://127.0.0.1"; "ip address")]
    #[test_case("https://docs.rs/path")]
    #[test_case("https://docs.rs/?query")]
    #[test_case("https://user@docs.rs")]
    fn apex_url_is_rejected(url: &str) {
        assert!(apex(url).is_err());
    }
}
