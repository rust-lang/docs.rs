use crate::goml::*;
use ferridriver_test::prelude::*;

/// The alert fixture is configured by `just prepare-gui-tests`.
#[ferritest]
async fn dismissing_the_alert_is_remembered(page: &Page) -> ferridriver_test::Result<()> {
    page.goto("/").await?;
    set_local_storage(page, "hide-alert-id", "").await?;
    page.reload().await?;

    // Wait for the asynchronously loaded popup to be visible.
    expect(page.locator("#alerts:not(.hidden) #docsrs-alert"))
        .to_be_visible()
        .await?;
    expect(page.locator("#docsrs-alert").first())
        .to_have_css("display", "flex")
        .await?;
    expect(page.locator("#docsrs-alert .alert-text"))
        .to_have_text("Scheduled maintenance")
        .await?;
    expect(page.locator("#docsrs-alert em"))
        .to_have_text("maintenance")
        .await?;

    page.locator("#docsrs-alert-hide").click().await?;
    expect(page.locator("#docsrs-alert").first())
        .to_have_css("display", "none")
        .await?;
    assert_local_storage(page, "hide-alert-id", "123").await?;

    page.reload().await?;
    expect(page.locator("#alerts:not(.hidden) #docsrs-alert"))
        .to_be_attached()
        .await?;
    expect(page.locator("#docsrs-alert").first())
        .to_have_css("display", "none")
        .await?;
    Ok(())
}
