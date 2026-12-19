use crate::common::{DOCS_RS, download};
use anyhow::{Result, bail};
use docs_rs_storage::AsyncStorage;
use docs_rs_utils::spawn_blocking;
use futures_util::{StreamExt as _, TryStreamExt as _, stream};
use regex::Regex;
use std::{collections::HashSet, fmt, path::Path, sync::LazyLock};
use tokio::{
    fs,
    io::{self, AsyncBufReadExt as _},
    process::Command,
};
use tracing::debug;
use walkdir::WalkDir;

const KNOWN_STATIC_PATHS: &[&str] = &[
    "/-/rustdoc.static/FiraSans-Italic-81dc35de.woff2",
    "/-/rustdoc.static/FiraSans-Medium-e1aa3f0a.woff2",
    "/-/rustdoc.static/FiraSans-MediumItalic-ccf7e434.woff2",
    "/-/rustdoc.static/FiraSans-Regular-0fe48ade.woff2",
    "/-/rustdoc.static/SourceCodePro-Regular-8badfe75.ttf.woff2",
    "/-/rustdoc.static/SourceCodePro-Semibold-aa29a496.ttf.woff2",
    "/-/rustdoc.static/SourceSerif4-Regular-6b053e98.ttf.woff2",
];

/// static files to import.
pub(crate) struct StaticPaths {
    /// referenced in the HTML (or statically known), must exist on docs.rs.
    pub(crate) required: HashSet<String>,
    /// guessed, might not exist for every toolchain.
    pub(crate) optional: HashSet<String>,
}

pub(crate) async fn find_static_paths(
    root_dir: impl AsRef<Path> + fmt::Debug,
) -> Result<StaticPaths> {
    static RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(&format!(
            // newer rustdoc: `/-/rustdoc.static/...`,
            // older rustdoc: root files with the rustc version in the name, like
            // `/main-20220227-1.61.0-nightly-6a7055661.js`.
            r#""({}[^"]+|/[\w-]+-\d{{8}}-[\w.]+-[a-z]+-[0-9a-f]+\.\w+)""#,
            docs_rs_utils::RUSTDOC_STATIC_PATH.replace(".", "\\.")
        ))
        .unwrap()
    });

    debug!("finding HTML files...");
    let root_dir = root_dir.as_ref();
    let html_files = spawn_blocking({
        let root_dir = root_dir.to_path_buf();
        move || {
            let mut files = Vec::new();
            for entry in WalkDir::new(&root_dir).follow_links(false).into_iter() {
                let entry = entry?;
                let path = entry.path();
                if entry.file_type().is_file()
                    && path
                        .extension()
                        .and_then(|ext| ext.to_str())
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("html"))
                {
                    files.push(path.to_path_buf());
                }
            }
            Ok(files)
        }
    })
    .await?;

    debug!(
        count = html_files.len(),
        "finding static URLs in HTML files..."
    );
    const MAX_RUSTDOC_STATIC_FILE_COUNT: usize = 64;
    let mut urls = stream::iter(html_files)
        .map(|path| async move {
            let reader = io::BufReader::new(fs::File::open(&path).await?);
            let mut lines = reader.lines();

            let mut matches = HashSet::with_capacity(MAX_RUSTDOC_STATIC_FILE_COUNT);
            while let Some(line) = lines.next_line().await? {
                matches.extend(
                    RE.captures_iter(&line)
                        .filter_map(|cap| cap.get(1).map(|m| m.as_str().to_string())),
                );
            }

            Ok::<_, anyhow::Error>(matches)
        })
        .buffer_unordered(16)
        .try_fold(
            HashSet::with_capacity(MAX_RUSTDOC_STATIC_FILE_COUNT),
            |mut urls, matches| async move {
                urls.extend(matches);
                Ok(urls)
            },
        )
        .await?;

    // these files aren't referenced directly in the HTML code, but their imports
    // are generated through JS.
    // Since these are statically known and barely change, I can just add them here.
    urls.remove("/-/rustdoc.static/${f}");
    urls.extend(KNOWN_STATIC_PATHS.iter().map(ToString::to_string));

    // legacy rustdoc loads `search-<toolchain>.js` & `settings-<toolchain>.js` through JS too.
    // The toolchain suffix is the same as for the other root files.
    static LEGACY_SUFFIX: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^/main(-\d{8}-[\w.]+-[a-z]+-[0-9a-f]+)\.js$").unwrap());
    let optional = urls
        .iter()
        .filter_map(|url| LEGACY_SUFFIX.captures(url))
        .flat_map(|cap| ["search", "settings"].map(|name| format!("/{name}{}.js", &cap[1])))
        .collect();

    Ok(StaticPaths {
        required: urls,
        optional,
    })
}

pub(crate) async fn download_static_files(
    storage: &AsyncStorage,
    paths: impl IntoIterator<Item = &str>,
    required: bool,
) -> Result<()> {
    for path in paths {
        // legacy toolchain assets live in the bucket root, newer ones under the prefix.
        let key = match path.strip_prefix(docs_rs_utils::RUSTDOC_STATIC_PATH) {
            Some(name) => format!("{}{name}", docs_rs_utils::RUSTDOC_STATIC_STORAGE_PREFIX),
            None => path.trim_start_matches('/').to_string(),
        };

        if storage.exists(&key).await? {
            debug!("static file already exists in storage: {}", &key);
            continue;
        }

        let Some(content) = download(format!("{DOCS_RS}{path}")).await? else {
            if required {
                bail!("static file not found: {path}");
            }
            debug!("optional static file not found on docs.rs, skipping: {path}");
            continue;
        };
        storage.store_one(key, content).await?;
    }

    Ok(())
}

pub(crate) async fn find_successful_build_targets(
    rustdoc_dir: impl AsRef<Path> + fmt::Debug,
    default_target: &str,
    other_targets: impl IntoIterator<Item = &str>,
) -> Result<Vec<String>> {
    let rustdoc_dir = rustdoc_dir.as_ref();

    let mut potential_other_targets: HashSet<String> =
        other_targets.into_iter().map(ToString::to_string).collect();
    potential_other_targets.extend(fetch_target_list().await?);
    potential_other_targets.remove(default_target);

    let mut targets: Vec<String> = vec![default_target.into()];
    for t in potential_other_targets {
        if rustdoc_dir.join(&t).is_dir() {
            // non-default targets lead to a subdirectory in rustdoc
            targets.push(t);
        }
    }

    Ok(targets)
}

async fn fetch_target_list() -> Result<HashSet<String>> {
    let output = Command::new("rustc")
        .arg("--print")
        .arg("target-list")
        .output()
        .await?;

    if !output.status.success() {
        bail!(
            "`rustc --print target-list` failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    let stdout = String::from_utf8(output.stdout)?;

    Ok(stdout
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect())
}

/// find the static files referenced via relative `url(...)` in a rustdoc CSS file
/// (fonts, icons), as absolute docs.rs paths. These aren't mentioned in the HTML.
fn css_asset_paths(css_path: &str, css: &str) -> HashSet<String> {
    static URL_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"url\(\s*["']?([^"')\s]+)["']?\s*\)"#).unwrap());

    let dir = css_path.rsplit_once('/').map_or("", |(dir, _)| dir);

    // only relative URLs, they resolve next to the CSS file.
    URL_RE
        .captures_iter(css)
        .map(|cap| cap[1].to_string())
        .filter(|url| !url.starts_with(['/', '#']) && !url.contains(':'))
        .map(|url| format!("{dir}/{url}"))
        .collect()
}

/// download the files referenced via `url(...)` in the given rustdoc CSS files.
pub(crate) async fn download_css_assets(
    storage: &AsyncStorage,
    css_paths: impl IntoIterator<Item = &str>,
) -> Result<()> {
    for css_path in css_paths {
        let Some(css) = download(format!("{DOCS_RS}{css_path}")).await? else {
            continue;
        };
        let assets = css_asset_paths(css_path, &String::from_utf8_lossy(&css));

        download_static_files(storage, assets.iter().map(AsRef::as_ref), false).await?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use test_case::test_case;

    // fixtures are real files downloaded from docs.rs, named `{crate}-{version}.{html,css}`:
    // * `.html`: the crate root page `/{crate}/{version}/{crate}/index.html`
    // * `.css`: the rustdoc CSS file referenced by that page.
    fn fixture(name: &str, version: &str, ext: &str) -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(format!("{name}-{version}.{ext}"))
    }

    async fn static_paths(name: &str, version: &str) -> Result<StaticPaths> {
        let dir = tempfile::tempdir()?;
        fs::copy(
            fixture(name, version, "html"),
            dir.path().join("index.html"),
        )
        .await?;
        find_static_paths(dir.path()).await
    }

    fn sorted(set: &HashSet<String>) -> Vec<&str> {
        let mut v: Vec<_> = set.iter().map(String::as_str).collect();
        v.sort_unstable();
        v
    }

    #[tokio::test]
    async fn static_paths_sysinfo_0_23_5() -> Result<()> {
        let paths = static_paths("sysinfo", "0.23.5").await?;
        let required = sorted(&paths.required);

        for expected in [
            "/main-20220227-1.61.0-nightly-6a7055661.js",
            "/storage-20220227-1.61.0-nightly-6a7055661.js",
            "/rustdoc-20220227-1.61.0-nightly-6a7055661.css",
            "/normalize-20220227-1.61.0-nightly-6a7055661.css",
            "/brush-20220227-1.61.0-nightly-6a7055661.svg",
            "/wheel-20220227-1.61.0-nightly-6a7055661.svg",
        ] {
            assert!(
                required.contains(&expected),
                "{expected} missing: {required:?}"
            );
        }
        // relative assets are part of the rustdoc archive.
        assert!(required.iter().all(|p| p.starts_with('/')));
        assert!(!required.iter().any(|p| p.contains("sidebar-items")));

        assert_eq!(
            sorted(&paths.optional),
            [
                "/search-20220227-1.61.0-nightly-6a7055661.js",
                "/settings-20220227-1.61.0-nightly-6a7055661.js",
            ]
        );
        Ok(())
    }

    #[tokio::test]
    async fn static_paths_smallvec_0_6_4() -> Result<()> {
        let paths = static_paths("smallvec", "0.6.4").await?;
        let required = sorted(&paths.required);

        for expected in [
            "/main-20180602-1.28.0-dev-b9bf4f162.js",
            "/storage-20180602-1.28.0-dev-b9bf4f162.js",
            "/theme-20180602-1.28.0-dev-b9bf4f162.js",
            "/rustdoc-20180602-1.28.0-dev-b9bf4f162.css",
            "/dark-20180602-1.28.0-dev-b9bf4f162.css",
        ] {
            assert!(
                required.contains(&expected),
                "{expected} missing: {required:?}"
            );
        }
        // the suffix has `dev` instead of `nightly` here.
        assert_eq!(
            sorted(&paths.optional),
            [
                "/search-20180602-1.28.0-dev-b9bf4f162.js",
                "/settings-20180602-1.28.0-dev-b9bf4f162.js",
            ]
        );
        Ok(())
    }

    #[tokio::test]
    async fn static_paths_zbus_5_15_0() -> Result<()> {
        let paths = static_paths("zbus", "5.15.0").await?;
        let required = sorted(&paths.required);

        for expected in [
            "/-/rustdoc.static/main-aa4d37ac.js",
            "/-/rustdoc.static/storage-41dd4d93.js",
            "/-/rustdoc.static/rustdoc-17e0aaed.css",
            "/-/rustdoc.static/normalize-9960930a.css",
        ] {
            assert!(
                required.contains(&expected),
                "{expected} missing: {required:?}"
            );
        }
        for known in KNOWN_STATIC_PATHS {
            assert!(required.contains(known), "{known} missing");
        }
        // JS template placeholder & the bare prefix are no files.
        assert!(!required.contains(&"/-/rustdoc.static/${f}"));
        assert!(!required.contains(&"/-/rustdoc.static/"));
        // no legacy root files, so nothing to guess.
        assert!(required.iter().all(|p| p.starts_with("/-/rustdoc.static/")));
        assert!(paths.optional.is_empty());
        Ok(())
    }

    #[test_case("sysinfo", "0.23.5", "/rustdoc-20220227-1.61.0-nightly-6a7055661.css", &[
        "/FiraSans-Regular.woff2",
        "/SourceSerif4-Regular.ttf.woff2",
        "/down-arrow-20220227-1.61.0-nightly-6a7055661.svg",
        "/toggle-minus-20220227-1.61.0-nightly-6a7055661.svg",
    ]; "legacy root css")]
    #[test_case("zbus", "5.15.0", "/-/rustdoc.static/rustdoc-17e0aaed.css", &[
        "/-/rustdoc.static/FiraSans-Regular-0fe48ade.woff2",
    ]; "css below the static path")]
    fn css_assets(name: &str, version: &str, css_path: &str, expected: &[&str]) -> Result<()> {
        let css = std::fs::read_to_string(fixture(name, version, "css"))?;
        let assets = css_asset_paths(css_path, &css);
        let assets = sorted(&assets);

        for expected in expected {
            assert!(assets.contains(expected), "{expected} missing: {assets:?}");
        }
        // only relative URLs are followed, no data URLs or absolute links.
        assert!(
            assets
                .iter()
                .all(|p| !p.contains("data:") && !p.contains("//") && !p.contains('#'))
        );
        Ok(())
    }

    #[test]
    fn css_assets_smallvec_0_6_4() -> Result<()> {
        let css = std::fs::read_to_string(fixture("smallvec", "0.6.4", "css"))?;
        let assets = css_asset_paths("/rustdoc-20180602-1.28.0-dev-b9bf4f162.css", &css);
        assert_eq!(
            sorted(&assets),
            [
                "/FiraSans-Medium.woff",
                "/FiraSans-Regular.woff",
                "/Heuristica-Italic.woff",
                "/SourceCodePro-Regular.woff",
                "/SourceCodePro-Semibold.woff",
                "/SourceSerifPro-Bold.woff",
                "/SourceSerifPro-Regular.woff",
            ]
        );
        Ok(())
    }
}
