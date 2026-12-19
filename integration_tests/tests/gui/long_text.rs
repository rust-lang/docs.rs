use crate::support::{approx, eval, goto, rect, resize, set_text};
use ferridriver_test::prelude::*;

const DESCRIPTION: &str = "div.recent-releases-container .description";

/// A crate description with a very long sequence of characters doesn't result in a horizontal
/// scroll bar, and hovering a truncated description doesn't make the release list jump.
#[ferritest]
async fn long_crate_description(page: &Page) -> ferridriver_test::Result<()> {
    goto(page, "/releases/search?query=sysinfo").await?;

    set_text(
        page,
        DESCRIPTION,
        "SOME/VERYVERY/LONG/SEQUENCE/OF/TEXT/SEPARATED/BY/SLASHES\nAnotherveryveryveryveryveryveryveryveryveryveryveryveryveryveryveryveryveryveryveryveryveryveryveryveryveryveryveryveryveryveryveryveryveryveryveryveryveryverylongWord",
    )
    .await?;

    // Smaller than media-sm, which is when we don't truncate the text.
    let screen_width = 567;
    resize(page, screen_width, 800).await?;
    let scroll_width: i64 = eval(
        page,
        "(s) => document.querySelector(s).scrollWidth",
        DESCRIPTION,
    )
    .await?;
    // It should be smaller due to padding, but if it overflows it'll be wider than the screen anyway.
    assert!(
        scroll_width <= screen_width,
        "description is {scroll_width}px wide"
    );

    // Desktop release descriptions are truncated, but hovering them should not change the row
    // height and make the release list jump around.
    resize(page, 1200, 800).await?;
    let release = "div.recent-releases-container a.release";
    set_text(
        page,
        DESCRIPTION,
        "A very long crate description that should remain on one line when hovered instead of expanding and moving nearby release rows",
    )
    .await?;
    let before = rect(page, release).await?.height;
    page.locator(DESCRIPTION).first().hover().await?;
    let after = rect(page, release).await?.height;
    assert!(
        approx(before, after),
        "release height changed from {before} to {after}"
    );
    Ok(())
}

/// The crate name in the release list doesn't overflow when hovered.
#[ferritest]
async fn long_crate_name_in_release_list(page: &Page) -> ferridriver_test::Result<()> {
    goto(page, "/").await?;
    let name = "ul a.release .name";
    set_text(page, name, "blabla_under_something_longname_right-0.7.0").await?;

    resize(page, 1200, 600).await?;
    page.locator(name).first().hover().await?;
    expect(page.locator(&format!("{name}:hover")))
        .to_have_css("line-height", "22.4px")
        .await?;
    // 45 / 2 = 22.5, so it's on 2 lines
    let height = rect(page, &format!("{name}:hover")).await?.height;
    assert!(approx(height, 45.0), "expected 2 lines, got {height}px");

    // Narrower, it should now take 3 lines.
    resize(page, 800, 600).await?;
    page.locator(name).first().hover().await?;
    // 67 / 2 = 33.5, so it's more than 2 lines
    let height = rect(page, &format!("{name}:hover")).await?.height;
    assert!(approx(height, 67.0), "expected 3 lines, got {height}px");
    Ok(())
}
