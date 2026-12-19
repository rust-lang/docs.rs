use crate::support::{css, goto, local_storage, set_local_storage};
use ferridriver_test::prelude::*;
use std::sync::Arc;

/// The alert fixture is configured by `just prepare-gui-tests`.
#[ferritest]
async fn dismissing_the_alert_is_remembered(page: &Page) -> ferridriver_test::Result<()> {
    goto(page, "/").await?;
    set_local_storage(page, "hide-alert-id", "").await?;
    page.reload().await?;

    // the popup is loaded asynchronously
    expect(page.locator("#alerts:not(.hidden) #docsrs-alert"))
        .to_be_visible()
        .await?;
    expect(page.locator("#docsrs-alert"))
        .to_have_css("display", "flex")
        .await?;
    expect(page.locator("#docsrs-alert .alert-text"))
        .to_have_text("Scheduled maintenance")
        .await?;
    expect(page.locator("#docsrs-alert em"))
        .to_have_text("maintenance")
        .await?;

    page.locator("#docsrs-alert-hide").click().await?;
    expect(page.locator("#docsrs-alert"))
        .to_have_css("display", "none")
        .await?;
    assert_eq!(
        local_storage(page, "hide-alert-id").await?.as_deref(),
        Some("123")
    );

    page.reload().await?;
    expect(page.locator("#alerts:not(.hidden)"))
        .to_be_attached()
        .await?;
    assert_eq!(css(page, "#docsrs-alert", "display").await?, "none");
    Ok(())
}
