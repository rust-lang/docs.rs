use crate::goml::*;
use ferridriver_test::prelude::*;
use std::sync::Arc;

async fn assert_sidebar_below_topbar(
    page: &Arc<Page>,
    topbar_height: f64,
) -> ferridriver_test::Result<()> {
    assert_position(page, ".rustdoc .sidebar", 0.0, topbar_height).await
}

/// Checks the sidebar display. We use `gethostname` because it allows to trigger a bug where the
/// content of the page is too small, making the sidebar being positioned under docs.rs top navbar.
#[ferritest]
async fn rustdoc_sidebar_is_below_topbar(page: &Page) -> ferridriver_test::Result<()> {
    page.goto("/gethostname").await?;
    page.set_viewport_size(1000, 2000).await?;

    // First we check that the rustdoc sidebar is not overlaying the docs.rs topbar.
    let nav = ".rustdoc-page .nav-container";
    let topbar_height = bounding_box(page, nav).await?.height;
    expect(page.locator(nav).first())
        .to_have_css("position", "fixed")
        .await?;
    assert_sidebar_below_topbar(page, topbar_height).await?;

    // We check the same in "mobile mode".
    page.set_viewport_size(600, 2000).await?;
    expect(page.locator("rustdoc-topbar"))
        .not()
        .to_have_css("display", "none")
        .await?;
    assert_position(page, "rustdoc-topbar", 0.0, topbar_height).await?;
    // We check when the sidebar is shown now.
    page.locator("rustdoc-topbar .sidebar-menu-toggle")
        .click()
        .await?;
    expect(page.locator(".rustdoc .sidebar.shown"))
        .to_be_attached()
        .await?;
    // The mobile sidebar is supposed to be under the rustdoc mobile topbar + docs.rs topbar.
    let rustdoc_topbar_height = bounding_box(page, "rustdoc-topbar").await?.height;
    assert_position(
        page,
        ".rustdoc .sidebar.shown",
        0.0,
        topbar_height + rustdoc_topbar_height,
    )
    .await?;

    // We reset the window's size and go to the source code page.
    page.set_viewport_size(1000, 2000).await?;
    page.locator(".main-heading a.src").click().await?;

    // We wait for the page to load (by waiting for the sidebar to be filled)...
    expect(page.locator("#src-sidebar"))
        .to_be_attached()
        .await?;
    expect(page.locator(nav).first())
        .to_have_css("position", "fixed")
        .await?;
    // We check that the sidebar has the correct position.
    assert_sidebar_below_topbar(page, topbar_height).await?;
    // We expand the sidebar and check the position again.
    page.locator("#sidebar-button a").click().await?;
    expect(page.locator(".src-sidebar-expanded"))
        .to_be_attached()
        .await?;
    assert_sidebar_below_topbar(page, topbar_height).await?;

    // We check in "mobile mode".
    page.set_viewport_size(600, 2000).await?;
    assert_sidebar_below_topbar(page, topbar_height).await
}

/// The top navbar is "sticky", and not fixed, for non-rustdoc pages.
#[ferritest]
async fn topbar_is_sticky_outside_rustdoc(page: &Page) -> ferridriver_test::Result<()> {
    for path in ["/", "/releases/queue"] {
        page.goto(path).await?;
        expect(page.locator("body > .nav-container").first())
            .to_have_css("position", "sticky")
            .await?;
    }
    Ok(())
}
