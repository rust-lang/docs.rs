use crate::support::{css, goto, set_local_storage};
use ferridriver_test::prelude::*;
use std::sync::Arc;

/// Links have the expected color, with the theme forced to light.
#[ferritest]
async fn links_color(page: &Page) -> ferridriver_test::Result<()> {
    goto(page, "/").await?;
    set_local_storage(page, "rustdoc-theme", "light").await?;
    page.reload().await?;

    // The "Recent releases" and the feed icon should have the default color.
    expect(page.locator("//a[@href='/releases']"))
        .to_have_css("color", "rgb(0, 0, 0)")
        .await?;
    expect(page.locator("//a[@href='/releases/feed']"))
        .to_have_css("color", "rgb(0, 0, 0)")
        .await?;
    // The release links should be different.
    for name in page.locator("li a.release .name").all().await? {
        expect(&name)
            .to_have_css("color", "rgb(77, 118, 174)")
            .await?;
    }

    goto(page, "/crate/sysinfo/0.23.5/builds").await?;
    for item in page.locator("li a.release > div").all().await? {
        expect(&item).to_have_css("color", "rgb(0, 0, 0)").await?;
    }
    // also guard against the selector matching nothing
    assert_eq!(
        css(page, "li a.release > div", "color").await?,
        "rgb(0, 0, 0)"
    );
    Ok(())
}
