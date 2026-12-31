# Crate Subdomains

Rustdoc output may contain HTML, CSS and JavaScript provided by the crate
author. Serving each crate's documentation from its own subdomain
(`<crate>.docs.rs`) keeps that content from reaching docs.rs itself or other
crates.

## Current state

- The apex domain (`docs.rs`) is the default and serves everything, as before.
- Crate subdomains can be used, but nothing links to them, and they are hidden
  from search engines (`robots.txt` disallows everything, every response has
  `X-Robots-Tag: noindex, nofollow, noarchive`).
- The protection only takes effect once rustdoc URLs on the apex redirect to the
  crate subdomain, and the apex serves no content from doc archives at all.

The subdomain label is the crate name with `_` replaced by `-`, because host
names can't contain `_`. Crate subdomains are only enabled when
`DOCSRS_APEX_URL` is set (e.g. `https://docs.rs`); absolute links are built from
it. Without it, every host is served by the apex router and all links stay
relative.

## Why the content can't escape the subdomain

Each crate subdomain is its own origin. JavaScript from a crate's docs can't
read or change the DOM, storage or responses of the apex or of other crates, and
can't register service workers for them.

This holds as long as these rules are followed:

- The apex never embeds, frames or fetches anything from a crate subdomain. Data
  only flows from the apex to subdomains.
- Crate subdomains only serve what rustdoc's stored HTML needs, or what only
  works on the same origin: rustdoc pages and their redirects,
  `/-/rustdoc.static/`, `robots.txt`, `favicon.ico`, storage-change detection
  and target redirects. Everything else is fetched from or linked to the apex.
- Responses that crate subdomains may read cross-origin (CORS) contain only
  public data, and never allow credentials (`Access-Control-Allow-Credentials`).
  - static assets: any origin.
  - partials (alerts, abnormalities, crate warnings, the crate details and
    platforms menus): only our crate subdomains, with `Vary: Origin`.
- The crate details and platforms menus link to the crate's subdomain when a
  crate subdomain requests them (`Origin`). A page can't forge `Origin`, and
  other clients only get the same public content.
- Content generated from user data on the apex (source view, READMEs) stays
  escaped or sanitized.

## Remaining issue: one site for all subdomains

`krate.docs.rs` and `docs.rs` are different origins, but the same _site_.
JavaScript on a crate subdomain can still:

- set cookies for all of `docs.rs` (`Domain=docs.rs`), which are then sent to
  the apex and to every other crate. Since docs.rs only uses cookies for the
  last closed alert and the rustdoc settings, this is harmless today, except for
  a "cookie bomb": enough large cookies make every request of that user to
  docs.rs fail until the cookies are deleted. All of these cookies can be
  overwritten by crate code, so their values must be validated. The web server
  must never use them to render cached pages.
- make requests to the apex that count as same-site, so `SameSite` cookies don't
  help. This would matter if docs.rs ever used cookies for logins.
- share the browser's HTTP cache with the apex and other crates, which allows
  timing probes, e.g. to guess which crates a user has visited.

### Options to close it

Adding the subdomain's parent to the
[Public Suffix List](https://publicsuffix.org) makes browsers treat each crate
subdomain as its own site: no shared cookies, separate caches, `SameSite`
applies. Entries are added through a pull request to `publicsuffix/list` and
reach users with browser releases, which takes months. They are very hard to
remove again. Older clients still treat everything as one site, so this is
defense in depth on top of the origin isolation.

| Layout                                                     | Remarks                                                                                   |
| ---------------------------------------------------------- | ----------------------------------------------------------------------------------------- |
| `docs.rs` on the list, crates at `*.docs.rs`               | Current URLs. The apex keeps working, but becomes a public suffix itself.                 |
| `crates.docs.rs` on the list, crates at `*.crates.docs.rs` | Apex unaffected, longer URLs, subdomains live below a separate domain.                    |
| a separate domain on the list                              | Cleanest separation (like `githubusercontent.com`), crate URLs no longer mention docs.rs. |

#### `docs.rs` itself on the list, or a separate domain?

Most platforms only host user content on the listed domain, and redirect its
root to their main site (e.g. `github.io`, `readthedocs.io`, `netlify.app`).
Serving a site from the listed domain itself works too, but is less common (e.g.
`codeberg.page`, `js.org`, and `hexdocs.pm` once it is listed). For `docs.rs` it
would mean:

- **Cookies**: the apex can still set cookies
  [for itself](https://www.rfc-editor.org/rfc/rfc6265#section-5.3), but not
  share them with crate subdomains. Neocities
  [decided against the list](https://github.com/publicsuffix/list/pull/223)
  because they were not sure about this. In Chrome, cookies and `localStorage`
  work on `codeberg.page`; other browsers are not tested.
- **Email**: `docs.rs` receives email. DMARC implementations that use the list
  [might not accept](https://github.com/publicsuffix/list/pull/223#issuecomment-3870250348)
  a policy for a listed domain.
- **Certificates**: Let's Encrypt
  [ignores](https://community.letsencrypt.org/t/what-happens-to-existing-wildcard-cert-when-domain-is-added-to-public-suffix-list/172552)
  the part of the list we would be in, so a wildcard certificate stays possible.
- **Blocking**: search engines and filters
  [can block](https://github.com/publicsuffix/list/pull/223#issuecomment-3865123083)
  a single crate subdomain instead of all of `docs.rs`.

Listing `docs.rs` itself is the preferred option: it keeps the short URLs that
people know, and still allows a login later.

The URL layout has to be decided before crate subdomains become public; the list
entry itself can follow later.

#### If docs.rs gets a login

There are no plans for a login yet. If we add one, we would probably reuse the
crates.io accounts instead of having our own.

This also works with `docs.rs` on the list. `crates.io` is a different site
already, so its session cookie never reaches `docs.rs`, with or without the
list. The login has to be a redirect instead (like OAuth):

1. `docs.rs` redirects to `crates.io`, where the user logs in and approves.
2. `crates.io` redirects back to `docs.rs` with a one-time code.
3. `docs.rs` exchanges the code for the user's identity, and sets its own
   session cookie, only for `docs.rs` itself. A listed domain can still do that.

The list even helps: crate subdomains can't set cookies for `docs.rs` anymore,
and `SameSite` applies to their requests. They also can't show who is logged in,
which would be the same with a separate domain.

What we would need:

- crates.io has to offer such a login, which it doesn't today. Logging in with
  GitHub directly is only a partial alternative, since crates.io
  [might support other identity providers](https://github.com/rust-lang/crates.io/issues/10611)
  in the future.
- crates.io may only redirect back to one exact URL on `docs.rs`, never to
  `*.docs.rs`. Otherwise a crate could receive the code.
- docs.rs only gets the identity, no permission to publish.
- no crate content on the apex anymore, otherwise its JavaScript could act as
  the logged-in user.
- the list entry long before the login, so that it has reached the browsers.
- a `__Host-` cookie, which crate subdomains can't set even in browsers with an
  outdated list, and CSRF tokens.

What the list can't prevent is phishing: a crate can show a fake login page on
its subdomain, with an address that ends in `docs.rs`. But since the real login
happens on `crates.io`, there is no docs.rs password to steal. If we ever need a
stricter separation, moving the login to its own domain is easier than moving
the docs.

## How other platforms do it

- **Hex** (Elixir, Erlang) is the closest match: it moved its public docs from
  `hexdocs.pm/<package>` to `<package>.hexdocs.pm` in 2026, to
  [isolate packages instead of restricting what their docs can contain](https://hex.pm/blog/hexdocs-per-package-subdomains).
  The old URLs redirect permanently, the search stays on the apex, and `_` in
  package names becomes `-`. Some months after the move, they
  [requested](https://github.com/publicsuffix/list/pull/3813) to add
  `hexdocs.pm` itself to the Public Suffix List, because a package can still set
  cookies for all others (open as of December 2026). Unlike `docs.rs`,
  `hexdocs.pm` is not their main site: accounts and package pages are on
  `hex.pm`, and private docs, which need a login, moved to a third domain,
  `hexorgs.pm`.
- **Read the Docs** serves each project from `<project>.readthedocs.io`, a
  separate domain that is on the list.
- **GitHub Pages** moved to `<user>.github.io` in 2013, to
  [prevent cross-domain attacks on `github.com`](https://github.blog/news-insights/product-news/new-github-pages-domain-github-io/).
  `github.io` is on the list, like the domains of GitLab Pages, Codeberg Pages,
  Cloudflare Pages, Netlify and Vercel.

`pkg.go.dev` (Go), `javadoc.io` and `rubydoc.info` serve all packages from a
single host.

## Open questions and next steps

### Try crate subdomains, hidden from search engines

First on the new docs.rs staging environment, then the same on production:

- **DNS and TLS**: a wildcard record and a wildcard certificate for the
  subdomains of the environment's apex. Hosts that already exist below it must
  keep working.
- **CDN config**: accept the wildcard hosts, and always overwrite
  `X-Forwarded-Host` with the host the browser requested. A value sent by the
  client must never reach the web server, since it selects the crate and is part
  of the cache key. For the same reason, the web server must not be reachable
  without going through the CDN. Rate limits and bot rules have to cover the
  subdomains too.
- **`DOCSRS_APEX_URL`**: set it to the apex of the environment. Unsetting it
  disables crate subdomains again.
- **Purging**: check that purging a crate's surrogate key also removes the
  responses cached for its subdomain.
- **Logs and metrics**: make the requested host visible, to tell subdomain
  traffic apart.

### Make crate subdomains the official URLs

Before rustdoc URLs on the apex can redirect to crate subdomains:

- **URL layout and Public Suffix List**: confirm that we want `docs.rs` itself
  on the list, see above. Hex requested the same for its docs domain, so we can
  learn from their experience. The list also
  [requires](https://github.com/publicsuffix/list/blob/main/.github/pull_request_template.md)
  a page for abuse reports, `abuse@` and `security@` mailboxes, a `security.txt`
  ([#3056](https://github.com/rust-lang/docs.rs/issues/3056)) and a domain
  registration that is valid for at least two more years.
- **Crate names with 64 characters**: crates.io allows names of up to 64
  characters, but a DNS label can only have 63. These crates can't have a
  subdomain under their own name, and links to it (e.g. from the dependency list
  of another crate) don't resolve. They either stay on the apex, which then
  keeps serving content from their doc archives, or need a shortened label. As
  of December 2026 there are six:
  - `emu198x-peripheral-romantic-robot-sinclair-zx-spectrum-multiface`
  - `googleapis-tonic-google-cloud-saasaccelerator-management-logs-v1`
  - `googleapis-tonic-google-shopping-merchant-issueresolution-v1beta`
  - `cnbprobe_358115_001xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx`
  - `cnbprobe_361971_008xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx`
  - `cnbprobe_361971_027xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx`
- **Sitemaps**: ours only list `https://docs.rs/...` URLs. By the
  [protocol](https://www.sitemaps.org/protocol.html), a sitemap only lists URLs
  of a single host, so each crate subdomain would need its own small sitemap,
  linked from its `robots.txt`. Hex avoids that: its sitemap
  [keeps the apex URLs](https://github.com/hexpm/hexdocs/pull/117), and search
  engines follow the permanent redirects.
- **`robots.txt` and `noindex`**: crate subdomains need the rules of the apex
  instead of `Disallow: /`, and `noindex` only for versioned URLs, not for
  `/latest/`. Both have to change together: crawlers don't see `noindex` on
  pages that `robots.txt` blocks.
- **Redirects from the apex**: search engines only move their results to the new
  URLs with
  [permanent redirects](https://developers.google.com/search/docs/crawling-indexing/301-redirects),
  but browsers cache these, which makes a rollback hard. So start with temporary
  redirects, roll out in steps, then switch to permanent ones. They have to keep
  the query (e.g. `?search=`), and should lead to the final URL directly.
- **Cost of the redirects**: links between crates in already built docs point to
  `https://docs.rs/...`, so following one needs an additional redirect, and a
  new connection for each crate. The CDN cache for crate subdomains starts
  empty.
- **Archive content that stays on the apex**: rustdoc JSON and the zip download
  must stay downloads (`Content-Disposition: attachment`), so browsers never
  render them.

### Smaller follow-ups

- Redirect subdomains with `_` to the ones with `-`, instead of rejecting them.
  This might not be possible: for Hex, Fastly rejects hosts with `_` itself
  (421), because they don't match the wildcard certificate.
- `localStorage` is separate for each subdomain, so closed alerts and the
  rustdoc settings (e.g. the theme) are shared through cookies for all of
  `docs.rs`. These can be overwritten by crate code (see above). Once `docs.rs`
  is on the Public Suffix List, browsers don't share them anymore, and we need
  another way. New rustdoc settings have to be added to `sync-settings.js`.
- `/-/rustdoc.static/` is the same for all crates, but cached once per subdomain
  in the CDN. The Fastly WASM module could forward these requests to the apex.
- A nicer URL builder for links in the web server.
