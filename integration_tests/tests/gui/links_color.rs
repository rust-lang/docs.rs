use crate::goml::*;
use ferridriver_test::prelude::*;

/// Links have the expected color, with the theme forced to light.
#[ferritest]
async fn links_color(page: &Page) -> ferridriver_test::Result<()> {
    page.goto("/").await?;
    set_local_storage(page, "rustdoc-theme", "light").await?;
    page.reload().await?;

    // The "Recent releases" and the feed icon should have the default color.
    expect(page.locator("//a[@href='/releases']").first())
        .to_have_css("color", "rgb(0, 0, 0)")
        .await?;
    expect(page.locator("//a[@href='/releases/feed']").first())
        .to_have_css("color", "rgb(0, 0, 0)")
        .await?;
    // The release links should be different.
    assert_css_all(page, "li a.release .name", "color", "rgb(77, 118, 174)").await?;

    page.goto("/crate/sysinfo/0.23.5/builds").await?;
    // The builds link color should have the default color.
    assert_css_all(page, "li a.release > div", "color", "rgb(0, 0, 0)").await?;
    Ok(())
}
