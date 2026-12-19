use crate::support::{approx, css, goto, rect, resize, set_local_storage};
use ferridriver_test::prelude::*;

/// The docs.rs source code viewer page looks as expected.
#[ferritest]
async fn source_viewer(page: &Page) -> ferridriver_test::Result<()> {
    goto(page, "/crate/sysinfo/latest/source/Cargo.toml").await?;
    // We enforce a theme to ensure that the color checks will succeed.
    set_local_storage(page, "rustdoc-theme", "dark").await?;
    set_local_storage(page, "rustdoc-use-system-theme", "false").await?;
    page.reload().await?;

    // Bugs appear when the window size is at the maximum given width, so we set it.
    resize(page, 800, 800).await?;

    // First we ensure that the "documentation link button" is taking only one line.
    let icon_height = rect(page, ".doc-link > span").await?.height;
    let button_height = rect(page, ".doc-link").await?.height;
    assert_eq!(css(page, ".doc-link", "padding-top").await?, "10px");
    assert_eq!(css(page, ".doc-link", "padding-bottom").await?, "10px");
    // There is 20px of padding, so we subtract it from the check below.
    assert!(
        button_height - 20.0 < icon_height * 2.0,
        "{button_height} vs {icon_height}"
    );

    // Hovering the side menu toggle updates the border color and keeps the mouse cursor.
    let toggle = page.locator(".toggle-source");
    expect(&toggle)
        .to_have_css("border-color", "rgb(78, 78, 78)")
        .await?;
    expect(&toggle).to_have_css("cursor", "pointer").await?;
    expect(page.locator(".toggle-source > button"))
        .to_have_css("cursor", "pointer")
        .await?;
    page.locator(".toggle-source > button").hover().await?;
    expect(&toggle)
        .to_have_css("border-color", "rgb(192, 192, 192)")
        .await?;
    expect(&toggle).to_have_css("cursor", "pointer").await?;

    let side_menu = rect(page, "#side-menu").await?.width;
    let source = rect(page, "#source-code-container").await?.width;

    // Now we hide the side menu.
    page.locator(".toggle-source > button").click().await?;
    expect(page.locator("#side-menu.collapsed"))
        .to_be_attached()
        .await?;

    let side_menu2 = rect(page, "#side-menu").await?.width;
    let source2 = rect(page, "#source-code-container").await?.width;

    // The elements width should have changed (smaller side menu and bigger source).
    assert!(side_menu > side_menu2, "{side_menu} <= {side_menu2}");
    assert!(source < source2, "{source} >= {source2}");
    // The total width should not have changed.
    assert!(approx(source2 + side_menu2, source + side_menu));
    Ok(())
}
