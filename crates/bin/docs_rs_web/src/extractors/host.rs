use crate::error::AxumNope;
use anyhow::{Context as _, anyhow};
use axum::{
    extract::FromRequestParts,
    http::{HeaderMap, Uri, request::Parts, uri::Authority},
};
use axum_extra::headers::HeaderMapExt;
use docs_rs_headers::{Host, X_FORWARDED_HOST, XForwardedHost};
use docs_rs_uri::EscapedURI;
use http::{HeaderName, header::HOST, uri::Scheme};
use serde::Serialize;
use std::net::IpAddr;

pub(crate) const DEFAULT_APEX_DOMAIN: &str = "docs.rs";

static X_FORWARDED_PROTO: HeaderName = HeaderName::from_static("x-forwarded-proto");

/// The host the client requested, split into the crate subdomain (if any) and the apex domain.
///
/// Parsed once in `HostDispatchService` and stored in the request extensions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct RequestedHost {
    apex_domain: String,
    subdomain: Option<String>,
    #[serde(skip)]
    port: Option<u16>,
    #[serde(skip)]
    scheme: Scheme,
}

impl RequestedHost {
    pub fn subdomain(&self) -> Option<&str> {
        self.subdomain.as_deref()
    }

    /// URL for `path` on the apex domain (`subdomain = None`) or on a crate subdomain.
    ///
    /// Relative when the target is the origin of the current request.
    pub fn url(&self, subdomain: Option<&str>, path: impl AsRef<str>) -> EscapedURI {
        let same_origin = match (self.subdomain(), subdomain) {
            (None, None) => true,
            (Some(current), Some(target)) => current.eq_ignore_ascii_case(target),
            _ => false,
        };
        if same_origin {
            EscapedURI::from_path(path)
        } else {
            self.absolute_url(subdomain, path)
        }
    }

    /// For HTML that is embedded into pages on other origins.
    pub fn absolute_apex_url(&self, path: &str) -> EscapedURI {
        self.absolute_url(None, path)
    }

    fn absolute_url(&self, subdomain: Option<&str>, path: impl AsRef<str>) -> EscapedURI {
        let relative = EscapedURI::from_path(path);
        let host = match subdomain {
            Some(subdomain) => format!("{subdomain}.{}", self.apex_domain),
            None => self.apex_domain.clone(),
        };
        let port = self.port.map(|port| format!(":{port}")).unwrap_or_default();

        let mut parts = relative.into_inner().into_parts();
        parts.scheme = Some(self.scheme.clone());
        parts.authority = Some(
            format!("{host}{port}")
                .parse()
                .expect("apex domain is a parsed host, crate names are valid labels"),
        );
        EscapedURI::from_uri(Uri::from_parts(parts).expect("scheme, authority & path are set"))
    }

    /// a request for `host`, with the default apex domain.
    #[cfg(test)]
    pub(crate) fn test(host: &'static str) -> Self {
        let mut headers = HeaderMap::new();
        headers.insert(HOST, http::HeaderValue::from_static(host));
        Self::from_request(&Uri::from_static("/"), &headers, DEFAULT_APEX_DOMAIN).unwrap()
    }

    pub fn build_apex_url(&self, path: &str) -> EscapedURI {
        self.url(None, path)
    }

    pub(crate) fn from_request(
        uri: &Uri,
        headers: &HeaderMap,
        apex_domain: &str,
    ) -> Result<Self, AxumNope> {
        let authority = requested_authority(headers)?.or_else(|| uri.authority().cloned());

        let (host, port) = match &authority {
            Some(authority) => (
                authority.host().trim_end_matches('.').to_ascii_lowercase(),
                authority.port_u16(),
            ),
            // shortcut: without any host we assume the apex domain; real requests always have one.
            None => (apex_domain.to_string(), None),
        };
        if host.is_empty() {
            return Err(AxumNope::BadRequest(anyhow!("host is empty")));
        }

        let subdomain = host
            .strip_suffix(apex_domain)
            .and_then(|prefix| prefix.strip_suffix('.'))
            .filter(|label| !label.is_empty() && !label.contains('.'))
            .map(ToOwned::to_owned);

        let scheme = headers
            .get(&X_FORWARDED_PROTO)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| match value {
                "http" => Some(Scheme::HTTP),
                "https" => Some(Scheme::HTTPS),
                _ => None,
            })
            .or_else(|| uri.scheme().cloned())
            .unwrap_or_else(|| {
                // local development runs on plain http
                let bare = host.trim_matches(['[', ']']);
                if bare == "localhost"
                    || bare.ends_with(".localhost")
                    || bare.parse::<IpAddr>().is_ok()
                {
                    Scheme::HTTP
                } else {
                    Scheme::HTTPS
                }
            });

        Ok(Self {
            apex_domain: if subdomain.is_some() {
                apex_domain.to_string()
            } else {
                // stay on whatever host the apex was requested with (localhost, IPs, ...)
                host
            },
            subdomain,
            port,
            scheme,
        })
    }
}

fn requested_authority(headers: &HeaderMap) -> Result<Option<Authority>, AxumNope> {
    if let Some(header) = headers
        .typed_try_get::<XForwardedHost>()
        .with_context(|| format!("invalid {X_FORWARDED_HOST} header"))
        .map_err(AxumNope::BadRequest)?
        .filter(|h| !h.is_empty())
    {
        Ok(header.iter().next().cloned())
    } else if let Some(header) = headers
        .typed_try_get::<Host>()
        .with_context(|| format!("invalid {HOST} header"))
        .map_err(AxumNope::BadRequest)?
    {
        let host = header.hostname();
        let authority = match header.port() {
            Some(port) => format!("{host}:{port}"),
            None => host.to_string(),
        };
        Ok(Some(authority.parse().map_err(|err| {
            AxumNope::BadRequest(anyhow!("invalid {HOST} header authority: {err}"))
        })?))
    } else {
        Ok(None)
    }
}

impl<S> FromRequestParts<S> for RequestedHost
where
    S: Send + Sync,
{
    type Rejection = AxumNope;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        if let Some(host) = parts.extensions.get::<Self>() {
            return Ok(host.clone());
        }
        // only routers used without `HostDispatchService` (unit tests) end up here.
        Self::from_request(&parts.uri, &parts.headers, DEFAULT_APEX_DOMAIN)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use http::HeaderValue;
    use test_case::test_case;

    fn host(headers: &[(&HeaderName, &'static str)]) -> Result<RequestedHost, AxumNope> {
        let mut map = HeaderMap::new();
        for (name, value) in headers {
            map.insert(*name, HeaderValue::from_static(value));
        }
        RequestedHost::from_request(&Uri::from_static("/"), &map, "docs.rs")
    }

    #[test_case("foo.docs.rs", Some("foo"))]
    #[test_case("FOO.docs.rs.", Some("foo"))]
    #[test_case("foo.docs.rs:443", Some("foo"))]
    #[test_case("docs.rs", None)]
    #[test_case("foo.bar.docs.rs", None; "nested subdomain")]
    #[test_case("web.internal.example", None; "other domain")]
    #[test_case("xdocs.rs", None; "suffix without dot")]
    #[test_case("localhost:3000", None)]
    #[test_case("127.0.0.1:3000", None)]
    #[test_case("[::1]:3000", None)]
    fn subdomain_only_below_apex(value: &'static str, expected: Option<&str>) {
        assert_eq!(host(&[(&HOST, value)]).unwrap().subdomain(), expected);
    }

    #[test]
    fn prefers_x_forwarded_host_over_host() {
        let host = host(&[
            (&HOST, "docs.rs"),
            (&X_FORWARDED_HOST, "krate.docs.rs, docs.rs"),
        ])
        .unwrap();
        assert_eq!(host.subdomain(), Some("krate"));
    }

    #[test]
    fn empty_forwarded_host_header_is_ignored() {
        let host = host(&[(&HOST, "krate.docs.rs"), (&X_FORWARDED_HOST, "")]).unwrap();
        assert_eq!(host.subdomain(), Some("krate"));
    }

    #[test_case(&HOST, "bad/host")]
    #[test_case(&X_FORWARDED_HOST, "bad/host")]
    fn invalid_host_is_rejected(name: &'static HeaderName, value: &'static str) {
        assert!(host(&[(name, value)]).is_err());
    }

    #[test]
    fn missing_host_falls_back_to_apex() {
        assert_eq!(
            host(&[]).unwrap().url(Some("krate"), "/"),
            "https://krate.docs.rs/"
        );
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
    #[test_case("krate.docs.rs:8443", None, "/about", "https://docs.rs:8443/about")]
    #[test_case("localhost:3000", Some("krate"), "/", "http://krate.localhost:3000/"; "dev on localhost uses http, keeps host")]
    fn url(current: &'static str, target: Option<&str>, path: &str, expected: &str) {
        assert_eq!(
            host(&[(&HOST, current)]).unwrap().url(target, path),
            expected
        );
    }

    #[test_case("docs.rs", "https://docs.rs/-/status/")]
    #[test_case("krate.docs.rs", "https://docs.rs/-/status/")]
    #[test_case("localhost:3000", "http://localhost:3000/-/status/")]
    fn absolute_apex_url(current: &'static str, expected: &str) {
        assert_eq!(
            host(&[(&HOST, current)])
                .unwrap()
                .absolute_apex_url("/-/status/"),
            expected
        );
    }

    #[test]
    fn forwarded_proto_wins() {
        let host = host(&[(&HOST, "krate.docs.rs"), (&X_FORWARDED_PROTO, "http")]).unwrap();
        assert_eq!(host.url(None, "/"), "http://docs.rs/");
    }
}
