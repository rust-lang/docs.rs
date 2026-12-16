# docs.rs

> docs.rs builds and hosts the API documentation of every crate published on
> crates.io, the Rust package registry. Documentation is available as rustdoc
> HTML pages, as rustdoc JSON, and as ZIP archives. For programmatic access,
> prefer rustdoc JSON over the HTML pages.

### Data sources

- Rustdoc JSON: `https://docs.rs/crate/{name}/{version}/json`. The full
  documentation of one crate version as structured JSON: modules, items,
  signatures, trait implementations and doc comments. Compressed with zstd by
  default; add `.gz` for gzip (`/json.gz`). `{version}` can be an exact version,
  `latest`, or a semver requirement such as `~4`. For a target other than the
  default, use `/crate/{name}/{version}/{target}/json`. Releases built before
  2025-05-23 may return 404 until docs.rs has rebuilt them.
- Documentation archive: `https://docs.rs/crate/{name}/{version}/download`. A
  ZIP file with the rustdoc HTML output of all targets of one crate version.
- HTML pages: `https://docs.rs/{name}/{version}/` redirects to the documentation
  root of a crate, `https://docs.rs/{name}/{version}/{lib_name}/`. `{lib_name}`
  is the name of the crate's library target, usually the crate name with `-`
  replaced by `_`, for example `https://docs.rs/tokio-util/latest/tokio_util/`.
  There is one page per item, and `all.html` in the documentation root lists
  every item of the crate.
- Build status: `https://docs.rs/crate/{name}/{version}/status.json`. Whether
  the documentation of a version built successfully, with the exact crate name
  and version that were matched.
- Crate metadata, versions, dependencies and source code: crates.io, see
  `https://crates.io/data-access`.

### Which source to use

- Signatures, items, trait implementations or doc comments of a crate: rustdoc
  JSON
- A single item that a user asked about: its HTML page, or rustdoc JSON when you
  need more than a few items
- Documentation of many crates or versions: rustdoc JSON or the documentation
  archive, one download per crate version. Do not crawl the HTML pages.
- Whether a version has documentation: build status
- Versions, features or dependencies of a crate: crates.io sparse index
- Source code of a crate: crates.io crate files

### Rustdoc JSON format

The rustdoc JSON format is not stable and changes between Rust releases. Each
file has a `format_version` field. Older releases on docs.rs can have older
format versions, so check `format_version` before parsing. A specific format
version is available at
`https://docs.rs/crate/{name}/{version}/json/{format_version}`, if docs.rs has
built it. The format has no written specification: its schema is the
[rustdoc-types](https://docs.rs/rustdoc-types) crate, whose documented types
describe every field, and whose `FORMAT_VERSION` constant says which format
version a crate release reads.

### Usage

docs.rs is run by the Rust project on a small number of servers. Downloads and
documentation pages are served from a CDN.

- `latest` URLs serve the latest version directly. Semver URLs such as `~4` are
  redirects to the matching exact version, so follow redirects.
- Do not crawl the HTML pages to collect documentation in bulk. Download rustdoc
  JSON or the documentation archive instead.
- When you write a script or tool that downloads from docs.rs, send a
  `User-Agent` header that names the tool and gives contact information, for
  example `my_tool (https://example.com/my_tool)`. docs.rs logs the `User-Agent`
  to tell well-behaved clients apart from abusive ones, and to contact the
  operator if a client causes problems.

## Reference

- [Rustdoc JSON](https://docs.rs/about/rustdoc-json): download URLs and format
  versions
- [rustdoc-types](https://docs.rs/rustdoc-types/latest/rustdoc_types/): the
  rustdoc JSON schema, as Rust types
- [Rustdoc JSON output](https://doc.rust-lang.org/nightly/rustdoc/unstable-features.html#json-output):
  how to generate rustdoc JSON with `--output-format json`
- [Documentation download](https://docs.rs/about/download): archive contents and
  caveats
- [Shorthand URLs](https://docs.rs/about/redirections): semver and `latest` URLs
- [Metadata](https://docs.rs/about/metadata): how crate authors configure their
  docs.rs builds
- [Builds](https://docs.rs/about/builds): the docs.rs build environment and its
  limits

## Contact

- [docs.rs on GitHub](https://github.com/rust-lang/docs.rs): issues and
  questions
- [docs.rs on Zulip](https://rust-lang.zulipchat.com/#narrow/stream/356853-t-docs-rs):
  the docs.rs team's channel
