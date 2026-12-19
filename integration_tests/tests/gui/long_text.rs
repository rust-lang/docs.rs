use crate::goml::*;
use ferridriver_test::prelude::*;

const DESCRIPTION: &str = "div.recent-releases-container .description";

/// A crate description with a very long sequence of characters doesn't result in a horizontal
/// scroll bar, and hovering a truncated description doesn't make the release list jump.
#[ferritest]
async fn long_crate_description(page: &Page) -> ferridriver_test::Result<()> {
    page.goto("/releases/search?query=sysinfo").await?;

    set_text(
        page,
        DESCRIPTION,
        "SOME/VERYVERY/LONG/SEQUENCE/OF/TEXT/SEPARATED/BY/SLASHES\nAnotherveryveryveryveryveryveryveryveryveryveryveryveryveryveryveryveryveryveryveryveryveryveryveryveryveryveryveryveryveryveryveryveryveryveryveryveryveryverylongWord",
    )
    .await?;

    // Set width to size smaller than media-sm as that's when we don't truncate the text
    let screen_width = 567.0;
    page.set_viewport_size(screen_width as i64, 800).await?;
    let description_width: f64 = page
        .locator(DESCRIPTION)
        .first()
        .eval("el => el.scrollWidth")
        .await?;
    // Check that the description width isn't wider than the screen. It should be smaller due to
    // padding, but if it overflows it'll be wider than the screen anyway.
    assert!(
        description_width <= screen_width,
        "description is {description_width}px wide"
    );

    // Desktop release descriptions are truncated, but hovering them should not change the row
    // height and make the release list jump around.
    page.set_viewport_size(1200, 800).await?;
    let release = "div.recent-releases-container a.release";
    set_text(
        page,
        DESCRIPTION,
        "A very long crate description that should remain on one line when hovered instead of expanding and moving nearby release rows",
    )
    .await?;
    let release_height = bounding_box(page, release).await?.height;
    page.locator(DESCRIPTION).first().hover().await?;
    assert_size(page, release, None, Some(release_height)).await?;
    Ok(())
}

/// The crate name in the release list doesn't overflow when hovered.
#[ferritest]
async fn long_crate_name_in_release_list(page: &Page) -> ferridriver_test::Result<()> {
    page.goto("/").await?;
    let name = "ul a.release .name";
    set_text(page, name, "blabla_under_something_longname_right-0.7.0").await?;

    page.set_viewport_size(1200, 600).await?;
    page.locator(name).first().hover().await?;
    expect(page.locator(&format!("{name}:hover")).first())
        .to_have_css("line-height", "22.4px")
        .await?;
    // 45 / 2 = 22.5, so it's on 2 lines
    assert_size(page, &format!("{name}:hover"), None, Some(45.0)).await?;

    // We reduce the width so it should now take 3 lines.
    page.set_viewport_size(800, 600).await?;
    page.locator(name).first().hover().await?;
    // 67 / 2 = 33.5, so it's more than 2 lines
    assert_size(page, &format!("{name}:hover"), None, Some(67.0)).await?;
    Ok(())
}
