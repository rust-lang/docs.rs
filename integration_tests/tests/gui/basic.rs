use crate::goml::go_to;
use ferridriver_test::prelude::*;

/// The "latest" URL leads to the last version of the crate, and the
/// rustdoc and crate pages are told apart.
#[ferritest]
async fn latest_redirects_and_page_kinds(page: &Page) -> ferridriver_test::Result<()> {
    go_to(page, "/sysinfo").await?;
    expect(page)
        .to_have_url(regex::Regex::new("/sysinfo/latest/sysinfo/$")?)
        .await?;

    go_to(page, "/sysinfo/0.23.5/sysinfo/index.html").await?;
    expect(page.locator("//*[@class='title' and text()='sysinfo-0.23.5']"))
        .to_be_visible()
        .await?;
    expect(page.locator("#rustdoc_body_wrapper"))
        .to_be_attached()
        .await?;

    go_to(page, "/crate/sysinfo/0.23.5").await?;
    expect(page.locator("#rustdoc_body_wrapper"))
        .to_have_count(0)
        .await?;
    expect(page.locator("#crate-title"))
        .to_contain_text("sysinfo 0.23.5")
        .await?;
    Ok(())
}
