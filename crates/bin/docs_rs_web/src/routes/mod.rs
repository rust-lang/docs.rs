pub(crate) mod host_dispatch;
pub(crate) mod main;
pub(crate) mod subdomain;

pub(crate) use main::{cached_static_redirect, fallback, get_internal, get_rustdoc, get_static};
