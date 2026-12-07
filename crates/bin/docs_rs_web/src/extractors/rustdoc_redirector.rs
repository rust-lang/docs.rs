use crate::{
    error::AxumNope,
    extractors::{Path, RequestedHost},
};
use anyhow::anyhow;
use axum::{RequestPartsExt as _, extract::FromRequestParts};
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
    pub(crate) version: Option<String>,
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
}

impl<S> FromRequestParts<S> for RustdocRedirectorParams
where
    S: Send + Sync,
{
    type Rejection = AxumNope;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        let requested_host = parts.extract::<RequestedHost>().await?;
        Ok(if let Some(subdomain) = requested_host.subdomain() {
            let Path(params) =
                parts
                    .extract::<Path<SubdomainUrlParams>>()
                    .await
                    .map_err(|err| {
                        AxumNope::BadRequest(
                            anyhow!(err).context("error parsing subdomain url params"),
                        )
                    })?;

            RustdocRedirectorParams {
                name: subdomain.to_string(),
                version: params.version,
                target: params.target,
                requested_host,
            }
        } else {
            let Path(params) = parts.extract::<Path<UrlParams>>().await.map_err(|err| {
                AxumNope::BadRequest(anyhow!(err).context("error parsing full url params"))
            })?;
            RustdocRedirectorParams {
                name: params.name,
                version: params.version,
                target: params.target,
                requested_host,
            }
        })
    }
}
