use crate::support::{approx, css, eval, goto, rect, resize};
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
    resize(page, 1100, HEIGHT).await?;
    let nav_height = rect(page, NAV).await?.height;

    for &(width, text_display) in WIDTHS {
        resize(page, width, HEIGHT).await?;
        expect(page.locator(TITLE).first())
            .to_have_css("display", text_display)
            .await?;

        assert_eq!(
            eval::<i64>(page, "() => window.innerWidth", ()).await?,
            width
        );
        assert_eq!(css(page, NAV, "position").await?, "fixed");
        // The top navbar height didn't change.
        let height = rect(page, NAV).await?.height;
        assert!(
            approx(height, nav_height),
            "at {width}px: {height} != {nav_height}"
        );
        // There is no x-axis scrollbar: the scroll width is the same as the viewport width.
        let scroll_width: i64 = eval(page, "() => document.body.scrollWidth", ()).await?;
        assert_eq!(scroll_width, width, "horizontal scrollbar at {width}px");
    }
    Ok(())
}

/// Like [`check_topbar_sizes`], but only checks that the topbar doesn't end up narrower than
/// the rustdoc content.
async fn check_topbar_vs_content(page: &Arc<Page>, is_crate: bool) -> ferridriver_test::Result<()> {
    resize(page, 1100, HEIGHT).await?;
    for &(width, text_display) in WIDTHS {
        resize(page, width, HEIGHT).await?;
        expect(page.locator(TITLE).first())
            .to_have_css("display", text_display)
            .await?;
        if is_crate {
            let nav = rect(page, ".nav-container").await?.width;
            let rust = rect(page, "main .rust").await?.width;
            assert!(nav >= rust, "at {width}px: nav {nav} < content {rust}");
        }
    }
    Ok(())
}

#[ferritest]
async fn topbar_on_crate_page(page: &Page) -> ferridriver_test::Result<()> {
    goto(page, "/sysinfo").await?;
    check_topbar_sizes(page).await?;

    goto(page, "/sysinfo").await?;
    check_topbar_vs_content(page, true).await
}

#[ferritest]
async fn topbar_on_search_page(page: &Page) -> ferridriver_test::Result<()> {
    goto(page, "/releases/search?query=sysinfo").await?;
    check_topbar_vs_content(page, false).await
}

/// Checks a crate having both "unsoundness" and "security advisories" in its topbar. The smaller
/// we reduce everything, the more items get reduced, starting from the right-most first.
#[ferritest]
async fn topbar_items_shrink_from_the_right(page: &Page) -> ferridriver_test::Result<()> {
    goto(page, "/smallvec/0.6.4/smallvec/").await?;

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
        // `nth-last-child(1..=3)`
        let actual: Vec<f64> = eval(
            page,
            "() => [1, 2, 3].map(n => document.querySelector(`#nav-search-form .pure-menu-list.shrinkable > .pure-menu-item:nth-last-child(${n})`).getBoundingClientRect().width)",
            (),
        )
        .await?;
        assert!(
            actual.iter().zip(expected).all(|(a, e)| approx(*a, e)),
            "at {width}px: expected {expected:?}, got {actual:?}"
        );
    }
    Ok(())
}
