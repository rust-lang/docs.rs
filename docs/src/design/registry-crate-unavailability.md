# Registry Crate Unavailability (RFC 4016)

This document explains how docs.rs handles `availability` registry index field
changes as specified in [RFC 4016](https://github.com/rust-lang/rfcs/pull/4016).

## Overview

`availability` is a mutable field that is used to indicate when
an index entry's bytes are no longer available. It currently has two statuses:
- `available` (equivalent to absent, `null`, or `"available`"): bytes are available
and the crate can be resolved normally.
- `unavailable` (equivalent to `unavailable` or any unknown value): bytes are no longer
available and the crate should not be resolved.

It is primarily used for malware redactions, but also may be used for reasons like DMCA takedowns.
Built documentation contain crates' source code, along with other artifacts derived from crates'
source code. So, serving them would undo the unavailability guarantee of the feature.

Per the RFC, if a version becomes unavailable, docs.rs must redact its built documentation
and any other crate-provided data, leaving only an indicator that it is unavailable, with
a pointer to its crates.io page. If docs.rs first sees a version already set to `unavailable`, it should skip
building documentation but still generate the placeholder page indicating unavailable staus.

Meanwhile, because `availability` field is mutable, the version might later be restored to an `available`
state. In this case, docs.rs should restore its documentation to its original state, or build
the documentation fresh if not yet stored.

## Scope

### Definitions

- "hide": mark a version unavailable in docs.rs's database, and remove it from the build queue. The web server then serves only a placeholder for it.
- "restore": clear the unavailable marker, and queue a build if the version never built
successfully.
- "purge": tell the CDN to drop its cached copies of the version's pages and files, and of the crate's pages that list it.
- "delete": the closest existing equivalent to "hide". When a version, or entire crate, is deleted from the index, docs.rs deletes its database rows, stored artifact, and purges its cached pages. Requests for it then return 404 or redirect to a different matching verison.

### Goals

- If docs.rs sees an unavailable version, no build is triggered. For already-built versions, docs.rs doesn't serve any of their docs, source, or derived files.
- Unavailable versions show a placeholder page with a status badge and a link to crates.io for more information.
- Restored versions will serve any fresh docs again without a rebuild. If they have never been successfully built, they are built fresh.
- Hides and restores are at least as reliable as present-day deletes. As part of this work, we will tactically improve reliability that also benefits deletes if it does not add significant complexity.
- New unavailable handling will not meaningfully stall or slow docs.rs handling for other operations.

### Non-goals

- Showing why a version is unavailable. docs.rs just links to crates.io. This could change in the future if the index started to show the availability reason.
- A docs.rs-specific takedown workflow. docs.rs mirrors avilability from the crates.io index. Admins retain the ability to manually delete versions via existing operational processes.
- An event feed from crates.io. This design only covers the current polling implementation.

## Guarantees

- The watcher will apply a hide or restore on the poll that sees that change, ~within a minute. While the consistency check is running, or other reasons for a locked database row, the change will instead run on the subsequent poll.
- After a successful hide, the web server only serves the placeholder page, and the CDN does not cache any pre-unavailable version pages or static files.
- If a change fails, the watcher will log an error that reaches docs.rs alert channels. The consistency check will then finish the operation on its daily run, unless an operator intervenes sooner.
  - Today, the consistency check is not scheduled run on the legacy infrastructure. An early implementation task will be to add a cronjob for the task.

The following pre-existing gaps remain unaddressed, and also affect deletes:
- If a purge fails after client-side retries, pages are cached until the next cache purge (with an alert sent to docs.rs operations channels)
- Old S3 object versions and database backups retain removed files, though they are not served to users

## Prerequisites

- `crates-index` (for the consistency check) and `crates-index-diff` (for the watcher) propagate the `availability` field state.
- `crates-index-diff` only generates one change event even if multiple states change (eg, new version, yanked, availability)

## Data model

- `releases` table adds an `availability` column which holds a status string, or `NULL` when available (meaning explicitly `"available"` on the index, or null/unset). The status string is shown literally (with escaping) in the placeholder badge on unavailable pages.
- Unavailable releases get a row even if never built; the watcher creates it directly if not existing.
- Only the watcher and consistency check ever write to the `availability` column. The builder ignores it.

## Hide and restore

The watcher runs the following operations whenever it sees a change to `availability` (including a freshly created version set to `unavailable`). The daily consistency check also runs them for any version whose `availability` column disagrees with the index, or that is unavailable and has no `releases` row.

A hide's steps:

1. Create the version's `releases` row if it doesn't exist.
2. Set the `availability` column, and update the crate's latest version, in a single transaction.
3. Don't queue a new build. Instead, remove any existing entries for the version in the build queue (ignoring any already-running builds)[^1].
4. Purge the crate tag and the version's tag.[^2]

A restore's steps:

1. If the version was never successfully built, queue a low-priority build, if one is not already queued.[^3]
2. Clear the `availability` column, and update the crate's latest version using `update_latest_version_id`, in a single transaction.
3. Purge the crate tag and the version's tag.

Bonus: A delete's steps:
1. Same as before
2. When purging, also purge the version's tag (or for a crate-wide delete, the tag for all versions).

[^1]: We prevent races when hiding versions with already-running builds by guaranteeing that it has a row in `releases` with the `availability` column set. The builder will never touch that column. This means that even if docs are built, the webserver will refrain from serving them. This means that the watcher can purge immediately and continue without waiting on the build, avoiding stalling other changes.
[^2]: Version tags are a new addition, see [Per-version CDN cache tag](#per-version-cdn-cache-tag).
[^3]: Restore-triggered builds fire their own purge, like all builds, so the watcher can purge immediately, without waiting for the build to finish.

## Web server

- The crate's page (`/crate/{name}/{version}`) becomes the placeholder. It includes name, version, availability status badge, and a link to the version's crates.io page.
- Every other route of an unavailable version redirects redirects to its placeholder page showing availability status. Other assets, such as rustdoc JSON or static files, return 404.
- `status.json` will return `doc_status: false`, so crates.io won't link to the docs.
- "Latest" links and 
- `status.json` reports `doc_status: false`, so crates.io stops linking to
  the docs.
- "Latest" and and semver-matching redirects skip unavailable versions, similar to yanked versions
- The crate's version list and search pages include the unavailable status badge, taking precedence over yanked. The badge is not displayed on other multi-version views, similar to yanked (recent, feed, and owner pages).

## Per-version CDN cache tag

rustdoc's static files (search index, source file lists, sidebar item lists, impl listings, and images) have a one-year CDN cache policy. They don't have the crate-scoped cache tag, so they aren't purged by existing workflows.

This is because, unlike most doc page HTML, they do not contain references to other versions, and rarely change. Because they can be fairly large (particularly the search index), docs.rs would rather avoid unnecessarily purging them on every build for a crate.

But, this leaves a hole for deletes and hides, particularly for DMCA takedowns. For example, `type.impl` assets could contain method docs and potentially code samples.

We can cheaply close this hole by associating a per-version cache tag with all static files. Hides, restores, and deletes purge it along with the crate tag. This does not add significant code complexity (one new tag creation, one new tag purge, in existing flows).

We have no plans to backfill historical static assets with the tag. This means that static files associated with already-built versions will not have the tag, and will continue to be cached for up to a year despite hides or deletes.

## Resilience improvements

Beyond the per-version cache tag, we can take this opportunity to close a few holes that impact existing operations, particularly deletes:

- The consistency check now purge the CDN for every repair it makes, including delete/yank fixes (and availability repairs).
- The consistency check's failures log as errors, so they reach docs.rs alerting channels.
- Fastly calls have a request timeout to avoid stalling the watcher or builder.

## Alternatives considered

- Store availability status in its own table, keyed on crate name and version
  - Forces a join for any query that checks visibility
- Delete a version's docs when it becomes unavailable, then rebuild them after restore
  - Storage is cheap; builds are expensive. If there is a bulk restore, for example after an account freeze is lifted, it could stall out the rebuild queue.
  - Restoring them depends on a rebuild, and old crates might no longer build with the current toolchain.
  - If we start to care about having no storage whatsoever, we could, but this is a gap that cuts across crates.io and docs.rs already (since we only use delete markers rather than hard deletes). I imagine that we would mostly want this for eg GDPR hard deletes, rather than unavailable crates, anyway, so somewhat separate scope.
- Have the builder check availability before it builds
  - We could, but it doesn't buy us very much, since we are already guarding against serving built docs.
  - It doesn't seem worth the added code complexity to cover a rare/harmless case.
- Store a boolean for `availability` column
  - RFC 4016 intentionally leaves open the possibility of future statuses beyond "unavailable", so the boolean would be lossy in showing those statuses.

## Future work

- Handle cases for deletes and hides where the database is successfully updated, but the purge failed. Today, our daily consistency check only repairs differences between the index and our database, so a successful database write but a failed purge is not handled. We could for instance add a short log of recent hides and deletes that the consistency check always purges.
- One could imagine a more resilient retry workflow for failed watcher changes, where they are retried on subsequent polls. This was deferred because it requires new machinery such as cross-poll retry tracking and goes beyond the "narrow tactical improvements to existing delete workflows" goal.
- In the consistency check, avoid deleting crates on index parse failures. Today, `crates-index` skips the entire crate file if it sees a line it can't parse, which looks like a crate-wide deletes to us. `crates-index` could instead report the failure, and we could skip reparing that crate in favor of logging an error and alerting on it.
- In the watcher, avoid poison pills from bad index lines. Currently, `crates-index-diff` errors out on the first unparseable line, so each poll fails at that line, making no forward progress until we get a "no successful docs.rs builds in the last hour" alert. `crates-index-diff` could instead report the failure and continue, and the watcher could continue and log an error.
