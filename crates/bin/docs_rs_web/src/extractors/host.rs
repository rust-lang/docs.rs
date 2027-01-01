use crate::{config::ApexUrl, error::AxumNope};
use anyhow::{Context as _, Result, anyhow, bail};
use axum::{
    extract::FromRequestParts,
    http::{HeaderMap, Uri, request::Parts},
};
use axum_extra::headers::HeaderMapExt;
use docs_rs_headers::{Host, Origin, X_FORWARDED_HOST, XForwardedHost};
use docs_rs_uri::EscapedURI;
use http::header::HOST;
use url::Url;

/// The host the client requested, split into the crate subdomain (if any) and the apex domain.
///
/// Parsed once in `HostDispatchService` and stored in the request extensions.
/// Without an apex URL, crate subdomains are disabled and all links are relative.
///
/// Additionally provides methods to build URLs on or between apex- and subdomain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RequestedHost {
    /// The configured apex domain, including the scheme.
    /// * used to generate absolute URLs, and
    /// * to switch on the subdomain machinery.
    apex_domain: Option<ApexUrl>,
    /// The requested crate subdomain, if there was one.
    subdomain: Option<String>,
    /// The request was for the apex domain or a crate subdomain, not for an internal hostname.
    is_public_host: bool,
}

/// constructors, getters
impl RequestedHost {
    /// Reads the requested hostname (`X-Forwarded-Host`, then the URI, then `Host`) and finds the
    /// crate label below the apex host.
    /// Without a configured apex URL there's never a subdomain.
    /// We ignore any given port, and `X-Forwarded-Proto`.
    ///
    /// `X-Forwarded-Host` is set by our fastly compute WASM module, ignoring any incoming
    /// header that might have been spoofed.
    ///
    /// Any `Err` from this method is converted to a `BAD_REQUEST` in our `host_dispatch`.
    pub(crate) fn from_request(
        uri: &Uri,
        headers: &HeaderMap,
        apex: Option<&ApexUrl>,
    ) -> Result<Self> {
        let Some(host) = requested_hostname(uri, headers)?
            .map(|host| host.trim_end_matches('.').to_ascii_lowercase())
            .filter(|host| !host.is_empty())
        else {
            // HTTP/1.0 clients and our tests send no host: they get the apex, as on main.
            return Ok(Self {
                apex_domain: apex.cloned(),
                subdomain: None,
                is_public_host: apex.is_some(),
            });
        };

        // fetch the crate-subdomain from the requested host, but only if the
        // requested domainname is below the apex domain.
        //
        // So:
        // * `something.docs.rs` -> `something` (=> serve our subdomain routes)
        // * `docs.rs` => serve apex routes.
        // * `docsrs.prod.something` -> None (=> serve our apex routes)
        //
        // We assume when request are made using another domain name, they come
        // from inside our infrastructure, like health checks.
        let subdomain = apex
            .map(|apex| subdomain_label(&host, apex))
            .transpose()?
            .flatten()
            .map(ToOwned::to_owned);

        Ok(Self {
            is_public_host: subdomain.is_some() || apex.is_some_and(|apex| apex.host() == host),
            subdomain,
            apex_domain: apex.cloned(),
        })
    }

    /// The crate label of the current request (`serde` on `serde.docs.rs`), `None` on the apex.
    pub fn subdomain(&self) -> Option<&str> {
        self.subdomain.as_deref()
    }

    pub fn apex_domain(&self) -> Option<&ApexUrl> {
        self.apex_domain.as_ref()
    }

    /// Parses a CORS `Origin` header into the crate subdomain it points to.
    ///
    /// `None` unless scheme, port & host match a crate subdomain. Doesn't check if the
    /// crate exists.
    ///
    /// Used when a partial is loaded via apex domain, but the partial
    /// should look at the origin header to find the subdomain / crate.
    pub(crate) fn subdomain_from_origin(&self, origin: &Origin) -> Option<Self> {
        let apex = self.apex_domain.as_ref()?;
        // a `null` origin has an empty scheme, so it never matches.
        if origin.scheme() != apex.scheme() || origin.port() != apex.port() {
            return None;
        }
        Some(Self {
            subdomain: Some(
                subdomain_label(&origin.hostname().to_ascii_lowercase(), apex)
                    .ok()
                    .flatten()?
                    .to_owned(),
            ),
            apex_domain: Some(apex.clone()),
            is_public_host: true,
        })
    }

    /// `Domain` for cookies that the apex and all crate subdomains should share.
    ///
    /// `None` when browsers would reject it, since it
    /// * doesn't match the requested host, or
    /// * has no dot (`localhost`).
    ///
    /// Crate code can change these cookies, so never trust their values.
    pub fn cookie_domain(&self) -> Option<&str> {
        self.apex_domain
            .as_ref()
            .filter(|_| self.is_public_host)
            .map(ApexUrl::host)
            .filter(|host| host.contains('.'))
    }

    /// A request for `host`, with the default apex domain.
    #[cfg(test)]
    pub(crate) fn test(host: http::uri::Authority) -> Self {
        let mut headers = HeaderMap::new();
        headers.typed_insert(Host::from(host));
        Self::from_request(&Uri::from_static("/"), &headers, Some(&ApexUrl::test())).unwrap()
    }
}

impl<S> FromRequestParts<S> for RequestedHost
where
    S: Send + Sync,
{
    type Rejection = AxumNope;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        parts.extensions.get::<Self>().cloned().ok_or_else(|| {
            AxumNope::InternalError(anyhow!(
                "missing RequestedHost, the request didn't go through HostDispatchService"
            ))
        })
    }
}

/// URL builders
impl RequestedHost {
    /// Builds a link to `path` on the apex or a crate subdomain that works from all origins we serve.
    ///
    /// The single place where cross-origin links are built; `url`, `build_apex_url`,
    /// `build_cross_origin_apex_url` and `build_static_url` all end up here.
    ///
    /// The path is escaped by `EscapedURI::from_path`, like all our other URLs, and then set
    /// on a copy of the configured apex URL; scheme, host & port never come from the request.
    /// Without an apex URL (subdomains disabled) the link stays relative.
    ///
    /// Examples, rendered on `krate.docs.rs` with apex `https://docs.rs`:
    /// - `build_static_url("style.css")` in `base.html`
    ///   → `https://docs.rs/-/static/v/{hash}/style.css`
    /// - `build_apex_url("/about")` in `header/topbar_end.html` → `https://docs.rs/about`
    /// - `build_cross_origin_apex_url("/-/status/")` in `header/abnormalities.html`, which is also
    ///   embedded on the apex → `https://docs.rs/-/status/` everywhere
    /// - `RustdocParams` links for a crate subdomain, e.g. the permalink in the details menu
    ///   rendered on the apex → `https://krate.docs.rs/0.1.0/krate/`
    fn build_cross_origin_url(
        &self,
        target_subdomain: Option<&str>,
        path: impl AsRef<str>,
    ) -> EscapedURI {
        let relative = EscapedURI::from_path(path);
        let Some(apex) = &self.apex_domain else {
            // without subdomains, everything is on one origin.
            debug_assert!(
                target_subdomain.is_none(),
                "link to a crate subdomain, but there's no apex URL"
            );
            return relative;
        };

        let mut url = Url::clone(apex);
        if let Some(subdomain) = target_subdomain {
            url.set_host(Some(&format!("{subdomain}.{}", apex.host())))
                .expect("crate names are valid host labels");
        }
        // `set_path`, not `join`: a path starting with `//` must never replace the host.
        url.set_path(relative.path());
        url.set_query(relative.query());
        url.as_str().parse().expect("built from a valid Url")
    }

    /// Builds a link to `path` on the apex (`subdomain = None`) or on a crate subdomain.
    ///
    /// Relative when the target is the origin of the current request, absolute otherwise.
    pub fn build_url(&self, target_subdomain: Option<&str>, path: impl AsRef<str>) -> EscapedURI {
        // both sides are lowercase: hosts are lowercased when parsed, and so are crate labels.
        if self.subdomain() == target_subdomain {
            EscapedURI::from_path(path)
        } else {
            self.build_cross_origin_url(target_subdomain, path)
        }
    }

    /// Builds a link to `path` on the apex: relative on the apex, absolute on crate subdomains.
    pub fn build_apex_url(&self, path: impl AsRef<str>) -> EscapedURI {
        self.build_url(None, path)
    }

    /// Builds a link to one of our static files, with the asset hash in the path.
    ///
    /// Always served from the apex, so all crates share one cache entry.
    pub fn build_static_url(&self, path: impl AsRef<str>) -> EscapedURI {
        self.build_apex_url(format!(
            "/-/static/v/{}/{}",
            crate::STATIC_ASSET_HASH,
            path.as_ref()
        ))
    }

    /// Builds a link to `path` on the apex that works from all origins we serve.
    ///
    /// For HTML that is embedded into pages on other origins: absolute even on the apex.
    /// Without an apex URL there's only one origin, so the link is relative.
    pub fn build_cross_origin_apex_url(&self, path: impl AsRef<str>) -> EscapedURI {
        self.build_cross_origin_url(None, path)
    }
}

/// The crate label in front of `.<apex host>`.
///
/// `Ok(None)` when `host` isn't below the apex at all, an error when it is, but isn't a single
/// label (we don't serve the apex on nested hosts), or contains `_` (crate subdomains always
/// use dashes, see `RustdocParams::subdomain_label`).
fn subdomain_label<'a>(host: &'a str, apex: &ApexUrl) -> Result<Option<&'a str>> {
    let Some(label) = host
        .strip_suffix(apex.host())
        .and_then(|prefix| prefix.strip_suffix('.'))
    else {
        return Ok(None);
    };
    if label.is_empty() || label.contains(['.', '_']) {
        bail!("{host} is not a valid crate subdomain");
    }
    Ok(Some(label))
}

/// The hostname the client asked for, without port: the apex URL decides scheme & port.
fn requested_hostname(uri: &Uri, headers: &HeaderMap) -> Result<Option<String>> {
    if let Some(header) = headers
        .typed_try_get::<XForwardedHost>()
        .with_context(|| format!("invalid {X_FORWARDED_HOST} header"))?
        .filter(|h| !h.is_empty())
    {
        Ok(header.iter().next().map(|host| host.host().to_owned()))
    } else if let Some(authority) = uri.authority() {
        // the request target wins over `Host` (RFC 9112, section 3.2.2; RFC 9113, section 8.3.1).
        Ok(Some(authority.host().to_owned()))
    } else {
        Ok(headers
            .typed_try_get::<Host>()
            .with_context(|| format!("invalid {HOST} header"))?
            .map(|header| header.hostname().to_owned()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use docs_rs_headers::HostExt as _;
    use docs_rs_headers::testing::{APEX_HOST, SUBDOMAIN_ORIGIN};
    use http::{HeaderName, HeaderValue};
    use test_case::test_case;

    fn parse_host_with_apex(
        apex: Option<ApexUrl>,
        set_headers: impl FnOnce(&mut HeaderMap),
    ) -> Result<RequestedHost> {
        let mut map = HeaderMap::new();
        set_headers(&mut map);
        RequestedHost::from_request(&Uri::from_static("/"), &map, apex.as_ref())
    }

    fn parse_host(set_headers: impl FnOnce(&mut HeaderMap)) -> Result<RequestedHost> {
        parse_host_with_apex(Some(ApexUrl::test()), set_headers)
    }

    fn with_host(value: &'static str) -> impl FnOnce(&mut HeaderMap) {
        move |h| h.typed_insert(Host::from_static(value))
    }

    #[test_case("foo.docs.rs", Some("foo"))]
    #[test_case("FOO.docs.rs.", Some("foo"))]
    #[test_case("foo.docs.rs:443", Some("foo"))]
    #[test_case("docs.rs", None)]
    #[test_case("web.internal.example", None; "other domain")]
    #[test_case("xdocs.rs", None; "suffix without dot")]
    #[test_case("[::1]:3000", None; "ipv6")]
    fn subdomain_only_below_apex(value: &'static str, expected: Option<&str>) {
        assert_eq!(parse_host(with_host(value)).unwrap().subdomain(), expected);
    }

    #[test_case("https://docs.rs", "docs.rs", Some("docs.rs"); "apex")]
    #[test_case("https://docs.rs", "krate.docs.rs", Some("docs.rs"); "subdomain")]
    #[test_case("https://docs.rs", "web.internal.example", None; "other domain")]
    #[test_case("http://localhost:3000", "localhost:3000", None; "apex without dot")]
    #[test_case("http://localhost:3000", "krate.localhost:3000", None; "subdomain without dot")]
    fn cookie_domain(apex: &str, host: &'static str, expected: Option<&str>) {
        let apex = Url::parse(apex).unwrap().try_into().unwrap();
        let host = parse_host_with_apex(Some(apex), with_host(host)).unwrap();
        assert_eq!(host.cookie_domain(), expected);
    }

    #[test_case("foo.bar.docs.rs"; "nested subdomain")]
    #[test_case(".docs.rs"; "empty label")]
    #[test_case("foo_bar.docs.rs"; "underscore")]
    fn invalid_subdomain_is_rejected(value: &'static str) {
        assert!(parse_host(with_host(value)).is_err());
    }

    #[test_case(Some("krate.docs.rs, docs.rs"), "/", "docs.rs"; "forwarded over host")]
    #[test_case(Some("krate.docs.rs"), "https://docs.rs/", "docs.rs"; "forwarded over uri")]
    #[test_case(None, "https://krate.docs.rs/", "docs.rs"; "uri over host")]
    #[test_case(Some(""), "/", "krate.docs.rs"; "empty forwarded is ignored")]
    fn host_precedence(forwarded: Option<&'static str>, uri: &'static str, host: &'static str) {
        let mut headers = HeaderMap::new();
        headers.typed_insert(Host::from_static(host));
        if let Some(forwarded) = forwarded {
            headers.insert(&X_FORWARDED_HOST, HeaderValue::from_static(forwarded));
        }
        let host =
            RequestedHost::from_request(&Uri::from_static(uri), &headers, Some(&ApexUrl::test()))
                .unwrap();
        assert_eq!(host.subdomain(), Some("krate"));
    }

    #[test_case(&HOST, "bad/host")]
    #[test_case(&HOST, ""; "empty host")]
    #[test_case(&X_FORWARDED_HOST, "bad/host")]
    fn invalid_host_is_rejected(name: &'static HeaderName, value: &'static str) {
        assert!(
            parse_host(|h| {
                h.insert(name, HeaderValue::from_static(value));
            })
            .is_err()
        );
    }

    #[test_case(None; "no host")]
    #[test_case(Some(":80"); "only a port")]
    #[test_case(Some("."); "only a dot")]
    fn empty_host_is_the_apex(value: Option<&'static str>) {
        let host = parse_host(|h| {
            if let Some(value) = value {
                h.insert(HOST, HeaderValue::from_static(value));
            }
        })
        .unwrap();
        assert_eq!(host.subdomain(), None);
        assert_eq!(host.build_url(Some("krate"), "/"), "https://krate.docs.rs/");
    }

    #[test_case("docs.rs", None, "/about", "/about")]
    #[test_case(
        "docs.rs",
        Some("krate"),
        "/1.0.0/krate/",
        "https://krate.docs.rs/1.0.0/krate/"
    )]
    #[test_case("krate.docs.rs", Some("krate"), "/1.0.0/krate/", "/1.0.0/krate/")]
    #[test_case(
        "krate.docs.rs",
        Some("other"),
        "/1.0.0/",
        "https://other.docs.rs/1.0.0/"
    )]
    #[test_case("krate.docs.rs", None, "/about", "https://docs.rs/about")]
    #[test_case("krate.docs.rs:8443", None, "/about", "https://docs.rs/about"; "request port is ignored")]
    #[test_case(
        "krate.docs.rs",
        None,
        "//evil.example/x",
        "https://docs.rs//evil.example/x";
        "path can't replace the host"
    )]
    fn build_url(
        current: &'static str,
        target_subdomain: Option<&str>,
        path: &str,
        expected: &str,
    ) {
        assert_eq!(
            parse_host(with_host(current))
                .unwrap()
                .build_url(target_subdomain, path),
            expected
        );
    }

    #[test_case("localhost:3000", Some("krate"), "http://krate.localhost:3000/")]
    #[test_case("krate.localhost:3000", None, "http://localhost:3000/")]
    fn url_on_local_apex(current: &'static str, target_subdomain: Option<&str>, expected: &str) {
        let apex = Url::parse("http://localhost:3000").unwrap();
        assert_eq!(
            parse_host_with_apex(Some(apex.try_into().unwrap()), with_host(current))
                .unwrap()
                .build_url(target_subdomain, "/"),
            expected
        );
    }

    #[test]
    fn build_cross_origin_apex_url() {
        assert_eq!(
            RequestedHost::test(APEX_HOST).build_cross_origin_apex_url("/-/status/"),
            "https://docs.rs/-/status/"
        );
    }

    #[test_case("https://krate.docs.rs", Some("krate"))]
    #[test_case("https://KRATE.docs.rs", Some("krate"))]
    #[test_case("https://docs.rs", None; "apex")]
    #[test_case("http://krate.docs.rs", None; "other scheme")]
    #[test_case("https://krate.docs.rs:8443", None; "other port")]
    #[test_case("https://a.b.docs.rs", None; "nested")]
    #[test_case("https://krate.example.com", None; "other domain")]
    #[test_case("https://evildocs.rs", None; "apex as suffix")]
    #[test_case("https://krate.docs.rs.example.com", None; "apex as infix")]
    #[test_case("null", None)]
    fn subdomain_from_origin(origin: &'static str, expected: Option<&str>) {
        let host = RequestedHost::test(APEX_HOST);
        assert_eq!(
            host.subdomain_from_origin(&origin.parse::<Origin>().unwrap())
                .as_ref()
                .and_then(RequestedHost::subdomain),
            expected
        );
    }

    #[test_case("krate.docs.rs")]
    #[test_case("foo.bar.docs.rs"; "nested subdomain is fine")]
    fn without_apex_url_subdomains_are_disabled(value: &'static str) {
        let host = parse_host_with_apex(None, with_host(value)).unwrap();

        assert_eq!(host.subdomain(), None);
        assert_eq!(host.cookie_domain(), None);
        assert_eq!(host.build_cross_origin_apex_url("/-/status/"), "/-/status/");
        assert!(host.subdomain_from_origin(&SUBDOMAIN_ORIGIN).is_none());
    }
}
