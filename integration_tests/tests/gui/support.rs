use ferridriver_test::prelude::*;
use serde::de::DeserializeOwned;
use std::sync::Arc;

/// Where the docs.rs web server under test is expected to be running.
pub const BASE_URL: &str = "http://localhost:43389";

pub fn url(path: &str) -> String {
    format!("{BASE_URL}{path}")
}

pub async fn goto(page: &Arc<Page>, path: &str) -> ferridriver_test::Result<()> {
    page.goto(&url(path)).await?;
    Ok(())
}

/// Evaluate `fn_source` (a JS function taking `arg`) in the page.
pub async fn eval<T: DeserializeOwned>(
    page: &Arc<Page>,
    fn_source: &str,
    arg: impl serde::Serialize,
) -> ferridriver_test::Result<T> {
    Ok(page.eval_with(fn_source, &arg).await?)
}

/// Computed CSS property of the first element matching `selector`.
pub async fn css(page: &Arc<Page>, selector: &str, prop: &str) -> ferridriver_test::Result<String> {
    eval(
        page,
        "([s, p]) => getComputedStyle(document.querySelector(s))[p]",
        (selector, prop),
    )
    .await
}

/// `localStorage.setItem` on the current page.
pub async fn set_local_storage(
    page: &Arc<Page>,
    key: &str,
    value: &str,
) -> ferridriver_test::Result<()> {
    eval::<()>(page, "([k, v]) => localStorage.setItem(k, v)", (key, value)).await
}

pub async fn local_storage(
    page: &Arc<Page>,
    key: &str,
) -> ferridriver_test::Result<Option<String>> {
    eval(page, "(k) => localStorage.getItem(k)", key).await
}

/// Size (width, height) and position (x, y) of the first element matching `selector`.
pub async fn rect(page: &Arc<Page>, selector: &str) -> ferridriver_test::Result<Rect> {
    eval(
        page,
        "(s) => { const r = document.querySelector(s).getBoundingClientRect(); return {x: r.x, y: r.y, width: r.width, height: r.height}; }",
        selector,
    )
    .await
}

#[derive(Debug, serde::Deserialize)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

pub fn approx(actual: f64, expected: f64) -> bool {
    (actual - expected).abs() < 1.0
}

/// Replace the text content of the first element matching `selector`.
pub async fn set_text(
    page: &Arc<Page>,
    selector: &str,
    text: &str,
) -> ferridriver_test::Result<()> {
    eval::<()>(
        page,
        "([s, t]) => { document.querySelector(s).textContent = t; }",
        (selector, text),
    )
    .await
}

/// Wait until the layout viewport is exactly `width` wide, after a resize.
pub async fn resize(page: &Arc<Page>, width: i64, height: i64) -> ferridriver_test::Result<()> {
    page.set_viewport_size(width, height).await?;
    page.wait_for_function_with("(w) => document.documentElement.clientWidth === w", &width)
        .await?;
    Ok(())
}
