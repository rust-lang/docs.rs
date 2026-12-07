use crate::{
    Config,
    cache::{CachePolicy, STATIC_ASSET_CACHE_POLICY},
    error::{AxumNope, AxumResult},
    extractors::{
        DbConnection,
        rustdoc::{PageKind, RustdocParams},
    },
    file::StreamingFile,
    impl_axum_webpage,
    match_release::match_version,
    metadata::MetaData,
    page::templates::{RenderBrands, RenderRegular, RenderSolid, filters},
    search_indexing::SearchIndexing,
};

use anyhow::{Context as _, Result};
use askama::Template;
use axum::{extract::State, response::IntoResponse};
use axum_extra::TypedHeader;
use docs_rs_headers::IfNoneMatch;
use docs_rs_storage::{AsyncStorage, FolderEntry, PathNotFoundError, source_archive_path};
use docs_rs_types::{BuildId, KrateName, Version};
use futures_util::TryStreamExt as _;
use std::sync::Arc;
use tracing::instrument;

/// A list of source files
#[derive(Debug, Clone, PartialEq, Default)]
struct FileList {
    files: Vec<FolderEntry>,
}

impl FileList {
    async fn from_archive_index(
        storage: &AsyncStorage,
        name: &KrateName,
        version: &Version,
        latest_build_id: Option<BuildId>,
        folder: Option<&str>,
    ) -> Result<FileList> {
        let mut files = storage
            .find_archive_index(&source_archive_path(name, version), latest_build_id)
            .await?
            .folder_contents(folder)
            .try_filter(|entry| std::future::ready(entry.name() != ".cargo-ok"))
            .try_collect::<Vec<_>>()
            .await?;

        files.sort_unstable();

        Ok(Self { files })
    }
}

#[derive(Template)]
#[template(path = "crate/source.html")]
#[derive(Debug, Clone)]
struct SourcePage {
    file_list: FileList,
    metadata: MetaData,
    show_parent_link: bool,
    file: Option<FolderEntry>,
    file_content: Option<String>,
    is_file_too_large: bool,
    is_file_empty: bool,
    is_latest_url: bool,
    params: RustdocParams,
}

impl_axum_webpage! {
    SourcePage,
    cache_policy = |page| cache_policy(page.is_latest_url, page.metadata.name.clone()),
    cpu_intensive_rendering = true,
}

fn cache_policy(is_latest_url: bool, name: KrateName) -> CachePolicy {
    if is_latest_url {
        CachePolicy::ForeverInCdn(name.into())
    } else {
        CachePolicy::ForeverInCdnAndStaleInBrowser(name.into())
    }
}

// Used in templates.
impl SourcePage {
    pub(crate) fn use_direct_platform_links(&self) -> bool {
        true
    }
}

#[instrument(skip(conn, storage))]
pub(crate) async fn source_browser_handler(
    params: RustdocParams,
    State(storage): State<Arc<AsyncStorage>>,
    State(config): State<Arc<Config>>,
    mut conn: DbConnection,
    if_none_match: Option<TypedHeader<IfNoneMatch>>,
) -> AxumResult<impl IntoResponse> {
    let params = params.with_page_kind(PageKind::Source);
    let matched_release = match_version(&mut conn, params.name(), params.req_version())
        .await?
        .into_exactly_named_or_else(|corrected_name, req_version| {
            AxumNope::Redirect(
                params
                    .clone()
                    .with_name(corrected_name)
                    .with_req_version(req_version)
                    .source_url(),
                CachePolicy::NoCaching,
            )
        })?
        .into_canonical_req_version_or_else(|confirmed_name, version| {
            let params = params
                .clone()
                .with_name(confirmed_name)
                .with_req_version(version);
            AxumNope::Redirect(
                params.source_url(),
                CachePolicy::ForeverInCdn(confirmed_name.into()),
            )
        })?;
    let params = params.apply_matched_release(&matched_release);
    let version = &matched_release.release.version;

    let inner_path = params.inner_path();

    let current_folder = inner_path
        .rfind('/')
        .map(|last_slash_pos| &inner_path[..last_slash_pos + 1]);

    let show_parent_link = current_folder.is_some();

    let metadata = MetaData::from_crate(
        &mut conn,
        params.name(),
        version,
        Some(params.req_version().clone()),
    )
    .await?;

    // NOTE: we want to give back the db connection to the pool
    // before we do the long S3 requests.
    drop(conn);

    let file_list = FileList::from_archive_index(
        &storage,
        params.name(),
        version,
        metadata.latest_build_id,
        current_folder,
    )
    .await?;

    // try to get actual file first
    // skip if request is a directory
    let stream = if !params.path_is_folder() {
        match storage
            .stream_source_file(params.name(), version, metadata.latest_build_id, inner_path)
            .await
            .context("error fetching source file")
        {
            Ok(stream) => Some(stream),
            Err(err) => match err {
                err if err.is::<PathNotFoundError>() => None,
                _ => return Err(err.into()),
            },
        }
    } else {
        None
    };

    let is_latest_url = params.req_version().is_latest();
    let search_indexing = SearchIndexing::latest_only(is_latest_url);

    let mut is_file_too_large = false;
    let mut is_file_empty = false;

    let (file, file_content) = if let Some(stream) = stream {
        let is_text = stream.mime.type_() == mime::TEXT || stream.mime == mime::APPLICATION_JSON;
        if !is_text {
            // if the file isn't text, serve it directly to the client
            let mut response = StreamingFile(stream)
                .into_response(if_none_match.as_deref(), STATIC_ASSET_CACHE_POLICY);
            response
                .extensions_mut()
                .insert(cache_policy(is_latest_url, matched_release.name));
            return Ok((search_indexing, response).into_response());
        } else {
            let max_file_size = storage.config().max_file_size_for(&stream.path);

            // otherwise we'll now download the content to render it into our template.
            match stream.materialize(max_file_size).await {
                Ok(blob) if blob.content.is_empty() => {
                    is_file_empty = true;
                    (None, None)
                }
                Ok(blob) => {
                    let path = blob
                        .path
                        .rsplit_once('/')
                        .map(|(_, path)| path)
                        .unwrap_or(&blob.path);
                    (
                        Some(FolderEntry::from_path(path)),
                        Some(String::from_utf8_lossy(&blob.content).to_string()),
                    )
                }
                Err(err)
                    // if file is too large, set is_file_too_large to true
                    if err.downcast_ref::<std::io::Error>().is_some_and(|err| {
                        err.get_ref()
                            .map(|err| err.is::<docs_rs_storage::SizeLimitReached>())
                            .unwrap_or(false)
                    }) =>
                {
                    is_file_too_large = true;
                    (None, None)
                }
                Err(err) => return Err(err.into()),
            }
        }
    } else {
        (None, None)
    };

    Ok((
        search_indexing,
        SourcePage {
            file_list,
            metadata,
            show_parent_link,
            file,
            file_content,
            is_file_too_large,
            is_file_empty,
            is_latest_url,
            params,
        },
    )
        .into_response())
}

#[cfg(test)]
mod tests {
    use crate::{
        cache::CachePolicy,
        testing::{
            AxumResponseTestExt, AxumRouterTestExt, TestEnvironment, TestEnvironmentExt as _,
            async_wrapper,
        },
    };
    use anyhow::Result;
    use axum_extra::headers::{ContentType, ETag, HeaderMapExt as _};
    use docs_rs_headers::IfNoneMatch;
    use docs_rs_storage::StorageKind;
    use docs_rs_types::{ByteSize, KrateName};
    use kuchikiki::traits::TendrilSink;
    use mime::APPLICATION_PDF;
    use reqwest::StatusCode;
    use std::str::FromStr as _;
    use test_case::test_case;

    fn get_file_list_links(body: &str) -> Vec<String> {
        let dom = kuchikiki::parse_html().one(body);

        dom.select(".package-menu > ul > li > a")
            .expect("invalid selector")
            .map(|el| {
                let attributes = el.attributes.borrow();
                attributes.get("href").unwrap().to_string()
            })
            .collect()
    }

    #[test_case("序.pdf", "%E5%BA%8F.pdf"; "utf8 path")]
    #[test_case(
        "templates/_base_/src-tauri/capabilities/%(v2)%default.json.lte",
        "templates/_base_/src-tauri/capabilities/%25(v2)%25default.json.lte";
        "literal percent signs"
    )]
    fn fetch_source_file_utf8_path(filename: &str, encoded_filename: &str) {
        async_wrapper(|env| async move {
            env.fake_release()
                .await
                .name("fake")
                .version("0.1.0")
                .source_file(filename, b"some_random_content")
                .create()
                .await?;

            let web = env.web_app().await;
            let response = web
                .get(&format!("/crate/fake/0.1.0/source/{encoded_filename}"))
                .await?;
            assert!(response.status().is_success());
            assert!(response.text().await?.contains("some_random_content"));
            Ok(())
        });
    }

    #[test]
    fn fetch_source_file_content() {
        async_wrapper(|env| async move {
            env.fake_release()
                .await
                .name("fake")
                .version("0.1.0")
                .source_file("some_filename.rs", b"some_random_content")
                .create()
                .await?;
            let web = env.web_app().await;
            web.assert_success_cached(
                "/crate/fake/0.1.0/source/",
                CachePolicy::ForeverInCdnAndStaleInBrowser(
                    KrateName::from_str("fake").unwrap().into(),
                ),
                env.config(),
            )
            .await?;
            let response = web.get("/crate/fake/0.1.0/source/some_filename.rs").await?;
            assert!(response.status().is_success());
            response.assert_cache_control(
                CachePolicy::ForeverInCdnAndStaleInBrowser(
                    KrateName::from_str("fake").unwrap().into(),
                ),
                env.config(),
            );
            assert!(response.text().await?.contains("some_random_content"));
            Ok(())
        });
    }

    #[test]
    fn fetch_binary() {
        async_wrapper(|env| async move {
            env.fake_release()
                .await
                .name("fake")
                .version("0.1.0")
                .source_file("some_file.pdf", b"some_random_content")
                .create()
                .await?;
            let web = env.web_app().await;

            const URL: &str = "/crate/fake/0.1.0/source/some_file.pdf";

            // first request, uncached
            let response = web.get(URL).await?;
            assert!(response.status().is_success());
            let headers = response.headers();
            assert_eq!(
                headers.typed_get::<ContentType>().unwrap(),
                APPLICATION_PDF.into(),
            );
            response.assert_cache_control(
                CachePolicy::ForeverInCdnAndStaleInBrowser(
                    KrateName::from_str("fake").unwrap().into(),
                ),
                env.config(),
            );

            let etag: ETag = headers.typed_get().unwrap();

            assert!(response.text().await?.contains("some_random_content"));

            let response = web
                .get_with_headers(URL, |headers| {
                    headers.typed_insert(IfNoneMatch::from(etag));
                })
                .await?;
            assert_eq!(response.status(), StatusCode::NOT_MODIFIED);

            web.get("/crate/fake/latest/source/some_file.pdf")
                .await?
                .assert_cache_control(
                    CachePolicy::ForeverInCdn(KrateName::from_str("fake").unwrap().into()),
                    env.config(),
                );

            Ok(())
        });
    }

    #[test]
    fn cargo_ok_not_skipped() {
        async_wrapper(|env| async move {
            env.fake_release()
                .await
                .name("fake")
                .version("0.1.0")
                .source_file(".cargo-ok", b"ok")
                .source_file("README.md", b"hello")
                .create()
                .await?;
            let web = env.web_app().await;
            web.assert_success("/crate/fake/0.1.0/source/").await?;
            Ok(())
        });
    }

    #[test]
    fn latest_contains_links_to_latest() {
        async_wrapper(|env| async move {
            env.fake_release()
                .await
                .name("fake")
                .version("0.1.0")
                .source_file(".cargo-ok", b"ok")
                .source_file("README.md", b"hello")
                .create()
                .await?;
            let resp = env
                .web_app()
                .await
                .get("/crate/fake/latest/source/")
                .await?;
            resp.assert_cache_control(
                CachePolicy::ForeverInCdn(KrateName::from_str("fake").unwrap().into()),
                env.config(),
            );
            let body = resp.text().await?;
            assert!(body.contains("<a href=\"/crate/fake/latest/builds\""));
            assert!(body.contains("<a href=\"/crate/fake/latest/source/\""));
            assert!(body.contains("<a href=\"/crate/fake/latest\""));
            assert!(body.contains("<a href=\"/crate/fake/latest/features\""));

            Ok(())
        });
    }

    #[test]
    fn directory_not_found() {
        async_wrapper(|env| async move {
            env.fake_release()
                .await
                .name("mbedtls")
                .version("0.2.0")
                .create()
                .await?;
            let web = env.web_app().await;
            web.assert_success("/crate/mbedtls/0.2.0/source/test/")
                .await?;
            Ok(())
        })
    }

    #[test]
    fn semver_handled_latest() {
        async_wrapper(|env| async move {
            env.fake_release()
                .await
                .name("mbedtls")
                .version("0.2.0")
                .source_file("README.md", b"hello")
                .create()
                .await?;
            let web = env.web_app().await;
            web.assert_success("/crate/mbedtls/0.2.0/source/").await?;
            web.assert_redirect_cached(
                "/crate/mbedtls/*/source/",
                "/crate/mbedtls/latest/source/",
                CachePolicy::ForeverInCdn(KrateName::from_str("mbedtls").unwrap().into()),
                env.config(),
            )
            .await?;
            Ok(())
        })
    }

    #[test]
    fn semver_handled() {
        async_wrapper(|env| async move {
            env.fake_release()
                .await
                .name("mbedtls")
                .version("0.2.0")
                .source_file("README.md", b"hello")
                .create()
                .await?;
            let web = env.web_app().await;
            web.assert_success("/crate/mbedtls/0.2.0/source/").await?;
            web.assert_redirect_cached(
                "/crate/mbedtls/~0.2.0/source/",
                "/crate/mbedtls/0.2.0/source/",
                CachePolicy::ForeverInCdn(KrateName::from_str("mbedtls").unwrap().into()),
                env.config(),
            )
            .await?;
            Ok(())
        })
    }

    #[test]
    fn literal_krate_description() {
        async_wrapper(|env| async move {
            env.fake_release()
                .await
                .name("rustc-ap-syntax")
                .version("178.0.0")
                .description("some stuff with krate")
                .source_file("fold.rs", b"fn foo() {}")
                .create()
                .await?;
            let web = env.web_app().await;
            web.assert_success_cached(
                "/crate/rustc-ap-syntax/178.0.0/source/fold.rs",
                CachePolicy::ForeverInCdnAndStaleInBrowser(
                    KrateName::from_str("rustc-ap-syntax").unwrap().into(),
                ),
                env.config(),
            )
            .await?;
            Ok(())
        })
    }

    #[test]
    fn cargo_special_filetypes_are_highlighted() {
        async_wrapper(|env| async move {
            env.fake_release()
                .await
                .name("fake")
                .version("0.1.0")
                .source_file("Cargo.toml.orig", b"[package]")
                .source_file("Cargo.lock", b"[dependencies]")
                .create()
                .await?;

            let web = env.web_app().await;

            let response = web
                .get("/crate/fake/0.1.0/source/Cargo.toml.orig")
                .await?
                .text()
                .await?;
            assert!(response.contains(r#"<span class="syntax-source syntax-toml">"#));

            let response = web
                .get("/crate/fake/0.1.0/source/Cargo.lock")
                .await?
                .text()
                .await?;
            assert!(response.contains(r#"<span class="syntax-source syntax-toml">"#));

            Ok(())
        });
    }

    #[test]
    fn dotfiles_with_extension_are_highlighted() {
        async_wrapper(|env| async move {
            env.fake_release()
                .await
                .name("fake")
                .version("0.1.0")
                .source_file(".rustfmt.toml", b"[rustfmt]")
                .create()
                .await?;

            let web = env.web_app().await;

            let response = web
                .get("/crate/fake/0.1.0/source/.rustfmt.toml")
                .await?
                .text()
                .await?;
            assert!(response.contains(r#"<span class="syntax-source syntax-toml">"#));

            Ok(())
        });
    }

    #[test]
    fn json_is_served_as_rendered_html() {
        async_wrapper(|env| async move {
            env.fake_release()
                .await
                .name("fake")
                .version("0.1.0")
                .source_file("Cargo.toml", b"")
                .source_file("config.json", b"{}")
                .create()
                .await?;

            let web = env.web_app().await;

            let response = web.get("/crate/fake/0.1.0/source/config.json").await?;
            assert!(
                response
                    .headers()
                    .get("content-type")
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .starts_with("text/html")
            );

            let text = response.text().await?;
            assert!(text.starts_with(r#"<!DOCTYPE html>"#));

            // file list doesn't show "../"
            assert_eq!(
                get_file_list_links(&text),
                vec!["./Cargo.toml", "./config.json"]
            );

            Ok(())
        });
    }

    #[test]
    fn root_file_list() {
        async_wrapper(|env| async move {
            env.fake_release()
                .await
                .name("fake")
                .version("0.1.0")
                .source_file("Cargo.toml", b"some_random_content")
                .source_file("folder1/some_filename.rs", b"some_random_content")
                .source_file("folder2/another_filename.rs", b"some_random_content")
                .source_file("root_filename.rs", b"some_random_content")
                .create()
                .await?;

            let web = env.web_app().await;
            let response = web.get("/crate/fake/0.1.0/source/").await?;
            assert!(response.status().is_success());
            response.assert_cache_control(
                CachePolicy::ForeverInCdnAndStaleInBrowser(
                    KrateName::from_str("fake").unwrap().into(),
                ),
                env.config(),
            );

            assert_eq!(
                get_file_list_links(&response.text().await?),
                vec![
                    "./folder1/",
                    "./folder2/",
                    "./Cargo.toml",
                    "./root_filename.rs"
                ]
            );
            Ok(())
        });
    }

    #[test]
    fn child_file_list() {
        async_wrapper(|env| async move {
            env.fake_release()
                .await
                .name("fake")
                .version("0.1.0")
                .source_file("folder1/some_filename.rs", b"some_random_content")
                .source_file("folder1/more_filenames.rs", b"some_random_content")
                .source_file("folder2/another_filename.rs", b"some_random_content")
                .source_file("root_filename.rs", b"some_random_content")
                .create()
                .await?;

            let web = env.web_app().await;
            let response = web
                .get("/crate/fake/0.1.0/source/folder1/some_filename.rs")
                .await?;
            assert!(response.status().is_success());
            response.assert_cache_control(
                CachePolicy::ForeverInCdnAndStaleInBrowser(
                    KrateName::from_str("fake").unwrap().into(),
                ),
                env.config(),
            );

            assert_eq!(
                get_file_list_links(&response.text().await?),
                vec!["../", "./more_filenames.rs", "./some_filename.rs"],
            );
            Ok(())
        });
    }

    #[test]
    fn only_latest_is_indexed() {
        async_wrapper(|env| async move {
            env.fake_release()
                .await
                .name("fake")
                .version("0.1.0")
                .source_file("README.md", b"hello")
                .source_file("some_file.pdf", b"some_random_content")
                .create()
                .await?;
            let web = env.web_app().await;

            for path in ["", "README.md", "some_file.pdf"] {
                let response = web.get(&format!("/crate/fake/0.1.0/source/{path}")).await?;
                assert!(response.status().is_success());
                assert_eq!(response.headers().get("x-robots-tag").unwrap(), "noindex");
                assert!(response.headers().get("link").is_none());

                let response = web
                    .get(&format!("/crate/fake/latest/source/{path}"))
                    .await?;
                assert!(response.status().is_success());
                assert!(response.headers().get("x-robots-tag").is_none());
                assert!(response.headers().get("link").is_none());
            }
            Ok(())
        })
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn large_file_test() -> Result<()> {
        let env = TestEnvironment::builder()
            .storage_config(
                docs_rs_storage::Config::test_config_with_kind(StorageKind::Memory)?.set(
                    |mut cfg| {
                        let size = ByteSize::b(1);
                        cfg.max_file_size = size;
                        cfg.max_file_size_html = size;
                        cfg
                    },
                ),
            )
            .build()
            .await?;

        env.fake_release()
            .await
            .name("fake")
            .version("0.1.0")
            .source_file("large_file.rs", b"some_random_content")
            .create()
            .await?;

        let web = env.web_app().await;
        let response = web.get("/crate/fake/0.1.0/source/large_file.rs").await?;
        assert_eq!(response.status(), StatusCode::OK);
        assert!(
            response
                .text()
                .await?
                .contains("This file is too large to display")
        );
        Ok(())
    }

    #[test]
    fn empty_file_test() {
        async_wrapper(|env| async move {
            env.fake_release()
                .await
                .name("fake")
                .version("0.1.0")
                .source_file("empty.rs", b"")
                .create()
                .await?;

            let web = env.web_app().await;
            let response = web.get("/crate/fake/0.1.0/source/empty.rs").await?;
            assert_eq!(response.status(), StatusCode::OK);
            let body = response.text().await?;
            assert!(body.contains("This file is empty."));
            assert!(!body.contains("source.js"));

            let dom = kuchikiki::parse_html().one(body);
            assert!(dom.select_first("#source-code-container").is_err());
            Ok(())
        });
    }
}
