use crate::goml::{go_to, store_css};
use ferridriver_test::prelude::*;
use std::sync::Arc;

const TABS_MENU: &str = ".description-container .pure-menu-horizontal ul.pure-menu-list";

/// Walks through the tab menu, checking the active tab and that the page layout is
/// (not) centered, as expected for this kind of page.
async fn check_tabs(
    page: &Arc<Page>,
    centered: bool,
    tabs: &[&str],
) -> ferridriver_test::Result<()> {
    // Big enough to have "margin: auto" to kick in.
    page.set_viewport_size(1300, 800).await?;

    // If this assert fails, it means we added new entries for this menu so this test needs to be
    // updated.
    expect(page.locator(&format!("{TABS_MENU} > li")))
        .to_have_count(tabs.len())
        .await?;

    for (idx, name) in tabs.iter().enumerate() {
        let nth = idx + 1;
        let active = page.locator(&format!(
            "{TABS_MENU} > li:nth-of-type({nth}) a.pure-menu-active"
        ));
        expect(&active).to_be_attached().await?;
        expect(page.locator(&format!("{TABS_MENU} > li a.pure-menu-active .title")))
            .to_have_text(*name)
            .await?;

        let (body, margin) = if centered {
            ("body.centered", "70px")
        } else {
            ("body:not(.centered)", "0px")
        };
        expect(page.locator(body)).to_be_attached().await?;
        for side in ["margin-top", "margin-bottom"] {
            assert_eq!(
                store_css(page, "div.container", side).await?,
                "0px",
                "{name}: {side}"
            );
        }
        for side in ["margin-left", "margin-right"] {
            assert_eq!(
                store_css(page, "div.container", side).await?,
                margin,
                "{name}: {side}"
            );
        }

        if let Some(next) = (idx + 1 < tabs.len()).then_some(idx + 2) {
            page.locator(&format!("{TABS_MENU} > li:nth-of-type({next})"))
                .click()
                .await?;
        }
    }
    Ok(())
}

/// The "crate pages" have all the same style (ie: not centered).
#[ferritest]
async fn crate_pages_are_not_centered(page: &Page) -> ferridriver_test::Result<()> {
    go_to(page, "/crate/sysinfo").await?;
    check_tabs(
        page,
        false,
        &[" Crate", " Source", " Builds", "Feature flags"],
    )
    .await
}

/// The "release pages" have all the same style (ie: centered).
#[ferritest]
async fn release_pages_are_centered(page: &Page) -> ferridriver_test::Result<()> {
    go_to(page, "/releases").await?;
    check_tabs(
        page,
        true,
        &[
            "Recent",
            "Stars",
            "Recent Failures",
            "Failures By Stars",
            "Activity",
            "Queue",
        ],
    )
    .await
}
