//! rustdoc handlerr

use crate::{
    BUILD_VERSION, Config, RUSTDOC_STATIC_STORAGE_PREFIX,
    cache::{CachePolicy, STATIC_ASSET_CACHE_POLICY},
    error::{AxumNope, AxumResult},
    extractors::{
        DbConnection, Path, RequestedHost, WantedCompression,
        rustdoc::{PageKind, RustdocParams, UrlParams},
        rustdoc_redirector::RustdocRedirectorParams,
    },
    file::StreamingFile,
    handlers::axum_cached_redirect,
    match_release::match_version,
    metadata::MetaData,
    metrics::WebMetrics,
    middleware::csp::Csp,
    page::{
        TemplateData,
        templates::{RenderBrands, RenderSolid, filters},
    },
    routes::cached_static_redirect,
    search_indexing::SearchIndexing,
    utils,
};
use anyhow::{Context as _, anyhow};
use askama::Template;
use axum::{
    body::Body,
    extract::{Extension, MatchedPath, Query, RawQuery, State},
    http::StatusCode,
    response::{IntoResponse, Response as AxumResponse},
};
use axum_extra::{
    headers::{ContentType, ETag, Header as _, HeaderMapExt as _},
    typed_header::TypedHeader,
};
use docs_rs_database::Pool;
use docs_rs_headers::{ETagComputer, IfNoneMatch};
use docs_rs_rustdoc_json::RustdocJsonFormatVersion;
use docs_rs_storage::{
    AsyncStorage, PathNotFoundError, StreamingBlob, rustdoc_archive_path, rustdoc_json_path,
};
use docs_rs_types::{ByteSize, CompressionAlgorithm, KrateName, ReqVersion};
use docs_rs_uri::EscapedURI;
use http::{HeaderMap, HeaderValue, Uri, header::CONTENT_DISPOSITION};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    iter,
    sync::{Arc, LazyLock},
};
use tracing::{Instrument, error, info_span, instrument, trace};

/// generate a "attachment" content disposition header for downloads.
///
/// Used in archive-download & json-download endpoints.
///
/// Typically I like typed-headers more, but the `headers::ContentDisposition` impl is lacking,
/// and I don't want to rebuild it now.
fn generate_content_disposition_header(storage_path: &str) -> anyhow::Result<HeaderValue> {
    format!(
        "attachment; filename=\"{}\"",
        storage_path.replace("/", "-")
    )
    .parse()
    .map_err(Into::into)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OfficialCrateDescription {
    pub(crate) name: KrateName,
    pub(crate) aliases: Vec<KrateName>,
    pub(crate) href: Uri,
    pub(crate) description: &'static str,
}

pub(crate) static DOC_RUST_LANG_ORG_REDIRECTS: LazyLock<
    HashMap<KrateName, OfficialCrateDescription>,
> = LazyLock::new(|| {
    HashMap::from_iter(
        [
            OfficialCrateDescription {
                name: "alloc".parse().unwrap(),
                aliases: vec!["liballoc".parse().unwrap()],
                href: "https://doc.rust-lang.org/stable/alloc/".parse().unwrap(),
                description: "Rust alloc library",
            },
            OfficialCrateDescription {
                name: "core".parse().unwrap(),
                aliases: vec!["libcore".parse().unwrap()],
                href: "https://doc.rust-lang.org/stable/core/".parse().unwrap(),
                description: "Rust core library",
            },
            OfficialCrateDescription {
                name: "proc_macro".parse().unwrap(),
                aliases: vec![
                    "libproc_macro".parse().unwrap(),
                    "proc-macro".parse().unwrap(),
                    "libproc-macro".parse().unwrap(),
                ],
                href: "https://doc.rust-lang.org/stable/proc_macro/"
                    .parse()
                    .unwrap(),
                description: "Rust proc_macro library",
            },
            OfficialCrateDescription {
                name: "std".parse().unwrap(),
                aliases: vec!["libstd".parse().unwrap()],
                href: "https://doc.rust-lang.org/stable/std/".parse().unwrap(),
                description: "Rust standard library",
            },
            OfficialCrateDescription {
                name: "test".parse().unwrap(),
                aliases: vec!["libtest".parse().unwrap()],
                href: "https://doc.rust-lang.org/stable/test/".parse().unwrap(),
                description: "Rust test library",
            },
            OfficialCrateDescription {
                name: "rustc".parse().unwrap(),
                aliases: vec![],
                href: "https://doc.rust-lang.org/nightly/nightly-rustc/"
                    .parse()
                    .unwrap(),
                description: "rustc API",
            },
            OfficialCrateDescription {
                name: "rustdoc".parse().unwrap(),
                aliases: vec![],
                href: "https://doc.rust-lang.org/nightly/nightly-rustc/rustdoc/"
                    .parse()
                    .unwrap(),
                description: "rustdoc API",
            },
        ]
        .into_iter()
        .flat_map(|desc| {
            iter::once(desc.name.clone())
                .chain(desc.aliases.clone())
                .map(move |name| (name, desc.clone()))
        }),
    )
});

/// try to serve a toolchain specific asset from the legacy location.
///
/// Newer rustdoc builds use a specific subfolder on the bucket,
/// a new `static-root-path` prefix (`/-/rustdoc.static/...`), which
/// is served via our `static_asset_handler`.
///
/// The legacy location is the root, both on the bucket & the URL
/// path, which is suboptimal since the route overlaps with other routes.
///
/// See also https://github.com/rust-lang/docs.rs/pull/1889
async fn try_serve_legacy_toolchain_asset(
    storage: Arc<AsyncStorage>,
    path: impl AsRef<str>,
    if_none_match: Option<&IfNoneMatch>,
) -> AxumResult<AxumResponse> {
    let path = path.as_ref().to_owned();
    // FIXME: this could be optimized: when a path doesn't exist
    // in storage, we don't need to recheck on every request.
    // Existing files are returned with caching headers, so
    // are cached by the CDN.
    // If cached, it doesn't need to be invalidated,
    // since new nightly versions will always put their
    // toolchain specific resources into the new folder,
    // which is reached via the new handler.
    Ok(StreamingFile::from_path(&storage, &path)
        .await?
        .into_response(if_none_match, STATIC_ASSET_CACHE_POLICY))
}

/// Redirects to `url`, optionally with a search for `path_in_crate`.
///
/// Fails when the redirect would lead to the requested URL again.
fn redirect_to_doc(
    original_uri: &Uri,
    url: EscapedURI,
    cache_policy: CachePolicy,
    path_in_crate: Option<&str>,
) -> AxumResult<AxumResponse> {
    let url = if let Some(path) = path_in_crate {
        url.append_query_pair("search", path)
    } else {
        url
    };

    // links to the current origin are always relative, absolute ones go to another host.
    if original_uri.path() == url.path() && url.authority().is_none() && url.fragment().is_none() {
        return Err(anyhow!(
            "infinite redirect detected, \noriginal_uri = {}, redirect_url = {}",
            original_uri,
            url
        )
        .into());
    }

    trace!(%url, ?cache_policy, path_in_crate, "redirect to doc");
    Ok(axum_cached_redirect(url, cache_policy)?)
}

/// Handler called for `/:crate` and `/:crate/:version` URLs. Automatically redirects to the docs
/// or crate details page based on whether the given crate version was successfully built.
#[allow(clippy::too_many_arguments)]
#[instrument(skip(storage, pool))]
pub(crate) async fn rustdoc_redirector_handler(
    params: RustdocRedirectorParams,
    original_uri: Uri,
    matched_path: MatchedPath,
    State(storage): State<Arc<AsyncStorage>>,
    State(pool): State<Pool>,
    if_none_match: Option<TypedHeader<IfNoneMatch>>,
    RawQuery(original_query): RawQuery,
) -> AxumResult<impl IntoResponse> {
    // edge case 1:
    // global static assets for older builds are served from the root, which ends up
    // in this handler as the first path element.
    if let Some(first_path_element) = params.first_path_element()
        && let Some((_, extension)) = first_path_element.rsplit_once('.')
        && ["css", "js", "png", "svg", "woff", "woff2"]
            .binary_search(&extension)
            .is_ok()
    {
        return try_serve_legacy_toolchain_asset(
            storage,
            first_path_element,
            if_none_match.as_deref(),
        )
        .instrument(info_span!("serve static asset"))
        .await;
    }

    // edge case 2:
    // Redirect all `.ico` requests to the global favicon location.
    if original_uri.path().to_lowercase().ends_with(".ico") {
        // redirect all ico requests
        // originally from:
        // https://github.com/rust-lang/docs.rs/commit/f3848a34c391841a2516a9e6ad1f80f6f490c6d0
        return Ok(cached_static_redirect(&params.requested_host, "favicon.ico").into_response());
    }

    // edge case 3:
    // we split `{krate}::{what_to_search}` here from the `{name}` param.
    let (crate_name, path_in_crate) = match params.name.split_once("::") {
        Some((krate, path)) => (krate.to_owned(), Some(path.to_owned())),
        None => (params.name.clone(), None),
    };

    // If we're here, we only should have valid crate names.
    let crate_name: KrateName = crate_name
        .parse()
        .context("couldn't parse crate name")
        .map_err(AxumNope::BadRequest)?;

    // edge case 4:
    // official rust crates redirect to doc.rust-lang.org
    if let Some(description) = DOC_RUST_LANG_ORG_REDIRECTS.get(&crate_name) {
        let target_uri =
            EscapedURI::from_uri(description.href.clone()).append_raw_query(original_query);
        return redirect_to_doc(
            &original_uri,
            target_uri,
            CachePolicy::ForeverInCdnAndStaleInBrowser(crate_name.into()),
            path_in_crate.as_deref(),
        );
    }

    let version = params.req_version()?;

    // after we handled the edge cases above we can generate our "normal"
    // `RustdocParam`.
    let params = RustdocParams::from_parts(
        UrlParams {
            name: crate_name.clone(),
            version,
            target: params.target,
            path: None,
        },
        original_uri.clone(),
        matched_path,
        params.requested_host,
    )
    .map_err(AxumNope::BadRequest)?
    .with_page_kind(PageKind::Rustdoc);

    // NOTE: we try to shorten the time we hold the database connection from the pool.
    let mut conn = pool.get_async().await?;

    // it doesn't matter if the version that was given was exact or not, since we're redirecting
    // anyway
    let matched_release = match_version(&mut conn, &crate_name, &params.req_version().clone())
        .await?
        .into_exactly_named()
        .into_canonical_req_version();

    // after `match_version` we should only use `matched_release.name()` and not the initial
    // crate_name, because `.into_exactly_named` above might give us a corrected name.
    drop(crate_name);

    let params = params.apply_matched_release(&matched_release);
    trace!(
        ?matched_release,
        ?params,
        "parsed params with matched version"
    );

    // we might get requests to crate-specific JS/CSS files here.
    if params.inner_path().ends_with(".js") || params.inner_path().ends_with(".css") {
        let inner_path = params.inner_path();
        // this URL is actually from a crate-internal path, serve it there instead
        return async {
            let metadata = MetaData::from_matched_release(&mut conn, &matched_release).await?;

            // NOTE: we want to give back the db connection to the pool
            // before we do the long S3 requests.
            drop(conn);

            match storage
                .stream_rustdoc_file(
                    params.name(),
                    &metadata.version,
                    metadata.latest_build_id,
                    inner_path,
                )
                .await
            {
                Ok(blob) => Ok(StreamingFile(blob)
                    .into_response(if_none_match.as_deref(), STATIC_ASSET_CACHE_POLICY)),
                Err(err) => {
                    if !matches!(err.downcast_ref(), Some(AxumNope::ResourceNotFound))
                        && !matches!(err.downcast_ref(), Some(PathNotFoundError))
                    {
                        error!(inner_path, ?err, "got error serving file");
                    }
                    // FIXME: we sometimes still get requests for toolchain
                    // specific static assets under the crate/version/ path.
                    // This is fixed in rustdoc, but pending a rebuild for
                    // docs that were affected by this bug.
                    // https://github.com/rust-lang/docs.rs/issues/1979
                    if inner_path.starts_with("search-") || inner_path.starts_with("settings-") {
                        try_serve_legacy_toolchain_asset(
                            storage,
                            inner_path,
                            if_none_match.as_deref(),
                        )
                        .await
                    } else {
                        Err(err.into())
                    }
                }
            }
        }
        .instrument(info_span!("serve asset for crate"))
        .await;
    }

    if matched_release.rustdoc_status() {
        Ok(redirect_to_doc(
            &original_uri,
            params.rustdoc_url().append_raw_query(original_query),
            if matched_release.is_latest_url() {
                CachePolicy::ForeverInCdn(params.name().into())
            } else {
                CachePolicy::ForeverInCdnAndStaleInBrowser(params.name().into())
            },
            path_in_crate.as_deref(),
        )?
        .into_response())
    } else {
        Ok(axum_cached_redirect(
            params.crate_details_url().append_raw_query(original_query),
            CachePolicy::ForeverInCdn(params.name().into()),
        )?
        .into_response())
    }
}

#[derive(Template, Serialize)]
#[template(path = "rustdoc/topbar.html")]
pub struct RustdocPage {
    pub latest_path: EscapedURI,
    pub permalink_path: EscapedURI,
    /// The lazy-loaded crate dropdown, with the page's query for its permalink & version links.
    /// Other crate pages set `None` and get a plain link in the topbar.
    crate_details_menu_url: EscapedURI,
    // true if we are displaying the latest version of the crate, regardless
    // of whether the URL specifies a version number or the string "latest."
    pub is_latest_version: bool,
    // true if the URL specifies a version using the string "latest."
    pub is_latest_url: bool,
    pub is_prerelease: bool,
    pub metadata: MetaData,
    pub current_target: String,
    params: RustdocParams,
    /// rendered into the `<head>`, part of this struct so changes end up in the ETag.
    pub(crate) head_scripts: Vec<EscapedURI>,
}

impl RustdocPage {
    /// generate an ETag for this rustdoc page, currently based on
    /// * the ETag of the original rustdoc HTML file
    /// * the BUILD_VERSION
    /// * the serialized RustdocPage struct
    ///
    /// we might not use all of the details in html rewriting, so we might
    /// change the etag more often than we could, but this is for now the
    /// safe and easy way.
    ///
    /// Can be optimized by removing data from the struct or its children
    /// that we don't need in the HTML rewriting.
    #[instrument(skip_all)]
    fn generate_etag(&self, original_rustdoc_html_etag: &ETag) -> ETag {
        let mut etag = ETagComputer::new();

        // a new release might change the HTML we generate
        etag.consume(BUILD_VERSION);

        {
            // add the etag of the original rustdoc file from storage.
            //
            // This is a little annoying, there is no other way to get the inner
            // entity-tag value out of an `headers::ETag`.
            let mut map = HeaderMap::with_capacity(1);
            map.typed_insert(original_rustdoc_html_etag.clone());
            etag.consume(map.get(ETag::name()).expect("we just inserted this header"));
        }

        // we assume that all the info we put into the `RustdocPage` struct might change the
        // page content. So we have to pipe all of it into the ETag.
        // I chose to add the additional postcard dependency because I was worried about the
        // added processing time when handling these responses, since this is our
        // most accessed handler on the origin.
        postcard::to_io(self, &mut etag)
            .expect("postcard::to_io can only when the underlying write fails, which it can't");

        etag.finalize()
    }

    #[instrument(skip_all)]
    async fn into_response(
        self: &Arc<Self>,
        requested_host: RequestedHost,
        template_data: Arc<TemplateData>,
        otel_metrics: Arc<WebMetrics>,
        rustdoc_html: StreamingBlob,
        max_parse_memory: ByteSize,
        if_none_match: Option<&IfNoneMatch>,
    ) -> AxumResponse {
        let crate_name = &self.metadata.name;

        let cache_policy = if self.is_latest_url {
            CachePolicy::ForeverInCdn(crate_name.into())
        } else {
            CachePolicy::ForeverInCdnAndStaleInBrowser(crate_name.into())
        };
        let search_indexing = SearchIndexing::latest_only(self.is_latest_url);

        let etag = rustdoc_html
            .etag
            .as_ref()
            .map(|etag| self.generate_etag(etag));

        if let Some(if_none_match) = if_none_match
            && let Some(ref etag) = etag
            && !if_none_match.precondition_passes(etag)
        {
            (
                StatusCode::NOT_MODIFIED,
                search_indexing,
                TypedHeader(etag.clone()),
                Extension(cache_policy),
            )
                .into_response()
        } else {
            (
                StatusCode::OK,
                search_indexing,
                etag.map(TypedHeader),
                Extension(cache_policy),
                TypedHeader(ContentType::from(mime::TEXT_HTML_UTF_8)),
                Body::from_stream(utils::html_rewrite::rewrite_rustdoc_html_stream(
                    requested_host,
                    template_data,
                    rustdoc_html.content,
                    max_parse_memory,
                    self.clone(),
                    otel_metrics,
                )),
            )
                .into_response()
        }
    }

    pub(crate) fn use_direct_platform_links(&self) -> bool {
        !&self.latest_path.path().contains("/target-redirect/")
    }
}

/// Serves documentation generated by rustdoc.
///
/// This includes all HTML files for an individual crate, as well as the `search-index.js`, which is
/// also crate-specific.
#[allow(clippy::too_many_arguments)]
#[instrument(skip_all)]
pub(crate) async fn rustdoc_html_server_handler(
    params: RustdocParams,
    requested_host: RequestedHost,
    State(otel_metrics): State<Arc<WebMetrics>>,
    State(templates): State<Arc<TemplateData>>,
    State(storage): State<Arc<AsyncStorage>>,
    State(config): State<Arc<Config>>,
    Extension(csp): Extension<Arc<Csp>>,
    RawQuery(original_query): RawQuery,
    if_none_match: Option<TypedHeader<IfNoneMatch>>,
    mut conn: DbConnection,
) -> AxumResult<AxumResponse> {
    let params = params.with_page_kind(PageKind::Rustdoc);

    trace!(?params, ?original_query, "original params");
    // Pages generated by Rustdoc are not ready to be served with a CSP yet.
    csp.suppress(true);

    trace!("match version");

    // Check the database for releases with the requested version while doing the following:
    // * If no matching releases are found, return a 404 with the underlying error
    // Then:
    // * If both the name and the version are an exact match, return the version of the crate.
    // * If there is an exact match, but the requested crate name was corrected (dashes vs. underscores), redirect to the corrected name.
    // * If there is a semver (but not exact) match, redirect to the exact version.
    let matched_release = match_version(&mut conn, params.name(), params.req_version()).await?;
    let matched_release = if params.is_on_subdomain() {
        // the subdomain is always the dashed, lowercase name (`foo-bar.docs.rs` for `foo_bar`),
        // `match_version` finds the crate regardless of `-` vs `_`. A redirect to the
        // corrected name would lead to the same subdomain again, so we just continue with
        // the real name.
        matched_release.into_exactly_named()
    } else {
        matched_release.into_exactly_named_or_else(|corrected_name, req_version| {
            AxumNope::Redirect(
                params
                    .clone()
                    .with_name(corrected_name)
                    .with_req_version(req_version)
                    .rustdoc_url()
                    .append_raw_query(original_query.as_deref()),
                CachePolicy::NoCaching,
            )
        })?
    };
    let matched_release =
        matched_release.into_canonical_req_version_or_else(|confirmed_name, version| {
            let params = params.clone().with_req_version(version);
            AxumNope::Redirect(
                params.rustdoc_url(),
                CachePolicy::ForeverInCdn(confirmed_name.into()),
            )
        })?;
    let params = params.apply_matched_release(&matched_release);

    if !matched_release.rustdoc_status() {
        return Ok(axum_cached_redirect(
            params.crate_details_url(),
            CachePolicy::ForeverInCdn(matched_release.name.into()),
        )?
        .into_response());
    }

    let metadata = MetaData::from_matched_release(&mut conn, &matched_release).await?;

    // NOTE: we want to give back the db connection to the pool
    // before we do the long S3 requests.
    drop(conn);

    trace!(
        ?params,
        doc_targets=?metadata.doc_targets,
        default_target=?metadata.default_target,

        "parsed params"
    );

    if params.target_is_default() {
        // if visiting the full path to the default target, remove the target from the path
        // expects a req_path that looks like `[/:target]/.*`
        return Ok(axum_cached_redirect(
            params
                .rustdoc_url()
                .append_raw_query(original_query.as_deref()),
            CachePolicy::ForeverInCdn(metadata.name.clone().into()),
        )?);
    }

    let storage_path = params.storage_path();

    trace!(
        storage_path,
        inner_path = params.inner_path(),
        "try fetching from storage"
    );

    // Attempt to load the given file from storage.
    let blob = match storage
        .stream_rustdoc_file(
            params.name(),
            &metadata.version,
            metadata.latest_build_id,
            &storage_path,
        )
        .await
    {
        Ok(file) => file,
        Err(err) => {
            if !matches!(err.downcast_ref(), Some(AxumNope::ResourceNotFound))
                && !matches!(err.downcast_ref(), Some(PathNotFoundError))
            {
                // a storage error is no 404, so skip the fallbacks below,
                // they cache their redirects forever.
                // Logged once when the `InternalError` response is rendered.
                return Err(err
                    .context(format!("got error serving {storage_path}"))
                    .into());
            }

            if !params.path_is_folder() && params.file_extension().is_none() {
                // for 404s we try again attaching `/index.html` if:
                // * the path doesn't already ends with `/`, because then we already tried this path
                // * the path doesn't contain a file extension. in this case, we won't ever find
                //   a file with another `/index.html` attached.

                let mut new_path = params.inner_path().trim_end_matches('/').to_owned();
                new_path.push_str("/index.html");
                let params = params.clone().with_inner_path(new_path);

                if storage
                    .rustdoc_file_exists(
                        params.name(),
                        &metadata.version,
                        metadata.latest_build_id,
                        &params.storage_path(),
                    )
                    .await?
                {
                    return Ok(axum_cached_redirect(
                        params
                            .rustdoc_url()
                            .append_raw_query(original_query.as_deref()),
                        CachePolicy::ForeverInCdn(metadata.name.clone().into()),
                    )?);
                }
            }

            if params.doc_target().is_some() {
                // This is a target, not a module; it may not have been built.
                // Redirect to the default target and show a search page instead of a hard 404.
                // NOTE: I'm not sure about the use-case here.
                // we are forwarding 404s to a target-redirect ( = likely a search),
                // but only if the first element after the version is a target?
                return Ok(axum_cached_redirect(
                    params.target_redirect_url(),
                    CachePolicy::ForeverInCdn(metadata.name.clone().into()),
                )?);
            }

            if storage_path
                == format!(
                    "{}/index.html",
                    metadata.target_name.as_deref().expect(
                        "we check rustdoc_status = true above, and with docs we have target_name"
                    )
                )
            {
                error!(
                    krate = %params.name(),
                    version = %metadata.version,
                    original_path = params.original_path(),
                    storage_path,
                    "Couldn't find crate documentation root on storage.
                        Something is wrong with the build."
                )
            }

            // The crate and version exist and have docs, but this specific
            // page within them does not (e.g. a module removed/renamed in a
            // newer release reached via `/latest/`). Return a 404 that
            // acknowledges the version and offers recovery links instead of a
            // bare "resource not found" (issue #2568).
            return Err(AxumNope::ResourceNotFoundInVersion {
                name: params.name().clone(),
                version: metadata.version,
                is_latest_url: params.req_version().is_latest(),
                version_root_url: params.clone().with_inner_path("").rustdoc_url(),
                crate_details_url: params.crate_details_url(),
            });
        }
    };

    // Serve non-html files directly
    if !storage_path.ends_with(".html") {
        trace!(?storage_path, "serve asset");

        // default asset caching behaviour is `Cache::ForeverInCdnAndBrowser`.
        // This is an edge-case when we serve invocation specific static assets under `/latest/`:
        // https://github.com/rust-lang/docs.rs/issues/1593
        return Ok(
            StreamingFile(blob).into_response(if_none_match.as_deref(), STATIC_ASSET_CACHE_POLICY)
        );
    }

    let latest_release = matched_release.latest_release.as_ref();

    // Get the latest version of the crate
    let latest_version = latest_release
        .map(|release| release.version.clone())
        .unwrap_or_else(|| metadata.version.clone());
    let is_latest_version = latest_version == metadata.version;
    let is_prerelease = !(metadata.version.pre.is_empty());

    let latest_path = if latest_release.is_some_and(|release| release.build_status.is_success()) {
        params
            .clone()
            .with_req_version(&ReqVersion::Latest)
            .target_redirect_url()
    } else {
        params
            .clone()
            .with_req_version(&ReqVersion::Latest)
            .crate_details_url()
    }
    .append_raw_query(original_query.as_deref());

    let permalink_path = params
        .clone()
        .with_req_version(&metadata.version)
        .rustdoc_url()
        .append_raw_query(original_query.as_deref());
    let crate_details_menu_url = params
        .crate_details_partial_url()
        .append_raw_query(original_query.as_deref());

    let current_target = params.doc_target_or_default().unwrap_or_default();

    // Build the page of documentation,
    let page = Arc::new(RustdocPage {
        latest_path,
        permalink_path,
        crate_details_menu_url,
        is_latest_version,
        is_latest_url: params.req_version().is_latest(),
        is_prerelease,
        metadata,
        current_target: current_target.to_owned(),
        params,
        head_scripts: config.head_scripts.clone(),
    });
    Ok(page
        .into_response(
            requested_host,
            templates,
            otel_metrics,
            blob,
            config.max_parse_memory,
            if_none_match.as_deref(),
        )
        .await)
}

#[instrument(skip_all)]
pub(crate) async fn target_redirect_handler(
    params: RustdocParams,
    mut conn: DbConnection,
    State(storage): State<Arc<AsyncStorage>>,
) -> AxumResult<impl IntoResponse> {
    let params = params.with_page_kind(PageKind::Rustdoc);

    trace!(params=?params, "target redirect endpoint with params");

    let matched_release = match_version(&mut conn, params.name(), params.req_version()).await?;
    let matched_release = if params.is_on_subdomain() {
        // the host label is always dashed & lowercase, so we need the crate's real name to find
        // its files. On the apex, the page we redirect to corrects the name.
        matched_release.into_exactly_named()
    } else {
        matched_release
    }
    .into_canonical_req_version_or_else(|_, _| AxumNope::VersionNotFound)?;
    let params = params.apply_matched_release(&matched_release);
    trace!(?params, "parsed params");

    if !matched_release.rustdoc_status() {
        return Ok(axum_cached_redirect(
            params.crate_details_url(),
            if matched_release.is_latest_url() {
                CachePolicy::ForeverInCdn(matched_release.name.into())
            } else {
                CachePolicy::ForeverInCdnAndStaleInBrowser(matched_release.name.into())
            },
        )?);
    }

    let metadata = MetaData::from_matched_release(&mut conn, &matched_release).await?;

    // NOTE: we want to give back the db connection to the pool
    // before we do the long S3 requests.
    drop(conn);

    let storage_path = params.storage_path();
    trace!(storage_path, "checking if path exists in other version");
    let redirect_uri = if storage
        .rustdoc_file_exists(
            params.name(),
            &metadata.version,
            metadata.latest_build_id,
            &storage_path,
        )
        .await?
    {
        // Simple case: page exists in the other target & version, so just change these
        trace!(storage_path, "path exist, redirecting");
        params.rustdoc_url()
    } else {
        trace!(
            storage_path,
            "path doesn't exist, generating redirect to search"
        );
        params.generate_fallback_url()
    };

    trace!(?redirect_uri, "generate URL");
    Ok(axum_cached_redirect(
        redirect_uri,
        if params.req_version().is_latest() {
            CachePolicy::ForeverInCdn(metadata.name.into())
        } else {
            CachePolicy::ForeverInCdnAndStaleInBrowser(metadata.name.into())
        },
    )?)
}

#[derive(Debug, Deserialize)]
pub(crate) struct BadgeQueryParams {
    version: Option<ReqVersion>,
}

#[instrument(skip_all)]
pub(crate) async fn badge_handler(
    Path(name): Path<KrateName>,
    Query(query): Query<BadgeQueryParams>,
) -> AxumResult<impl IntoResponse> {
    let url = url::Url::parse(&format!(
        "https://img.shields.io/docsrs/{name}/{}",
        query.version.unwrap_or_default(),
    ))
    .context("could not parse URL")?;

    Ok((
        StatusCode::MOVED_PERMANENTLY,
        [(http::header::LOCATION, url.to_string())],
        Extension(CachePolicy::ForeverInCdnAndBrowser),
    ))
}

#[derive(Clone, Debug, Deserialize)]
pub(crate) struct JsonDownloadParams {
    pub(crate) format_version: Option<String>,
}

#[instrument(skip_all)]
pub(crate) async fn json_download_handler(
    mut params: RustdocParams,
    Path(json_params): Path<JsonDownloadParams>,
    mut conn: DbConnection,
    State(storage): State<Arc<AsyncStorage>>,
    wanted_compression: Option<WantedCompression>,
    if_none_match: Option<TypedHeader<IfNoneMatch>>,
) -> AxumResult<AxumResponse> {
    let matched_release = match_version(&mut conn, params.name(), params.req_version())
        .await?
        .assume_exact_name()?
        .into_canonical_req_version_or_else(|confirmed_name, version| {
            let params = params
                .clone()
                .with_name(confirmed_name)
                .with_req_version(version);

            AxumNope::Redirect(
                params.json_download_url(
                    wanted_compression.clone().map(|c| c.0),
                    json_params.format_version.as_deref(),
                ),
                CachePolicy::ForeverInCdn(confirmed_name.into()),
            )
        })?;

    // this validates the doc ttarget too
    params = params.apply_matched_release(&matched_release);

    if params.doc_target().is_none() && !params.inner_path().is_empty() {
        // an unknown target leads to doc-target being removed, and the target being
        // added to the inner path
        return Err(AxumNope::TargetNotFound);
    }

    if !matched_release.rustdoc_status() {
        // without docs we'll never have JSON docs too
        return Err(AxumNope::ResourceNotFound);
    }

    let name = matched_release.name;
    let version = matched_release.release.version;

    // NOTE: we want to give back the db connection to the pool
    // before we do the long S3 requests.
    drop(conn);

    let wanted_format_version = if let Some(request_format_version) = json_params.format_version {
        // axum doesn't support extension suffixes in the route yet, not as parameter, and not
        // statically, when combined with a parameter (like `.../{format_version}.gz`).
        // This is solved in matchit 0.8.6, but not yet in axum:
        // https://github.com/ibraheemdev/matchit/issues/17
        // https://github.com/tokio-rs/axum/pull/3143
        //
        // Because of this we have cases where `format_version` also contains a file extension
        // suffix like `.zstd`. `wanted_compression` is already extracted above, so we only
        // need to strip the extension from the `format_version` before trying to parse it.
        let stripped_format_version = if let Some(ref wanted_compression) = wanted_compression {
            request_format_version
                .strip_suffix(&format!(".{}", wanted_compression.file_extension()))
                .expect("should exist")
        } else {
            &request_format_version
        };

        stripped_format_version
            .parse::<RustdocJsonFormatVersion>()
            .context("can't parse format version")
            .map_err(AxumNope::BadRequest)?
    } else {
        RustdocJsonFormatVersion::Latest
    };

    let wanted_compression = wanted_compression.map(|c| c.0).unwrap_or_default();

    let target = params.doc_target().unwrap_or_else(|| {
        params
            .default_target()
            .expect("with applied matched version we always have a default target")
    });

    let storage_path = rustdoc_json_path(
        &name,
        &version,
        target,
        wanted_format_version,
        Some(wanted_compression),
    );

    let cache_policy = CachePolicy::ForeverInCdn(name.clone().into());

    let (mut response, updated_storage_path) = match storage.get_raw_stream(&storage_path).await {
        Ok(file) => (
            StreamingFile(file).into_response(if_none_match.as_deref(), cache_policy),
            None,
        ),
        Err(err) if matches!(err.downcast_ref(), Some(PathNotFoundError)) => {
            // we have old files on the bucket where we stored zstd compressed files,
            // with content-encoding=zstd & just a `.json` file extension.
            // As a fallback, we redirect to that, if zstd was requested (which is also the default).
            if wanted_compression == CompressionAlgorithm::Zstd {
                let storage_path =
                    rustdoc_json_path(&name, &version, target, wanted_format_version, None);
                // we have an old file with a `.json` extension,
                // redirect to that as fallback
                (
                    StreamingFile(storage.get_raw_stream(&storage_path).await?)
                        .into_response(if_none_match.as_deref(), cache_policy),
                    Some(storage_path),
                )
            } else {
                return Err(AxumNope::ResourceNotFound);
            }
        }
        Err(err) => return Err(err.into()),
    };

    // set content-disposition to attachment to trigger download in browsers
    // For the attachment filename we can use just the filename without the path,
    // since that already contains all the info.
    let storage_path = updated_storage_path.unwrap_or(storage_path);
    let (_, filename) = storage_path.rsplit_once('/').unwrap_or(("", &storage_path));
    response.headers_mut().insert(
        CONTENT_DISPOSITION,
        generate_content_disposition_header(filename)
            .context("could not generate content-disposition header")?,
    );

    Ok(response)
}

#[instrument(skip_all)]
pub(crate) async fn download_handler(
    mut params: RustdocParams,
    mut conn: DbConnection,
    State(storage): State<Arc<AsyncStorage>>,
    if_none_match: Option<TypedHeader<IfNoneMatch>>,
) -> AxumResult<impl IntoResponse> {
    let matched_release = match_version(&mut conn, params.name(), params.req_version())
        .await?
        .assume_exact_name()?
        .into_canonical_req_version_or_else(|confirmed_name, version| {
            let params = params
                .clone()
                .with_name(confirmed_name)
                .with_req_version(version);
            AxumNope::Redirect(
                params.zip_download_url(),
                CachePolicy::ForeverInCdn(confirmed_name.into()),
            )
        })?;

    // NOTE: we want to give back the db connection to the pool
    // before we do the long S3 requests.
    drop(conn);

    params = params.apply_matched_release(&matched_release);

    let version = &matched_release.release.version;
    let archive_path = rustdoc_archive_path(params.name(), version);

    let mut response = StreamingFile(storage.get_raw_stream(&archive_path).await?).into_response(
        if_none_match.as_deref(),
        CachePolicy::ForeverInCdn(matched_release.name.into()),
    );

    // set content-disposition to attachment to trigger download in browsers
    response.headers_mut().insert(
        CONTENT_DISPOSITION,
        generate_content_disposition_header(&archive_path)
            .context("could not generate content-disposition header")?,
    );

    Ok(response)
}

/// Serves shared resources used by rustdoc-generated documentation.
///
/// This serves files from S3, and is pointed to by the `--static-root-path` flag to rustdoc.
#[instrument(skip_all)]
pub(crate) async fn static_asset_handler(
    Path(path): Path<String>,
    State(storage): State<Arc<AsyncStorage>>,
    if_none_match: Option<TypedHeader<IfNoneMatch>>,
) -> AxumResult<impl IntoResponse> {
    let storage_path = format!("{RUSTDOC_STATIC_STORAGE_PREFIX}{path}");

    Ok(StreamingFile::from_path(&storage, &storage_path)
        .await?
        .into_response(if_none_match.as_deref(), STATIC_ASSET_CACHE_POLICY))
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::{Config, cache::CachePolicy, testing::*};
    use anyhow::{Context, Result};
    use docs_rs_cargo_metadata::Dependency;
    use docs_rs_headers::testing::{APEX_HOST, INTERNAL_HOST, SUBDOMAIN_HOST};
    use docs_rs_headers::{Host, HostExt as _, XForwardedHost};
    use docs_rs_registry_api::{CrateOwner, OwnerKind};
    use docs_rs_rustdoc_json::{
        RUSTDOC_JSON_COMPRESSION_ALGORITHMS, read_format_version_from_rustdoc_json,
    };
    use docs_rs_storage::{decompress, testing::check_archive_consistency};
    use docs_rs_types::timestamp;
    use docs_rs_types::{
        Duration, Version,
        testing::{DUMMY, KRATE, V0_1, V1, V2},
    };
    use docs_rs_uri::encode_url_path;
    use http::{
        header::{CONTENT_LENGTH, CONTENT_SECURITY_POLICY},
        uri::Authority,
    };
    use kuchikiki::traits::TendrilSink;
    use pretty_assertions::assert_eq;
    use reqwest::StatusCode;
    use std::{collections::BTreeMap, str::FromStr as _};
    use test_case::test_case;
    use tracing::info;

    #[test_case("/krate/0.1.0/krate/", false; "same url")]
    #[test_case("/krate/latest/krate/", true; "other path")]
    #[test_case("https://docs.rs/krate/0.1.0/krate/", true; "same path on another host")]
    fn redirect_to_doc_detects_infinite_redirects(url: &str, ok: bool) {
        let original_uri = Uri::from_static("/krate/0.1.0/krate/");
        let url = url.parse().unwrap();
        assert_eq!(
            redirect_to_doc(&original_uri, url, CachePolicy::NoCaching, None).is_ok(),
            ok
        );
    }

    // `origin` is the prefix of links to the apex.
    #[test_case(on_apex, "/rust-logo.ico", "")]
    #[test_case(on_apex, "/some-crate/1.0.0/favicon.ico", "")]
    #[test_case(on_subdomain, "/favicon.ico", "https://docs.rs"; "subdomain")]
    #[test_case(on_subdomain, "/rust-logo.ico", "https://docs.rs"; "subdomain, rust logo")]
    #[test_case(on_subdomain, "/1.0.0/favicon.ico", "https://docs.rs"; "subdomain, with version")]
    #[tokio::test(flavor = "multi_thread")]
    async fn favicon_redirect(headers: fn(&mut HeaderMap), path: &str, origin: &str) -> Result<()> {
        let env = TestEnvironment::new().await?;
        let web = env.web_app().await;
        let target = format!("/-/static/v/{}/favicon.ico", crate::STATIC_ASSET_HASH);
        let response = web
            .with_headers(headers)
            .assert_redirect_cached_unchecked(
                path,
                &format!("{origin}{target}"),
                CachePolicy::ForeverInCdn(crate::cache::SURROGATE_KEY_DOCSRS_STATIC.into()),
                env.config(),
            )
            .await?;
        assert_eq!(response.status(), StatusCode::TEMPORARY_REDIRECT);
        // always served by the apex
        web.assert_success(&target).await?;
        Ok(())
    }

    fn has_content_len(headers: &HeaderMap) -> bool {
        let content_length: usize = headers
            .get(CONTENT_LENGTH)
            .unwrap()
            .to_str()
            .unwrap()
            .parse()
            .unwrap();

        content_length > 0
    }

    async fn try_latest_version_redirect(
        krate: &str,
        path: &str,
        web: &impl AxumRouterTestExt,
        config: &Config,
    ) -> Result<Option<String>, anyhow::Error> {
        web.assert_success(path).await?;
        let response = web.get(path).await?;
        response.assert_cache_control(
            CachePolicy::ForeverInCdnAndStaleInBrowser(KrateName::from_str(krate).unwrap().into()),
            config,
        );
        let data = response.text().await?;
        info!(
            "fetched path {} and got content {}\nhelp: if this is missing the header, remember to add <html><head></head><body></body></html>",
            path, data
        );
        let dom = kuchikiki::parse_html().one(data);

        if let Some(elem) = dom
            .select("form > ul > li > a.warn")
            .expect("invalid selector")
            .next()
        {
            let link = elem.attributes.borrow().get("href").unwrap().to_string();
            let response = web.get(&link).await?;
            response.assert_cache_control(
                CachePolicy::ForeverInCdn(KrateName::from_str(krate).unwrap().into()),
                config,
            );
            assert!(response.status().is_success() || response.status().is_redirection());
            Ok(Some(link))
        } else {
            Ok(None)
        }
    }

    async fn latest_version_redirect(
        krate: &str,
        path: &str,
        web: &impl AxumRouterTestExt,
        config: &Config,
    ) -> Result<String, anyhow::Error> {
        try_latest_version_redirect(krate, path, web, config)
            .await?
            .with_context(|| anyhow!("no redirect found for {}", path))
    }

    #[test]
    // https://github.com/rust-lang/docs.rs/issues/2313
    fn help_html() {
        async_wrapper(|env| async move {
            env.fake_release()
                .await
                .name("krate")
                .version("0.1.0")
                .rustdoc_file("help.html")
                .create()
                .await?;
            let web = env.web_app().await;
            web.assert_success_cached(
                "/krate/0.1.0/help.html",
                CachePolicy::ForeverInCdnAndStaleInBrowser(
                    KrateName::from_str("krate").unwrap().into(),
                ),
                env.config(),
            )
            .await?;

            web.assert_success_and_conditional_get("/krate/0.1.0/help.html")
                .await?;
            Ok(())
        });
    }

    #[test]
    // regression test for https://github.com/rust-lang/docs.rs/issues/552
    fn settings_html() {
        async_wrapper(|env| async move {
            // first release works, second fails
            env.fake_release()
                .await
                .name("buggy")
                .version("0.1.0")
                .rustdoc_file("settings.html")
                .rustdoc_file("scrape-examples-help.html")
                .rustdoc_file("directory_1/index.html")
                .rustdoc_file("directory_2.html/index.html")
                .rustdoc_file("all.html")
                .rustdoc_file("directory_3/.gitignore")
                .rustdoc_file("directory_4/empty_file_no_ext")
                .create()
                .await?;
            env.fake_release()
                .await
                .name("buggy")
                .version("0.2.0")
                .build_result_failed()
                .create()
                .await?;
            let web = env.web_app().await;
            web.assert_success_cached("/", CachePolicy::ShortInCdnAndBrowser, env.config())
                .await?;
            web.assert_success_cached(
                "/crate/buggy/0.1.0",
                CachePolicy::ForeverInCdnAndStaleInBrowser(
                    KrateName::from_str("buggy").unwrap().into(),
                ),
                env.config(),
            )
            .await?;
            web.assert_success_cached(
                "/buggy/0.1.0/directory_1/index.html",
                CachePolicy::ForeverInCdnAndStaleInBrowser(
                    KrateName::from_str("buggy").unwrap().into(),
                ),
                env.config(),
            )
            .await?;
            web.assert_success_cached(
                "/buggy/0.1.0/directory_2.html/index.html",
                CachePolicy::ForeverInCdnAndStaleInBrowser(
                    KrateName::from_str("buggy").unwrap().into(),
                ),
                env.config(),
            )
            .await?;
            web.assert_success_cached(
                "/buggy/0.1.0/directory_3/.gitignore",
                CachePolicy::ForeverInCdnAndBrowser,
                env.config(),
            )
            .await?;
            web.assert_success_cached(
                "/buggy/0.1.0/settings.html",
                CachePolicy::ForeverInCdnAndStaleInBrowser(
                    KrateName::from_str("buggy").unwrap().into(),
                ),
                env.config(),
            )
            .await?;
            web.assert_success_cached(
                "/buggy/0.1.0/scrape-examples-help.html",
                CachePolicy::ForeverInCdnAndStaleInBrowser(
                    KrateName::from_str("buggy").unwrap().into(),
                ),
                env.config(),
            )
            .await?;
            web.assert_success_cached(
                "/buggy/0.1.0/all.html",
                CachePolicy::ForeverInCdnAndStaleInBrowser(
                    KrateName::from_str("buggy").unwrap().into(),
                ),
                env.config(),
            )
            .await?;
            web.assert_success_cached(
                "/buggy/0.1.0/directory_4/empty_file_no_ext",
                CachePolicy::ForeverInCdnAndBrowser,
                env.config(),
            )
            .await?;
            Ok(())
        });
    }

    #[test]
    fn default_target_redirects_to_base() {
        async_wrapper(|env| async move {
            env.fake_release()
                .await
                .name("dummy")
                .version("0.1.0")
                .rustdoc_file("dummy/index.html")
                .create()
                .await?;

            let web = env.web_app().await;
            // no explicit default-target
            let base = "/dummy/0.1.0/dummy/";
            web.assert_success_cached(
                base,
                CachePolicy::ForeverInCdnAndStaleInBrowser(
                    KrateName::from_str("dummy").unwrap().into(),
                ),
                env.config(),
            )
            .await?;
            web.assert_redirect_cached(
                "/dummy/0.1.0/x86_64-unknown-linux-gnu/dummy/",
                base,
                CachePolicy::ForeverInCdn(KrateName::from_str("dummy").unwrap().into()),
                env.config(),
            )
            .await?;

            web.assert_success_and_conditional_get("/dummy/latest/dummy/")
                .await?;

            // set an explicit target that requires cross-compile
            let target = "x86_64-pc-windows-msvc";
            env.fake_release()
                .await
                .name("dummy")
                .version("0.2.0")
                .rustdoc_file("dummy/index.html")
                .default_target(target)
                .create()
                .await?;
            let base = "/dummy/0.2.0/dummy/";
            web.assert_success_and_conditional_get(base).await?;
            web.assert_redirect("/dummy/0.2.0/x86_64-pc-windows-msvc/dummy/", base)
                .await?;

            // set an explicit target without cross-compile
            // also check that /:crate/:version/:platform/all.html doesn't panic
            let target = "x86_64-unknown-linux-gnu";
            env.fake_release()
                .await
                .name("dummy")
                .version("0.3.0")
                .rustdoc_file("dummy/index.html")
                .rustdoc_file("all.html")
                .default_target(target)
                .create()
                .await?;
            let base = "/dummy/0.3.0/dummy/";
            web.assert_success(base).await?;
            web.assert_redirect("/dummy/0.3.0/x86_64-unknown-linux-gnu/dummy/", base)
                .await?;
            web.assert_redirect(
                "/dummy/0.3.0/x86_64-unknown-linux-gnu/all.html",
                "/dummy/0.3.0/all.html",
            )
            .await?;
            web.assert_redirect("/dummy/0.3.0/", base).await?;
            web.assert_redirect("/dummy/0.3.0/index.html", base).await?;
            Ok(())
        });
    }

    #[test]
    fn latest_url() {
        async_wrapper(|env| async move {
            env.fake_release()
                .await
                .name("dummy")
                .version("0.1.0")
                .rustdoc_file("dummy/index.html")
                .create()
                .await?;

            let resp = env
                .web_app()
                .await
                .get("/dummy/latest/dummy/")
                .await?
                .error_for_status()?;

            resp.assert_cache_control(
                CachePolicy::ForeverInCdn(KrateName::from_str("dummy").unwrap().into()),
                env.config(),
            );
            // the dropdown is lazy-loaded
            let menu = crate_details_menu(&env, "/dummy/latest/dummy/").await?;
            assert!(
                menu.contains("<a href=\"/crate/dummy/latest/source/\""),
                "{}",
                menu
            );
            assert!(menu.contains("<a href=\"/crate/dummy/latest\""), "{}", menu);
            assert!(menu.contains("<a href=\"/dummy/0.1.0/dummy/\""), "{}", menu);
            Ok(())
        })
    }

    #[test]
    fn rustdoc_topbar_without_js() {
        async_wrapper(|env| async move {
            env.fake_release()
                .await
                .name("dummy")
                .version("0.1.0")
                .rustdoc_file("dummy/index.html")
                .create()
                .await?;

            let body = env
                .web_app()
                .await
                .get("/dummy/latest/dummy/")
                .await?
                .error_for_status()?
                .text()
                .await?;
            // crawlers get the crate page link without loading the dropdown
            assert!(
                body.contains(
                    "<a href=\"/crate/dummy/latest\" class=\"pure-menu-link crate-name\""
                ),
                "{}",
                body
            );
            Ok(())
        })
    }

    // for the `y` shortcut
    #[test_case(on_apex, "/krate/latest/krate/?foo=bar", "/krate/0.1.0/krate/?foo=bar"; "apex")]
    #[test_case(on_subdomain, "/latest/krate/?foo=bar", "/0.1.0/krate/?foo=bar"; "subdomain")]
    #[tokio::test(flavor = "multi_thread")]
    async fn metadata_permalink_keeps_query(
        headers: fn(&mut HeaderMap),
        path: &str,
        expected: &str,
    ) -> Result<()> {
        let env = TestEnvironment::new().await?;
        env.fake_release()
            .await
            .name(KRATE)
            .version(V0_1)
            .rustdoc_file("krate/index.html")
            .create()
            .await?;

        let body = env
            .web_app()
            .await
            .with_headers(headers)
            .assert_success(path)
            .await?
            .text()
            .await?;
        let metadata: serde_json::Value = serde_json::from_str(
            &kuchikiki::parse_html()
                .one(body)
                .select_first("#crate-metadata")
                .expect("missing crate metadata")
                .text_contents(),
        )?;
        assert_eq!(metadata["permalink"], expected);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn menu_permalink_keeps_query() -> Result<()> {
        let env = TestEnvironment::new().await?;
        env.fake_release()
            .await
            .name(KRATE)
            .version(V0_1)
            .rustdoc_file("krate/index.html")
            .create()
            .await?;

        let menu = crate_details_menu(&env, "/krate/latest/krate/?foo=bar").await?;
        assert!(
            menu.contains("<a href=\"/krate/0.1.0/krate/?foo=bar\""),
            "{menu}"
        );
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn cache_headers_on_version() -> Result<()> {
        let env = TestEnvironment::builder()
            .config(
                Config::builder()
                    .test_config()?
                    .cache_control_stale_while_revalidate(Duration::from_days(30))
                    .build(),
            )
            .build()
            .await?;

        env.fake_release()
            .await
            .name("dummy")
            .version("0.1.0")
            .rustdoc_file("dummy/index.html")
            .create()
            .await?;

        let web = env.web_app().await;

        {
            let resp = web.get("/dummy/latest/dummy/").await?;
            resp.assert_cache_control(
                CachePolicy::ForeverInCdn(KrateName::from_str("dummy").unwrap().into()),
                env.config(),
            );
            web.assert_conditional_get("/dummy/latest/dummy/", &resp)
                .await?;
        }

        {
            let resp = web.get("/dummy/0.1.0/dummy/").await?;
            resp.assert_cache_control(
                CachePolicy::ForeverInCdnAndStaleInBrowser(
                    KrateName::from_str("dummy").unwrap().into(),
                ),
                env.config(),
            );
            web.assert_conditional_get("/dummy/0.1.0/dummy/", &resp)
                .await?;
        }
        Ok(())
    }

    #[test]
    fn go_to_latest_version() {
        async_wrapper(|env| async move {
            env.fake_release()
                .await
                .name("dummy")
                .version("0.1.0")
                .rustdoc_file("dummy/blah/index.html")
                .rustdoc_file("dummy/blah/blah.html")
                .rustdoc_file("dummy/struct.will-be-deleted.html")
                .create()
                .await?;
            env.fake_release()
                .await
                .name("dummy")
                .version("0.2.0")
                .rustdoc_file("dummy/blah/index.html")
                .rustdoc_file("dummy/blah/blah.html")
                .create()
                .await?;

            let web = env.web_app().await;

            // check it works at all
            let redirect =
                latest_version_redirect("dummy", "/dummy/0.1.0/dummy/", &web, env.config()).await?;
            assert_eq!(redirect, "/crate/dummy/latest/target-redirect/dummy/");

            let redirect =
                latest_version_redirect("dummy", "/dummy/0.1.0/dummy/blah/", &web, env.config())
                    .await?;
            assert_eq!(redirect, "/crate/dummy/latest/target-redirect/dummy/blah/");

            // check it keeps the subpage
            let redirect = latest_version_redirect(
                "dummy",
                "/dummy/0.1.0/dummy/blah/blah.html",
                &web,
                env.config(),
            )
            .await?;
            assert_eq!(
                redirect,
                "/crate/dummy/latest/target-redirect/dummy/blah/blah.html"
            );

            // check it also works for deleted pages
            let redirect = latest_version_redirect(
                "dummy",
                "/dummy/0.1.0/dummy/struct.will-be-deleted.html",
                &web,
                env.config(),
            )
            .await?;
            assert_eq!(
                redirect,
                "/crate/dummy/latest/target-redirect/dummy/struct.will-be-deleted.html"
            );

            Ok(())
        })
    }

    #[test]
    fn go_to_latest_version_keeps_platform() {
        async_wrapper(|env| async move {
            env.fake_release()
                .await
                .name("dummy")
                .version("0.1.0")
                .add_platform("x86_64-pc-windows-msvc")
                .rustdoc_file("dummy/struct.Blah.html")
                .create()
                .await?;
            env.fake_release()
                .await
                .name("dummy")
                .version("0.2.0")
                .add_platform("x86_64-pc-windows-msvc")
                .create()
                .await?;

            let web = env.web_app().await;

            let redirect = latest_version_redirect(
                "dummy",
                "/dummy/0.1.0/x86_64-pc-windows-msvc/dummy/index.html",
                &web,
                env.config(),
            )
            .await?;
            assert_eq!(
                redirect,
                "/crate/dummy/latest/target-redirect/x86_64-pc-windows-msvc/dummy/"
            );

            let redirect = latest_version_redirect(
                "dummy",
                "/dummy/0.1.0/x86_64-pc-windows-msvc/dummy/",
                &web,
                env.config(),
            )
            .await?;
            assert_eq!(
                redirect,
                "/crate/dummy/latest/target-redirect/x86_64-pc-windows-msvc/dummy/"
            );

            let redirect = latest_version_redirect(
                "dummy",
                "/dummy/0.1.0/x86_64-pc-windows-msvc/dummy/struct.Blah.html",
                &web,
                env.config(),
            )
            .await?;
            assert_eq!(
                redirect,
                "/crate/dummy/latest/target-redirect/x86_64-pc-windows-msvc/dummy/struct.Blah.html"
            );

            Ok(())
        })
    }

    #[test]
    fn redirect_latest_goes_to_crate_if_build_failed() {
        async_wrapper(|env| async move {
            env.fake_release()
                .await
                .name("dummy")
                .version("0.1.0")
                .rustdoc_file("dummy/index.html")
                .create()
                .await?;
            env.fake_release()
                .await
                .name("dummy")
                .version("0.2.0")
                .build_result_failed()
                .create()
                .await?;

            let web = env.web_app().await;
            let redirect =
                latest_version_redirect("dummy", "/dummy/0.1.0/dummy/", &web, env.config()).await?;
            assert_eq!(redirect, "/crate/dummy/latest");

            Ok(())
        })
    }

    #[test]
    fn redirect_latest_does_not_go_to_yanked_versions() {
        async_wrapper(|env| async move {
            env.fake_release()
                .await
                .name("dummy")
                .version("0.1.0")
                .rustdoc_file("dummy/index.html")
                .create()
                .await?;
            env.fake_release()
                .await
                .name("dummy")
                .version("0.2.0")
                .rustdoc_file("dummy/index.html")
                .create()
                .await?;
            env.fake_release()
                .await
                .name("dummy")
                .version("0.2.1")
                .rustdoc_file("dummy/index.html")
                .yanked(true)
                .create()
                .await?;

            let web = env.web_app().await;
            let redirect =
                latest_version_redirect("dummy", "/dummy/0.1.0/dummy/", &web, env.config()).await?;
            assert_eq!(redirect, "/crate/dummy/latest/target-redirect/dummy/");

            let redirect =
                latest_version_redirect("dummy", "/dummy/0.2.1/dummy/", &web, env.config()).await?;
            assert_eq!(redirect, "/crate/dummy/latest/target-redirect/dummy/");

            Ok(())
        })
    }

    #[test]
    fn no_latest_stable_button_when_latest_stable_is_yanked() {
        async fn has_latest_redirect_button(
            path: &str,
            web: &impl AxumRouterTestExt,
        ) -> Result<bool, anyhow::Error> {
            web.assert_success(path).await?;
            let data = web.get(path).await?.text().await?;
            Ok(kuchikiki::parse_html()
                .one(data)
                .select("form > ul > li > a.warn")
                .expect("invalid selector")
                .next()
                .is_some())
        }

        async_wrapper(|env| async move {
            env.fake_release()
                .await
                .name("dummy")
                .version("0.2.0-pre.1")
                .rustdoc_file("dummy/index.html")
                .create()
                .await?;
            env.fake_release()
                .await
                .name("dummy")
                .version("0.2.0")
                .rustdoc_file("dummy/index.html")
                .yanked(true)
                .create()
                .await?;

            let web = env.web_app().await;
            assert!(!has_latest_redirect_button("/dummy/latest/dummy/", &web).await?);
            assert!(!has_latest_redirect_button("/dummy/0.2.0-pre.1/dummy/", &web).await?);

            Ok(())
        })
    }

    #[test]
    fn yanked_release_shows_warning_in_nav() {
        async fn has_yanked_warning(
            path: &str,
            web: &impl AxumRouterTestExt,
        ) -> Result<bool, anyhow::Error> {
            web.assert_success(path).await?;
            let data = web.get(path).await?.text().await?;
            Ok(kuchikiki::parse_html()
                .one(data)
                .select("form > ul > li > .warn")
                .expect("invalid selector")
                .any(|el| el.text_contents().contains("yanked")))
        }

        async_wrapper(|env| async move {
            let web = env.web_app().await;

            env.fake_release()
                .await
                .name("dummy")
                .version("0.1.0")
                .rustdoc_file("dummy/index.html")
                .yanked(true)
                .create()
                .await?;

            assert!(has_yanked_warning("/dummy/0.1.0/dummy/", &web).await?);

            env.fake_release()
                .await
                .name("dummy")
                .version("0.2.0")
                .rustdoc_file("dummy/index.html")
                .yanked(true)
                .create()
                .await?;

            assert!(has_yanked_warning("/dummy/0.1.0/dummy/", &web).await?);

            Ok(())
        })
    }

    #[test]
    fn badges_are_urlencoded() {
        async_wrapper(|env| async move {
            env.fake_release()
                .await
                .name("zstd")
                .version("0.5.1+zstd.1.4.4")
                .create()
                .await?;

            let frontend = env.web_app().await;
            let response = frontend
                .assert_redirect_cached_unchecked(
                    "/zstd/badge.svg",
                    "https://img.shields.io/docsrs/zstd/latest",
                    CachePolicy::ForeverInCdnAndBrowser,
                    env.config(),
                )
                .await?;
            assert_eq!(response.status(), StatusCode::MOVED_PERMANENTLY);

            Ok(())
        })
    }

    #[test]
    fn crate_name_percent_decoded_redirect() {
        async_wrapper(|env| async move {
            env.fake_release()
                .await
                .name("fake-crate")
                .version("0.0.1")
                .rustdoc_file("fake_crate/index.html")
                .create()
                .await?;

            let web = env.web_app().await;
            web.assert_redirect("/fake%2Dcrate", "/fake-crate/latest/fake_crate/")
                .await?;

            Ok(())
        });
    }

    #[test_case("/", "/latest/krate/", true)]
    #[test_case("/latest", "/latest/krate/", true)]
    #[test_case("/0.1.0/", "/0.1.0/krate/", false)]
    #[test_case("/latest/krate", "/latest/krate/", true)]
    #[tokio::test(flavor = "multi_thread")]
    async fn subdomain_base_redirect(path: &str, expected: &str, latest: bool) -> Result<()> {
        let env = TestEnvironment::new().await?;
        env.fake_release()
            .await
            .name(KRATE)
            .version(V0_1)
            .create()
            .await?;

        env.web_app()
            .await
            .with_headers(on_subdomain)
            .assert_redirect_cached(
                path,
                expected,
                if latest {
                    CachePolicy::ForeverInCdn(KRATE.into())
                } else {
                    CachePolicy::ForeverInCdnAndStaleInBrowser(KRATE.into())
                },
                env.config(),
            )
            .await?;
        Ok(())
    }

    #[test_case("/0.1/krate/", "/0.1.0/krate/"; "semver range")]
    #[test_case("/0.1.0/x86_64-unknown-linux-gnu/krate/", "/0.1.0/krate/"; "default target")]
    #[test_case(
        "/0.1.0/x86_64-pc-windows-msvc/krate/struct.Missing.html",
        "/crate/0.1.0/target-redirect/x86_64-pc-windows-msvc/krate/struct.Missing.html";
        "missing page in other target"
    )]
    #[test_case("/1.0.0/krate/", "https://docs.rs/crate/krate/1.0.0"; "no docs")]
    #[tokio::test(flavor = "multi_thread")]
    async fn subdomain_rustdoc_redirects(path: &str, expected: &str) -> Result<()> {
        let env = TestEnvironment::new().await?;
        env.fake_release()
            .await
            .name(KRATE)
            .version(V0_1)
            .add_platform("x86_64-pc-windows-msvc")
            .create()
            .await?;
        env.fake_release()
            .await
            .name(KRATE)
            .version(V1)
            .binary(true)
            .create()
            .await?;

        env.web_app()
            .await
            .with_headers(on_subdomain)
            .assert_redirect_cached_unchecked(
                path,
                expected,
                CachePolicy::ForeverInCdn(KRATE.into()),
                env.config(),
            )
            .await?;
        Ok(())
    }

    #[test_case("/-/storage-change-detection.html")]
    #[test_case("/0.1.0/settings.html")]
    #[test_case("/0.1.0/help.html")]
    #[test_case("/0.1.0/all.html")]
    #[test_case("/0.1.0/scrape-examples-help.html")]
    #[test_case("/0.1.0/x86_64-pc-windows-msvc/krate/"; "other target")]
    #[tokio::test(flavor = "multi_thread")]
    async fn subdomain_serves(path: &str) -> Result<()> {
        let env = TestEnvironment::new().await?;
        env.fake_release()
            .await
            .name(KRATE)
            .version(V0_1)
            .add_platform("x86_64-pc-windows-msvc")
            .rustdoc_file("settings.html")
            .rustdoc_file("help.html")
            .rustdoc_file("all.html")
            .rustdoc_file("scrape-examples-help.html")
            .create()
            .await?;
        env.web_app()
            .await
            .with_headers(on_subdomain)
            .assert_success(path)
            .await?;
        Ok(())
    }

    #[test_case("upper-case.docs.rs", Some("Upper_Case"), "/", "/latest/Upper_Case/"; "upper case")]
    #[test_case(
        "dummy-underscore.docs.rs", Some("dummy_underscore"), "/", "/latest/dummy_underscore/";
        "underscore"
    )]
    #[test_case(
        "dummy-underscore.docs.rs", Some("dummy_underscore"),
        "/crate/0.1.0/target-redirect/dummy_underscore/", "/0.1.0/dummy_underscore/";
        "underscore, target redirect"
    )]
    #[test_case("std.docs.rs", None, "/", "https://doc.rust-lang.org/stable/std/"; "official crate")]
    #[tokio::test(flavor = "multi_thread")]
    async fn subdomain_redirects_by_crate_name(
        host: &'static str,
        release: Option<&'static str>,
        path: &str,
        expected: &str,
    ) -> Result<()> {
        let env = TestEnvironment::new().await?;
        if let Some(name) = release {
            let index = format!("{name}/index.html");
            env.fake_release()
                .await
                .name(name)
                .version(V0_1)
                .rustdoc_file(&index)
                .create()
                .await?;
        }

        let app = env.web_app().await;
        let web = app.with_headers(move |h| h.typed_insert(Host::from_static(host)));
        if expected.starts_with('/') {
            // a wrong name on the subdomain would redirect in a loop.
            web.assert_redirect(path, expected).await?;
        } else {
            web.assert_redirect_unchecked(path, expected).await?;
        }
        Ok(())
    }

    // on the apex, search engines may index `latest` pages.
    #[test_case("/latest/krate/", StatusCode::OK; "latest page")]
    #[test_case("/9.9.9/krate/", StatusCode::NOT_FOUND; "not found")]
    #[tokio::test(flavor = "multi_thread")]
    async fn subdomain_is_never_indexed(path: &str, expected: StatusCode) -> Result<()> {
        let env = TestEnvironment::new().await?;
        env.fake_release()
            .await
            .name(KRATE)
            .version(V0_1)
            .rustdoc_file("krate/index.html")
            .create()
            .await?;

        let response = env
            .web_app()
            .await
            .get_with_headers(path, on_subdomain)
            .await?;
        assert_eq!(response.status(), expected);
        assert_eq!(
            response.headers()[&docs_rs_headers::X_ROBOTS_TAG],
            "noindex, nofollow, noarchive"
        );
        Ok(())
    }

    // errors from the rustdoc handler itself have no CSP, like its pages.
    #[test_case("/9.9.9/krate/", StatusCode::NOT_FOUND, false; "from the rustdoc handler")]
    #[test_case("/does/not/exist", StatusCode::BAD_REQUEST, true; "from the extractor")]
    #[tokio::test(flavor = "multi_thread")]
    async fn subdomain_error_pages_use_apex_styles(
        path: &str,
        expected: StatusCode,
        has_csp: bool,
    ) -> Result<()> {
        let env = TestEnvironment::new().await?;
        let response = env
            .web_app()
            .await
            .get_with_headers(path, on_subdomain)
            .await?;
        assert_eq!(response.status(), expected);

        let csp = response.headers().get(CONTENT_SECURITY_POLICY);
        assert_eq!(csp.is_some(), has_csp);
        if let Some(csp) = csp {
            let csp = csp.to_str()?;
            for directive in ["style-src", "font-src", "connect-src"] {
                assert!(
                    csp.contains(&format!("{directive} 'self' https://docs.rs;")),
                    "{csp}"
                );
            }
        }

        assert!(response.text().await?.contains(&format!(
            "https://docs.rs/-/static/v/{}/style.css",
            crate::STATIC_ASSET_HASH
        )));
        Ok(())
    }

    // `apex` is the prefix of links to pages that only exist on the apex.
    #[test_case(APEX_HOST, "/krate/0.1.0/krate/", ""; "apex")]
    #[test_case(SUBDOMAIN_HOST, "/0.1.0/krate/", "https://docs.rs"; "subdomain")]
    #[tokio::test(flavor = "multi_thread")]
    async fn topbar_links(host: Authority, path: &str, apex: &str) -> Result<()> {
        let env = TestEnvironment::new().await?;
        env.fake_release()
            .await
            .name(KRATE)
            .version(V0_1)
            .rustdoc_file("krate/index.html")
            .create()
            .await?;

        let response = env
            .web_app()
            .await
            .get_with_headers(path, |h| {
                // like production: the CDN talks plain http to the origin.
                h.typed_insert(Host::from(INTERNAL_HOST));
                h.typed_insert(XForwardedHost::from(host));
                h.insert("x-forwarded-proto", "http".parse().unwrap());
            })
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let page = kuchikiki::parse_html().one(response.text().await?);
        let attr = |selector: &str, name: &str| {
            page.select_first(selector)
                .unwrap_or_else(|_| panic!("missing {selector}"))
                .attributes
                .borrow()
                .get(name)
                .unwrap()
                .to_owned()
        };

        // apex pages
        assert_eq!(
            attr("#nav-search-form", "action"),
            format!("{apex}/releases/search")
        );
        assert_eq!(
            attr(r#"a[href$="/about"]"#, "href"),
            format!("{apex}/about")
        );
        // site-wide partials are fetched from the apex
        assert_eq!(
            attr("#alerts", "data-url"),
            format!("{apex}/-/partial/alerts/")
        );
        assert_eq!(
            attr("#abnormalities", "data-url"),
            format!("{apex}/-/partial/abnormalities/")
        );
        assert_eq!(
            attr("#crate-warnings", "data-url"),
            format!("{apex}/-/partial/crate-warnings/krate/0.1.0/")
        );
        // the logo stays on the current origin
        assert_eq!(attr(".docsrs-logo", "href"), "/");
        // our own static assets are shared by all crates
        let static_url = format!("{apex}/-/static/v/{}", crate::STATIC_ASSET_HASH);
        assert_eq!(
            attr(r#"script[src$="/menu.js"]"#, "src"),
            format!("{static_url}/menu.js")
        );
        assert_eq!(
            attr(r#"link[href$="/font-awesome.css"]"#, "href"),
            format!("{static_url}/font-awesome.css")
        );
        // crate menus are fetched from the apex, rendered for the requesting origin
        assert!(
            attr("#platforms", "data-url")
                .starts_with(&format!("{apex}/crate/krate/0.1.0/menus/platforms/"))
        );
        assert!(
            attr("#crate-details-menu", "data-url")
                .starts_with(&format!("{apex}/crate/krate/0.1.0/menus/details/"))
        );
        Ok(())
    }

    #[test]
    fn base_redirect_handles_mismatched_separators() {
        async_wrapper(|env| async move {
            let rels = [
                ("dummy-dash", "0.1.0"),
                ("dummy-dash", "0.2.0"),
                ("dummy_underscore", "0.1.0"),
                ("dummy_underscore", "0.2.0"),
                ("dummy_mixed-separators", "0.1.0"),
                ("dummy_mixed-separators", "0.2.0"),
            ];

            for (name, version) in rels {
                env.fake_release()
                    .await
                    .name(name)
                    .version(version)
                    .rustdoc_file(&(name.replace('-', "_") + "/index.html"))
                    .create()
                    .await?;
            }

            let web = env.web_app().await;

            web.assert_redirect("/dummy_dash", "/dummy-dash/latest/dummy_dash/")
                .await?;
            web.assert_redirect("/dummy_dash/*", "/dummy-dash/latest/dummy_dash/")
                .await?;
            web.assert_redirect("/dummy_dash/0.1.0", "/dummy-dash/0.1.0/dummy_dash/")
                .await?;
            web.assert_redirect(
                "/dummy-underscore",
                "/dummy_underscore/latest/dummy_underscore/",
            )
            .await?;
            web.assert_redirect(
                "/dummy-underscore/*",
                "/dummy_underscore/latest/dummy_underscore/",
            )
            .await?;
            web.assert_redirect(
                "/dummy-underscore/0.1.0",
                "/dummy_underscore/0.1.0/dummy_underscore/",
            )
            .await?;
            web.assert_redirect(
                "/dummy-mixed_separators",
                "/dummy_mixed-separators/latest/dummy_mixed_separators/",
            )
            .await?;
            web.assert_redirect(
                "/dummy_mixed_separators/*",
                "/dummy_mixed-separators/latest/dummy_mixed_separators/",
            )
            .await?;
            web.assert_redirect(
                "/dummy-mixed-separators/0.1.0",
                "/dummy_mixed-separators/0.1.0/dummy_mixed_separators/",
            )
            .await?;

            Ok(())
        })
    }

    #[test]
    fn specific_pages_do_not_handle_mismatched_separators() {
        async_wrapper(|env| async move {
            env.fake_release()
                .await
                .name("dummy-dash")
                .version("0.1.0")
                .rustdoc_file("dummy_dash/index.html")
                .create()
                .await?;

            env.fake_release()
                .await
                .name("dummy_mixed-separators")
                .version("0.1.0")
                .rustdoc_file("dummy_mixed_separators/index.html")
                .create()
                .await?;

            let web = env.web_app().await;

            web.assert_success("/dummy-dash/0.1.0/dummy_dash/index.html")
                .await?;
            web.assert_redirect_unchecked(
                "/crate/dummy_mixed-separators",
                "/crate/dummy_mixed-separators/latest",
            )
            .await?;

            web.assert_redirect(
                "/dummy_dash/0.1.0/dummy_dash/index.html",
                "/dummy-dash/0.1.0/dummy_dash/",
            )
            .await?;

            assert_eq!(
                web.get("/crate/dummy_mixed_separators/latest")
                    .await?
                    .status(),
                StatusCode::NOT_FOUND
            );

            Ok(())
        })
    }

    #[test]
    fn nonexistent_crate_404s() {
        async_wrapper(|env| async move {
            assert_eq!(
                env.web_app().await.get("/dummy").await?.status(),
                StatusCode::NOT_FOUND
            );

            Ok(())
        })
    }

    #[test]
    fn no_target_target_redirect_404s() {
        async_wrapper(|env| async move {
            assert_eq!(
                env.web_app()
                    .await
                    .get("/crate/dummy/0.1.0/target-redirect")
                    .await?
                    .status(),
                StatusCode::NOT_FOUND
            );

            assert_eq!(
                env.web_app()
                    .await
                    .get("/crate/dummy/0.1.0/target-redirect/")
                    .await?
                    .status(),
                StatusCode::NOT_FOUND
            );

            Ok(())
        })
    }

    #[test]
    fn platform_links_go_to_current_path() {
        async fn get_platform_links(
            path: &str,
            web: &impl AxumRouterTestExt,
        ) -> Result<Vec<(String, String, String)>, anyhow::Error> {
            web.assert_success(path).await?;
            let data = web.get(path).await?.text().await?;
            let dom = kuchikiki::parse_html().one(data);
            Ok(dom
                .select(r#"a[aria-label="Platform"] + ul li a"#)
                .expect("invalid selector")
                .map(|el| {
                    let attributes = el.attributes.borrow();
                    let url = attributes.get("href").expect("href").to_string();
                    let rel = attributes.get("rel").unwrap_or("").to_string();
                    let name = el.text_contents();
                    (name, url, rel)
                })
                .collect())
        }
        async fn assert_platform_links(
            web: &impl AxumRouterTestExt,
            path: &str,
            links: &[(&str, &str)],
        ) -> Result<(), anyhow::Error> {
            let mut links: BTreeMap<_, _> = links.iter().copied().collect();

            for (platform, link, rel) in get_platform_links(path, web).await? {
                assert_eq!(rel, "nofollow");
                web.assert_redirect(&link, links.remove(platform.as_str()).unwrap())
                    .await?;
            }

            assert!(links.is_empty());

            Ok(())
        }

        async_wrapper(|env| async move {
            let web = env.web_app().await;

            // no explicit default-target
            env.fake_release()
                .await
                .name("dummy")
                .version("0.1.0")
                .rustdoc_file("dummy/index.html")
                .rustdoc_file("dummy/struct.Dummy.html")
                .add_target("x86_64-unknown-linux-gnu")
                .create()
                .await?;

            assert_platform_links(
                &web,
                "/dummy/0.1.0/dummy/",
                &[("x86_64-unknown-linux-gnu", "/dummy/0.1.0/dummy/")],
            )
            .await?;

            assert_platform_links(
                &web,
                "/dummy/0.1.0/dummy/",
                &[("x86_64-unknown-linux-gnu", "/dummy/0.1.0/dummy/")],
            )
            .await?;

            assert_platform_links(
                &web,
                "/dummy/0.1.0/dummy/struct.Dummy.html",
                &[(
                    "x86_64-unknown-linux-gnu",
                    "/dummy/0.1.0/dummy/struct.Dummy.html",
                )],
            )
            .await?;

            assert_platform_links(
                &web,
                "/dummy/latest/dummy/",
                &[("x86_64-unknown-linux-gnu", "/dummy/latest/dummy/")],
            )
            .await?;

            assert_platform_links(
                &web,
                "/dummy/latest/dummy/index.html",
                &[("x86_64-unknown-linux-gnu", "/dummy/latest/dummy/")],
            )
            .await?;

            assert_platform_links(
                &web,
                "/dummy/latest/dummy/struct.Dummy.html",
                &[(
                    "x86_64-unknown-linux-gnu",
                    "/dummy/latest/dummy/struct.Dummy.html",
                )],
            )
            .await?;

            // set an explicit target that requires cross-compile
            env.fake_release()
                .await
                .name("dummy")
                .version("0.2.0")
                .rustdoc_file("dummy/index.html")
                .rustdoc_file("dummy/struct.Dummy.html")
                .default_target("x86_64-pc-windows-msvc")
                .create()
                .await?;

            assert_platform_links(
                &web,
                "/dummy/0.2.0/dummy/",
                &[("x86_64-pc-windows-msvc", "/dummy/0.2.0/dummy/")],
            )
            .await?;

            assert_platform_links(
                &web,
                "/dummy/0.2.0/dummy/index.html",
                &[("x86_64-pc-windows-msvc", "/dummy/0.2.0/dummy/")],
            )
            .await?;

            assert_platform_links(
                &web,
                "/dummy/0.2.0/dummy/struct.Dummy.html",
                &[(
                    "x86_64-pc-windows-msvc",
                    "/dummy/0.2.0/dummy/struct.Dummy.html",
                )],
            )
            .await?;

            assert_platform_links(
                &web,
                "/dummy/latest/dummy/",
                &[("x86_64-pc-windows-msvc", "/dummy/latest/dummy/")],
            )
            .await?;

            assert_platform_links(
                &web,
                "/dummy/latest/dummy/index.html",
                &[("x86_64-pc-windows-msvc", "/dummy/latest/dummy/")],
            )
            .await?;

            assert_platform_links(
                &web,
                "/dummy/latest/dummy/struct.Dummy.html",
                &[(
                    "x86_64-pc-windows-msvc",
                    "/dummy/latest/dummy/struct.Dummy.html",
                )],
            )
            .await?;

            // set an explicit target without cross-compile
            env.fake_release()
                .await
                .name("dummy")
                .version("0.3.0")
                .rustdoc_file("dummy/index.html")
                .rustdoc_file("dummy/struct.Dummy.html")
                .default_target("x86_64-unknown-linux-gnu")
                .create()
                .await?;

            assert_platform_links(
                &web,
                "/dummy/0.3.0/dummy/",
                &[("x86_64-unknown-linux-gnu", "/dummy/0.3.0/dummy/")],
            )
            .await?;

            assert_platform_links(
                &web,
                "/dummy/0.3.0/dummy/index.html",
                &[("x86_64-unknown-linux-gnu", "/dummy/0.3.0/dummy/")],
            )
            .await?;

            assert_platform_links(
                &web,
                "/dummy/0.3.0/dummy/struct.Dummy.html",
                &[(
                    "x86_64-unknown-linux-gnu",
                    "/dummy/0.3.0/dummy/struct.Dummy.html",
                )],
            )
            .await?;

            assert_platform_links(
                &web,
                "/dummy/latest/dummy/",
                &[("x86_64-unknown-linux-gnu", "/dummy/latest/dummy/")],
            )
            .await?;

            assert_platform_links(
                &web,
                "/dummy/latest/dummy/index.html",
                &[("x86_64-unknown-linux-gnu", "/dummy/latest/dummy/")],
            )
            .await?;

            assert_platform_links(
                &web,
                "/dummy/latest/dummy/struct.Dummy.html",
                &[(
                    "x86_64-unknown-linux-gnu",
                    "/dummy/latest/dummy/struct.Dummy.html",
                )],
            )
            .await?;

            // multiple targets
            env.fake_release()
                .await
                .name("dummy")
                .version("0.4.0")
                .rustdoc_file("settings.html")
                .rustdoc_file("dummy/index.html")
                .rustdoc_file("dummy/struct.Dummy.html")
                .rustdoc_file("dummy/struct.DefaultOnly.html")
                .rustdoc_file("x86_64-pc-windows-msvc/settings.html")
                .rustdoc_file("x86_64-pc-windows-msvc/dummy/index.html")
                .rustdoc_file("x86_64-pc-windows-msvc/dummy/struct.Dummy.html")
                .rustdoc_file("x86_64-pc-windows-msvc/dummy/struct.WindowsOnly.html")
                .default_target("x86_64-unknown-linux-gnu")
                .add_target("x86_64-pc-windows-msvc")
                .create()
                .await?;

            assert_platform_links(
                &web,
                "/dummy/0.4.0/settings.html",
                &[
                    (
                        "x86_64-pc-windows-msvc",
                        "/dummy/0.4.0/x86_64-pc-windows-msvc/settings.html",
                    ),
                    ("x86_64-unknown-linux-gnu", "/dummy/0.4.0/settings.html"),
                ],
            )
            .await?;

            assert_platform_links(
                &web,
                "/dummy/latest/settings.html",
                &[
                    (
                        "x86_64-pc-windows-msvc",
                        "/dummy/latest/x86_64-pc-windows-msvc/settings.html",
                    ),
                    ("x86_64-unknown-linux-gnu", "/dummy/latest/settings.html"),
                ],
            )
            .await?;

            assert_platform_links(
                &web,
                "/dummy/0.4.0/dummy/",
                &[
                    (
                        "x86_64-pc-windows-msvc",
                        "/dummy/0.4.0/x86_64-pc-windows-msvc/dummy/",
                    ),
                    ("x86_64-unknown-linux-gnu", "/dummy/0.4.0/dummy/"),
                ],
            )
            .await?;

            assert_platform_links(
                &web,
                "/dummy/0.4.0/x86_64-pc-windows-msvc/dummy/",
                &[
                    (
                        "x86_64-pc-windows-msvc",
                        "/dummy/0.4.0/x86_64-pc-windows-msvc/dummy/",
                    ),
                    ("x86_64-unknown-linux-gnu", "/dummy/0.4.0/dummy/"),
                ],
            )
            .await?;

            assert_platform_links(
                &web,
                "/dummy/0.4.0/dummy/",
                &[
                    (
                        "x86_64-pc-windows-msvc",
                        "/dummy/0.4.0/x86_64-pc-windows-msvc/dummy/",
                    ),
                    ("x86_64-unknown-linux-gnu", "/dummy/0.4.0/dummy/"),
                ],
            )
            .await?;

            assert_platform_links(
                &web,
                "/dummy/0.4.0/dummy/struct.DefaultOnly.html",
                &[
                    (
                        "x86_64-pc-windows-msvc",
                        "/dummy/0.4.0/x86_64-pc-windows-msvc/dummy/?search=DefaultOnly",
                    ),
                    (
                        "x86_64-unknown-linux-gnu",
                        "/dummy/0.4.0/dummy/struct.DefaultOnly.html",
                    ),
                ],
            )
            .await?;

            assert_platform_links(
                &web,
                "/dummy/0.4.0/dummy/struct.Dummy.html",
                &[
                    (
                        "x86_64-pc-windows-msvc",
                        "/dummy/0.4.0/x86_64-pc-windows-msvc/dummy/struct.Dummy.html",
                    ),
                    (
                        "x86_64-unknown-linux-gnu",
                        "/dummy/0.4.0/dummy/struct.Dummy.html",
                    ),
                ],
            )
            .await?;

            assert_platform_links(
                &web,
                "/dummy/0.4.0/x86_64-pc-windows-msvc/dummy/struct.Dummy.html",
                &[
                    (
                        "x86_64-pc-windows-msvc",
                        "/dummy/0.4.0/x86_64-pc-windows-msvc/dummy/struct.Dummy.html",
                    ),
                    (
                        "x86_64-unknown-linux-gnu",
                        "/dummy/0.4.0/dummy/struct.Dummy.html",
                    ),
                ],
            )
            .await?;

            assert_platform_links(
                &web,
                "/dummy/0.4.0/x86_64-pc-windows-msvc/dummy/struct.WindowsOnly.html",
                &[
                    (
                        "x86_64-pc-windows-msvc",
                        "/dummy/0.4.0/x86_64-pc-windows-msvc/dummy/struct.WindowsOnly.html",
                    ),
                    (
                        "x86_64-unknown-linux-gnu",
                        "/dummy/0.4.0/dummy/?search=WindowsOnly",
                    ),
                ],
            )
            .await?;

            Ok(())
        });
    }

    #[test]
    fn test_target_redirect_with_corrected_name() {
        async_wrapper(|env| async move {
            env.fake_release()
                .await
                .name("foo_ab")
                .version("0.0.1")
                .create()
                .await?;

            let web = env.web_app().await;
            web.assert_redirect_unchecked(
                "/crate/foo-ab/0.0.1/target-redirect/x86_64-unknown-linux-gnu",
                "/foo-ab/0.0.1/foo_ab/",
            )
            .await?;
            // `-` becomes `_` but we keep the query arguments.
            web.assert_redirect_unchecked(
                "/foo-ab/0.0.1/foo_ab/?search=a",
                "/foo_ab/0.0.1/foo_ab/?search=a",
            )
            .await?;
            Ok(())
        })
    }

    #[test_case(false, "0.1.0"; "failed build")]
    #[test_case(true, "0.1.0"; "binary crate")]
    #[test_case(false, "latest"; "latest failed build")]
    #[test_case(true, "latest"; "latest binary crate")]
    fn target_redirect_without_docs_skips_archive_lookup(binary: bool, version: &str) {
        async_wrapper(|env| async move {
            let release = env.fake_release().await.name(KRATE).version(V0_1);
            if binary {
                release.binary(true).create().await?;
            } else {
                release.build_result_failed().create().await?;
            }
            let web = env.web_app().await;
            web.assert_redirect_cached_unchecked(
                &format!("/crate/{KRATE}/{version}/target-redirect/fake/struct.Missing.html"),
                &format!("/crate/{KRATE}/{version}"),
                if version == "latest" {
                    CachePolicy::ForeverInCdn(KRATE.into())
                } else {
                    CachePolicy::ForeverInCdnAndStaleInBrowser(KRATE.into())
                },
                env.config(),
            )
            .await?;

            assert!(
                env.collected_metrics()
                    .get_metric("storage", "docsrs.storage.archive_index_cache.find_total",)
                    .is_err(),
                "releases without docs must not look up an archive index"
            );
            Ok(())
        })
    }

    #[test]
    fn test_target_redirect_not_found() {
        async_wrapper(|env| async move {
            let web = env.web_app().await;
            assert_eq!(
                web.get("/crate/fdsafdsafdsafdsa/0.1.0/target-redirect/aarch64-apple-darwin/")
                    .await?
                    .status(),
                StatusCode::NOT_FOUND,
            );
            Ok(())
        })
    }

    #[test]
    fn test_redirect_to_latest_302() {
        async_wrapper(|env| async move {
            env.fake_release()
                .await
                .name("dummy")
                .version("1.0.0")
                .create()
                .await?;
            let web = env.web_app().await;
            web.assert_redirect_cached(
                "/dummy",
                "/dummy/latest/dummy/",
                CachePolicy::ForeverInCdn(KrateName::from_str("dummy").unwrap().into()),
                env.config(),
            )
            .await?;
            Ok(())
        })
    }

    #[test]
    fn test_fully_yanked_crate_404s() {
        async_wrapper(|env| async move {
            env.fake_release()
                .await
                .name("dummy")
                .version("1.0.0")
                .yanked(true)
                .create()
                .await?;

            assert_eq!(
                env.web_app()
                    .await
                    .get("/crate/dummy/latest")
                    .await?
                    .status(),
                StatusCode::NOT_FOUND
            );

            assert_eq!(
                env.web_app().await.get("/dummy/").await?.status(),
                StatusCode::NOT_FOUND
            );

            Ok(())
        })
    }

    #[test]
    fn test_no_trailing_target_slash() {
        // regression test for https://github.com/rust-lang/docs.rs/issues/856
        async_wrapper(|env| async move {
            env.fake_release()
                .await
                .name("dummy")
                .version("0.1.0")
                .create()
                .await?;
            let web = env.web_app().await;
            web.assert_redirect(
                "/crate/dummy/0.1.0/target-redirect/aarch64-apple-darwin",
                "/dummy/0.1.0/dummy/",
            )
            .await?;
            env.fake_release()
                .await
                .name("dummy")
                .version("0.2.0")
                .add_platform("aarch64-apple-darwin")
                .create()
                .await?;
            web.assert_redirect(
                "/crate/dummy/0.2.0/target-redirect/aarch64-apple-darwin",
                "/dummy/0.2.0/aarch64-apple-darwin/dummy/",
            )
            .await?;
            web.assert_redirect(
                "/crate/dummy/0.2.0/target-redirect/platform-that-does-not-exist",
                "/dummy/0.2.0/dummy/",
            )
            .await?;
            Ok(())
        })
    }

    #[test]
    fn test_redirect_crate_coloncolon_path() {
        async_wrapper(|env| async move {
            let web = env.web_app().await;
            env.fake_release()
                .await
                .name("some_random_crate")
                .create()
                .await?;
            env.fake_release()
                .await
                .name("some_other_crate")
                .create()
                .await?;

            web.assert_redirect(
                "/some_random_crate::somepath",
                "/some_random_crate/latest/some_random_crate/?search=somepath",
            )
            .await?;
            web.assert_redirect(
                "/some_random_crate::some::path",
                "/some_random_crate/latest/some_random_crate/?search=some%3A%3Apath",
            )
            .await?;
            web.assert_redirect(
                "/some_random_crate::some::path?go_to_first=true",
                "/some_random_crate/latest/some_random_crate/?go_to_first=true&search=some%3A%3Apath",
            ).await?;

            web.assert_redirect_unchecked(
                "/std::some::path",
                "https://doc.rust-lang.org/stable/std/?search=some%3A%3Apath",
            )
            .await?;

            Ok(())
        })
    }

    #[test]
    // regression test for https://github.com/rust-lang/docs.rs/pull/885#issuecomment-655147643
    fn test_no_panic_on_missing_kind() {
        async_wrapper(|env| async move {
            let id = env
                .fake_release()
                .await
                .name("strum")
                .version("0.13.0")
                .create()
                .await?;

            let mut conn = env.async_conn().await?;
            // https://stackoverflow.com/questions/18209625/how-do-i-modify-fields-inside-the-new-postgresql-json-datatype
            sqlx::query!(
                    r#"UPDATE releases SET dependencies = dependencies::jsonb #- '{0,2}' WHERE id = $1"#, id.0
            ).execute(&mut *conn).await?;

            let web = env.web_app().await;
            web.assert_success("/strum/0.13.0/strum/").await?;
            web.assert_success("/crate/strum/0.13.0").await?;
            Ok(())
        })
    }

    #[test]
    // regression test for https://github.com/rust-lang/docs.rs/pull/885#issuecomment-655154405
    fn test_readme_rendered_as_html() {
        async_wrapper(|env| async move {
            let readme = "# Overview";
            env.fake_release()
                .await
                .name("strum")
                .version("0.18.0")
                .readme(readme)
                .create()
                .await?;
            let page = kuchikiki::parse_html().one(
                env.web_app()
                    .await
                    .get("/crate/strum/0.18.0")
                    .await?
                    .text()
                    .await?,
            );
            let rendered = page.select_first("#main").expect("missing readme");
            println!("{}", rendered.text_contents());
            rendered
                .as_node()
                .select_first("h1")
                .expect("`# Overview` was not rendered as HTML");
            Ok(())
        })
    }

    #[test]
    // regression test for https://github.com/rust-lang/docs.rs/pull/885#issuecomment-655149288
    fn test_build_status_is_accurate() {
        async_wrapper(|env| async move {
            env.fake_release()
                .await
                .name("hexponent")
                .version("0.3.0")
                .create()
                .await?;
            env.fake_release()
                .await
                .name("hexponent")
                .version("0.2.0")
                .build_result_failed()
                .create()
                .await?;
            let web = env.web_app().await;

            let status = |version| {
                let web = web.clone();
                async move {
                    let page = kuchikiki::parse_html()
                        .one(web.get("/crate/hexponent/0.3.0").await?.text().await?);
                    let selector = format!(r#"ul > li a[href="/crate/hexponent/{version}"]"#);
                    let anchor = page
                        .select(&selector)
                        .unwrap()
                        .find(|a| a.text_contents().trim().split(" ").next().unwrap() == version)
                        .unwrap();
                    let attributes = anchor.as_node().as_element().unwrap().attributes.borrow();
                    let classes = attributes.get("class").unwrap();
                    Ok::<_, anyhow::Error>(classes.split(' ').all(|c| c != "warn"))
                }
            };

            assert!(status("0.3.0").await?);
            assert!(!status("0.2.0").await?);
            Ok(())
        })
    }

    #[test]
    fn test_crate_release_version_and_date() {
        async_wrapper(|env| async move {
            env.fake_release()
                .await
                .name("hexponent")
                .version("0.3.0")
                .release_time(timestamp(2021, 1, 12, 0, 0, 0))
                .create()
                .await?;
            env.fake_release()
                .await
                .name("hexponent")
                .version("0.2.0")
                .release_time(timestamp(2020, 12, 1, 0, 0, 0))
                .create()
                .await?;
            let web = env.web_app().await;

            let status = |version, date| {
                let web = web.clone();
                async move {
                    let page = kuchikiki::parse_html()
                        .one(web.get("/crate/hexponent/0.3.0").await?.text().await?);
                    let selector = format!(r#"ul > li a[href="/crate/hexponent/{version}"]"#);
                    let full = format!("{version} ({date})");
                    Result::<bool, anyhow::Error>::Ok(page.select(&selector).unwrap().any(|a| {
                        eprintln!("++++++> {:?}", a.text_contents());
                        a.text_contents().trim() == full
                    }))
                }
            };

            assert!(status("0.3.0", "2021-01-12").await?);
            assert!(status("0.2.0", "2020-12-01").await?);
            Ok(())
        })
    }

    #[test]
    fn test_no_trailing_rustdoc_slash() {
        async_wrapper(|env| async move {
            env.fake_release()
                .await
                .name("tokio")
                .version("0.2.21")
                .rustdoc_file("tokio/time/index.html")
                .create()
                .await?;

            env.web_app()
                .await
                .assert_redirect("/tokio/0.2.21/tokio/time", "/tokio/0.2.21/tokio/time/")
                .await?;

            Ok(())
        })
    }

    #[test]
    fn test_non_ascii() {
        async_wrapper(|env| async move {
            env.fake_release()
                .await
                .name("const_unit_poc")
                .version("1.0.0")
                .rustdoc_file("const_unit_poc/units/constant.Ω.html")
                .create()
                .await?;
            env.web_app()
                .await
                .assert_success(&encode_url_path(
                    "/const_unit_poc/1.0.0/const_unit_poc/units/constant.Ω.html",
                ))
                .await?;
            Ok(())
        })
    }

    #[test]
    fn test_latest_version_keeps_query() {
        async_wrapper(|env| async move {
            env.fake_release()
                .await
                .name("tungstenite")
                .version("0.10.0")
                .rustdoc_file("tungstenite/index.html")
                .create()
                .await?;
            env.fake_release()
                .await
                .name("tungstenite")
                .version("0.11.0")
                .rustdoc_file("tungstenite/index.html")
                .create()
                .await?;
            assert_eq!(
                latest_version_redirect(
                    "tungstenite",
                    "/tungstenite/0.10.0/tungstenite/?search=String+-%7B+Message",
                    &env.web_app().await,
                    env.config()
                )
                .await?,
                "/crate/tungstenite/latest/target-redirect/tungstenite/?search=String+-%7B+Message",
            );
            Ok(())
        });
    }

    #[test]
    fn latest_version_works_when_source_deleted() {
        async_wrapper(|env| async move {
            env.fake_release()
                .await
                .name("pyo3")
                .version("0.2.7")
                .source_file("src/objects/exc.rs", b"//! some docs")
                .create()
                .await?;
            env.fake_release()
                .await
                .name("pyo3")
                .version("0.13.2")
                .create()
                .await?;
            let target_redirect = "/crate/pyo3/latest/target-redirect/src/pyo3/objects/exc.rs.html";
            let web = env.web_app().await;
            assert_eq!(
                latest_version_redirect(
                    "pyo3",
                    "/pyo3/0.2.7/src/pyo3/objects/exc.rs.html",
                    &web,
                    env.config(),
                )
                .await?,
                target_redirect
            );

            web.assert_redirect(target_redirect, "/pyo3/latest/pyo3/?search=exc")
                .await?;
            Ok(())
        })
    }

    fn parse_release_links_from_menu(body: &str) -> Vec<String> {
        kuchikiki::parse_html()
            .one(body)
            .select(r#"#releases-list li > a"#)
            .expect("invalid selector")
            .map(|elem| elem.attributes.borrow().get("href").unwrap().to_string())
            .collect()
    }

    #[test]
    fn test_version_link_goes_to_docs() {
        async_wrapper(|env| async move {
            env.fake_release()
                .await
                .name("hexponent")
                .version("0.3.0")
                .rustdoc_file("hexponent/index.html")
                .add_target("x86_64-unknown-linux-gnu")
                .default_target("x86_64-pc-windows-msvc")
                .create()
                .await?;
            env.fake_release()
                .await
                .name("hexponent")
                .version("0.3.1")
                .rustdoc_file("hexponent/index.html")
                .rustdoc_file("hexponent/something.html")
                .add_target("x86_64-unknown-linux-gnu")
                .default_target("x86_64-pc-windows-msvc")
                .create()
                .await?;

            // test rustdoc pages stay on the documentation
            let menu_response = env
                .web_app()
                .await
                .get("/crate/hexponent/0.3.1/menus/details/x86_64-unknown-linux-gnu/hexponent/index.html")
                .await?;
            assert!(menu_response.status().is_success());
            menu_response.assert_cache_control(
                CachePolicy::ForeverInCdn(KrateName::from_str("hexponent").unwrap().into()),
                env.config(),
            );
            assert_eq!(
                parse_release_links_from_menu(&menu_response.text().await?),
                vec![
                    "/crate/hexponent/0.3.1/target-redirect/x86_64-unknown-linux-gnu/hexponent/"
                        .to_owned(),
                    "/crate/hexponent/0.3.0/target-redirect/x86_64-unknown-linux-gnu/hexponent/"
                        .to_owned(),
                ]
            );

            // test if target-redirect includes path
            let menu_response = env
                .web_app()
                .await
                .get("/crate/hexponent/0.3.1/menus/details/hexponent/something.html")
                .await?;
            assert!(menu_response.status().is_success());
            menu_response.assert_cache_control(
                CachePolicy::ForeverInCdn(KrateName::from_str("hexponent").unwrap().into()),
                env.config(),
            );
            assert_eq!(
                parse_release_links_from_menu(&menu_response.text().await?),
                vec![
                    "/crate/hexponent/0.3.1/target-redirect/hexponent/something.html".to_owned(),
                    "/crate/hexponent/0.3.0/target-redirect/hexponent/something.html".to_owned(),
                ]
            );

            // test /crate pages stay on /crate
            let page = kuchikiki::parse_html().one(
                env.web_app()
                    .await
                    .get("/crate/hexponent/0.3.0")
                    .await?
                    .text()
                    .await?,
            );
            let selector = r#"ul > li a[href="/crate/hexponent/0.3.1"]"#.to_string();
            assert_eq!(
                page.select(&selector).unwrap().count(),
                1,
                "link to /crate not found"
            );

            Ok(())
        })
    }

    #[test]
    fn test_repository_link_in_topbar_dropdown() {
        async_wrapper(|env| async move {
            env.fake_release()
                .await
                .name("testing")
                .repo("https://git.example.com")
                .version("0.1.0")
                .rustdoc_file("testing/index.html")
                .create()
                .await?;

            let dom = kuchikiki::parse_html()
                .one(crate_details_menu(&env, "/testing/0.1.0/testing/").await?);

            assert_eq!(
                dom.select(r#"ul > li a[href="https://git.example.com"]"#)
                    .unwrap()
                    .count(),
                1,
            );

            Ok(())
        })
    }

    #[test]
    fn test_repository_link_in_topbar_dropdown_github() {
        async_wrapper(|env| async move {
            env.fake_release()
                .await
                .name("testing")
                .version("0.1.0")
                .rustdoc_file("testing/index.html")
                .github_stats("https://git.example.com", 123, 321, 333)
                .create()
                .await?;

            let dom = kuchikiki::parse_html()
                .one(crate_details_menu(&env, "/testing/0.1.0/testing/").await?);

            assert_eq!(
                dom.select(r#"ul > li a[href="https://git.example.com"]"#)
                    .unwrap()
                    .count(),
                1,
            );

            Ok(())
        })
    }

    #[test]
    fn test_owner_links_with_team() {
        async_wrapper(|env| async move {
            env.fake_release()
                .await
                .name("testing")
                .version("0.1.0")
                .add_owner(CrateOwner {
                    login: "some-user".into(),
                    kind: OwnerKind::User,
                    avatar: "".into(),
                })
                .add_owner(CrateOwner {
                    login: "some-team".into(),
                    kind: OwnerKind::Team,
                    avatar: "".into(),
                })
                .create()
                .await?;

            let dom = kuchikiki::parse_html()
                .one(crate_details_menu(&env, "/testing/0.1.0/testing/").await?);

            let owner_links: Vec<_> = dom
                .select(r#"#topbar-owners > li > a"#)
                .expect("invalid selector")
                .map(|el| {
                    let attributes = el.attributes.borrow();
                    let url = attributes.get("href").expect("href").trim().to_string();
                    let name = el.text_contents().trim().to_string();
                    (name, url)
                })
                .collect();

            assert_eq!(
                owner_links,
                vec![
                    (
                        "some-user".into(),
                        "https://crates.io/users/some-user".into()
                    ),
                    (
                        "some-team".into(),
                        "https://crates.io/teams/some-team".into()
                    ),
                ]
            );

            Ok(())
        })
    }

    #[test]
    fn test_dependency_optional_suffix() {
        async_wrapper(|env| async move {
            env.fake_release()
                .await
                .name("testing")
                .version("0.1.0")
                .rustdoc_file("testing/index.html")
                .add_dependency(
                    Dependency::new("optional-dep".to_string(), "1.2.3".parse().unwrap())
                        .set_optional(true),
                )
                .create()
                .await?;

            let dom = kuchikiki::parse_html()
                .one(crate_details_menu(&env, "/testing/0.1.0/testing/").await?);
            assert!(
                dom.select(
                    r#"a[href="/optional-dep/^1.2.3/"] > i[class="dependencies normal"] + i"#
                )
                .expect("should have optional dependency")
                .any(|el| { el.text_contents().contains("optional") })
            );
            let dom = kuchikiki::parse_html().one(
                env.web_app()
                    .await
                    .get("/crate/testing/0.1.0")
                    .await?
                    .text()
                    .await?,
            );
            assert!(
                dom.select(
                    r#"a[href="/crate/optional-dep/^1.2.3"] > i[class="dependencies normal"] + i"#
                )
                .expect("should have optional dependency")
                .any(|el| { el.text_contents().contains("optional") })
            );
            Ok(())
        })
    }

    #[test]
    fn storage_error_with_target_is_uncached_500() {
        const PLATFORM: &str = "x86_64-pc-windows-msvc";
        const PATH: &str = "dummy/struct.Blah.html";

        async_wrapper(|env| async move {
            env.fake_release()
                .await
                .name(DUMMY)
                .version(V0_1)
                .add_platform(PLATFORM)
                .rustdoc_file(PATH)
                .create()
                .await?;

            let url = format!("/{DUMMY}/{V0_1}/{PLATFORM}/{PATH}");

            let web = env.web_app().await;
            web.assert_success(&url).await?;

            // keep the index, but make the zip content undecodable, like an index
            // pointing into a zip that was just replaced.
            // 0xff starts a deflate block with the reserved block type.
            let storage = env.storage()?;
            let archive = docs_rs_storage::rustdoc_archive_path(&DUMMY, &V0_1);
            let zip_len = storage.get(&archive).await?.content.len();
            storage
                .store_one_uncompressed(&archive, vec![0xff_u8; zip_len])
                .await?;

            let response = web.get(&url).await?;
            assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
            response.assert_cache_control(CachePolicy::NoCaching, env.config());

            Ok(())
        })
    }

    #[test]
    fn test_missing_target_redirects_to_search() {
        async_wrapper(|env| async move {
            env.fake_release()
                .await
                .name("winapi")
                .version("0.3.9")
                .rustdoc_file("winapi/macro.ENUM.html")
                .create()
                .await?;

            let web = env.web_app().await;
            web.assert_redirect(
                "/winapi/0.3.9/x86_64-unknown-linux-gnu/winapi/macro.ENUM.html",
                "/winapi/0.3.9/winapi/macro.ENUM.html",
            )
            .await?;

            web.assert_cached_not_found(
                "/winapi/0.3.9/winapi/struct.not_here.html",
                CachePolicy::ForeverInCdnAndStaleInBrowser(
                    KrateName::from_str("winapi").unwrap().into(),
                ),
                env.config(),
            )
            .await?;

            Ok(())
        })
    }

    #[test]
    fn test_redirect_source_not_rust() {
        async_wrapper(|env| async move {
            env.fake_release()
                .await
                .name("winapi")
                .version("0.3.8")
                .source_file("src/docs.md", b"created by Peter Rabbit")
                .create()
                .await?;

            env.fake_release()
                .await
                .name("winapi")
                .version("0.3.9")
                .create()
                .await?;

            let web = env.web_app().await;
            web.assert_success("/winapi/0.3.8/src/winapi/docs.md.html")
                .await?;
            // people can end up here from clicking "go to latest" while in source view
            web.assert_redirect(
                "/crate/winapi/0.3.9/target-redirect/src/winapi/docs.md.html",
                "/winapi/0.3.9/winapi/",
            )
            .await?;
            Ok(())
        })
    }

    #[test]
    fn noindex_nonlatest() {
        async_wrapper(|env| async move {
            env.fake_release()
                .await
                .name("dummy")
                .version("0.1.0")
                .rustdoc_file("dummy/index.html")
                .create()
                .await?;

            let web = env.web_app().await;

            assert!(
                web.get("/dummy/0.1.0/dummy/")
                    .await?
                    .headers()
                    .get("x-robots-tag")
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .contains("noindex")
            );

            assert!(
                web.get("/dummy/latest/dummy/")
                    .await?
                    .headers()
                    .get("x-robots-tag")
                    .is_none()
            );
            Ok(())
        })
    }

    #[test]
    fn download_unknown_version_404() {
        async_wrapper(|env| async move {
            let web = env.web_app().await;
            web.assert_not_found("/crate/dummy/0.1.0/download").await?;

            Ok(())
        });
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn download_semver() -> Result<()> {
        let env = TestEnvironment::new().await?;

        env.fake_release()
            .await
            .name("dummy")
            .version("0.1.0")
            .create()
            .await?;

        let web = env.web_app().await;

        web.assert_redirect_cached(
            "/crate/dummy/0.1/download",
            "/crate/dummy/0.1.0/download",
            CachePolicy::ForeverInCdn(KrateName::from_str("dummy").unwrap().into()),
            env.config(),
        )
        .await?;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn download_specific_version() -> Result<()> {
        let env = TestEnvironment::new().await?;

        env.fake_release()
            .await
            .name("dummy")
            .version("0.1.0")
            .create()
            .await?;

        let web = env.web_app().await;
        let path = "/crate/dummy/0.1.0/download";

        let resp = web
            .assert_success_cached(
                path,
                CachePolicy::ForeverInCdn(KrateName::from_str("dummy").unwrap().into()),
                env.config(),
            )
            .await?;
        assert_eq!(
            resp.headers().get(CONTENT_DISPOSITION).unwrap(),
            "attachment; filename=\"rustdoc-dummy-0.1.0.zip\""
        );
        web.assert_conditional_get(path, &resp).await?;

        check_archive_consistency(&web.assert_success(path).await?.bytes().await?)?;

        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn download_latest_version() -> Result<()> {
        let env = TestEnvironment::new().await?;

        env.fake_release()
            .await
            .name("dummy")
            .version("0.1.0")
            .create()
            .await?;

        env.fake_release()
            .await
            .name("dummy")
            .version("0.2.0")
            .create()
            .await?;

        let web = env.web_app().await;
        let path = "/crate/dummy/latest/download";

        let resp = web
            .assert_success_cached(
                path,
                CachePolicy::ForeverInCdn(KrateName::from_str("dummy").unwrap().into()),
                env.config(),
            )
            .await?;
        assert_eq!(
            resp.headers().get(CONTENT_DISPOSITION).unwrap(),
            "attachment; filename=\"rustdoc-dummy-0.2.0.zip\""
        );
        assert!(has_content_len(resp.headers()));
        web.assert_conditional_get(path, &resp).await?;

        check_archive_consistency(&web.assert_success(path).await?.bytes().await?)?;

        Ok(())
    }

    #[test_case(on_apex, "/krate/0.1.0/something.js"; "apex, js")]
    #[test_case(on_apex, "/krate/0.1.0/something.css"; "apex, css")]
    #[test_case(on_subdomain, "/0.1.0/something.js"; "subdomain, js")]
    #[test_case(on_subdomain, "/0.1.0/something.css"; "subdomain, css")]
    #[tokio::test(flavor = "multi_thread")]
    async fn serve_release_specific_static_assets(
        headers: fn(&mut HeaderMap),
        path: &str,
    ) -> Result<()> {
        let env = TestEnvironment::new().await?;
        env.fake_release()
            .await
            .name(KRATE)
            .version(V0_1)
            .rustdoc_file_with("something.js", b"content")
            .rustdoc_file_with("something.css", b"content")
            .create()
            .await?;

        let app = env.web_app().await;
        let web = app.with_headers(headers);

        assert_eq!(web.assert_success(path).await?.text().await?, "content");
        web.assert_success_and_conditional_get(path).await?;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    #[test_case(on_apex, "folder/file.js")]
    #[test_case(on_apex, "root.css")]
    #[test_case(on_subdomain, "folder/file.js"; "subdomain")]
    async fn test_static_asset_handler(headers: fn(&mut HeaderMap), path: &str) -> Result<()> {
        let env = TestEnvironment::new().await?;

        let storage = env.storage()?;
        storage
            .store_one(
                format!("{RUSTDOC_STATIC_STORAGE_PREFIX}{path}"),
                "static content",
            )
            .await?;

        let app = env.web_app().await;
        let web = app.with_headers(headers);

        assert_eq!(
            web.assert_success(&format!("/-/rustdoc.static/{path}"),)
                .await?
                .text()
                .await?,
            "static content"
        );

        web.assert_success_and_conditional_get(&format!("/-/rustdoc.static/{path}"))
            .await?;

        Ok(())
    }

    // `prefix` is where the crate's docs are served.
    #[test_case(on_apex, "/krate", "search-1234.js")]
    #[test_case(on_apex, "/krate", "settings-1234.js")]
    #[test_case(on_subdomain, "", "search-1234.js"; "subdomain, search")]
    #[test_case(on_subdomain, "", "settings-1234.js"; "subdomain, settings")]
    #[tokio::test(flavor = "multi_thread")]
    async fn fallback_to_root_storage_for_some_js_assets(
        headers: fn(&mut HeaderMap),
        prefix: &str,
        path: &str,
    ) -> Result<()> {
        // tests for two separate things needed to serve old rustdoc content
        // 1. `/{crate}/{version}/asset.js`, where we try to find the assets in the rustdoc archive
        // 2. `/asset.js` where we try to find it in RUSTDOC_STATIC_STORAGE_PREFIX
        //
        // For 2), new builds use the assets from RUSTDOC_STATIC_STORAGE_PREFIX via
        // `/-/rustdoc.static/asset.js`.
        //
        // For 1) I'm actually not sure, new builds don't seem to have these assets.
        // ( the logic is special-cased to `search-` and `settings-` prefixes.)
        let env = TestEnvironment::new().await?;
        env.fake_release()
            .await
            .name(KRATE)
            .version(V0_1)
            .create()
            .await?;

        const ROOT_ASSET: &str = "normalize-20200403-1.44.0-nightly-74bd074ee.css";

        let storage = env.storage()?;
        storage.store_one(ROOT_ASSET, "content").await?;
        storage.store_one(path, "more_content").await?;

        let app = env.web_app().await;
        let web = app.with_headers(headers);

        let response = web.get(&format!("{prefix}/0.1.0/{ROOT_ASSET}")).await?;
        assert_eq!(
            response.status(),
            StatusCode::NOT_FOUND,
            "{:?}",
            response.headers().get("Location"),
        );

        for (path, expected_content) in [
            (format!("/{ROOT_ASSET}"), "content"),
            (format!("{prefix}/0.1.0/{path}"), "more_content"),
        ] {
            let resp = web.assert_success(&path).await?;
            web.assert_conditional_get(&path, &resp).await?;
            assert_eq!(resp.text().await?, expected_content);
        }
        Ok(())
    }

    #[test]
    fn redirect_with_encoded_chars_in_path() {
        async_wrapper(|env| async move {
            env.fake_release()
                .await
                .name("clap")
                .version("2.24.0")
                .add_platform("i686-pc-windows-gnu")
                .create()
                .await?;
            let web = env.web_app().await;

            web.assert_redirect_cached_unchecked(
                "/clap/2.24.0/i686-pc-windows-gnu/clap/which%20is%20a%20part%20of%20%5B%60Display%60%5D",
                "/crate/clap/2.24.0/target-redirect/i686-pc-windows-gnu/clap/which%20is%20a%20part%20of%20[%60Display%60]",
                CachePolicy::ForeverInCdn(KrateName::from_str("clap").unwrap().into()),
                env.config(),
            ).await?;

            Ok(())
        })
    }

    #[test]
    fn search_with_encoded_chars_in_path() {
        async_wrapper(|env| async move {
            env.fake_release()
                .await
                .name("clap")
                .version("2.24.0")
                .create()
                .await?;
            let web = env.web_app().await;

            web.assert_redirect_cached_unchecked(
                "/clap/latest/clapproc%20macro%20%60Parser%60%20not%20expanded:%20Cannot%20create%20expander%20for",
                "/clap/latest/clap/clapproc%20macro%20%60Parser%60%20not%20expanded:%20Cannot%20create%20expander%20for",
                CachePolicy::ForeverInCdn(KrateName::from_str("clap").unwrap().into()),
                env.config(),
            ).await?;

            Ok(())
        })
    }

    #[test_case("/something/1.2.3/some_path/", "/crate/something/1.2.3")]
    #[test_case("/something/latest/some_path/", "/crate/something/latest")]
    fn rustdoc_page_from_failed_build_redirects_to_crate(path: &str, expected: &str) {
        async_wrapper(|env| async move {
            env.fake_release()
                .await
                .name("something")
                .version("1.2.3")
                .build_result_failed()
                .create()
                .await?;
            let web = env.web_app().await;

            web.assert_redirect_cached(
                path,
                expected,
                CachePolicy::ForeverInCdn(KrateName::from_str("something").unwrap().into()),
                env.config(),
            )
            .await?;

            Ok(())
        })
    }

    #[test]
    fn test_redirect_with_query_args() {
        async_wrapper(|env| async move {
            env.fake_release()
                .await
                .name("fake")
                .version("0.0.1")
                .rustdoc_file("fake/index.html")
                .binary(true) // binary => rustdoc_status = false
                .create()
                .await?;

            let web = env.web_app().await;
            web.assert_redirect("/fake?a=b", "/crate/fake/latest?a=b")
                .await?;

            Ok(())
        });
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_redirect_with_encoded_slash() -> Result<()> {
        let env = TestEnvironment::new().await?;

        env.fake_release()
            .await
            .name("minidumper")
            .version("0.1.0")
            .create()
            .await?;

        let web = env.web_app().await;

        web.assert_redirect_cached_unchecked(
            "/minidumper/latest/%7d%2f%73%63%72%69%70%74%7b%7d%74%65%73%74%65%7b",
            "/minidumper/latest/%7D/script%7B%7Dteste%7B",
            CachePolicy::ForeverInCdn(KrateName::from_str("minidumper").unwrap().into()),
            env.config(),
        )
        .await?;

        Ok(())
    }

    #[test_case("/crate/dummy/0.1/json", "/crate/dummy/0.1.0/json")]
    #[tokio::test(flavor = "multi_thread")]
    async fn json_download_semver_redirect(path: &str, expected_redirect: &str) -> Result<()> {
        let env = TestEnvironment::new().await?;

        env.fake_release()
            .await
            .name("dummy")
            .version("0.1.0")
            .default_target("x86_64-unknown-linux-gnu")
            .add_target("i686-pc-windows-msvc")
            .create()
            .await?;

        env.fake_release()
            .await
            .name("dummy")
            .version("0.2.0")
            .default_target("x86_64-unknown-linux-gnu")
            .add_target("i686-pc-windows-msvc")
            .create()
            .await?;

        let web = env.web_app().await;

        web.assert_redirect_cached(
            path,
            expected_redirect,
            CachePolicy::ForeverInCdn(KrateName::from_str("dummy").unwrap().into()),
            env.config(),
        )
        .await?;
        Ok(())
    }

    #[test_case(
        "latest/json",
        CompressionAlgorithm::Zstd,
        "x86_64-unknown-linux-gnu",
        "latest",
        "0.2.0"
    )]
    #[test_case(
        "latest/json.gz",
        CompressionAlgorithm::Gzip,
        "x86_64-unknown-linux-gnu",
        "latest",
        "0.2.0"
    )]
    #[test_case(
        "0.1.0/json",
        CompressionAlgorithm::Zstd,
        "x86_64-unknown-linux-gnu",
        "latest",
        "0.1.0"
    )]
    #[test_case(
        "latest/json/latest",
        CompressionAlgorithm::Zstd,
        "x86_64-unknown-linux-gnu",
        "latest",
        "0.2.0"
    )]
    #[test_case(
        "latest/json/latest.gz",
        CompressionAlgorithm::Gzip,
        "x86_64-unknown-linux-gnu",
        "latest",
        "0.2.0"
    )]
    #[test_case(
        "latest/json/42",
        CompressionAlgorithm::Zstd,
        "x86_64-unknown-linux-gnu",
        "42",
        "0.2.0"
    )]
    #[test_case(
        "latest/i686-pc-windows-msvc/json",
        CompressionAlgorithm::Zstd,
        "i686-pc-windows-msvc",
        "latest",
        "0.2.0"
    )]
    #[test_case(
        "latest/i686-pc-windows-msvc/json.gz",
        CompressionAlgorithm::Gzip,
        "i686-pc-windows-msvc",
        "latest",
        "0.2.0"
    )]
    #[test_case(
        "latest/i686-pc-windows-msvc/json/42",
        CompressionAlgorithm::Zstd,
        "i686-pc-windows-msvc",
        "42",
        "0.2.0"
    )]
    #[test_case(
        "latest/i686-pc-windows-msvc/json/42.gz",
        CompressionAlgorithm::Gzip,
        "i686-pc-windows-msvc",
        "42",
        "0.2.0"
    )]
    #[test_case(
        "latest/i686-pc-windows-msvc/json/42.zst",
        CompressionAlgorithm::Zstd,
        "i686-pc-windows-msvc",
        "42",
        "0.2.0"
    )]
    #[tokio::test(flavor = "multi_thread")]
    async fn json_download(
        request_path_suffix: &str,
        expected_compression: CompressionAlgorithm,
        expected_target: &str,
        expected_format_version: &str,
        expected_version: &str,
    ) -> Result<()> {
        let env = TestEnvironment::new().await?;

        env.fake_release()
            .await
            .name("dummy")
            .version("0.1.0")
            .default_target("x86_64-unknown-linux-gnu")
            .add_target("i686-pc-windows-msvc")
            .create()
            .await?;

        env.fake_release()
            .await
            .name("dummy")
            .version("0.2.0")
            .default_target("x86_64-unknown-linux-gnu")
            .add_target("i686-pc-windows-msvc")
            .create()
            .await?;

        let web = env.web_app().await;

        let path = format!("/crate/dummy/{request_path_suffix}");
        let resp = web
            .assert_success_cached(
                &path,
                CachePolicy::ForeverInCdn(KrateName::from_str("dummy").unwrap().into()),
                env.config(),
            )
            .await?;
        assert_eq!(
            resp.headers().get(CONTENT_DISPOSITION).unwrap(),
            &format!(
                "attachment; filename=\"dummy_{expected_version}_{expected_target}_{expected_format_version}.json.{}\"",
                expected_compression.file_extension()
            )
        );

        assert!(has_content_len(resp.headers()));

        web.assert_conditional_get(&path, &resp).await?;

        {
            let compressed_body = web.assert_success(&path).await?.bytes().await?.to_vec();
            let json_body = decompress(&*compressed_body, expected_compression, usize::MAX)?;
            assert_eq!(
                read_format_version_from_rustdoc_json(&*json_body)?,
                // for both "Latest", and "Version(42)", the version number in json is the
                // specific number.
                "42".parse().unwrap()
            );
        }

        Ok(())
    }

    #[test_case("")]
    #[test_case(".zst")]
    #[tokio::test(flavor = "multi_thread")]
    async fn test_json_download_fallback_to_old_files_without_compression_extension(
        ext: &str,
    ) -> Result<()> {
        let env = TestEnvironment::new().await?;

        const NAME: &KrateName = &KrateName::from_static("dummy");
        const VERSION: Version = Version::new(0, 1, 0);
        const TARGET: &str = "x86_64-unknown-linux-gnu";
        const FORMAT_VERSION: RustdocJsonFormatVersion = RustdocJsonFormatVersion::Latest;

        env.fake_release()
            .await
            .name(NAME)
            .version(VERSION)
            .default_target(TARGET)
            .create()
            .await?;

        let storage = env.storage()?;

        let zstd_blob = storage
            .get(&rustdoc_json_path(
                NAME,
                &VERSION,
                TARGET,
                FORMAT_VERSION,
                Some(CompressionAlgorithm::Zstd),
            ))
            .await?;

        for compression in RUSTDOC_JSON_COMPRESSION_ALGORITHMS {
            let path =
                rustdoc_json_path(NAME, &VERSION, TARGET, FORMAT_VERSION, Some(*compression));
            storage.delete_prefix(&path).await?;
            assert!(!storage.exists(&path).await?);
        }
        storage
            .store_one(
                &rustdoc_json_path(NAME, &VERSION, TARGET, FORMAT_VERSION, None),
                zstd_blob.content,
            )
            .await?;

        let web = env.web_app().await;

        let path = format!("/crate/dummy/latest/json{ext}");
        let resp = web
            .assert_success_cached(
                &path,
                CachePolicy::ForeverInCdn(KrateName::from_str("dummy").unwrap().into()),
                env.config(),
            )
            .await?;
        assert_eq!(
            resp.headers().get(CONTENT_DISPOSITION).unwrap(),
            &format!("attachment; filename=\"{NAME}_{VERSION}_{TARGET}_latest.json\""),
        );
        web.assert_conditional_get(&path, &resp).await?;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn json_download_bad_request() -> Result<()> {
        let env = TestEnvironment::new().await?;

        env.fake_release()
            .await
            .name(KRATE)
            .version(V2)
            .default_target("x86_64-unknown-linux-gnu")
            .create()
            .await?;

        let web = env.web_app().await;

        let response = web
            .get(&format!("/crate/{KRATE}/{V2}/json/963570%40"))
            .await?;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(
            response
                .text()
                .await?
                .contains("can&#39;t parse format version")
        );
        Ok(())
    }

    #[test_case("0.1.0/json"; "rustdoc status false")]
    #[test_case("0.2.0/unknown-target/json"; "unknown target")]
    #[test_case("0.2.0/json/99"; "target file doesnt exist")]
    #[test_case("0.42.0/json"; "unknown version")]
    #[tokio::test(flavor = "multi_thread")]
    async fn json_download_not_found(request_path_suffix: &str) -> Result<()> {
        let env = TestEnvironment::new().await?;

        env.fake_release()
            .await
            .name("dummy")
            .version("0.1.0")
            .default_target("x86_64-unknown-linux-gnu")
            .add_target("i686-pc-windows-msvc")
            .binary(true) // binary => rustdoc_status = false
            .create()
            .await?;

        env.fake_release()
            .await
            .name("dummy")
            .version("0.2.0")
            .default_target("x86_64-unknown-linux-gnu")
            .add_target("i686-pc-windows-msvc")
            .create()
            .await?;

        let web = env.web_app().await;

        let response = web
            .get(&format!("/crate/dummy/{request_path_suffix}"))
            .await?;
        assert!(response.headers().get(CONTENT_DISPOSITION).is_none());
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    #[test_case("/dummy/"; "only krate")]
    #[test_case("/dummy/latest/"; "with version")]
    #[test_case("/dummy/latest/dummy"; "target-name as path, without trailing slash")]
    #[test_case("/dummy/latest/dummy/"; "final target")]
    async fn test_full_latest_url_without_trailing_slash(path: &str) -> Result<()> {
        // test for https://github.com/rust-lang/docs.rs/issues/2989

        let env = TestEnvironment::new().await?;

        env.fake_release()
            .await
            .name("dummy")
            .version("1.0.0")
            .create()
            .await?;

        let web = env.web_app().await;
        const TARGET: &str = "/dummy/latest/dummy/";
        if path == TARGET {
            web.get(path).await?.status().is_success();
        } else {
            web.assert_redirect_unchecked(path, "/dummy/latest/dummy/")
                .await?;
        }

        Ok(())
    }
    #[tokio::test(flavor = "multi_thread")]
    #[test_case(
        "/dummy/latest/other_path",
        "/dummy/latest/dummy/other_path";
        "other path, without trailing slash"
    )]
    #[test_case(
        "/dummy/latest/other_path.html",
        "/dummy/latest/dummy/other_path.html";
        "other html path, without trailing slash"
    )]
    async fn test_full_latest_url_some_path_but_trailing_slash(
        path: &str,
        expected_redirect: &str,
    ) -> Result<()> {
        // test for https://github.com/rust-lang/docs.rs/issues/2989

        let env = TestEnvironment::new().await?;

        env.fake_release()
            .await
            .name("dummy")
            .version("1.0.0")
            .create()
            .await?;

        let web = env.web_app().await;
        web.assert_redirect_unchecked(path, expected_redirect)
            .await?;

        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_fetch_item_with_semver_url() -> Result<()> {
        // https://github.com/rust-lang/docs.rs/issues/3036
        // This fixes an issue where we mistakenly attached a
        // trailing `/` to a rustdoc URL when redirecting
        // to the exact version, coming from a semver version.
        let env = TestEnvironment::new().await?;

        env.fake_release()
            .await
            .name("itertools")
            .version("0.14.0")
            .rustdoc_file("itertools/trait.Itertools.html")
            .create()
            .await?;

        let web = env.web_app().await;
        web.assert_redirect(
            "/itertools/^0.14/itertools/trait.Itertools.html",
            "/itertools/0.14.0/itertools/trait.Itertools.html",
        )
        .await?;

        Ok(())
    }
}
