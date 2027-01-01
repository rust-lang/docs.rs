//! Structs to build Surrogate-Key header for Fastly CDN
//! see
//! https://www.fastly.com/documentation/reference/http/http-headers/Surrogate-Key/haeders.surrogate keys

use anyhow::bail;
use docs_rs_types::KrateName;
use headers::{self, Header};
use http::{HeaderName, HeaderValue};
use itertools::Itertools as _;
use std::{collections::BTreeSet, fmt::Display, iter, str::FromStr};

pub static SURROGATE_KEY: HeaderName = HeaderName::from_static("surrogate-key");

/// All surrogate keys we use, the typical Fastly `Surrogate-Key` header might include
/// more than one.
///
/// Surrogate keys are tags we can tag our content with, to be able to purge only pages
/// with a specific tag.
///
/// Site-wide keys are plain words, keys for named things use `{kind}:{identifier}`,
/// the same format as crates.io. Crate names can't contain `:`, so these can't overlap.
///
/// When adding a variant, also extend `FromStr` and the samples in `test_keys_dont_overlap`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SurrogateKey {
    /// Attached to _all_ content.
    /// This enables us to use the fastly "soft purge" for everything.
    All,
    /// For content that is static and should be invalidated every time we deploy a new
    /// version of docs.rs.
    Static,
    /// On all OpenGraph images, to purge them after changing their design.
    OgImage,
    /// For content that should be invalidated when anything in the crate changes.
    Crate(KrateName),
}

impl Display for SurrogateKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::All => f.write_str("all"),
            Self::Static => f.write_str("static"),
            Self::OgImage => f.write_str("og-image"),
            Self::Crate(name) => write!(f, "crate:{name}"),
        }
    }
}

impl FromStr for SurrogateKey {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "all" => Ok(Self::All),
            "static" => Ok(Self::Static),
            "og-image" => Ok(Self::OgImage),
            _ => {
                let Some(name) = s.strip_prefix("crate:") else {
                    bail!(
                        "unknown surrogate key {s:?}, expected all, static, og-image or crate:{{name}}"
                    );
                };
                Ok(Self::Crate(name.parse()?))
            }
        }
    }
}

impl From<KrateName> for SurrogateKey {
    fn from(value: KrateName) -> Self {
        Self::Crate(value)
    }
}

/// A full Fastly Surrogate-Key header, containing zero or more keys.
#[derive(Debug, PartialEq, Clone, Default)]
pub struct SurrogateKeys(BTreeSet<SurrogateKey>);

impl IntoIterator for SurrogateKeys {
    type Item = SurrogateKey;
    type IntoIter = <BTreeSet<SurrogateKey> as IntoIterator>::IntoIter;

    fn into_iter(self) -> Self::IntoIter {
        self.0.into_iter()
    }
}

impl From<SurrogateKey> for SurrogateKeys {
    fn from(key: SurrogateKey) -> Self {
        SurrogateKeys(BTreeSet::from_iter(vec![key]))
    }
}

impl From<KrateName> for SurrogateKeys {
    fn from(name: KrateName) -> Self {
        SurrogateKey::from(name).into()
    }
}

impl From<&KrateName> for SurrogateKeys {
    fn from(name: &KrateName) -> Self {
        SurrogateKey::from(name.clone()).into()
    }
}

impl Display for SurrogateKeys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0.iter().format(" "))
    }
}

impl Header for SurrogateKeys {
    fn name() -> &'static http::HeaderName {
        &SURROGATE_KEY
    }

    fn decode<'i, I>(values: &mut I) -> Result<Self, headers::Error>
    where
        Self: Sized,
        I: Iterator<Item = &'i http::HeaderValue>,
    {
        let Some(value) = values.next() else {
            return Err(headers::Error::invalid());
        };

        let Ok(value) = value.to_str() else {
            return Err(headers::Error::invalid());
        };

        let keys = value
            .split(' ')
            .map(SurrogateKey::from_str)
            .collect::<Result<BTreeSet<_>, _>>()
            .map_err(|_| headers::Error::invalid())?;

        Ok(SurrogateKeys(keys))
    }

    fn encode<E: Extend<http::HeaderValue>>(&self, values: &mut E) {
        let header_value: HeaderValue = self.to_string().parse().expect(
            "all keys only contain printable ASCII characters,
                  so after joining using spaces, the joined version must be valid too",
        );
        values.extend(iter::once(header_value))
    }
}

impl SurrogateKeys {
    pub fn new() -> Self {
        Self(BTreeSet::new())
    }

    // Build SurrogateKeys from an iterator, de-duplicating keys.
    // Takes only as many elements as would fit into the header,
    // then stops consuming the iterator.
    pub fn extend_until_full<I>(&mut self, iter: I)
    where
        I: IntoIterator<Item = SurrogateKey>,
    {
        // From the Fastly documentation:
        //
        // > [...] and the total length of the Surrogate-Key header may not
        // > exceed 16,384 bytes.
        //
        // https://www.fastly.com/documentation/reference/http/http-headers/Surrogate-Key/

        const MAX_LEN: u64 = 16_384;

        let mut current_key_size: u64 = self.encoded_len();

        self.0.extend(iter.into_iter().take_while(|key| {
            let key_size = key.to_string().len() as u64 + 1; // +1 for the space or terminator
            if current_key_size + key_size > MAX_LEN {
                false
            } else {
                current_key_size += key_size;
                true
            }
        }))
    }

    pub fn from_iter_until_full<I>(iter: I) -> Self
    where
        I: IntoIterator<Item = SurrogateKey>,
    {
        let mut keys = SurrogateKeys::new();
        keys.extend_until_full(iter);
        keys
    }

    pub fn try_extend<I>(&mut self, iter: I) -> anyhow::Result<()>
    where
        I: IntoIterator<Item = SurrogateKey>,
    {
        let mut iter = iter.into_iter().peekable();

        self.extend_until_full(&mut iter);

        if iter.peek().is_some() {
            bail!("adding surrogate key would exceed maximum header length of 16,384 bytes");
        }

        Ok(())
    }

    pub fn try_from_iter<I>(iter: I) -> anyhow::Result<Self>
    where
        I: IntoIterator<Item = SurrogateKey>,
    {
        let mut keys = SurrogateKeys::new();
        keys.try_extend(iter)?;
        Ok(keys)
    }

    pub fn encoded_len(&self) -> u64 {
        self.0
            .iter()
            .map(|k| (k.to_string().len() + 1) as u64)
            .sum::<u64>()
    }

    pub fn key_count(&self) -> usize {
        self.0.len()
    }
}

#[cfg(feature = "testing")]
impl FromStr for SurrogateKeys {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let keys = s
            .split(' ')
            .map(SurrogateKey::from_str)
            .collect::<Result<BTreeSet<_>, _>>()?;
        Ok(SurrogateKeys(keys))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{test_typed_decode, test_typed_encode};
    use std::ops::RangeInclusive;
    use test_case::test_case;

    fn krate(name: &str) -> SurrogateKey {
        SurrogateKey::Crate(name.parse().unwrap())
    }

    #[test]
    fn test_keys_dont_overlap() {
        let longest_name = "x".repeat(64);
        let keys = [
            SurrogateKey::All,
            SurrogateKey::Static,
            SurrogateKey::OgImage,
            krate("all"),
            krate("static"),
            krate("og-image"),
            krate("crate"),
            krate("crate-all"),
            krate("some-crate"),
            krate("some_crate"),
            krate(&longest_name),
        ];

        for key in &keys {
            // no wildcard, so a new variant fails to compile here:
            // add samples for it above, including ones that look like other keys.
            match key {
                SurrogateKey::All
                | SurrogateKey::Static
                | SurrogateKey::OgImage
                | SurrogateKey::Crate(_) => {}
            }

            let rendered = key.to_string();
            // when every key can be parsed back, no two keys can share the same string.
            assert_eq!(&rendered.parse::<SurrogateKey>().unwrap(), key);
        }

        assert!(keys.iter().map(|key| key.to_string()).all_unique());
    }

    #[test_case(SurrogateKey::All)]
    #[test_case(SurrogateKey::Static)]
    #[test_case(SurrogateKey::OgImage)]
    #[test_case(krate("a"); "single character")]
    #[test_case(krate("serde"); "simple")]
    #[test_case(krate("Inflector"); "upper case")]
    #[test_case(krate("tokio-util"); "dash")]
    #[test_case(krate("proc_macro2"); "underscore and digit")]
    #[test_case(krate(&"x".repeat(64)); "longest name")]
    fn test_key_is_allowed_by_fastly(key: SurrogateKey) {
        // From the Fastly documentation:
        //
        // > Surrogate keys must contain only printable ASCII characters
        // > (those between 0x21 and 0x7E, inclusive).
        // > Any invalid keys will be ignored.
        // > Individual keys are limited to 1024 bytes in length [...]
        //
        // https://www.fastly.com/documentation/reference/http/http-headers/Surrogate-Key/
        let rendered = key.to_string();
        assert!(!rendered.is_empty());
        assert!(rendered.len() <= 1024);
        assert!(rendered.bytes().all(|b| (0x21..=0x7E).contains(&b)));

        // the header we send contains exactly this key
        assert_eq!(test_typed_encode(SurrogateKeys::from(key)), rendered);
    }

    #[test_case(""; "empty")]
    #[test_case(" "; "space")]
    #[test_case("\n"; "newline")]
    #[test_case("something"; "unknown")]
    #[test_case("docs-rs-static"; "old static key")]
    #[test_case("crate-some-crate"; "old crate key")]
    #[test_case("crate:"; "empty crate name")]
    #[test_case("crate:some:crate"; "invalid crate name")]
    fn test_parse_surrogate_key_err(input: &str) {
        assert!(SurrogateKey::from_str(input).is_err());
    }

    #[test]
    fn test_encode() {
        assert_eq!(
            test_typed_encode(SurrogateKeys::from_iter_until_full([
                krate("key-2"),
                krate("key-1"),
                // this key is duplicate, should be removed
                krate("key-2"),
                SurrogateKey::All,
            ])),
            "all crate:key-1 crate:key-2"
        );
    }

    #[test]
    fn test_decode() -> anyhow::Result<()> {
        assert_eq!(
            test_typed_decode::<SurrogateKeys, _>("crate:key-1 crate:key-2 crate:key-2")?.unwrap(),
            SurrogateKeys::from_iter_until_full([krate("key-2"), krate("key-1")]),
        );

        Ok(())
    }

    #[test_case('0'..='9'; "numbers")]
    #[test_case('a'..='z'; "lower case")]
    #[test_case('A'..='Z'; "upper case")]
    fn test_from_krate_name(range: RangeInclusive<char>) {
        // ensure that the valid character range for crate names also fits
        // into surrogate keys, and header values.
        for ch in range {
            let name = format!("k{}", ch);
            let krate_name: KrateName = name.parse().unwrap();
            let surrogate_key: SurrogateKey = krate_name.into();
            assert_eq!(surrogate_key.to_string(), format!("crate:{name}"));
            assert!(HeaderValue::from_str(&surrogate_key.to_string()).is_ok());
        }
    }

    #[test]
    fn test_try_from_iter_checks_full_length() -> anyhow::Result<()> {
        let mut it = (0..10_000).map(|n| krate(&format!("key-{n}")));

        let first_key = SurrogateKeys::from_iter_until_full(&mut it);
        assert_eq!(first_key.encoded_len(), 16380); // < the max length of 16384

        // elements remaining in the iterator
        assert_eq!(it.count(), 8833);

        Ok(())
    }
}
