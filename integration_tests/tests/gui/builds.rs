use crate::support::goto;
use ferridriver_test::prelude::*;

const RELEASES: &str = ".recent-releases-container li a.release";
const SUCCESS: &str = ".recent-releases-container li a.release span.fa-check";
const FAILURE: &str = ".recent-releases-container li a.release span.fa-xmark";

#[ferritest]
async fn builds_page_with_failures(page: &Page) -> ferridriver_test::Result<()> {
    goto(page, "/crate/zbus/5.15.0/builds").await?;

    // Some builds failed, so it should display a warning sign.
    let summary = page.locator(".recent-releases-container a.release").first();
    expect(
        page.locator(".recent-releases-container a.release span.fa-triangle-exclamation")
            .first(),
    )
    .to_be_attached()
    .await?;
    expect(&summary)
        .to_have_attribute("title", "Some builds failed")
        .await?;

    summary.click().await?;
    expect(page.locator(RELEASES)).to_have_count(12).await?;
    // Half should have succeeded, the others should have failed.
    expect(page.locator(SUCCESS)).to_have_count(6).await?;
    expect(page.locator(FAILURE)).to_have_count(6).await?;
    Ok(())
}

#[ferritest]
async fn builds_page_all_succeeded(page: &Page) -> ferridriver_test::Result<()> {
    goto(page, "/crate/sysinfo/0.23.5/builds").await?;

    let summary = page.locator(".recent-releases-container a.release").first();
    expect(
        page.locator(".recent-releases-container a.release span.fa-check")
            .first(),
    )
    .to_be_attached()
    .await?;
    expect(&summary)
        .to_have_attribute("title", "All builds succeeded")
        .await?;

    summary.click().await?;
    let builds = page.locator(RELEASES).count().await?;
    assert!(builds > 0);
    expect(page.locator(SUCCESS)).to_have_count(builds).await?;
    expect(page.locator(FAILURE)).to_have_count(0).await?;
    Ok(())
}
