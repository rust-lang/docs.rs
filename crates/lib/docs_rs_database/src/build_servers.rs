use anyhow::Result;
use docs_rs_types::{ByteSize, RustcVersion};
use jiff::{SignedDuration, Timestamp};
use jiff_sqlx::ToSqlx as _;
use url::Url;

/// What a build server reports about itself, as listed on the builds page.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
pub struct BuildServerReport {
    #[builder(start_fn, into)]
    pub name: String,
    pub rustc_version: RustcVersion,
    /// The sandbox image, with its registry digest when it has one.
    #[builder(into)]
    pub sandbox_image: Option<String>,
    /// The git commit the sandbox image was built from, from its OCI labels.
    #[builder(into)]
    pub sandbox_image_revision: Option<String>,
    /// The repository URL of the sandbox image, from its OCI labels.
    #[builder(into)]
    pub sandbox_image_repository: Option<String>,
    /// The server leaves crates that need more memory than this in the queue.
    pub max_build_memory: Option<ByteSize>,
    /// When the build server was last known to be alive.
    #[builder(default = Timestamp::now())]
    pub last_ping: Timestamp,
}

use build_server_report_builder::{IsComplete, State};
impl<S: State> BuildServerReportBuilder<S> {
    pub async fn send(self, conn: &mut sqlx::PgConnection) -> Result<()>
    where
        S: IsComplete,
    {
        self.build().send(conn).await
    }
}

impl BuildServerReport {
    /// A report with `last_ping` set to now.
    pub fn new(
        name: impl Into<String>,
        rustc_version: RustcVersion,
        sandbox_image: Option<String>,
    ) -> Self {
        Self::builder(name)
            .rustc_version(rustc_version)
            .maybe_sandbox_image(sandbox_image)
            .build()
    }

    /// `linux@sha256:61361fe0a1c2`: last path segment of the image, digest cut to 12 chars.
    pub fn short_sandbox_image(&self) -> Option<String> {
        let image = self.sandbox_image.as_deref()?;
        let image = image.rsplit('/').next().unwrap_or(image);
        Some(match image.split_once("@sha256:") {
            Some((name, digest)) => {
                format!("{name}@sha256:{}", digest.get(..12).unwrap_or(digest))
            }
            None => image.to_owned(),
        })
    }

    /// The revision / SHA of the commit of the sandbox image was built from.
    pub fn sandbox_image_revision(&self) -> Option<&str> {
        let revision = self.sandbox_image_revision.as_deref()?;
        if revision.is_empty() || !revision.chars().all(|c| c.is_ascii_hexdigit()) {
            return None;
        }
        Some(revision)
    }

    /// The first 7 characters of the commit the sandbox image was built from.
    pub fn sandbox_image_revision_short(&self) -> Option<&str> {
        let revision = self.sandbox_image_revision()?;
        Some(revision.get(..7).unwrap_or(revision))
    }

    /// Link to the commit the sandbox image was built from, on GitHub.
    ///
    /// The repository comes from an image label and the link format is GitHub's, so other
    /// hosts get no link.
    pub fn sandbox_image_commit_url(&self) -> Option<Url> {
        let revision = self.sandbox_image_revision()?;
        let mut url = Url::parse(self.sandbox_image_repository.as_deref()?).ok()?;

        if url.scheme() != "https"
            || url.host_str() != Some("github.com")
            || !url.username().is_empty()
            || url.port().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return None;
        }

        let mut segments: Vec<_> = url
            .path_segments()?
            .filter(|segment| !segment.is_empty())
            .collect();
        let [_owner, repo] = segments.as_mut_slice() else {
            return None;
        };
        *repo = repo.strip_suffix(".git").unwrap_or(repo);
        if repo.is_empty() {
            return None;
        }
        segments.extend(["commit", revision]);

        let path = segments.join("/");
        url.set_path(&path);
        Some(url)
    }

    /// Store this report, creating the build server's row if needed.
    ///
    /// `last_ping` is written as it is, [`Self::ping`] uses the database's time.
    pub async fn send(&self, conn: &mut sqlx::PgConnection) -> Result<()> {
        sqlx::query!(
            "INSERT INTO build_servers (
                 name, rustc_version, sandbox_image,
                 sandbox_image_revision, sandbox_image_repository, last_ping,
                 max_build_memory_bytes
             )
             VALUES ($1, $2, $3, $4, $5, $6, $7)
             ON CONFLICT (name) DO UPDATE
             SET rustc_version = $2, sandbox_image = $3,
                 sandbox_image_revision = $4, sandbox_image_repository = $5,
                 last_ping = $6, max_build_memory_bytes = $7",
            self.name,
            &self.rustc_version as _,
            self.sandbox_image,
            self.sandbox_image_revision,
            self.sandbox_image_repository,
            self.last_ping.to_sqlx(),
            self.max_build_memory as _,
        )
        .execute(conn)
        .await?;
        Ok(())
    }

    /// The stored report of the build server `name`, however old.
    #[cfg(any(test, feature = "testing"))]
    pub async fn fetch(conn: &mut sqlx::PgConnection, name: &str) -> Result<Option<Self>> {
        Ok(sqlx::query_as!(
            Self,
            r#"SELECT
                   name,
                   rustc_version as "rustc_version: RustcVersion",
                   sandbox_image,
                   sandbox_image_revision,
                   sandbox_image_repository,
                   max_build_memory_bytes as "max_build_memory: ByteSize",
                   last_ping as "last_ping: jiff_sqlx::Timestamp"
               FROM build_servers
               WHERE name = $1"#,
            name,
        )
        .fetch_optional(conn)
        .await?)
    }

    /// Remove the build server `name`, returns whether it existed.
    #[cfg(any(test, feature = "testing"))]
    pub async fn delete(conn: &mut sqlx::PgConnection, name: &str) -> Result<bool> {
        Ok(
            sqlx::query!("DELETE FROM build_servers WHERE name = $1", name)
                .execute(conn)
                .await?
                .rows_affected()
                > 0,
        )
    }

    /// Mark the build server `name` as alive.
    ///
    /// Returns whether its row exists. A missing row is only recreated by [`Self::send`].
    pub async fn ping(conn: &mut sqlx::PgConnection, name: &str) -> Result<bool> {
        let result = sqlx::query!(
            "UPDATE build_servers SET last_ping = NOW() WHERE name = $1",
            name
        )
        .execute(conn)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    /// All build servers, by name, however old their last ping is.
    pub async fn list_all(conn: &mut sqlx::PgConnection) -> Result<Vec<Self>> {
        Ok(sqlx::query_as!(
            Self,
            r#"SELECT
                   name,
                   rustc_version as "rustc_version: RustcVersion",
                   sandbox_image,
                   sandbox_image_revision,
                   sandbox_image_repository,
                   max_build_memory_bytes as "max_build_memory: ByteSize",
                   last_ping as "last_ping: jiff_sqlx::Timestamp"
               FROM build_servers
               ORDER BY name"#
        )
        .fetch_all(conn)
        .await?)
    }

    /// Build servers that pinged in the last 15 minutes, by name.
    ///
    /// The heartbeat is every minute; this tolerates restarts and hides retired servers.
    pub async fn list_active(conn: &mut sqlx::PgConnection) -> Result<Vec<Self>> {
        let cutoff = Timestamp::now() - SignedDuration::from_mins(15);
        Ok(Self::list_all(conn)
            .await?
            .into_iter()
            .filter(|server| server.last_ping > cutoff)
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TestDatabase;
    use test_case::test_case;

    const BUILDER_1: &str = "builder-1";
    const BUILDER_2: &str = "builder-2";
    const IMAGE: &str = "img";
    const REVISION: &str = "15458c19cf5eeadd48989c35dac7cd3664360390";
    const REPOSITORY: &str = "https://github.com/rust-lang/crates-build-env";

    fn rustc() -> RustcVersion {
        "rustc 1.97.0-nightly (abcdef123 2026-12-18)"
            .parse()
            .unwrap()
    }

    fn hour_ago() -> Timestamp {
        Timestamp::now() - SignedDuration::from_hours(1)
    }

    /// Store a build server that just pinged.
    async fn send_fresh(conn: &mut sqlx::PgConnection, name: &str) -> Result<()> {
        BuildServerReport::new(name, rustc(), None).send(conn).await
    }

    /// Store a build server that last pinged an hour ago.
    async fn store_stale(conn: &mut sqlx::PgConnection, name: &str) -> Result<()> {
        BuildServerReport::builder(name)
            .rustc_version(rustc())
            .last_ping(hour_ago())
            .send(conn)
            .await
    }

    #[test_case(
        Some("ghcr.io/rust-lang/crates-build-env/linux@sha256:61361fe0a1c2aabbccddeeff00112233445566778899aabbccddeeff00112233"),
        Some("linux@sha256:61361fe0a1c2");
        "registry digest"
    )]
    #[test_case(Some("my/image:dev"), Some("image:dev"); "no digest")]
    #[test_case(None, None; "no image")]
    fn short_sandbox_image(image: Option<&str>, expected: Option<&str>) {
        let report = BuildServerReport::new(BUILDER_1, rustc(), image.map(Into::into));
        assert_eq!(report.short_sandbox_image().as_deref(), expected);
    }

    #[test_case(
        Some(REVISION), Some(REPOSITORY),
        Some("https://github.com/rust-lang/crates-build-env/commit/15458c19cf5eeadd48989c35dac7cd3664360390");
        "revision and repository"
    )]
    #[test_case(
        Some("abcdef0"), Some("https://github.com/owner/repo/"),
        Some("https://github.com/owner/repo/commit/abcdef0");
        "trailing slash"
    )]
    #[test_case(
        Some("abcdef0"), Some("https://github.com/owner/repo.git"),
        Some("https://github.com/owner/repo/commit/abcdef0");
        "git suffix"
    )]
    #[test_case(Some(REVISION), Some("https://gitlab.com/owner/repo"), None; "other host")]
    #[test_case(Some(REVISION), Some("https://github.com.evil.com/owner/repo"), None; "lookalike host")]
    #[test_case(Some(REVISION), Some("https://github.com@evil.com/owner/repo"), None; "host in userinfo")]
    #[test_case(Some(REVISION), Some("http://github.com/owner/repo"), None; "repository is not https")]
    #[test_case(Some(REVISION), Some("javascript:alert(1)"), None; "repository is a script")]
    #[test_case(Some(REVISION), Some("https://github.com/owner"), None; "no repo")]
    #[test_case(Some(REVISION), Some("https://github.com/owner/repo/tree/main"), None; "extra path")]
    #[test_case(Some(REVISION), Some("https://github.com/owner/repo?tab=readme"), None; "query")]
    #[test_case(Some(REVISION), Some("https://github.com/owner/repo#readme"), None; "fragment")]
    #[test_case(Some("../x"), Some(REPOSITORY), None; "revision is not hex")]
    #[test_case(Some(REVISION), None, None; "no repository")]
    #[test_case(Some(""), Some(REPOSITORY), None; "empty revision")]
    #[test_case(Some(REVISION), Some("https://github.com/owner/.git"), None; "empty repo after git suffix")]
    #[test_case(None, Some(REPOSITORY), None; "no revision")]
    fn sandbox_image_commit(
        revision: Option<&str>,
        repository: Option<&str>,
        expected: Option<&str>,
    ) {
        let report = BuildServerReport::builder(BUILDER_1)
            .rustc_version(rustc())
            .maybe_sandbox_image_revision(revision)
            .maybe_sandbox_image_repository(repository)
            .build();
        assert_eq!(
            report.sandbox_image_commit_url().as_ref().map(Url::as_str),
            expected
        );
    }

    #[test_case(Some(REVISION), Some("15458c1"); "full revision")]
    #[test_case(Some("abc"), Some("abc"); "shorter than 7")]
    #[test_case(Some(""), None; "empty revision")]
    #[test_case(None, None; "no revision")]
    fn sandbox_image_revision_short(revision: Option<&str>, expected: Option<&str>) {
        let report = BuildServerReport::builder(BUILDER_1)
            .rustc_version(rustc())
            .maybe_sandbox_image_revision(revision)
            .build();
        assert_eq!(report.sandbox_image_revision_short(), expected);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn send_creates_and_updates_the_row() -> Result<()> {
        let db = TestDatabase::with_test_config().await?;
        let mut conn = db.async_conn().await?;

        store_stale(&mut conn, BUILDER_1).await?;
        assert!(BuildServerReport::list_active(&mut conn).await?.is_empty());

        let sent = BuildServerReport::new(BUILDER_1, rustc(), Some(IMAGE.into()));
        sent.send(&mut conn).await?;

        // new state, and the new ping
        assert_eq!(
            BuildServerReport::list_active(&mut conn)
                .await?
                .iter()
                .map(|server| (&server.name, &server.rustc_version, &server.sandbox_image))
                .collect::<Vec<_>>(),
            [(&sent.name, &sent.rustc_version, &sent.sandbox_image)]
        );
        assert!(sent.last_ping > hour_ago());

        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn fetch_returns_the_row_even_when_stale() -> Result<()> {
        let db = TestDatabase::with_test_config().await?;
        let mut conn = db.async_conn().await?;

        assert_eq!(BuildServerReport::fetch(&mut conn, BUILDER_1).await?, None);

        store_stale(&mut conn, BUILDER_1).await?;
        BuildServerReport::builder(BUILDER_2)
            .rustc_version(rustc())
            .sandbox_image(IMAGE)
            .sandbox_image_revision(REVISION)
            .sandbox_image_repository(REPOSITORY)
            .max_build_memory(ByteSize::gib(6))
            .send(&mut conn)
            .await?;

        let stale = BuildServerReport::fetch(&mut conn, BUILDER_1)
            .await?
            .unwrap();
        assert_eq!(stale.name, BUILDER_1);
        assert_eq!(stale.rustc_version, rustc());
        assert_eq!(stale.sandbox_image, None);
        assert_eq!(stale.sandbox_image_revision, None);
        assert_eq!(stale.sandbox_image_repository, None);
        assert_eq!(stale.max_build_memory, None);
        assert!(stale.last_ping <= hour_ago());

        let fresh = BuildServerReport::fetch(&mut conn, BUILDER_2)
            .await?
            .unwrap();
        assert_eq!(fresh.sandbox_image.as_deref(), Some(IMAGE));
        assert_eq!(fresh.sandbox_image_revision.as_deref(), Some(REVISION));
        assert_eq!(fresh.sandbox_image_repository.as_deref(), Some(REPOSITORY));
        assert_eq!(fresh.max_build_memory, Some(ByteSize::gib(6)));

        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn delete_removes_only_the_named_row() -> Result<()> {
        let db = TestDatabase::with_test_config().await?;
        let mut conn = db.async_conn().await?;

        send_fresh(&mut conn, BUILDER_1).await?;
        send_fresh(&mut conn, BUILDER_2).await?;

        assert!(BuildServerReport::delete(&mut conn, BUILDER_1).await?);
        assert!(!BuildServerReport::delete(&mut conn, BUILDER_1).await?);
        assert_eq!(BuildServerReport::fetch(&mut conn, BUILDER_1).await?, None);
        assert!(
            BuildServerReport::fetch(&mut conn, BUILDER_2)
                .await?
                .is_some()
        );

        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn ping_refreshes_existing_rows_only() -> Result<()> {
        let db = TestDatabase::with_test_config().await?;
        let mut conn = db.async_conn().await?;

        assert!(!BuildServerReport::ping(&mut conn, BUILDER_1).await?);

        store_stale(&mut conn, BUILDER_1).await?;
        assert!(BuildServerReport::list_active(&mut conn).await?.is_empty());

        assert!(BuildServerReport::ping(&mut conn, BUILDER_1).await?);
        assert_eq!(BuildServerReport::list_active(&mut conn).await?.len(), 1);

        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn lists_are_sorted_and_only_active_hides_stale_servers() -> Result<()> {
        let db = TestDatabase::with_test_config().await?;
        let mut conn = db.async_conn().await?;

        send_fresh(&mut conn, "builder-b").await?;
        store_stale(&mut conn, "builder-stale").await?;
        send_fresh(&mut conn, "builder-a").await?;

        let names: Vec<_> = BuildServerReport::list_active(&mut conn)
            .await?
            .into_iter()
            .map(|server| server.name)
            .collect();
        assert_eq!(names, ["builder-a", "builder-b"]);

        let all: Vec<_> = BuildServerReport::list_all(&mut conn)
            .await?
            .into_iter()
            .map(|server| server.name)
            .collect();
        assert_eq!(all, ["builder-a", "builder-b", "builder-stale"]);

        Ok(())
    }
}
