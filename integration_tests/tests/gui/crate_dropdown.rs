use crate::goml::*;
use ferridriver_test::prelude::*;

const ACTIVE_DROPDOWN: &str = "#nav-search-form .crate-dropdown.pure-menu-active";
const ITEMS: &str = ".package-details-menu > ul > .pure-menu-item";

/// The same padding is applied to the items of the "crate" dropdown menu from the topbar.
#[ferritest]
async fn dropdown_items_padding(page: &Page) -> ferridriver_test::Result<()> {
    page.goto("/sysinfo").await?;

    // The dropdown should not be "open" for now, and its content isn't loaded yet.
    expect(page.locator(ACTIVE_DROPDOWN))
        .to_have_count(0)
        .await?;
    expect(page.locator(".package-details-menu #topbar-owners"))
        .to_have_count(0)
        .await?;

    page.locator("#nav-search-form .crate-dropdown")
        .click()
        .await?;
    expect(page.locator(ACTIVE_DROPDOWN))
        .to_be_attached()
        .await?;
    // The crate button links to the crate page, but clicking it only opens the dropdown.
    assert!(
        !page.url().contains("/crate/"),
        "navigated to {}",
        page.url()
    );
    // The dropdown content is lazy-loaded when it opens.
    expect(page.locator(".package-details-menu #topbar-owners"))
        .to_be_attached()
        .await?;
    expect(page.locator(ITEMS)).to_have_count(4).await?;

    for width in [900, 730, 690, 510] {
        page.set_viewport_size(width, 800).await?;
        // They should all have the same padding.
        let children = format!("{ITEMS} > *");
        let padding: String = page
            .locator(&children)
            .first()
            .eval("el => getComputedStyle(el).padding")
            .await?;
        assert_css_all(page, &children, "padding", &padding).await?;
    }
    Ok(())
}
