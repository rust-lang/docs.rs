//! Browser tests, run against an already running docs.rs web server.
//!
//! These replace the `gui-tests/*.goml` suite. The server and its fixtures are
//! prepared by `just prepare-gui-tests`.

mod support;

mod alert;
mod basic;
mod builds;
mod crate_sizes;
mod crate_warnings;
mod links_color;
mod not_found;
mod tabs;
mod theme;

ferridriver_test::main!();
