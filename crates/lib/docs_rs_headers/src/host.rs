use headers::Host;
use http::uri::Authority;

pub trait HostExt {
    /// Panics when `host` isn't a valid authority, like `Authority::from_static`.
    fn from_static(host: &'static str) -> Self;
}

impl HostExt for Host {
    fn from_static(host: &'static str) -> Self {
        Authority::from_static(host).into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::test_typed_encode;

    #[test]
    fn from_static() {
        assert_eq!(
            test_typed_encode(Host::from_static("krate.docs.rs:3000")),
            "krate.docs.rs:3000"
        );
    }
}
