use crate::goml::go_to;
use ferridriver_test::prelude::*;

#[ferritest]
async fn missing_crate(page: &Page) -> ferridriver_test::Result<()> {
    go_to(page, "/non-existing-crate").await?;
    expect(page.locator("#crate-title"))
        .to_have_text("The requested crate does not exist")
        .await?;
    Ok(())
}

#[ferritest]
async fn missing_page_in_existing_crate(page: &Page) -> ferridriver_test::Result<()> {
    go_to(page, "/sysinfo/latest/sysinfo/removed_module/index.html").await?;
    expect(page.locator("#crate-title"))
        .to_have_text("This page does not exist")
        .await?;
    expect(page.locator(".description"))
        .to_contain_text("The latest version of `sysinfo` (0.23.5) exists")
        .await?;

    let links = page.locator("#recovery-links a");
    expect(&links).to_have_count(2).await?;
    expect(links.nth(0))
        .to_have_text("Documentation home for this version")
        .await?;
    expect(links.nth(0))
        .to_have_attribute("href", "/sysinfo/latest/sysinfo/")
        .await?;
    expect(links.nth(1))
        .to_have_text("All versions of sysinfo")
        .await?;
    expect(links.nth(1))
        .to_have_attribute("href", "/crate/sysinfo/latest")
        .await?;
    Ok(())
}
