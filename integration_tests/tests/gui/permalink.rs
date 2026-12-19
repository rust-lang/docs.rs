use crate::goml::go_to;
use ferridriver_test::prelude::*;
use std::sync::Arc;

/// Opens the dropdown and uses the permalink.
async fn click_permalink(page: &Arc<Page>) -> ferridriver_test::Result<()> {
    page.locator(".pure-menu-link.crate-name").click().await?;
    expect(page.locator(".crate-dropdown.pure-menu-active"))
        .to_be_attached()
        .await?;
    // The dropdown content is lazy-loaded when it opens.
    expect(page.locator("#permalink")).to_be_attached().await?;
    page.locator("#permalink").click().await?;
    Ok(())
}

async fn check_url_anchor(page: &Arc<Page>, anchor: &str) -> ferridriver_test::Result<()> {
    click_permalink(page).await?;
    expect(page)
        .to_have_url(regex::Regex::new(&format!("#{anchor}$"))?)
        .await?;
    // Since we clicked on the permalink, we should not have the `/latest/` part anymore.
    assert!(!page.url().contains("/latest/"), "{}", page.url());
    Ok(())
}

/// The permalink link should keep the anchor and query from the current URL.
#[ferritest]
async fn permalink_keeps_anchor(page: &Page) -> ferridriver_test::Result<()> {
    go_to(page, "/sysinfo/latest/sysinfo/index.html#test").await?;
    assert!(
        page.url().ends_with("#test") && page.url().contains("/latest/"),
        "{}",
        page.url()
    );
    check_url_anchor(page, "test").await?;

    // The permalink should also keep the query.
    go_to(page, "/sysinfo/latest/sysinfo/index.html?foo=bar#test").await?;
    check_url_anchor(page, "test").await?;
    assert!(page.url().ends_with("?foo=bar#test"), "{}", page.url());

    // The `y` shortcut works without opening the dropdown, it reads the permalink from
    // `#crate-metadata`.
    go_to(page, "/sysinfo/latest/sysinfo/index.html#test").await?;
    page.keyboard().press("y").await?;
    expect(page)
        .to_have_url(regex::Regex::new("#test$")?)
        .await?;
    assert!(!page.url().contains("/latest/"), "{}", page.url());

    // Clicking a link in the sidebar changes the anchor.
    go_to(page, "/sysinfo/latest/sysinfo/index.html").await?;
    page.locator("//*[@id=\"rustdoc-toc\"]//a[@href=\"#structs\"]")
        .first()
        .click()
        .await?;
    check_url_anchor(page, "structs").await
}
