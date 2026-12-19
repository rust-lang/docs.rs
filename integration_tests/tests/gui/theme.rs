use crate::support::{goto, local_storage, set_local_storage};
use ferridriver_test::prelude::*;
use std::sync::Arc;

/// Setting local-storage emulates how we detect rustdoc changing the theme. We only run this
/// detection on rustdoc pages, so the change must happen there before visiting other pages.
/// On rustdoc pages we only control the `.nav-container` and its descendants, on the crate page
/// we control the whole page.
#[ferritest]
async fn theme_follows_rustdoc_theme(page: &Page) -> ferridriver_test::Result<()> {
    for (theme, color) in [("light", "rgb(255, 255, 255)"), ("ayu", "rgb(15, 20, 25)")] {
        goto(page, "/sysinfo").await?;
        set_local_storage(page, "rustdoc-theme", theme).await?;
        expect(page.locator(".nav-container"))
            .to_have_css("background-color", color)
            .await?;

        goto(page, "/crate/sysinfo").await?;
        assert_eq!(
            local_storage(page, "rustdoc-theme").await?.as_deref(),
            Some(theme)
        );
        expect(page.locator("body"))
            .to_have_css("background-color", color)
            .await?;
    }
    Ok(())
}
