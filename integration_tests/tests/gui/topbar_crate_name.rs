use crate::goml::*;
use ferridriver_test::prelude::*;
use std::sync::Arc;

const LINK: &str = "#nav-search-form .pure-menu-link.crate-name";

/// Neither the crate name nor the menu arrow (`::after`) overflow the menu item.
async fn check_crate_name_elems(page: &Arc<Page>) -> ferridriver_test::Result<()> {
    let title_selector = format!("{LINK} .title");
    let (x, width) = (
        store_position(page, LINK).await?.x,
        store_size(page, LINK).await?.width,
    );
    let (title_x, title_width) = (
        store_position(page, &title_selector).await?.x,
        store_size(page, &title_selector).await?.width,
    );
    assert!(
        title_x + title_width < x + width,
        "title overflows the menu item"
    );
    // The arrow is a pseudo element, so it can't be measured directly. If it didn't fit,
    // the menu item's content would overflow it.
    let scroll_width = store_property(page, LINK, "scrollWidth").await?;
    let client_width = store_property(page, LINK, "clientWidth").await?;
    assert!(
        scroll_width <= client_width,
        "menu arrow overflows the menu item ({scroll_width} > {client_width})"
    );
    Ok(())
}

#[ferritest]
async fn long_crate_name_in_topbar(page: &Page) -> ferridriver_test::Result<()> {
    go_to(page, "/sysinfo").await?;
    set_window_size(page, 1000, 800).await?;

    check_crate_name_elems(page).await?;
    set_text(
        page,
        &format!("{LINK} .title"),
        "antesdfsdfdsfsdfsdcedent-stats-sdfksndflksdn",
    )
    .await?;
    check_crate_name_elems(page).await
}
