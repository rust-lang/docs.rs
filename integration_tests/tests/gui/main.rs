//! Browser tests, run against an already running docs.rs web server.
//!
//! These replace the `gui-tests/*.goml` suite. The server and its fixtures are
//! prepared by `just prepare-gui-tests`.

mod support;

mod alert;
mod basic;
mod builds;
mod clipboard;
mod crate_dropdown;
mod crate_sizes;
mod crate_warnings;
mod license_text;
mod links_color;
mod long_text;
mod not_found;
mod permalink;
mod sidebar;
mod source_viewer;
mod tabs;
mod theme;
mod topbar_crate_name;
mod topbar_resize;

ferridriver_test::main!();
