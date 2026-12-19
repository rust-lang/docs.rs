//! Helpers named after the `browser-ui-test` (goml) commands the old `gui-tests/*.goml` suite
//! used, so a test here reads like the goml file it replaces.
//!
//! Anything that waits (`assert_css`, `assert_text`, ...) retries until the timeout, like
//! `wait-for-*` did. Sizes and positions are compared with a tolerance of 1px, since
//! browsers report fractional values.

use ferridriver_test::prelude::*;
use serde::de::DeserializeOwned;
use std::sync::Arc;

type Result<T> = ferridriver_test::Result<T>;

/// Evaluate `fn_source` (a JS function taking `arg`) in the page.
async fn eval<T: DeserializeOwned>(
    page: &Arc<Page>,
    fn_source: &str,
    arg: impl serde::Serialize,
) -> Result<T> {
    Ok(page.eval_with(fn_source, &arg).await?)
}

/// `go-to`, relative to the harness `base_url`.
pub async fn go_to(page: &Arc<Page>, path: &str) -> Result<()> {
    page.goto(path).await?;
    Ok(())
}

/// `set-window-size`, waiting until the layout viewport has the new width.
pub async fn set_window_size(page: &Arc<Page>, width: i64, height: i64) -> Result<()> {
    page.set_viewport_size(width, height).await?;
    page.wait_for_function_with("(w) => document.documentElement.clientWidth === w", &width)
        .await?;
    Ok(())
}

/// `set-text`: replace the text content of the first element matching `selector`.
pub async fn set_text(page: &Arc<Page>, selector: &str, text: &str) -> Result<()> {
    eval::<()>(
        page,
        "([s, t]) => { document.querySelector(s).textContent = t; }",
        (selector, text),
    )
    .await
}

/// `set-local-storage`
pub async fn set_local_storage(page: &Arc<Page>, key: &str, value: &str) -> Result<()> {
    eval::<()>(page, "([k, v]) => localStorage.setItem(k, v)", (key, value)).await
}

/// `assert-local-storage`
pub async fn assert_local_storage(page: &Arc<Page>, key: &str, expected: &str) -> Result<()> {
    let actual: Option<String> = eval(page, "(k) => localStorage.getItem(k)", key).await?;
    assert_eq!(actual.as_deref(), Some(expected), "local storage `{key}`");
    Ok(())
}

/// `set-clipboard`
pub async fn set_clipboard(page: &Arc<Page>, text: &str) -> Result<()> {
    eval::<()>(page, "(t) => navigator.clipboard.writeText(t)", text).await
}

/// `assert-clipboard` with `CONTAINS`.
pub async fn assert_clipboard_contains(page: &Arc<Page>, text: &str) -> Result<()> {
    let actual: String = eval(page, "() => navigator.clipboard.readText()", ()).await?;
    assert!(
        actual.contains(text),
        "clipboard {actual:?} doesn't contain {text:?}"
    );
    Ok(())
}

/// `store-css`: computed CSS property of the first element matching `selector`.
pub async fn store_css(page: &Arc<Page>, selector: &str, property: &str) -> Result<String> {
    eval(
        page,
        "([s, p]) => getComputedStyle(document.querySelector(s))[p]",
        (selector, property),
    )
    .await
}

/// `assert-css` (and `wait-for-css`): the first element matching `selector` has the CSS value.
pub async fn assert_css(
    page: &Arc<Page>,
    selector: &str,
    property: &str,
    value: &str,
) -> Result<()> {
    expect(page.locator(selector).first())
        .to_have_css(property, value)
        .await?;
    Ok(())
}

/// `assert-css ... ALL`: every element matching `selector` has the CSS value.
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

#[derive(Debug, Clone, Copy, serde::Deserialize)]
pub struct Size {
    pub width: f64,
    pub height: f64,
}

#[derive(Debug, Clone, Copy, serde::Deserialize)]
pub struct Position {
    pub x: f64,
    pub y: f64,
}

/// `store-size`
pub async fn store_size(page: &Arc<Page>, selector: &str) -> Result<Size> {
    eval(
        page,
        "(s) => { const r = document.querySelector(s).getBoundingClientRect(); return {width: r.width, height: r.height}; }",
        selector,
    )
    .await
}

/// `store-position`
pub async fn store_position(page: &Arc<Page>, selector: &str) -> Result<Position> {
    eval(
        page,
        "(s) => { const r = document.querySelector(s).getBoundingClientRect(); return {x: r.x, y: r.y}; }",
        selector,
    )
    .await
}

fn approx(actual: f64, expected: f64) -> bool {
    (actual - expected).abs() < 1.0
}

/// Like `assert!(approx(..))`, for values stored earlier.
pub fn assert_approx_eq(actual: f64, expected: f64, what: &str) {
    assert!(approx(actual, expected), "{what}: {actual} != {expected}");
}

/// `assert-size`: only the given dimensions are checked.
pub async fn assert_size(
    page: &Arc<Page>,
    selector: &str,
    width: Option<f64>,
    height: Option<f64>,
) -> Result<()> {
    let size = store_size(page, selector).await?;
    if let Some(width) = width {
        assert_approx_eq(size.width, width, &format!("width of `{selector}`"));
    }
    if let Some(height) = height {
        assert_approx_eq(size.height, height, &format!("height of `{selector}`"));
    }
    Ok(())
}

/// `assert-position`
pub async fn assert_position(page: &Arc<Page>, selector: &str, x: f64, y: f64) -> Result<()> {
    let position = store_position(page, selector).await?;
    assert_approx_eq(position.x, x, &format!("x of `{selector}`"));
    assert_approx_eq(position.y, y, &format!("y of `{selector}`"));
    Ok(())
}

/// `store-property`: a numeric DOM property, e.g. `scrollWidth`.
pub async fn store_property(page: &Arc<Page>, selector: &str, property: &str) -> Result<f64> {
    eval(
        page,
        "([s, p]) => document.querySelector(s)[p]",
        (selector, property),
    )
    .await
}

/// `set-property`: append to a string DOM property, e.g. `innerHTML`.
pub async fn append_property(
    page: &Arc<Page>,
    selector: &str,
    property: &str,
    suffix: &str,
) -> Result<()> {
    eval::<()>(
        page,
        "([s, p, x]) => { document.querySelector(s)[p] += x; }",
        (selector, property, suffix),
    )
    .await
}

/// `assert-window-property`, e.g. `innerWidth`.
pub async fn assert_window_property(page: &Arc<Page>, property: &str, expected: i64) -> Result<()> {
    let actual: i64 = eval(page, "(p) => window[p]", property).await?;
    assert_eq!(actual, expected, "window.{property}");
    Ok(())
}

/// `assert-document-property`, e.g. `body.scrollWidth`.
pub async fn assert_document_property(page: &Arc<Page>, path: &str, expected: i64) -> Result<()> {
    let actual: i64 = eval(
        page,
        "(p) => p.split('.').reduce((o, k) => o[k], document)",
        path,
    )
    .await?;
    assert_eq!(actual, expected, "document.{path}");
    Ok(())
}
