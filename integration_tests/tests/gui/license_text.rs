use crate::support::{eval, goto, rect};
use ferridriver_test::prelude::*;

const MENU: &str = ".crate-dropdown";
const SUB_MENU: &str = ".crate-dropdown .pure-menu-children";
const LICENSE: &str = ".crate-dropdown .pure-menu-children .license";

/// A long license text wraps inside the dropdown, without making it wider.
#[ferritest]
async fn long_license_text(page: &Page) -> ferridriver_test::Result<()> {
    goto(page, "/sysinfo").await?;
    page.locator(MENU).click().await?;
    expect(page.locator(SUB_MENU))
        .to_have_css("display", "block")
        .await?;
    // The dropdown content is lazy-loaded when it opens.
    expect(page.locator(LICENSE)).to_be_attached().await?;

    let original = rect(page, LICENSE).await?;
    let menu = rect(page, SUB_MENU).await?;
    // Menu has a border of 1px, so both sides makes it 2px total.
    assert_eq!(menu.width - 2.0, original.width);

    // Change the content of the license to make it overflow the menu's width.
    eval::<()>(
        page,
        "(s) => { document.querySelector(s).innerHTML += 'OR LicenseRef-Slint-Royalty-free-2.0 OR LicenseRef-Slint-Software-3.0 OR blablablablabla'; }",
        LICENSE,
    )
    .await?;
    // The height should have increased while the width should remain the same.
    let new = rect(page, LICENSE).await?;
    assert_eq!(new.width, original.width);
    assert!(
        new.height > original.height,
        "{} <= {}",
        new.height,
        original.height
    );
    Ok(())
}
