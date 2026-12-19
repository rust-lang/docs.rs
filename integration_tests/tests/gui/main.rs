//! Browser tests, run against an already running docs.rs web server.
//!
//! These replace the `gui-tests/*.goml` suite. The server and its fixtures are
//! prepared by `just prepare-gui-tests`.

mod support;

mod basic;
mod not_found;

ferridriver_test::main!();
