use crate::goml::*;
use ferridriver_test::prelude::*;

/// Setting local-storage emulates how we detect rustdoc changing the theme. We only run this
/// detection on rustdoc pages, so the change must happen there before visiting other pages.
/// On rustdoc pages we only control the `.nav-container` and its descendants, on the crate page
/// we control the whole page.
#[ferritest]
async fn theme_follows_rustdoc_theme(page: &Page) -> ferridriver_test::Result<()> {
    for (theme, color) in [("light", "rgb(255, 255, 255)"), ("ayu", "rgb(15, 20, 25)")] {
        page.goto("/sysinfo").await?;
        set_local_storage(page, "rustdoc-theme", theme).await?;
        expect(page.locator(".nav-container").first())
            .to_have_css("background-color", color)
            .await?;

        page.goto("/crate/sysinfo").await?;
        assert_local_storage(page, "rustdoc-theme", theme).await?;
        expect(page.locator("body").first())
            .to_have_css("background-color", color)
            .await?;
    }
    Ok(())
}
