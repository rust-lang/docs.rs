use crate::Origin;
use headers::{self, Header, HeaderMapExt};
use http::{HeaderMap, HeaderValue, uri::Authority};
use std::sync::LazyLock;

pub const APEX_HOST: Authority = Authority::from_static("docs.rs");

/// The subdomain of `docs_rs_types::testing::KRATE`.
pub const SUBDOMAIN_HOST: Authority = Authority::from_static("krate.docs.rs");

/// The origin of pages on `SUBDOMAIN_HOST`.
pub static SUBDOMAIN_ORIGIN: LazyLock<Origin> =
    LazyLock::new(|| format!("https://{SUBDOMAIN_HOST}").parse().unwrap());

/// What the CDN sends as `Host` to our servers.
pub const INTERNAL_HOST: Authority = Authority::from_static("docsrs.infra.rust-lang.org");

/// Decode a `HeaderValue` into a typed header.
pub fn test_typed_decode<H, V>(value: V) -> Result<Option<H>, headers::Error>
where
    H: Header,
    V: TryInto<HeaderValue>,
    <V as TryInto<http::HeaderValue>>::Error: std::fmt::Debug,
{
    let mut map = HeaderMap::new();
    map.append(
        H::name(),
        // this `.try_into` only generates the `HeaderValue` items.
        value.try_into().unwrap(),
    );
    // parsing errors from the typed header end up here.
    map.typed_try_get()
}

/// Encode a typed header into a `HeaderValue`.
pub fn test_typed_encode<H: Header>(header: H) -> HeaderValue {
    let mut map = HeaderMap::new();
    map.typed_insert(header);
    map.get(H::name()).cloned().unwrap()
}
