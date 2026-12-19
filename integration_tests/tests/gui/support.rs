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
