use crate::support::{approx, css, goto, rect, resize};
use ferridriver_test::prelude::*;
use std::sync::Arc;

async fn assert_sidebar_below_topbar(
    page: &Arc<Page>,
    topbar_height: f64,
) -> ferridriver_test::Result<()> {
    let sidebar = rect(page, ".rustdoc .sidebar").await?;
    assert!(
        approx(sidebar.y, topbar_height),
        "sidebar at y={}, topbar is {topbar_height}",
        sidebar.y
    );
    assert!(approx(sidebar.x, 0.0), "sidebar at x={}", sidebar.x);
    Ok(())
}

/// Checks the sidebar display. We use `gethostname` because it allows to trigger a bug where the
/// content of the page is too small, making the sidebar being positioned under docs.rs top navbar.
#[ferritest]
async fn rustdoc_sidebar_is_below_topbar(page: &Page) -> ferridriver_test::Result<()> {
    goto(page, "/gethostname").await?;
    resize(page, 1000, 2000).await?;

    // First we check that the rustdoc sidebar is not overlaying the docs.rs topbar.
    let nav = ".rustdoc-page .nav-container";
    let topbar_height = rect(page, nav).await?.height;
    assert_eq!(css(page, nav, "position").await?, "fixed");
    assert_sidebar_below_topbar(page, topbar_height).await?;

    // We check the same in "mobile mode".
    resize(page, 600, 2000).await?;
    expect(page.locator("rustdoc-topbar"))
        .not()
        .to_have_css("display", "none")
        .await?;
    let mobile_topbar = rect(page, "rustdoc-topbar").await?;
    assert!(
        approx(mobile_topbar.y, topbar_height) && approx(mobile_topbar.x, 0.0),
        "{mobile_topbar:?}"
    );
    // We check when the sidebar is shown now.
    page.locator("rustdoc-topbar .sidebar-menu-toggle")
        .click()
        .await?;
    expect(page.locator(".rustdoc .sidebar.shown"))
        .to_be_attached()
        .await?;
    // The mobile sidebar is supposed to be under the rustdoc mobile topbar + docs.rs topbar.
    let sidebar = rect(page, ".rustdoc .sidebar.shown").await?;
    assert!(
        approx(sidebar.y, topbar_height + mobile_topbar.height) && approx(sidebar.x, 0.0),
        "{sidebar:?}"
    );

    // We reset the window's size and go to the source code page.
    resize(page, 1000, 2000).await?;
    page.locator(".main-heading a.src").click().await?;

    // We wait for the page to load (by waiting for the sidebar to be filled)...
    expect(page.locator("#src-sidebar"))
        .to_be_attached()
        .await?;
    assert_eq!(css(page, nav, "position").await?, "fixed");
    // We check that the sidebar has the correct position.
    assert_sidebar_below_topbar(page, topbar_height).await?;
    // We expand the sidebar and check the position again.
    page.locator("#sidebar-button a").click().await?;
    expect(page.locator(".src-sidebar-expanded"))
        .to_be_attached()
        .await?;
    assert_sidebar_below_topbar(page, topbar_height).await?;

    // We check in "mobile mode".
    resize(page, 600, 2000).await?;
    assert_sidebar_below_topbar(page, topbar_height).await
}

/// The top navbar is "sticky", and not fixed, for non-rustdoc pages.
#[ferritest]
async fn topbar_is_sticky_outside_rustdoc(page: &Page) -> ferridriver_test::Result<()> {
    for path in ["/", "/releases/queue"] {
        goto(page, path).await?;
        assert_eq!(
            css(page, "body > .nav-container", "position").await?,
            "sticky",
            "{path}"
        );
    }
    Ok(())
}
