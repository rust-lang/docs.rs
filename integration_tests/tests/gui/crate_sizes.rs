use crate::support::goto;
use ferridriver_test::prelude::*;

const SIZE: &str = "div.package-page-container div.package-menu .documented-info .size";

/// The size popup is shown on hover or click, and hidden again on blur.
#[ferritest]
async fn size_popup(page: &Page) -> ferridriver_test::Result<()> {
    goto(page, "/crate/sysinfo/latest").await?;
    let size = page.locator(SIZE).first();
    let info = page.locator(&format!("{SIZE} .info")).first();

    // By default, they're hidden.
    expect(&info).to_have_css("display", "none").await?;
    // Hovering the parent element makes them appear.
    size.hover().await?;
    expect(&info).to_have_css("display", "block").await?;
    // And when we move the mouse cursor away, it's hidden again.
    page.locator("#clipboard").first().hover().await?;
    expect(&info).to_have_css("display", "none").await?;

    // When clicked, the popup should remain visible.
    size.click().await?;
    expect(&info).to_have_css("display", "block").await?;
    page.locator("#clipboard").first().hover().await?;
    expect(&info).to_have_css("display", "block").await?;
    // Clicking somewhere else will change focus, making the popup disappear.
    page.locator("#main").click().await?;
    expect(&info).to_have_css("display", "none").await?;
    Ok(())
}
