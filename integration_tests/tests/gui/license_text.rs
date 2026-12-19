use crate::goml::*;
use ferridriver_test::prelude::*;

const MENU: &str = ".crate-dropdown";
const SUB_MENU: &str = ".crate-dropdown .pure-menu-children";
const LICENSE: &str = ".crate-dropdown .pure-menu-children .license";

/// A long license text wraps inside the dropdown, without making it wider.
#[ferritest]
async fn long_license_text(page: &Page) -> ferridriver_test::Result<()> {
    page.goto("/sysinfo").await?;
    page.locator(MENU).click().await?;
    expect(page.locator(SUB_MENU).first())
        .to_have_css("display", "block")
        .await?;
    // The dropdown content is lazy-loaded when it opens.
    expect(page.locator(LICENSE)).to_be_attached().await?;

    let original = bounding_box(page, LICENSE).await?;
    let menu = bounding_box(page, SUB_MENU).await?;
    // Menu has a border of 1px, so both sides makes it 2px total.
    assert_approx_eq(menu.width - 2.0, original.width, "license width in menu");

    // Now we change the content of the license to make it overflow the menu's width.
    page.locator(LICENSE)
        .first()
        .eval::<()>("el => { el.innerHTML += 'OR LicenseRef-Slint-Royalty-free-2.0 OR LicenseRef-Slint-Software-3.0 OR blablablablabla'; }")
        .await?;
    // And now, the height should have increased while the width should remain the same.
    let new = bounding_box(page, LICENSE).await?;
    assert_approx_eq(new.width, original.width, "license width");
    assert!(
        new.height > original.height,
        "{} <= {}",
        new.height,
        original.height
    );
    Ok(())
}
