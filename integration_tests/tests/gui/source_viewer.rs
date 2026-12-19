use crate::goml::*;
use ferridriver_test::prelude::*;

/// The docs.rs source code viewer page looks as expected.
#[ferritest]
async fn source_viewer(page: &Page) -> ferridriver_test::Result<()> {
    go_to(page, "/crate/sysinfo/latest/source/Cargo.toml").await?;
    // We enforce a theme to ensure that the color checks will succeed.
    set_local_storage(page, "rustdoc-theme", "dark").await?;
    set_local_storage(page, "rustdoc-use-system-theme", "false").await?;
    page.reload().await?;

    // Bugs appears when window size is at maximum given width so we set it.
    set_window_size(page, 800, 800).await?;

    // First we ensure that the "documentation link button" is taking only one line.
    let icon_height = store_size(page, ".doc-link > span").await?.height;
    let button_height = store_size(page, ".doc-link").await?.height;
    assert_css(page, ".doc-link", "padding-top", "10px").await?;
    assert_css(page, ".doc-link", "padding-bottom", "10px").await?;
    // As confirmed just above, there is 20px of padding, so we subtract it from the check below.
    assert!(
        button_height - 20.0 < icon_height * 2.0,
        "{button_height} vs {icon_height}"
    );

    // We check that hovering the side menu toggle will update the border color and also change
    // the mouse cursor.
    assert_css(page, ".toggle-source", "border-color", "rgb(78, 78, 78)").await?;
    assert_css(page, ".toggle-source", "cursor", "pointer").await?;
    assert_css(page, ".toggle-source > button", "cursor", "pointer").await?;
    page.locator(".toggle-source > button").hover().await?;
    assert_css(
        page,
        ".toggle-source:hover",
        "border-color",
        "rgb(192, 192, 192)",
    )
    .await?;
    assert_css(page, ".toggle-source:hover", "cursor", "pointer").await?;

    let side_menu_width = store_size(page, "#side-menu").await?.width;
    let source_width = store_size(page, "#source-code-container").await?.width;

    // Now we hide the side menu.
    page.locator(".toggle-source > button").click().await?;
    expect(page.locator("#side-menu.collapsed"))
        .to_be_attached()
        .await?;

    let side_menu_width2 = store_size(page, "#side-menu").await?.width;
    let source_width2 = store_size(page, "#source-code-container").await?.width;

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
