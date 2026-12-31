pub(crate) mod highlight;
pub(crate) mod html_rewrite;
pub(crate) mod licenses;
pub(crate) mod markdown;

use crate::{
    icons::{
        IconFile, IconFileLines, IconFolderOpen, IconGitAlt, IconLock, IconMarkdown, IconRust,
    },
    page::templates::{RenderBrands, RenderRegular, RenderSolid},
};
use askama::filters::Safe;
use docs_rs_mimes as mimes;
use docs_rs_storage::FolderEntry;
use jiff::{
    Timestamp, ToSpan as _,
    civil::{Date, date},
    fmt::friendly::{Designator, FractionalUnit, Spacing, SpanPrinter},
};

pub fn folder_entry_icon(entry: &FolderEntry) -> Safe<String> {
    if entry.is_dir() {
        return IconFolderOpen.render_regular(false, false, "");
    }

    let mime = entry.mime().expect("files always have mime");
    let name = entry.name();

    if *mime == *mimes::TEXT_RUST {
        IconRust.render_brands(false, false, "")
    } else if *mime == mime::TEXT_PLAIN && name == "Cargo.lock" {
        IconLock.render_solid(false, false, "")
    } else if *mime == *mimes::TEXT_MARKDOWN {
        IconMarkdown.render_brands(false, false, "")
    } else if *mime == mime::TEXT_PLAIN && name == ".gitignore" {
        IconGitAlt.render_brands(false, false, "")
    } else if *mime == mime::TEXT_PLAIN || mime.type_() == "text" {
        IconFileLines.render_regular(false, false, "")
    } else {
        IconFile.render_regular(false, false, "")
    }
}

/// Picks the correct "rustdoc.css" static file depending on which rustdoc version was used to
/// generate this version of this crate, based on the rustc nightly date of the build.
pub(crate) fn get_correct_docsrs_style_file(build_date: Date) -> &'static str {
    const RUSTC_PR_144476_MERGED: Date = date(2025, 8, 20);
    const RUSTC_PR_91356_MERGED: Date = date(2021, 12, 5);

    if RUSTC_PR_144476_MERGED < build_date {
        "rustdoc-2025-08-20.css"
    } else if RUSTC_PR_91356_MERGED < build_date {
        // If this is the new rustdoc layout, we need the newer docs.rs CSS file.
        "rustdoc-2021-12-05.css"
    } else {
        // By default, we return the old docs.rs CSS file.
        "rustdoc.css"
    }
}

/// Converts Timespec to nice readable relative time string
pub(crate) fn duration_to_str(init: Timestamp) -> String {
    let age = Timestamp::now().duration_since(init);
    let days = age.as_hours() / 24;
    let printer = SpanPrinter::new()
        .designator(Designator::Verbose)
        .spacing(Spacing::BetweenUnitsAndDesignators);

    if days > 5 {
        return init.strftime("%b %d, %Y").to_string();
    }
    if days > 0 {
        return printer.span_to_string(&(-days).days());
    }

    let unit = match age.as_secs() {
        3600.. => FractionalUnit::Hour,
        60.. => FractionalUnit::Minute,
        1.. => FractionalUnit::Second,
        _ => return "just now".into(),
    };

    // a fraction with precision 0 cuts the output off after `unit`
    printer
        .fractional(Some(unit))
        .precision(Some(0))
        .duration_to_string(&-age)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{AxumRouterTestExt as _, TestEnvironmentExt as _, async_wrapper};
    use jiff::SignedDuration;
    use test_case::test_case;

    #[test_case(0 => "just now")]
    #[test_case(1 => "1 second ago")]
    #[test_case(59 => "59 seconds ago")]
    #[test_case(60 => "1 minute ago")]
    #[test_case(3 * 60 + 20 => "3 minutes ago")]
    #[test_case(60 * 60 + 12 * 60 => "1 hour ago")]
    #[test_case(3 * 60 * 60 + 12 * 60 => "3 hours ago")]
    #[test_case(24 * 60 * 60 => "1 day ago")]
    #[test_case(5 * 24 * 60 * 60 + 60 * 60 => "5 days ago")]
    fn test_duration_to_str(secs_ago: i64) -> String {
        duration_to_str(Timestamp::now() - SignedDuration::from_secs(secs_ago))
    }

    #[test]
    fn test_duration_to_str_shows_date_after_five_days() {
        let init: Timestamp = "2020-01-02T03:04:05Z".parse().unwrap();
        assert_eq!(duration_to_str(init), "Jan 02, 2020");
    }

    #[test_case(2016, 5, 23, "rustdoc.css")]
    #[test_case(2021, 12, 5, "rustdoc.css")]
    #[test_case(2021, 12, 6, "rustdoc-2021-12-05.css")]
    #[test_case(2025, 8, 20, "rustdoc-2021-12-05.css")]
    #[test_case(2025, 8, 21, "rustdoc-2025-08-20.css")]
    #[test_case(2999, 12, 29, "rustdoc-2025-08-20.css"; "synthetic CI toolchain")]
    fn test_get_correct_docsrs_style_file(y: i16, m: i8, d: i8, expected: &'static str) {
        let css_file = get_correct_docsrs_style_file(date(y, m, d));
        assert_eq!(css_file, expected);

        // the file is actually served, at the URL `rustdoc/head.html` links to.
        async_wrapper(|env| async move {
            env.web_app()
                .await
                .assert_success(&format!(
                    "/-/static/v/{}/{css_file}",
                    crate::STATIC_ASSET_HASH
                ))
                .await?;
            Ok(())
        });
    }
}
