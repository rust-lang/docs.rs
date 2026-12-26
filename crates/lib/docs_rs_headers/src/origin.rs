//! `headers::Origin`, plus parsing from a string.
#![allow(clippy::disallowed_types)]

use headers::{Error, Header, HeaderMapExt as _};
use http::{HeaderMap, HeaderName, HeaderValue};
use std::{ops::Deref, str::FromStr};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Origin(pub headers::Origin);

impl Deref for Origin {
    type Target = headers::Origin;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Header for Origin {
    fn name() -> &'static HeaderName {
        headers::Origin::name()
    }

    fn decode<'i, I: Iterator<Item = &'i HeaderValue>>(values: &mut I) -> Result<Self, Error> {
        headers::Origin::decode(values).map(Self)
    }

    fn encode<E: Extend<HeaderValue>>(&self, values: &mut E) {
        self.0.encode(values)
    }
}

impl FromStr for Origin {
    type Err = Error;

    /// Parses a serialized origin like `https://docs.rs:8443`, or `null`.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let mut headers = HeaderMap::new();
        headers.insert(
            Self::name(),
            HeaderValue::from_str(s).map_err(|_| Error::invalid())?,
        );
        headers.typed_try_get()?.ok_or_else(Error::invalid)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{test_typed_decode, test_typed_encode};
    use test_case::test_case;

    #[test_case("https://docs.rs", "https", "docs.rs", None)]
    #[test_case("http://krate.localhost:3000", "http", "krate.localhost", Some(3000))]
    #[test_case("null", "", "", None)]
    fn parse(value: &str, scheme: &str, hostname: &str, port: Option<u16>) {
        let origin: Origin = value.parse().unwrap();
        assert_eq!(
            (origin.scheme(), origin.hostname(), origin.port()),
            (scheme, hostname, port)
        );
        // same result as reading it from a request.
        assert_eq!(
            test_typed_decode::<Origin, _>(value).unwrap(),
            Some(origin.clone())
        );
        assert_eq!(test_typed_encode(origin), value);
    }

    #[test_case(""; "empty")]
    #[test_case("docs.rs"; "no scheme")]
    #[test_case("https://docs.rs/path"; "with path")]
    #[test_case("https://docs.rs\n"; "invalid header value")]
    fn parse_invalid(value: &str) {
        assert!(value.parse::<Origin>().is_err());
    }
}
