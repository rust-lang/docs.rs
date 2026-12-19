use crate::support::{eval, goto};
use ferridriver_test::prelude::*;
use std::sync::Arc;

/// The copy button shows a `✓` when clicked, then goes back to the icon.
async fn check_clipboard(
    page: &Arc<Page>,
    selector: &str,
    expect_content: bool,
) -> ferridriver_test::Result<()> {
    let button = page.locator(selector);
    // Initial state: the icon is shown and there's no text.
    expect(page.locator(&format!("{selector} .fa-copy")))
        .to_have_count(1)
        .await?;
    expect(&button).to_have_text("").await?;
    eval::<()>(page, "() => navigator.clipboard.writeText('')", ()).await?;

    button.click().await?;
    // The icon is replaced with the `✓`, then comes back.
    expect(&button).to_have_text("✓").await?;
    expect(page.locator(&format!("{selector} .fa-copy")))
        .to_have_count(0)
        .await?;
    expect(page.locator(&format!("{selector} .fa-copy")))
        .to_have_count(1)
        .await?;
    expect(&button).to_have_text("").await?;

    if expect_content {
        let clipboard: String = eval(page, "() => navigator.clipboard.readText()", ()).await?;
        assert!(clipboard.contains("sysinfo = "), "clipboard: {clipboard:?}");
    }
    Ok(())
}

#[ferritest]
async fn copy_button_on_crate_page(page: &Page) -> ferridriver_test::Result<()> {
    page.context()
        .expect("page has a context")
        .grant_permissions(&["clipboard-read".into(), "clipboard-write".into()], None)
        .await?;
    goto(page, "/crate/sysinfo/latest").await?;
    check_clipboard(page, ".description-container #clipboard", true).await
}

/// In the lazy-loaded topbar dropdown on rustdoc pages.
#[ferritest]
async fn copy_button_in_topbar_dropdown(page: &Page) -> ferridriver_test::Result<()> {
    page.context()
        .expect("page has a context")
        .grant_permissions(&["clipboard-read".into(), "clipboard-write".into()], None)
        .await?;
    goto(page, "/sysinfo").await?;
    page.locator("#nav-search-form .crate-dropdown")
        .click()
        .await?;
    expect(page.locator(".package-details-menu #clipboard"))
        .to_be_visible()
        .await?;
    check_clipboard(page, ".package-details-menu #clipboard", false).await
}
