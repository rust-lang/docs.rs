use crate::goml::*;
use ferridriver_test::prelude::*;
use std::sync::Arc;

const NAV: &str = "body > .nav-container";
const TITLE: &str = ".nav-container > .container a > .title";
const HEIGHT: i64 = 1000;

/// (width, display of the crate name text in the topbar)
const WIDTHS: &[(i64, &str)] = &[
    (1000, "inline"),
    (900, "inline"),
    (872, "inline"),
    // From this point, text should not be displayed anymore.
    (871, "none"),
    (768, "none"),
    (767, "none"),
    (568, "none"),
    (567, "none"),
    // Even at very small width, we maintain the height of the topbar, but such cases will very
    // likely never happen "in real life".
    (310, "none"),
];

/// The topbar is correctly displayed, whatever the screen width, and the page has no horizontal
/// scrollbar because of it.
async fn check_topbar_sizes(page: &Arc<Page>) -> ferridriver_test::Result<()> {
    page.set_viewport_size(1100, HEIGHT).await?;
    let top_navbar_height = bounding_box(page, NAV).await?.height;

    for &(width, text_display) in WIDTHS {
        page.set_viewport_size(width, HEIGHT).await?;
        expect(page.locator(TITLE).first())
            .to_have_css("display", text_display)
            .await?;

        // We check that there is no horizontal scrollbar (which would be because of docs.rs
        // topbar).
        assert_eq!(page.eval::<i64>("() => window.innerWidth").await?, width);
        expect(page.locator(NAV).first())
            .to_have_css("position", "fixed")
            .await?;
        // And we check that the top navbar height didn't change.
        assert_size(page, NAV, None, Some(top_navbar_height)).await?;
        // If the scroll width is the same as the viewport width, then all good!
        expect(page.locator("body"))
            .to_have_js_property("scrollWidth", serde_json::json!(width))
            .await?;
    }
    Ok(())
}

/// Like [`check_topbar_sizes`], but only checks that the topbar doesn't end up narrower than
/// the rustdoc content.
async fn check_topbar_vs_content(page: &Arc<Page>, is_crate: bool) -> ferridriver_test::Result<()> {
    page.set_viewport_size(1100, HEIGHT).await?;
    for &(width, text_display) in WIDTHS {
        page.set_viewport_size(width, HEIGHT).await?;
        expect(page.locator(TITLE).first())
            .to_have_css("display", text_display)
            .await?;
        if is_crate {
            expect(page.locator("main .rust")).to_be_attached().await?;
            let nav_width = bounding_box(page, ".nav-container").await?.width;
            let rust_width = bounding_box(page, "main .rust").await?.width;
            assert!(
                nav_width >= rust_width,
                "at {width}px: nav {nav_width} < content {rust_width}"
            );
        }
    }
    Ok(())
}

#[ferritest]
async fn topbar_on_crate_page(page: &Page) -> ferridriver_test::Result<()> {
    page.goto("/sysinfo").await?;
    check_topbar_sizes(page).await?;

    page.goto("/sysinfo").await?;
    check_topbar_vs_content(page, true).await
}

#[ferritest]
async fn topbar_on_search_page(page: &Page) -> ferridriver_test::Result<()> {
    page.goto("/releases/search?query=sysinfo").await?;
    check_topbar_vs_content(page, false).await
}

/// Checks a crate having both "unsoundness" and "security advisories" in its topbar. The smaller
/// we reduce everything, the more items get reduced, starting from the right-most first.
#[ferritest]
async fn topbar_items_shrink_from_the_right(page: &Page) -> ferridriver_test::Result<()> {
    page.goto("/smallvec/0.6.4/smallvec/").await?;

    let min_width = 53.0;
    let (max1, max2, max3) = (172.0, 105.0, 128.0);

    // (window width, widths of the three right-most items)
    let cases = [
        (1400, [max1, max2, max3]),
        (1345, [max1 - 45.0, max2, max3]),
        (1226, [min_width, max2 - 44.0, max3 - 1.0]),
        (1124, [min_width, min_width, max3 - 48.0]),
    ];
    for (width, expected) in cases {
        page.set_viewport_size(width, 600).await?;
        for (nth, expected_width) in (1..=3).zip(expected) {
            let item = format!(
                "#nav-search-form .pure-menu-list.shrinkable > .pure-menu-item:nth-last-child({nth})"
            );
            assert_size(page, &item, Some(expected_width), None).await?;
        }
    }
    Ok(())
}
