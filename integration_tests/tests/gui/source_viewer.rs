use crate::goml::*;
use ferridriver_test::prelude::*;

/// The docs.rs source code viewer page looks as expected.
#[ferritest]
async fn source_viewer(page: &Page) -> ferridriver_test::Result<()> {
    page.goto("/crate/sysinfo/latest/source/Cargo.toml").await?;
    // We enforce a theme to ensure that the color checks will succeed.
    set_local_storage(page, "rustdoc-theme", "dark").await?;
    set_local_storage(page, "rustdoc-use-system-theme", "false").await?;
    page.reload().await?;

    // Bugs appears when window size is at maximum given width so we set it.
    page.set_viewport_size(800, 800).await?;

    // First we ensure that the "documentation link button" is taking only one line.
    let icon_height = bounding_box(page, ".doc-link > span").await?.height;
    let button_height = bounding_box(page, ".doc-link").await?.height;
    expect(page.locator(".doc-link").first())
        .to_have_css("padding-top", "10px")
        .await?;
    expect(page.locator(".doc-link").first())
        .to_have_css("padding-bottom", "10px")
        .await?;
    // As confirmed just above, there is 20px of padding, so we subtract it from the check below.
    assert!(
        button_height - 20.0 < icon_height * 2.0,
        "{button_height} vs {icon_height}"
    );

    // We check that hovering the side menu toggle will update the border color and also change
    // the mouse cursor.
    expect(page.locator(".toggle-source").first())
        .to_have_css("border-color", "rgb(78, 78, 78)")
        .await?;
    expect(page.locator(".toggle-source").first())
        .to_have_css("cursor", "pointer")
        .await?;
    expect(page.locator(".toggle-source > button").first())
        .to_have_css("cursor", "pointer")
        .await?;
    page.locator(".toggle-source > button").hover().await?;
    expect(page.locator(".toggle-source:hover").first())
        .to_have_css("border-color", "rgb(192, 192, 192)")
        .await?;
    expect(page.locator(".toggle-source:hover").first())
        .to_have_css("cursor", "pointer")
        .await?;

    let side_menu_width = bounding_box(page, "#side-menu").await?.width;
    let source_width = bounding_box(page, "#source-code-container").await?.width;

    // Now we hide the side menu.
    page.locator(".toggle-source > button").click().await?;
    expect(page.locator("#side-menu.collapsed"))
        .to_be_attached()
        .await?;

    let side_menu_width2 = bounding_box(page, "#side-menu").await?.width;
    let source_width2 = bounding_box(page, "#source-code-container").await?.width;

    // The elements width should have changed (smaller side menu and bigger source).
    assert!(side_menu_width > side_menu_width2);
    assert!(source_width < source_width2);
    // The total width should not have changed.
    assert_approx_eq(
        source_width2 + side_menu_width2,
        source_width + side_menu_width,
        "total width",
    );
    Ok(())
}
