use crate::{extractors::RequestedHost, metadata::MetaData};
use askama::{
    Template,
    filters::{Html, Safe},
};
use docs_rs_uri::EscapedURI;

/// What we need from the `<head>` of a rustdoc page for our OpenGraph tags.
#[derive(Default)]
pub(crate) struct RustdocHead {
    /// title, from head/title
    pub(crate) title: Option<Safe<String>>,
    /// description, from meta/description
    pub(crate) description: Option<Safe<String>>,
    /// marker if the header already has `og:` tags.
    /// These could come from crate authors using `--html-in-header`.
    pub(crate) has_opengraph: bool,
}

/// OpenGraph tags for the `<head>` of a page, for link previews in chat & social clients.
#[derive(Template)]
#[template(path = "opengraph.html")]
pub(crate) struct OpenGraph {
    title: Safe<String>,
    description: Option<Safe<String>>,
    image: EscapedURI,
}

impl OpenGraph {
    pub(crate) fn for_rustdoc_page(
        host: &RequestedHost,
        metadata: &MetaData,
        is_documentation_root: bool,
        rustdoc_head: RustdocHead,
    ) -> Self {
        Self {
            title: page_title(metadata, is_documentation_root, rustdoc_head.title),
            description: page_description(
                metadata,
                is_documentation_root,
                rustdoc_head.description,
            ),
            image: host.build_public_apex_url(format!("/-/og-image/{}", metadata.name)),
        }
    }
}

/// * `Mutex in tokio::sync - tokio 1.55.1` for most pages
/// * `tokio 1.55.1` for the documentation root, or without a `rustdoc_title`
///
/// `/latest/` URLs get no version: clients keep old previews, so it would become outdated.
fn page_title(
    metadata: &MetaData,
    is_documentation_root: bool,
    rustdoc_title: Option<Safe<String>>,
) -> Safe<String> {
    let krate = if metadata.req_version.is_latest() {
        escape(metadata.name.as_ref())
    } else {
        escape(&format!("{} {}", metadata.name, metadata.version))
    };
    if is_documentation_root {
        // On other pages rustdoc's title names the item, so we add the crate & version:
        // `Mutex in tokio::sync - Rust` -> `Mutex in tokio::sync - tokio 1.55.1`
        //
        // Here it's only the library name, `tokio - Rust`. Adding the crate would repeat it as
        // `tokio - tokio 1.55.1`, so we leave out rustdoc's title and return `tokio 1.55.1`.
        return krate;
    }

    let title = rustdoc_title.as_ref().map_or("", |title| title.0.trim());
    match title.trim_end_matches(" - Rust") {
        "" => krate,
        title => Safe(format!("{title} - {krate}")),
    }
}

/// Everywhere but on the documentation root we just repeat rustdoc's `<meta name="description">`,
/// since Discord ignores it when a page has OpenGraph tags.
fn page_description(
    metadata: &MetaData,
    is_documentation_root: bool,
    rustdoc_description: Option<Safe<String>>,
) -> Option<Safe<String>> {
    let rustdoc_description = rustdoc_description.filter(|text| !text.0.trim().is_empty());
    if !is_documentation_root {
        return rustdoc_description;
    }

    // rustdoc uses the start of the crate docs, here that's often just the heading or the badges
    // of the README, like `github crates-io docs-rs` for `syn`.
    // So we prefer the description from `Cargo.toml`.
    metadata
        .description
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(escape)
        .or(rustdoc_description)
}

fn escape(text: &str) -> Safe<String> {
    let Ok(escaped) = askama::filters::escape(text, Html);
    Safe(escaped.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use docs_rs_types::{KrateName, ReqVersion, Version};
    use test_case::test_case;

    fn metadata() -> MetaData {
        let version = Version::new(1, 55, 1);
        MetaData {
            name: KrateName::from_static("tokio"),
            version: version.clone(),
            req_version: ReqVersion::Exact(version),
            description: None,
            target_name: Some("tokio".into()),
            rustdoc_status: Some(true),
            default_target: None,
            doc_targets: None,
            yanked: Some(false),
            rustdoc_css_file: None,
            latest_build_id: None,
        }
    }

    fn html(text: &str) -> Safe<String> {
        Safe(text.to_owned())
    }

    #[test_case(false, Some("Mutex in tokio::sync - Rust") => "Mutex in tokio::sync - tokio 1.55.1"; "item")]
    #[test_case(false, Some("\n  serde::Serialize - Rust ") => "serde::Serialize - tokio 1.55.1"; "old title format")]
    #[test_case(false, Some("mutex.rs - source") => "mutex.rs - source - tokio 1.55.1"; "source")]
    #[test_case(false, Some("Vec&lt;T&gt; - Rust") => "Vec&lt;T&gt; - tokio 1.55.1"; "keeps entities")]
    #[test_case(false, Some("") => "tokio 1.55.1"; "empty title")]
    #[test_case(false, None => "tokio 1.55.1"; "no title")]
    #[test_case(true, Some("tokio - Rust") => "tokio 1.55.1"; "root")]
    fn title(is_documentation_root: bool, rustdoc_title: Option<&str>) -> String {
        page_title(&metadata(), is_documentation_root, rustdoc_title.map(html)).0
    }

    #[test_case(false => "Mutex in tokio::sync - tokio"; "item")]
    #[test_case(true => "tokio"; "root")]
    fn no_version_in_title_for_latest(is_documentation_root: bool) -> String {
        let mut metadata = metadata();
        metadata.req_version = ReqVersion::Latest;
        let title = html("Mutex in tokio::sync - Rust");
        page_title(&metadata, is_documentation_root, Some(title)).0
    }

    #[test_case(false, Some("crate"), Some("rustdoc") => Some("rustdoc".into()); "item")]
    #[test_case(false, Some("crate"), Some("&lt;c&gt;") => Some("&lt;c&gt;".into()); "item keeps entities")]
    #[test_case(false, Some("crate"), Some(" ") => None; "item with empty description")]
    #[test_case(false, Some("crate"), None => None; "item without description")]
    #[test_case(true, Some("crate"), Some("rustdoc") => Some("crate".into()); "root")]
    #[test_case(true, Some("Vec<T>"), None => Some("Vec&#60;T&#62;".into()); "root escapes crate description")]
    #[test_case(true, Some(" "), Some("rustdoc") => Some("rustdoc".into()); "root with empty crate description")]
    #[test_case(true, None, Some("rustdoc") => Some("rustdoc".into()); "root without crate description")]
    #[test_case(true, None, Some(" ") => None; "root without any description")]
    fn description(
        is_documentation_root: bool,
        crate_description: Option<&str>,
        rustdoc_description: Option<&str>,
    ) -> Option<String> {
        let mut metadata = metadata();
        metadata.description = crate_description.map(Into::into);
        page_description(
            &metadata,
            is_documentation_root,
            rustdoc_description.map(html),
        )
        .map(|description| description.0)
    }
}
