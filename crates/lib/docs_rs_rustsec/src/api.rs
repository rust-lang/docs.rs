use crate::Config;
use anyhow::{Context as _, Result};
use arc_swap::ArcSwapOption;
use docs_rs_types::{KrateName, Version};
use docs_rs_utils::spawn_blocking;
use rustsec::advisory::Informational;
use std::{path::PathBuf, sync::Arc, time::Duration};
use tokio::task::JoinHandle;
use tracing::{error, info, instrument, warn};

/// and opened & loaded rustsec advisory db.
///
/// NOTE: While the real advisory db is a git repo and stored locally on
/// disk, `rustsec::Database` loads everything into memory on `::open`.
#[derive(Debug)]
pub struct RustsecDatabase(pub(crate) Arc<rustsec::Database>);

impl RustsecDatabase {
    /// all non-withdrawn advisories affecting this version whose `informational` kind
    /// (`None` = vulnerability) matches, ordered by id.
    fn find<'a>(
        &'a self,
        name: &KrateName,
        version: &Version,
        matches: fn(Option<&Informational>) -> bool,
    ) -> impl Iterator<Item = &'a rustsec::Advisory> + use<'a> {
        let query = rustsec::database::Query::new()
            .collection(rustsec::Collection::Crates)
            .package_name(
                name.as_str()
                    .parse()
                    .expect("will never fail because we use KrateName"),
            )
            .package_version(version.0.clone())
            .withdrawn(false);

        let mut advisories = self.0.query(&query);
        advisories.retain(|advisory| matches(advisory.metadata.informational.as_ref()));
        advisories.sort_by_key(|advisory| advisory.id());
        advisories.into_iter()
    }

    /// Fetch the first unmaintained advisory that affects the given version.
    pub fn find_unmaintained(
        &self,
        name: &KrateName,
        version: &Version,
    ) -> Option<&rustsec::Advisory> {
        self.find(name, version, |kind| {
            kind == Some(&Informational::Unmaintained)
        })
        .next()
    }

    /// Fetch all unsound advisories that affect the given version.
    pub fn find_unsound<'a>(
        &'a self,
        name: &KrateName,
        version: &Version,
    ) -> impl Iterator<Item = &'a rustsec::Advisory> + use<'a> {
        self.find(name, version, |kind| kind == Some(&Informational::Unsound))
    }

    /// Fetch all vulnerabilities (non-informational advisories) that affect
    /// the given version.
    pub fn find_vulnerabilities<'a>(
        &'a self,
        name: &KrateName,
        version: &Version,
    ) -> impl Iterator<Item = &'a rustsec::Advisory> + use<'a> {
        self.find(name, version, |kind| kind.is_none())
    }
}

type DatabasePtr = Arc<ArcSwapOption<rustsec::Database>>;

/// global rustsec client.
///
/// Manages our local copy of the advisory-db git repo,
/// and it's regular refreshes.
#[derive(Debug)]
pub struct RustsecClient {
    database: DatabasePtr,
    background_task: Option<JoinHandle<()>>,
}

impl RustsecClient {
    pub async fn from_config(config: &Config) -> Result<Self> {
        let database = Arc::new(ArcSwapOption::empty());

        // we first try to open an existing local database at the configured location.
        // (either custom folder, or the rustsec standard folder).
        // `rustsec::Database` loads _everything_ into memory on open. At the time of writing
        // it takes ~20ms to load ~1250 advisories. 20ms is ok to add to our server startup time.
        //
        // The background thread will replace that DB later with an updated one.
        match spawn_blocking({
            let advisory_db = config.advisory_db.clone();
            move || Ok(rustsec::Database::open(&advisory_db)?)
        })
        .await
        {
            Ok(loaded) => {
                info!(
                    path = %config.advisory_db.display(),
                    entries = loaded.iter().count(),
                    "loaded existing RustSec advisory database"
                );
                database.store(Some(Arc::new(loaded)));
            }
            Err(error) => {
                warn!(
                    ?error,
                    path = %config.advisory_db.display(),
                    "failed to open existing RustSec advisory database; fetching it in the background"
                );
            }
        }

        let background_task = tokio::spawn({
            let database = database.clone();
            let path = config.advisory_db.clone();
            let refresh_frequency: Duration = config.refresh_frequency.into();

            async move {
                loop {
                    if let Err(err) = Self::refresh(path.clone(), &database).await {
                        error!(?err, "failed to load RustSec database");
                    }

                    tokio::time::sleep(refresh_frequency).await;
                }
            }
        });

        Ok(Self {
            database,
            background_task: Some(background_task),
        })
    }

    /// Create a client backed by an already loaded database.
    ///
    /// This is useful for consumers' tests, which should not need to configure
    /// or fetch a RustSec repository.
    #[cfg(any(test, feature = "testing"))]
    pub fn from_database(database: RustsecDatabase) -> Self {
        let pointer = Arc::new(ArcSwapOption::empty());
        pointer.store(Some(database.0));

        Self {
            database: pointer,
            background_task: None,
        }
    }

    #[instrument(skip_all, fields(path = %path.display()))]
    async fn refresh(path: PathBuf, database: &DatabasePtr) -> Result<()> {
        info!("refreshing rustsec advisory database");
        let loaded = spawn_blocking(move || {
            let repo = rustsec::Repository::fetch(
                rustsec::repository::git::DEFAULT_URL,
                path.clone(),
                true,
                Duration::from_mins(5),
            )
            .with_context(|| format!("failed to fetch RustSec database at {}", path.display()))?;
            rustsec::Database::load_from_repo(&repo)
                .context("failed to load fetched RustSec database")
        })
        .await?;
        info!(entries = loaded.iter().count(), "...done");
        database.store(Some(Arc::new(loaded)));
        Ok(())
    }

    /// gives you the database for queries, if it's already loaded.
    pub fn database(&self) -> Option<RustsecDatabase> {
        self.database.load().clone().map(RustsecDatabase)
    }
}

impl Drop for RustsecClient {
    fn drop(&mut self) {
        if let Some(background_task) = &self.background_task {
            background_task.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{advisory, database};
    use docs_rs_types::testing::{DUMMY, V0_1, V1, V2};
    use rustsec::VersionReq;
    use test_case::test_case;

    const OWNED_ALLOC: KrateName = KrateName::from_static("owned-alloc");

    fn assert_unmaintained(
        advisories: impl IntoIterator<Item = rustsec::Advisory>,
        expected: Option<&str>,
    ) -> Result<()> {
        let database = database(advisories)?;
        assert_eq!(
            database
                .find_unmaintained(&OWNED_ALLOC, &V1)
                .map(|advisory| advisory.id().as_str()),
            expected
        );
        Ok(())
    }

    #[test]
    fn finds_unmaintained_advisory() -> Result<()> {
        let inserted = advisory(&OWNED_ALLOC)
            .informational(Informational::Unmaintained)
            .build();

        let database = database([inserted.clone()])?;

        let queried = database
            .find_unmaintained(&OWNED_ALLOC, &V1)
            .expect("unmaintained advisory");
        assert_eq!(queried.id(), inserted.id());
        assert_eq!(queried.title(), "`owned-alloc` is unmaintained");
        assert_eq!(
            queried.metadata.informational,
            Some(Informational::Unmaintained)
        );
        Ok(())
    }

    #[test_case(Some(Informational::Unmaintained), Some("2026-09-24"); "withdrawn")]
    #[test_case(None, None; "security advisory")]
    #[test_case(Some(Informational::Unsound), None; "other informational")]
    #[test_case(Some(Informational::Other("future-notice".to_string())), None; "unknown informational")]
    fn ignores_non_matching_advisory(
        informational: Option<Informational>,
        withdrawn: Option<&str>,
    ) -> Result<()> {
        assert_unmaintained(
            [advisory(&OWNED_ALLOC)
                .maybe_informational(informational)
                .maybe_withdrawn(withdrawn)
                .build()],
            None,
        )
    }

    #[test_case(V0_1, true; "version below the unaffected range is unmaintained")]
    #[test_case(V1, false; "first unaffected version is not unmaintained")]
    #[test_case(V2, false; "later unaffected version is not unmaintained")]
    fn respects_unaffected_versions(version: Version, expected: bool) -> Result<()> {
        let database = database([advisory(&OWNED_ALLOC)
            .informational(Informational::Unmaintained)
            .unaffected(VersionReq::parse(">= 1.0.0").unwrap())
            .build()])?;
        assert_eq!(
            database.find_unmaintained(&OWNED_ALLOC, &version).is_some(),
            expected
        );
        Ok(())
    }

    #[test_case(V0_1, true; "version before the patch is unmaintained")]
    #[test_case(V1, false; "patched version is not unmaintained")]
    fn respects_patched_versions(version: Version, expected: bool) -> Result<()> {
        let database = database([advisory(&OWNED_ALLOC)
            .informational(Informational::Unmaintained)
            .patched(VersionReq::parse(">= 1.0.0").unwrap())
            .build()])?;
        assert_eq!(
            database.find_unmaintained(&OWNED_ALLOC, &version).is_some(),
            expected
        );
        Ok(())
    }

    #[test]
    fn ignores_advisory_for_another_crate() -> Result<()> {
        let advisory_for_other_crate = advisory(&DUMMY)
            .informational(Informational::Unmaintained)
            .build();
        assert_unmaintained([advisory_for_other_crate], None)
    }

    #[test]
    fn finds_no_unmaintained_advisory_in_empty_database() -> Result<()> {
        assert_unmaintained([], None)
    }

    #[test]
    fn finds_first_unmaintained_advisory() -> Result<()> {
        let first = advisory(&OWNED_ALLOC)
            .informational(Informational::Unmaintained)
            .build();

        let database = database([
            first.clone(),
            advisory(&OWNED_ALLOC)
                .informational(Informational::Unmaintained)
                .build(),
        ])?;

        assert_eq!(
            database.find_unmaintained(&OWNED_ALLOC, &V1).unwrap().id(),
            first.id()
        );
        Ok(())
    }

    #[test]
    fn finds_unmaintained_advisory_alongside_withdrawn_advisory() -> Result<()> {
        const ID: &str = "RUSTSEC-2026-0300";

        assert_unmaintained(
            [
                advisory(&OWNED_ALLOC)
                    .informational(Informational::Unmaintained)
                    .withdrawn("2026-09-24")
                    .build(),
                advisory(&OWNED_ALLOC)
                    .id(ID)
                    .informational(Informational::Unmaintained)
                    .build(),
            ],
            Some(ID),
        )
    }

    #[test]
    fn separates_unsound_from_vulnerabilities() -> Result<()> {
        let first = advisory(&OWNED_ALLOC).build();
        let second = advisory(&OWNED_ALLOC).build();
        let unsound = advisory(&OWNED_ALLOC)
            .informational(Informational::Unsound)
            .build();

        let database = database([
            second.clone(),
            unsound.clone(),
            first.clone(),
            advisory(&OWNED_ALLOC)
                .informational(Informational::Unmaintained)
                .build(),
        ])?;

        assert_eq!(
            database.find_unsound(&OWNED_ALLOC, &V1).collect::<Vec<_>>(),
            [&unsound]
        );
        assert_eq!(
            database
                .find_vulnerabilities(&OWNED_ALLOC, &V1)
                .collect::<Vec<_>>(),
            [&first, &second]
        );
        Ok(())
    }
}
