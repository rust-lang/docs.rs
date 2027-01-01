use crate::{
    extractors::RequestedHost,
    handlers::rustdoc::RustdocPage,
    metrics::WebMetrics,
    page::{
        TemplateData,
        opengraph::{OpenGraph, RustdocHead},
        templates::{Body, Head, Vendored},
    },
};
use anyhow::{Context as _, anyhow};
use askama::{Template, filters::Safe};
use async_stream::stream;
use axum::body::Bytes;
use bytes::BytesMut;
use docs_rs_types::ByteSize;
use futures_util::{Stream, StreamExt as _};
use lol_html::{element, end_tag, errors::RewritingError, text};
use std::{cell::RefCell, io, rc::Rc, sync::Arc};
use tokio::task::JoinHandle;
use tracing::{Span, error, instrument};
use tracing_futures::Instrument as _;

const CHANNEL_SIZE: usize = 64;
/// lol_html emits many tiny fragments; coalesce them so we don't send one frame per fragment.
const OUTPUT_BUFFER_SIZE: usize = 16 * 1024;

/// `lol_html` keeps entities encoded, so only quotes are missing to use the text in attributes.
fn escape_quotes(html: &str) -> Safe<String> {
    Safe(html.replace('"', "&quot;"))
}

#[derive(thiserror::Error, Debug)]
pub(crate) enum RustdocRewritingError {
    #[error("HTML rewriter error: {0}")]
    RewritingError(#[from] lol_html::errors::RewritingError),
    #[error("generic error while rewriting rustdoc HTML: {0}")]
    Other(#[from] anyhow::Error),
}

/// Rewrite a rustdoc page to have the docs.rs topbar
///
/// Given a rustdoc HTML page and a context to serialize it with,
/// render the `rustdoc/` templates with the `html`.
/// The output is an HTML page which has not yet been UTF-8 validated.
/// In practice, the output should always be valid UTF-8.
#[instrument(skip_all, fields(memory_limit = max_allowed_memory_usage.as_u64()))]
pub(crate) fn rewrite_rustdoc_html_stream<S>(
    requested_host: RequestedHost,
    template_data: Arc<TemplateData>,
    mut source_stream: S,
    max_allowed_memory_usage: ByteSize,
    data: Arc<RustdocPage>,
    otel_metrics: Arc<WebMetrics>,
) -> impl Stream<Item = Result<Bytes, RustdocRewritingError>> + Send + 'static
where
    S: Stream<Item = io::Result<Bytes>> + Unpin + Send + 'static,
{
    let stream_span = Span::current();

    stream!({
        let (input_sender, mut input_receiver) =
            tokio::sync::mpsc::channel::<Option<Bytes>>(CHANNEL_SIZE);
        let (result_sender, mut result_receiver) =
            tokio::sync::mpsc::channel::<Bytes>(CHANNEL_SIZE);

        let producer_span = tracing::info_span!("producer_task");

        let join_handle: JoinHandle<anyhow::Result<_>> = tokio::spawn(
            async move {
                // we're using the rendering threadpool to limit CPU usage on the server, and to
                // offload potentially CPU intensive stuff from the tokio runtime.
                // Also this lets us limit the threadpool size and through that the CPU usage.
                let render_span = tracing::info_span!("render_task");
                template_data
                    .render_in_threadpool(move || {
                        use lol_html::html_content::{ContentType, Element};
                        use lol_html::{HtmlRewriter, MemorySettings, Settings};

                        let values = [("requested_host", &requested_host as &dyn std::any::Any)];
                        let head_html = Head::new(&data).render_with_values(&values).unwrap();
                        let vendored_html = Vendored.render_with_values(&values).unwrap();
                        let body_html = Body.render_with_values(&values).unwrap();
                        let topbar_html = data.render_with_values(&values).unwrap();

                        // Before: <body> ... rustdoc content ... </body>
                        // After:
                        // ```html
                        // <div id="rustdoc_body_wrapper" class="{{ rustdoc_body_class }}" tabindex="-1">
                        //      ... rustdoc content ...
                        // </div>
                        // ```
                        let body_handler = |rustdoc_body_class: &mut Element| {
                            // Add the `rustdoc` classes to the html body
                            let mut tmp;
                            let klass =
                                if let Some(classes) = rustdoc_body_class.get_attribute("class") {
                                    tmp = classes;
                                    tmp.push_str(" container-rustdoc");
                                    &tmp
                                } else {
                                    "container-rustdoc"
                                };
                            rustdoc_body_class.set_attribute("class", klass)?;
                            rustdoc_body_class.set_attribute("id", "rustdoc_body_wrapper")?;
                            rustdoc_body_class.set_attribute("tabindex", "-1")?;
                            // Change the `body` to a `div`
                            rustdoc_body_class.set_tag_name("div")?;
                            // Prepend the askama content
                            rustdoc_body_class.prepend(&body_html, ContentType::Html);
                            // Wrap the transformed body and topbar into a <body> element
                            rustdoc_body_class
                                .before(r#"<body class="rustdoc-page">"#, ContentType::Html);
                            // Insert the topbar outside of the rustdoc div
                            rustdoc_body_class.before(&topbar_html, ContentType::Html);
                            // Finalize body with </body>
                            rustdoc_body_class.after("</body>", ContentType::Html);

                            Ok(())
                        };

                        let rustdoc_head = Rc::new(RefCell::new(RustdocHead::default()));

                        let settings = Settings::new()
                            .append_element_content_handler(
                                // Append `style.css` stylesheet after all head elements.
                                element!("head", |head: &mut Element| {
                                    head.append(&head_html, ContentType::Html);

                                    // only at the end of the `<head>` we know its content.
                                    let rustdoc_head = rustdoc_head.clone();
                                    let requested_host = requested_host.clone();
                                    let data = data.clone();
                                    head.on_end_tag(end_tag!(move |end| {
                                        let rustdoc_head = rustdoc_head.take();
                                        // crates can add their own tags with `--html-in-header`.
                                        if !rustdoc_head.has_opengraph {
                                            let opengraph = OpenGraph::for_rustdoc_page(
                                                &requested_host,
                                                &data.metadata,
                                                data.is_documentation_root(),
                                                rustdoc_head,
                                            );
                                            end.before(&opengraph.render()?, ContentType::Html);
                                        }
                                        Ok(())
                                    }))
                                }),
                            )
                            .append_element_content_handler(text!("head > title", |chunk| {
                                // Extract what rustdoc put into <head><title>.
                                // The text can arrive in multiple chunks since it's inside
                                // an element.
                                // `"` is valid in a `<title>`, but would end the `content="…"`
                                // attribute we put the text into, so we need to
                                // escape `"`.
                                rustdoc_head
                                    .borrow_mut()
                                    .title
                                    .get_or_insert_with(|| Safe(String::new()))
                                    .0
                                    .push_str(&escape_quotes(chunk.as_str()).0);
                                Ok(())
                            }))
                            .append_element_content_handler(element!(
                                "head > meta[name='description']",
                                |meta: &mut Element| {
                                    // Extract what rustdoc put into `<meta name="description">`.
                                    // The text arrives only fully, because it's an attribute.
                                    // the attribute can be in single quotes, then a `"` in it is
                                    // valid, but would end our double-quoted `content="…"`.
                                    rustdoc_head.borrow_mut().description =
                                        meta.get_attribute("content").as_deref().map(escape_quotes);
                                    Ok(())
                                }
                            ))
                            .append_element_content_handler(element!(
                                "head > meta[property^='og:']",
                                |_: &mut Element| {
                                    // Remember if we had any opengraph attributes in the HTML.
                                    // If yes, we don't add any.
                                    rustdoc_head.borrow_mut().has_opengraph = true;
                                    Ok(())
                                }
                            ))
                            .append_element_content_handler(element!("body", body_handler))
                            .append_element_content_handler(
                                // Append `vendored.css` before `rustdoc.css`, so that the duplicate copy of
                                // `normalize.css` will be overridden by the later version.
                                //
                                // Later rustdoc has `#mainThemeStyle` that could be used, but pre-2018 docs
                                // don't have this:
                                //
                                // https://github.com/rust-lang/rust/commit/003b2bc1c65251ec2fc80b78ed91c43fb35402ec
                                //
                                // Pre-2018 rustdoc also didn't have the resource suffix, but docs.rs was using a fork
                                // that had implemented it already then, so we can assume the css files are
                                // `<some path>/rustdoc-<some suffix>.css` and use the `-` to distinguish from the
                                // `rustdoc.static` path.
                                element!(
                                    "link[rel='stylesheet'][href*='rustdoc-']",
                                    move |rustdoc_css: &mut Element| {
                                        rustdoc_css.before(&vendored_html, ContentType::Html);
                                        Ok(())
                                    }
                                ),
                            )
                            .with_memory_settings(
                                MemorySettings::new().with_max_allowed_memory_usage(
                                    max_allowed_memory_usage.as_u64() as usize,
                                ),
                            );

                        // shared between the rewriter's output sink and the loop below,
                        // which flushes after each input chunk so we never hold output back
                        // while waiting for more input.
                        let output_buffer =
                            RefCell::new(BytesMut::with_capacity(OUTPUT_BUFFER_SIZE));
                        let flush = || {
                            let mut buffer = output_buffer.borrow_mut();
                            if !buffer.is_empty() {
                                // this can fail only when the receiver is dropped, in which case
                                // we exit this thread anyways.
                                let _ = result_sender.blocking_send(buffer.split().freeze());
                            }
                        };
                        let mut rewriter = HtmlRewriter::new(settings, |chunk: &[u8]| {
                            let full = {
                                let mut buffer = output_buffer.borrow_mut();
                                buffer.extend_from_slice(chunk);
                                buffer.len() >= OUTPUT_BUFFER_SIZE
                            };
                            if full {
                                flush();
                            }
                        });
                        while let Some(chunk) = input_receiver
                            .blocking_recv()
                            .ok_or_else(|| anyhow!("couldn't receive from input_receiver"))?
                        {
                            // receive data from the input receiver.
                            // `input_receiver` is a non-async one.
                            // Since we're in a normal background thread, we can use the blocking `.recv`
                            // here.
                            // We will get `None` when the reader is done reading,
                            // so that's our signal to exit this loop and call `rewriter.end()` below.
                            rewriter.write(&chunk)?;
                            flush();
                        }
                        // finalize everything. Will trigger the output sink (and through that,
                        // sending data to the `result_sender`).
                        rewriter.end()?;
                        flush();
                        Ok(())
                    })
                    .instrument(render_span)
                    .await?;
                Ok(())
            }
            .instrument(producer_span),
        );

        while let Some(chunk) = source_stream.next().await {
            let chunk = chunk.map_err(|err| {
                error!(?err, "error while reading from rustdoc HTML reader");
                RustdocRewritingError::Other(err.into())
            })?;

            if let Err(err) = input_sender.send(Some(chunk)).await {
                error!(
                    ?err,
                    "error when trying to send chunk to html rewriter thread"
                );
                yield Err(RustdocRewritingError::Other(err.into()));
                break;
            }

            while let Ok(bytes) = result_receiver.try_recv() {
                yield Ok(bytes);
            }
        }
        // This signals the renderer thread to finalize & exit.
        if let Err(err) = input_sender.send(None).await {
            error!(
                ?err,
                "error when trying to send end signal to html rewriter thread"
            );
            yield Err(RustdocRewritingError::Other(err.into()));
        }
        while let Some(bytes) = result_receiver.recv().await {
            yield Ok(bytes);
        }

        join_handle
            .await
            .context("task join failed")?
            .map_err(|e| {
                error!(?e, "error while rewriting rustdoc HTML");
                // our `render_in_threadpool` and so the async tokio task return an `anyhow::Result`.
                // In most cases this will be an error from the `HtmlRewriter`, which we'll get as a
                // `RewritingError` which we extract here again. The other cases remain an
                // `anyhow::Error`.
                match e.downcast::<RewritingError>() {
                    Ok(e) => {
                        if matches!(e, RewritingError::MemoryLimitExceeded(_)) {
                            otel_metrics.html_rewrite_ooms.add(1, &[]);
                        }
                        RustdocRewritingError::RewritingError(e)
                    }
                    Err(e) => RustdocRewritingError::Other(e),
                }
            })?;
    })
    .instrument(stream_span)
}

#[cfg(test)]
mod test {
    use crate::testing::{
        AxumResponseTestExt, AxumRouterTestExt, TestEnvironment, TestEnvironmentExt as _,
        async_wrapper, on_apex, on_subdomain,
    };
    use anyhow::Result;
    use crates_io_og_image::{IMAGE_HEIGHT, IMAGE_WIDTH};
    use docs_rs_types::testing::{KRATE, V1};
    use http::HeaderMap;
    use kuchikiki::traits::TendrilSink as _;
    use std::collections::BTreeMap;
    use test_case::test_case;

    #[test]
    fn rewriting_only_injects_css_once() {
        async_wrapper(|env| async move {
            env.fake_release().await
                .name("testing")
                .version(V1)
                // A somewhat representative rustdoc html file from 2016
                .rustdoc_file_with("2016/index.html", br#"
                    <html>
                        <head>
                            <meta charset="utf-8">
                            <link rel="stylesheet" type="text/css" href="../../../rustdoc-20160728-1.12.0-nightly-54c0dcfd6.css">
                            <link rel="stylesheet" type="text/css" href="../../../main-20160728-1.12.0-nightly-54c0dcfd6.css">
                        </head>
                    </html>
                "#)
                // A somewhat representative rustdoc html file from late 2022
                .rustdoc_file_with("2022/index.html", br#"
                    <html>
                        <head>
                            <meta charset="utf-8">
                            <link rel="preload" as="font" type="font/woff2" crossorigin="" href="/-/rustdoc.static/SourceSerif4-Regular-1f7d512b176f0f72.ttf.woff2">
                            <link rel="stylesheet" href="/-/rustdoc.static/normalize-76eba96aa4d2e634.css">
                            <link rel="stylesheet" href="/-/rustdoc.static/rustdoc-eabf764633b9d7be.css" id="mainThemeStyle">
                            <link rel="stylesheet" disabled="" href="/-/rustdoc.static/dark-e2f4109f2e82e3af.css">
                            <script src="/-/rustdoc.static/storage-d43fa987303ecbbb.js"></script>
                            <noscript><link rel="stylesheet" href="/-/rustdoc.static/noscript-13285aec31fa243e.css"></noscript>
                        </head>
                    </html>
                "#)
                .create().await?;

            let web = env.web_app().await;
            let output = web
                .get(&format!("/testing/{V1}/2016/"))
                .await?
                .text()
                .await?;
            let vendored_css = format!(
                r#"href="/-/static/v/{}/vendored.css""#,
                crate::STATIC_ASSET_HASH,
            );
            assert_eq!(output.matches(&vendored_css).count(), 1);

            let output = web
                .get(&format!("/testing/{V1}/2022/"))
                .await?
                .text()
                .await?;
            assert_eq!(output.matches(&vendored_css).count(), 1);

            Ok(())
        });
    }

    #[test]
    fn rewriting_large_page_keeps_all_content() {
        async_wrapper(|env| async move {
            // bigger than `OUTPUT_BUFFER_SIZE`, so we flush multiple times
            let body: String = (0..5_000).map(|i| format!("<p>line {i}</p>")).collect();
            env.fake_release()
                .await
                .name("testing")
                .version(V1)
                .rustdoc_file_with(
                    "big/index.html",
                    format!("<html><head></head><body>{body}<p>the end</p></body></html>")
                        .as_bytes(),
                )
                .create()
                .await?;

            let output = env
                .web_app()
                .await
                .get(&format!("/testing/{V1}/big/"))
                .await?
                .text()
                .await?;

            assert!(output.contains("<p>line 0</p>"));
            assert!(output.contains("<p>line 4999</p><p>the end</p>"));
            assert!(output.trim_end().ends_with("</html>"));
            Ok(())
        });
    }

    /// The decoded OpenGraph and twitter `<meta>` tags, by `property` or `name`.
    fn opengraph_tags(html: &str) -> BTreeMap<String, String> {
        let mut tags = BTreeMap::new();
        for element in kuchikiki::parse_html()
            .one(html)
            .select("head > meta[content]")
            .unwrap()
        {
            let attributes = element.attributes.borrow();
            let Some(name) = attributes
                .get("property")
                .or_else(|| attributes.get("name"))
                .filter(|name| name.starts_with("og:") || name.starts_with("twitter:"))
            else {
                continue;
            };
            let previous = tags.insert(
                name.to_owned(),
                attributes.get("content").unwrap().to_owned(),
            );
            assert!(previous.is_none(), "duplicate {name}");
        }
        tags
    }

    /// The tags of an item page with this `<head>`.
    async fn tags_for_head(head: &str) -> Result<BTreeMap<String, String>> {
        let env = TestEnvironment::new().await?;
        env.fake_release()
            .await
            .name(KRATE)
            .version(V1)
            .description("crate description")
            .rustdoc_file_with(
                "krate/struct.Item.html",
                format!("<html><head>{head}</head><body></body></html>").as_bytes(),
            )
            .create()
            .await?;
        let html = env
            .web_app()
            .await
            .assert_success(&format!("/krate/{V1}/krate/struct.Item.html"))
            .await?
            .text()
            .await?;

        assert!(html.contains(head), "we don't change what rustdoc wrote");
        Ok(opengraph_tags(&html))
    }

    fn expected_tags(title: &str, description: Option<&str>) -> BTreeMap<String, String> {
        [
            ("og:site_name", "docs.rs"),
            ("og:type", "website"),
            ("og:title", title),
            ("og:image", "https://docs.rs/-/og-image/krate"),
            ("og:image:width", &IMAGE_WIDTH.to_string()),
            ("og:image:height", &IMAGE_HEIGHT.to_string()),
            ("twitter:card", "summary_large_image"),
        ]
        .into_iter()
        .chain(description.map(|description| ("og:description", description)))
        .map(|(name, content)| (name.into(), content.into()))
        .collect()
    }

    #[test_case(
        r#"<meta name="description" content="An item."><title>Item in krate - Rust</title>"#,
        "Item in krate - krate 1.0.0", Some("An item.");
        "title and description"
    )]
    #[test_case("", "krate 1.0.0", None; "empty head")]
    #[test_case(
        &format!("<title>{} - Rust</title>", "long".repeat(50_000)),
        &format!("{} - krate 1.0.0", "long".repeat(50_000)), None;
        "title in multiple chunks"
    )]
    #[test_case(
        r#"<title>A "&gt;&lt;script&gt; - Rust</title><meta name="description" content='a "><script>'>"#,
        r#"A "><script> - krate 1.0.0"#, Some(r#"a "><script>"#);
        "quotes and entities"
    )]
    #[tokio::test(flavor = "multi_thread")]
    async fn opengraph_tags_from_rustdoc_head(
        head: &str,
        title: &str,
        description: Option<&str>,
    ) -> Result<()> {
        assert_eq!(
            tags_for_head(head).await?,
            expected_tags(title, description)
        );
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn opengraph_tags_from_the_crate_win() -> Result<()> {
        let tags =
            tags_for_head(r#"<title>Item</title><meta property="og:title" content="custom">"#)
                .await?;
        assert_eq!(tags, BTreeMap::from([("og:title".into(), "custom".into())]));
        Ok(())
    }

    #[test_case("/krate/1.0.0/krate/", on_apex, "krate 1.0.0"; "default target")]
    #[test_case("/krate/1.0.0/x86_64-pc-windows-msvc/krate/", on_apex, "krate 1.0.0"; "other target")]
    #[test_case("/latest/krate/", on_subdomain, "krate"; "crate subdomain")]
    #[tokio::test(flavor = "multi_thread")]
    async fn opengraph_tags_for_documentation_root(
        path: &str,
        host: fn(&mut HeaderMap),
        title: &str,
    ) -> Result<()> {
        let env = TestEnvironment::new().await?;
        env.fake_release()
            .await
            .name(KRATE)
            .version(V1)
            .description("crate description")
            .add_platform("x86_64-pc-windows-msvc")
            .rustdoc_file_with(
                "krate/index.html",
                b"<html><head><title>krate - Rust</title></head><body></body></html>",
            )
            .create()
            .await?;

        let html = env
            .web_app()
            .await
            .get_with_headers(path, host)
            .await?
            .error_for_status()?
            .text()
            .await?;
        assert_eq!(
            opengraph_tags(&html),
            expected_tags(title, Some("crate description"))
        );
        Ok(())
    }
}
