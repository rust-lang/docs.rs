use crate::goml::*;
use ferridriver_test::prelude::*;
use std::sync::Arc;

const LINK: &str = "#nav-search-form .pure-menu-link.crate-name";

/// Neither the crate name nor the menu arrow (`::after`) overflow the menu item.
async fn check_crate_name_elems(page: &Arc<Page>) -> ferridriver_test::Result<()> {
    let title_selector = format!("{LINK} .title");
    let (x, width) = (
        bounding_box(page, LINK).await?.x,
        bounding_box(page, LINK).await?.width,
    );
    let (title_x, title_width) = (
        bounding_box(page, &title_selector).await?.x,
        bounding_box(page, &title_selector).await?.width,
    );
    assert!(
        title_x + title_width < x + width,
        "title overflows the menu item"
    );
    // The arrow is a pseudo element, so it can't be measured directly. If it didn't fit,
    // the menu item's content would overflow it.
    let (scroll_width, client_width): (f64, f64) = page
        .locator(LINK)
        .first()
        .eval("el => [el.scrollWidth, el.clientWidth]")
        .await?;
    assert!(
        scroll_width <= client_width,
        "menu arrow overflows the menu item ({scroll_width} > {client_width})"
    );
    Ok(())
}

#[ferritest]
async fn long_crate_name_in_topbar(page: &Page) -> ferridriver_test::Result<()> {
    page.goto("/sysinfo").await?;
    page.set_viewport_size(1000, 800).await?;

    check_crate_name_elems(page).await?;
    set_text(
        page,
        &format!("{LINK} .title"),
        "antesdfsdfdsfsdfsdcedent-stats-sdfksndflksdn",
    )
    .await?;
    check_crate_name_elems(page).await
}
