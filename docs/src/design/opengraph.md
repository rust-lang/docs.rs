# OpenGraph tags and images

Issue: [#2861](https://github.com/rust-lang/docs.rs/issues/2861)

Rustdoc pages have OpenGraph tags, so a shared link shows the item, the crate, a
description and an image of the crate in chat and social clients.

Other pages, like `/crate/…`, have no tags. They could use the same image later.

## Title and description

| Page                 | `og:title`                            | `og:description`                  |
| -------------------- | ------------------------------------- | --------------------------------- |
| Documentation root   | `tokio 1.55.1`                        | from `Cargo.toml`, else rustdoc's |
| Items, modules, etc. | `Mutex in tokio::sync - tokio 1.55.1` | rustdoc's                         |
| Source files         | `mutex.rs - source - tokio 1.55.1`    | rustdoc's                         |

- **Title:** rustdoc's `<title>` without the `- Rust` suffix, plus the crate
  name and version. The version is part of the title because some clients don't
  show the description. `/latest/` URLs get no version: clients keep old
  previews, so it would go stale.
- **Description:** a copy of rustdoc's `<meta name="description">`. Slack and
  Beeper fall back to that tag on their own, but Discord ignores it as soon as
  there are other `og:` tags.
- **Documentation root:** rustdoc's description is often just the heading or the
  badges of the README, like "github crates-io docs-rs" for `syn`. That's why we
  prefer the one from `Cargo.toml`.

We read both values while streaming the page through `lol_html`, and write our
tags at the end of the `<head>`. If the page already has `og:` tags, for example
through `--html-in-header`, we don't add ours.

## Image

`/-/og-image/{name}` renders a PNG of the crate's latest release with
[`crates_io_og_image`](https://github.com/rust-lang/crates_io_og_image), the
library crates.io uses, and its docs.rs theme.

- **One image per crate,** for all versions, as on crates.io. One per release
  would be millions of images that differ in a few numbers.
- **Rendered on request, stored only in the CDN.** This needs no storage,
  background job or backfill. The response is tagged with the crate name, which
  the builder and the registry watcher already purge after builds and release
  changes. Crates without a latest release are a 404.
- **After changing the design,** purge all images with
  `docs_rs_admin cdn purge og-image`.
- **Light theme.** An image can't follow the reader's color scheme, and
  crates.io uses a light image too.
- **Users only, no teams,** in the owners, as on crates.io.
- **Avatars** are downloaded by the library. If one fails, we render again
  without any avatars and cache that image for a short time only.

`og:image` has to be absolute. Until `DOCSRS_APEX_URL` is set in production, we
fall back to `https://docs.rs`.

### Render time

Measured on a developer machine with 16 threads, using the benchmark for
`crates_io_og_image` with the docs.rs theme:

- **Rendering without avatars** takes about 10 ms per image. 16 images at once
  take about 30 ms.
- **The first image after a start** takes about 50 ms, since it also loads the
  fonts.
- **Avatar downloads** take most of the time: about 40 to 60 ms each, and the
  library downloads them one after another. In parallel, we estimate 50 to 100
  ms for all of them together, because only the slowest one counts.

So we expect about 60 to 110 ms for a typical image with parallel downloads. A
single slow download can still take much longer, we saw one with 400 ms.

### Fonts

| Font                            | Used for           | Where it comes from |
| ------------------------------- | ------------------ | ------------------- |
| Fira Sans Regular and Medium    | everything else    | `static/fonts/`     |
| Source Serif 4 Regular          | description        | `static/fonts/`     |
| Noto Sans CJK, Noto Color Emoji | CJK text and emoji | system packages     |

The library can't load the WOFF files we use on the website, so the OTF files
are there too. The system packages are part of the Docker image, and
[installed by hand](../infrastructure/legacy/deployment.md#system-packages) on
the legacy server. A missing font doesn't fail the render, but the library logs
a warning for every image.

## Known limits

- We don't limit how many images render at the same time, and avatar downloads
  have no time limit. We haven't measured either in production yet.
- One broken avatar removes all of them, until the library can skip single ones.
- A change of owners or avatars doesn't purge the image.
- Some clients store the preview when a message is written, so it never updates.
- Slack crops the image to a small square.
- Crate subdomains disallow all crawling, so clients that obey `robots.txt` show
  no preview for them.

## Alternatives

- **Render in the build and store on S3,** like crates.io. The load would be
  more predictable, but it needs storage, a backfill and re-rendering on
  changes. It's possible later behind the same URL.
- **Link to the crates.io image.** No rendering and far fewer dependencies, but
  it shows crates.io's branding, and has no documentation size.
