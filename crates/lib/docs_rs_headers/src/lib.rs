mod etag;
mod forwarded_host;
mod host;
mod if_none_match;
mod origin;
mod surrogate_key;
#[cfg(any(test, feature = "testing"))]
pub mod testing;

pub use etag::{ETagComputer, compute_etag};
pub use forwarded_host::{X_FORWARDED_HOST, XForwardedHost};
pub use headers::{Age, CacheControl, ETag, Header, HeaderMapExt, Host, UserAgent};
pub use host::HostExt;
pub use if_none_match::IfNoneMatch;
pub use origin::Origin;
pub use surrogate_key::{SURROGATE_KEY, SurrogateKey, SurrogateKeys};

use http::HeaderName;

/// Fastly's Surrogate-Control header
/// https://www.fastly.com/documentation/reference/http/http-headers/Surrogate-Control/
pub static SURROGATE_CONTROL: HeaderName = HeaderName::from_static("surrogate-control");

/// X-Robots-Tag header for search engines.
pub static X_ROBOTS_TAG: HeaderName = HeaderName::from_static("x-robots-tag");
