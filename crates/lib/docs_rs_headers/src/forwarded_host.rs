use headers::{Error, Header};
use http::{HeaderName, HeaderValue, uri::Authority};

pub static X_FORWARDED_HOST: HeaderName = HeaderName::from_static("x-forwarded-host");

/// Typed X-Forwarded-Host header.
///
/// Parsing:
/// Will skip over empty entries, but will fail completely when any
/// single entry is invalid.
#[derive(Clone, Debug, Default)]
pub struct XForwardedHost(Vec<Authority>);

impl XForwardedHost {
    pub fn from_static(host: &'static str) -> Self {
        Self(vec![Authority::from_static(host)])
    }

    pub fn iter(&self) -> impl Iterator<Item = &Authority> {
        self.0.iter()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl FromIterator<Authority> for XForwardedHost {
    fn from_iter<T: IntoIterator<Item = Authority>>(iter: T) -> Self {
        Self(iter.into_iter().collect())
    }
}

impl From<Authority> for XForwardedHost {
    fn from(host: Authority) -> Self {
        Self(vec![host])
    }
}

impl Header for XForwardedHost {
    fn name() -> &'static HeaderName {
        &X_FORWARDED_HOST
    }

    fn decode<'i, I: Iterator<Item = &'i HeaderValue>>(values: &mut I) -> Result<Self, Error> {
        // several header lines are one list, in order (RFC 9110, section 5.3).
        let mut hosts = Vec::new();
        for value in values {
            let value = value.to_str().map_err(|_| Error::invalid())?;
            for host in value
                .split(',')
                .map(str::trim)
                .filter(|host| !host.is_empty())
            {
                hosts.push(host.parse().map_err(|_| Error::invalid())?);
            }
        }
        Ok(Self(hosts))
    }

    fn encode<E: Extend<HeaderValue>>(&self, values: &mut E) {
        let hosts: Vec<_> = self.0.iter().map(Authority::as_str).collect();
        values.extend([HeaderValue::from_str(&hosts.join(","))
            .expect("authorities and the separator are valid header characters")]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{test_typed_decode, test_typed_encode};
    use headers::HeaderMapExt as _;
    use http::HeaderMap;
    use test_case::test_case;

    #[test_case(&["docs.rs"], "docs.rs"; "single host")]
    #[test_case(&["crate.docs.rs", "docs.rs"], "crate.docs.rs,docs.rs"; "multiple hosts")]
    #[test_case(&["docs.rs:443", "docs.rs:80"], "docs.rs:443,docs.rs:80"; "hosts with ports")]
    fn test_encode(hosts: &[&'static str], expected: &str) -> anyhow::Result<()> {
        let header: XForwardedHost = hosts.iter().copied().map(Authority::from_static).collect();

        assert_eq!(test_typed_encode(header), expected);

        Ok(())
    }

    #[test]
    fn test_encode_from_static() {
        assert_eq!(
            test_typed_encode(XForwardedHost::from_static("krate.docs.rs")),
            "krate.docs.rs"
        );
    }

    #[test]
    fn test_encode_empty() {
        assert_eq!(test_typed_encode(XForwardedHost::default()), "");
    }

    #[test_case("docs.rs", &["docs.rs"]; "single host")]
    #[test_case(
        "crate.docs.rs,docs.rs",
        &["crate.docs.rs", "docs.rs"];
        "multiple hosts no spaces"
    )]
    #[test_case(
        "crate.docs.rs, docs.rs",
        &["crate.docs.rs", "docs.rs"];
        "multiple hosts with spaces"
    )]
    #[test_case(
        "crate.docs.rs:443,docs.rs:80",
        &["crate.docs.rs:443", "docs.rs:80"];
        "multiple hosts with ports"
    )]
    fn test_decode(header: &str, expected: &[&str]) -> anyhow::Result<()> {
        let decoded = test_typed_decode::<XForwardedHost, _>(header)?.unwrap();

        let decoded = decoded
            .0
            .iter()
            .map(|host| host.as_str())
            .collect::<Vec<_>>();

        assert_eq!(decoded, expected);

        Ok(())
    }

    #[test_case("" ; "empty")]
    #[test_case(" " ; "single space")]
    #[test_case("   \t  " ; "whitespace only")]
    #[test_case(" , " ; "only empty hosts")]
    fn test_decode_empty_or_whitespace_values_are_empty(header: &str) -> anyhow::Result<()> {
        let decoded = test_typed_decode::<XForwardedHost, _>(header)?.unwrap();
        assert!(decoded.0.is_empty());

        Ok(())
    }

    #[test_case(",docs.rs", &["docs.rs"]; "ignore empty first host")]
    #[test_case("docs.rs, ", &["docs.rs"]; "ignore empty second host")]
    #[test_case("docs.rs,,crate.docs.rs", &["docs.rs", "crate.docs.rs"]; "ignore empty middle host")]
    fn test_decode_ignores_empty_hosts(header: &str, expected: &[&str]) -> anyhow::Result<()> {
        let decoded = test_typed_decode::<XForwardedHost, _>(header)?.unwrap();
        let decoded = decoded
            .0
            .iter()
            .map(|host| host.as_str())
            .collect::<Vec<_>>();
        assert_eq!(decoded, expected);

        Ok(())
    }

    #[test_case(&["krate.docs.rs", "docs.rs"], Some(&["krate.docs.rs", "docs.rs"]); "two lines")]
    #[test_case(&["", "krate.docs.rs"], Some(&["krate.docs.rs"]); "empty first line")]
    #[test_case(&["docs.rs", "bad/host"], None; "invalid later line")]
    fn test_decode_multiple_lines(lines: &[&'static str], expected: Option<&[&str]>) {
        let mut map = HeaderMap::new();
        for line in lines {
            map.append(&X_FORWARDED_HOST, HeaderValue::from_static(line));
        }
        let decoded = map.typed_try_get::<XForwardedHost>().ok().flatten();
        let decoded = decoded
            .as_ref()
            .map(|header| header.iter().map(Authority::as_str).collect::<Vec<_>>());
        assert_eq!(decoded.as_deref(), expected);
    }
}
