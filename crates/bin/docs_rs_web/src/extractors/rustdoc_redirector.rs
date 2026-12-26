use crate::{
    error::AxumNope,
    extractors::{Path, RequestedHost},
};
use anyhow::Context as _;
use axum::{RequestPartsExt as _, extract::FromRequestParts};
use docs_rs_types::ReqVersion;
use http::request::Parts;
use serde::Deserialize;

#[derive(Debug, Deserialize)]
struct UrlParams {
    name: String,
    version: Option<String>,
    target: Option<String>,
}

#[derive(Debug, Deserialize)]
struct SubdomainUrlParams {
    version: Option<String>,
    target: Option<String>,
}

/// Intermediate struct to accept more variants than
/// `RustdocParams` would accept.
///
/// After we handled the edge cases we convert this struct
/// into `RustdocParams`.
#[derive(Debug)]
pub(crate) struct RustdocRedirectorParams {
    /// From the path on the apex domain, from the host on a crate subdomain.
    pub(crate) name: String,
    version: Option<String>,
    pub(crate) target: Option<String>,
    pub(crate) requested_host: RequestedHost,
}

impl RustdocRedirectorParams {
    /// The first segment of the request path, where legacy root-level static assets end up.
    pub(crate) fn first_path_element(&self) -> Option<&str> {
        if self.requested_host.subdomain().is_some() {
            self.version.as_deref()
        } else {
            Some(&self.name)
        }
    }

    /// The requested version, `latest` when there is none.
    ///
    /// Only parsed on demand, after the handler dealt with its edge cases: on crate subdomains
    /// the first path element (e.g. a legacy `style.css`) ends up in `version`.
    pub(crate) fn req_version(&self) -> Result<ReqVersion, AxumNope> {
        match &self.version {
            Some(version) => version
                .parse()
                .context("couldn't parse version")
                .map_err(AxumNope::BadRequest),
            None => Ok(ReqVersion::default()),
        }
    }
}

impl<S> FromRequestParts<S> for RustdocRedirectorParams
where
    S: Send + Sync,
{
    type Rejection = AxumNope;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        let requested_host = parts.extract::<RequestedHost>().await?;

        Ok(if let Some(subdomain) = requested_host.subdomain() {
            let Path(params) = parts.extract::<Path<SubdomainUrlParams>>().await?;
            Self {
                name: subdomain.to_owned(),
                version: params.version,
                target: params.target,
                requested_host,
            }
        } else {
            let Path(params) = parts.extract::<Path<UrlParams>>().await?;

            Self {
                name: params.name,
                version: params.version,
                target: params.target,
                requested_host,
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{extract, on_apex, on_subdomain};
    use docs_rs_headers::testing::SUBDOMAIN_HOST;
    use docs_rs_types::testing::{KRATE, V1};
    use http::HeaderMap;
    use test_case::test_case;

    const TARGET: &str = "x86_64-pc-windows-msvc";

    #[test_case(on_apex, "/{name}", "/krate", None, None, Some("krate"); "apex, name")]
    #[test_case(
        on_apex, "/{name}/{version}/{target}", "/krate/1.0.0/x86_64-pc-windows-msvc",
        Some("1.0.0"), Some(TARGET), Some("krate");
        "apex, target"
    )]
    #[test_case(on_subdomain, "/", "/", None, None, None; "subdomain, root")]
    #[test_case(
        on_subdomain, "/{version}/{target}", "/1.0.0/x86_64-pc-windows-msvc",
        Some("1.0.0"), Some(TARGET), Some("1.0.0");
        "subdomain, target"
    )]
    #[test_case(
        on_subdomain, "/{version}", "/style.css",
        Some("style.css"), None, Some("style.css");
        "subdomain, root-level static file"
    )]
    #[tokio::test]
    async fn extract_params(
        headers: fn(&mut HeaderMap),
        route: &str,
        path: &str,
        version: Option<&str>,
        target: Option<&str>,
        first_path_element: Option<&str>,
    ) -> anyhow::Result<()> {
        let params: RustdocRedirectorParams = extract(route, path, headers).await?;

        assert_eq!(params.name, KRATE.as_str());
        assert_eq!(params.version.as_deref(), version);
        assert_eq!(params.target.as_deref(), target);
        assert_eq!(params.first_path_element(), first_path_element);
        Ok(())
    }

    #[test_case(None, Some(ReqVersion::Latest); "missing")]
    #[test_case(Some("1.0.0"), Some(ReqVersion::Exact(V1)); "exact")]
    #[test_case(Some("style.css"), None; "static file")]
    fn req_version(version: Option<&str>, expected: Option<ReqVersion>) {
        let params = RustdocRedirectorParams {
            name: KRATE.to_string(),
            version: version.map(Into::into),
            target: None,
            requested_host: RequestedHost::test(SUBDOMAIN_HOST),
        };
        assert_eq!(params.req_version().ok(), expected);
    }
}
