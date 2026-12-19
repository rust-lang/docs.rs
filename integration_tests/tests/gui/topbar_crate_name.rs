use crate::support::{eval, goto, rect, resize, set_text};
use ferridriver_test::prelude::*;
use std::sync::Arc;

const LINK: &str = "#nav-search-form .pure-menu-link.crate-name";

/// Neither the crate name nor the menu arrow (`::after`) overflow the menu item.
async fn check_crate_name_elems(page: &Arc<Page>) -> ferridriver_test::Result<()> {
    let link = rect(page, LINK).await?;
    let title = rect(page, &format!("{LINK} .title")).await?;
    assert!(
        title.x + title.width < link.x + link.width,
        "title overflows the menu item: {title:?} vs {link:?}"
    );
    // The arrow is a pseudo element, so it can't be measured directly. If it didn't fit,
    // the menu item's content would overflow it.
    let (scroll, client): (f64, f64) = eval(
        page,
        "(s) => { const e = document.querySelector(s); return [e.scrollWidth, e.clientWidth]; }",
        LINK,
    )
    .await?;
    assert!(
        scroll <= client,
        "menu arrow overflows the menu item ({scroll} > {client})"
    );
    Ok(())
}

#[ferritest]
async fn long_crate_name_in_topbar(page: &Page) -> ferridriver_test::Result<()> {
    goto(page, "/sysinfo").await?;
    resize(page, 1000, 800).await?;

    check_crate_name_elems(page).await?;
    set_text(
        page,
        &format!("{LINK} .title"),
        "antesdfsdfdsfsdfsdcedent-stats-sdfksndflksdn",
    )
    .await?;
    check_crate_name_elems(page).await
}
