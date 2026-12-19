use crate::support::goto;
use ferridriver_test::prelude::*;

/// The warning is loaded asynchronously into the rustdoc topbar.
#[ferritest]
async fn std_alternative_warning(page: &Page) -> ferridriver_test::Result<()> {
    goto(page, "/lazy_static/1.5.0/lazy_static/").await?;
    expect(page.locator("#rustdoc_body_wrapper"))
        .to_be_attached()
        .await?;
    expect(page.locator(".crate-warning a.warn").first())
        .to_be_visible()
        .await?;

    expect(page.locator(".crate-warning .title").first())
        .to_have_text("Std alternative")
        .await?;
    expect(page.locator(".crate-warning a").first())
        .to_have_attribute(
            "href",
            "https://doc.rust-lang.org/std/sync/struct.LazyLock.html",
        )
        .await?;
    expect(page.locator(".crate-warning a").first())
        .to_have_attribute("title", regex::Regex::new("std::sync::LazyLock")?)
        .await?;
    expect(page.locator(".crate-warning .fa-circle-info").first())
        .to_be_attached()
        .await?;
    // Keep the warning immediately after the feature-flags menu item.
    expect(page.locator(
        "//li[a/span[text()='Feature flags']]/following-sibling::li[1][contains(@class, 'crate-warning')]",
    ))
    .to_be_attached()
    .await?;
    Ok(())
}

#[ferritest]
async fn unmaintained_warning(page: &Page) -> ferridriver_test::Result<()> {
    goto(page, "/owned-alloc/0.2.0/owned_alloc/").await?;
    expect(page.locator("#rustdoc_body_wrapper"))
        .to_be_attached()
        .await?;
    expect(page.locator(".crate-warning a.warn").first())
        .to_be_visible()
        .await?;

    expect(page.locator(".crate-warning .title").first())
        .to_have_text("Unmaintained")
        .await?;
    expect(page.locator(".crate-warning a").first())
        .to_have_attribute(
            "href",
            "https://rustsec.org/advisories/RUSTSEC-2026-0299.html",
        )
        .await?;
    expect(page.locator(".crate-warning a").first())
        .to_have_attribute("title", "`owned-alloc` is unmaintained")
        .await?;
    expect(page.locator(".crate-warning .fa-circle-info").first())
        .to_be_attached()
        .await?;
    Ok(())
}
