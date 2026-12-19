//! Small helpers for what ferridriver has no direct API for. Everything else uses ferridriver's
//! own API (`page.goto`, `locator.bounding_box()`, `locator.eval()`, `expect(..)`).
//!
//! Sizes and positions are compared with a tolerance of 1px, since browsers report fractional
//! values.

use ferridriver::BoundingBox;
use ferridriver_test::prelude::*;
use std::sync::Arc;

type Result<T> = ferridriver_test::Result<T>;

/// Bounding box of the first element matching `selector`, in viewport coordinates.
pub async fn bounding_box(page: &Arc<Page>, selector: &str) -> Result<BoundingBox> {
    page.locator(selector)
        .first()
        .bounding_box()
        .await?
        .ok_or_else(|| TestFailure::msg(format!("`{selector}` has no bounding box")))
}

pub fn assert_approx_eq(actual: f64, expected: f64, what: &str) {
    assert!(
        (actual - expected).abs() < 1.0,
        "{what}: {actual} != {expected}"
    );
}

/// Only the given dimensions are checked.
pub async fn assert_size(
    page: &Arc<Page>,
    selector: &str,
    width: Option<f64>,
    height: Option<f64>,
) -> Result<()> {
    let bounds = bounding_box(page, selector).await?;
    if let Some(width) = width {
        assert_approx_eq(bounds.width, width, &format!("width of `{selector}`"));
    }
    if let Some(height) = height {
        assert_approx_eq(bounds.height, height, &format!("height of `{selector}`"));
    }
    Ok(())
}

pub async fn assert_position(page: &Arc<Page>, selector: &str, x: f64, y: f64) -> Result<()> {
    let bounds = bounding_box(page, selector).await?;
    assert_approx_eq(bounds.x, x, &format!("x of `{selector}`"));
    assert_approx_eq(bounds.y, y, &format!("y of `{selector}`"));
    Ok(())
}

/// Every element matching `selector` has the CSS value (`to_have_css` needs a single element).
pub async fn assert_css_all(
    page: &Arc<Page>,
    selector: &str,
    property: &str,
    value: &str,
) -> Result<()> {
    let elements = page.locator(selector).all().await?;
    assert!(!elements.is_empty(), "`{selector}` matched nothing");
    for element in elements {
        expect(&element).to_have_css(property, value).await?;
    }
    Ok(())
}

/// Replace the text content of the first element matching `selector`.
pub async fn set_text(page: &Arc<Page>, selector: &str, text: &str) -> Result<()> {
    page.locator(selector)
        .first()
        .eval_with::<()>("(el, text) => { el.textContent = text; }", &text)
        .await?;
    Ok(())
}

pub async fn set_local_storage(page: &Arc<Page>, key: &str, value: &str) -> Result<()> {
    page.eval_with::<()>("([k, v]) => localStorage.setItem(k, v)", &(key, value))
        .await?;
    Ok(())
}

pub async fn assert_local_storage(page: &Arc<Page>, key: &str, expected: &str) -> Result<()> {
    let actual: Option<String> = page
        .eval_with("(k) => localStorage.getItem(k)", &key)
        .await?;
    assert_eq!(actual.as_deref(), Some(expected), "local storage `{key}`");
    Ok(())
}
