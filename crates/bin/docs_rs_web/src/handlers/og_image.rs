use crate::{
    cache::CachePolicy,
    error::AxumResult,
    extractors::{DbConnection, Path},
    handlers::crate_details::fetch_owners,
    match_release::match_version,
};
use anyhow::{Context as _, Result};
use axum::{
    Extension,
    extract::State,
    response::{IntoResponse, Response as AxumResponse},
};
use axum_extra::{TypedHeader, headers::ContentType};
use crates_io_og_image::{OgImageAuthorData, OgImageData, OgImageError, OgImageGenerator};
use docs_rs_headers::{SurrogateKey, SurrogateKeys};
use docs_rs_registry_api::{CrateOwner, OwnerKind};
use docs_rs_types::{ByteSize, CrateId, KrateName, ReleaseId, ReqVersion};
use std::{borrow::Cow, sync::Arc};
use tracing::warn;
use url::Url;

pub(crate) async fn og_image_handler(
    Path(name): Path<KrateName>,
    State(generator): State<Arc<OgImageGenerator>>,
    mut conn: DbConnection,
) -> AxumResult<AxumResponse> {
    let release = match_version(&mut conn, &name, &ReqVersion::Latest)
        .await?
        .assume_exact_name()?
        .release;
    let details = fetch_details(&mut conn, release.id).await?;
    let owners = fetch_owners(&mut conn, details.crate_id).await?;
    // rendering might have to wait for avatars.
    drop(conn);

    let version = release.version.to_string();
    let authors: Vec<_> = authors_from_owners(&owners).collect();
    let generate = |authors| {
        // NOTE: `generate` is async.
        // The library already uses async `reqwest` for avatar downloads, and
        // `spawn_blocking` for the actual rendering.
        generator.generate(OgImageData {
            name: name.as_ref(),
            version: &version,
            description: details.description.as_deref(),
            license: details.license.as_deref(),
            tags: &[],
            authors,
            lines_of_code: None,
            crate_size: None,
            doc_size: details.documentation_size.map(|size| size.as_u64()),
            releases: details.release_count.try_into().unwrap_or(u32::MAX),
        })
    };

    let mut result = generate(&authors).await;
    let mut cache_policy = CachePolicy::ForeverInCdn(SurrogateKeys::try_from_iter([
        name.clone().into(),
        SurrogateKey::OgImage,
    ])?);

    if let Err(err @ OgImageError::AvatarDownloadError(_)) = &result {
        // when any avatar download fails, we just remove all avatars and try again,
        // but only cache for a short time.
        //
        // 404 / NOT_FOUND is handled separately by the library, so wouldn't end up here.
        warn!(%name, ?err, "avatar download for OpenGraph image failed, retrying without");
        let mut authors = authors.clone();
        authors.iter_mut().for_each(|author| author.avatar = None);

        result = generate(&authors).await;
        // nothing purges the image when the avatars work again.
        cache_policy = CachePolicy::LongerInCdnAndBrowser;
    }
    let png = result.context("error rendering OpenGraph image")?;

    Ok((
        Extension(cache_policy),
        TypedHeader(ContentType::png()),
        png,
    )
        .into_response())
}

struct Details {
    crate_id: CrateId,
    description: Option<String>,
    license: Option<String>,
    documentation_size: Option<ByteSize>,
    release_count: i64,
}

async fn fetch_details(conn: &mut sqlx::PgConnection, release_id: ReleaseId) -> Result<Details> {
    Ok(sqlx::query_as!(
        Details,
        r#"SELECT
            crate_id AS "crate_id: CrateId",
            description,
            license,
            (
                SELECT documentation_size
                FROM builds
                WHERE rid = releases.id AND build_status = 'success'
                ORDER BY build_finished DESC
                LIMIT 1
            ) AS "documentation_size: ByteSize",
            (
                SELECT COUNT(*)
                FROM releases AS all_releases
                WHERE all_releases.crate_id = releases.crate_id
            ) AS "release_count!"
        FROM releases
        WHERE id = $1"#,
        release_id as _,
    )
    .fetch_one(conn)
    .await?)
}

/// create opengraph author data from `CrateOwner` list.
fn authors_from_owners<'a>(
    owners: impl IntoIterator<Item = &'a CrateOwner>,
) -> impl Iterator<Item = OgImageAuthorData<'a>> {
    owners
        .into_iter()
        // For the initial version we skip teams, like the crates.io images do.
        .filter(|owner| matches!(owner.kind, OwnerKind::User))
        .map(|owner| {
            // The avatar can be an empty string.
            let avatar_is_valid = Url::parse(&owner.avatar)
                .ok()
                .filter(|url| url.scheme() == "https")
                .is_some();

            OgImageAuthorData::new(
                &owner.login,
                avatar_is_valid.then_some(Cow::Borrowed(&owner.avatar)),
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{
        AxumResponseTestExt as _, AxumRouterTestExt as _, TestEnvironment, TestEnvironmentExt as _,
    };
    use anyhow::Result;
    use axum::body::Bytes;
    use crates_io_og_image::{IMAGE_HEIGHT, IMAGE_WIDTH};
    use docs_rs_headers::HeaderMapExt as _;
    use docs_rs_types::testing::{FOO, V1, V2};
    use http::StatusCode;
    use test_case::test_case;

    async fn get_image(env: &TestEnvironment, policy: CachePolicy) -> Result<Bytes> {
        let response = env
            .web_app()
            .await
            .assert_success_cached(&format!("/-/og-image/{FOO}"), policy, env.config())
            .await?;
        let content_type: ContentType = response.headers().typed_get().unwrap();
        assert_eq!(content_type, ContentType::png());
        response.bytes().await
    }

    fn assert_is_rendered(png: &[u8]) {
        assert!(png.starts_with(b"\x89PNG"));
        // width & height in the PNG header
        assert_eq!(png[16..20], IMAGE_WIDTH.to_be_bytes());
        assert_eq!(png[20..24], IMAGE_HEIGHT.to_be_bytes());
    }

    #[test_case(true; "with docs")]
    #[test_case(false; "failed build")]
    #[tokio::test(flavor = "multi_thread")]
    async fn image_for_crate(with_docs: bool) -> Result<()> {
        let env = TestEnvironment::new().await?;
        env.fake_release()
            .await
            .name(FOO)
            .version(V1)
            .create()
            .await?;
        let mut release = env.fake_release().await.name(FOO).version(V2);
        if !with_docs {
            release = release.build_result_failed();
        }
        release.create().await?;

        assert_is_rendered(
            &get_image(
                &env,
                CachePolicy::ForeverInCdn("crate:foo og-image".parse()?),
            )
            .await?,
        );
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn broken_avatar_is_left_out() -> Result<()> {
        let env = TestEnvironment::new().await?;
        env.fake_release()
            .await
            .name(FOO)
            .version(V1)
            .add_owner(CrateOwner {
                login: "someone".into(),
                // nothing listens there
                avatar: "https://127.0.0.1:1/avatar.png".into(),
                kind: OwnerKind::User,
            })
            .create()
            .await?;

        assert_is_rendered(&get_image(&env, CachePolicy::LongerInCdnAndBrowser).await?);
        Ok(())
    }

    #[test_case("foo"; "all releases yanked")]
    #[test_case("foo_bar"; "inexact name")]
    #[test_case("missing"; "unknown crate")]
    #[tokio::test(flavor = "multi_thread")]
    async fn no_image(name: &str) -> Result<()> {
        let env = TestEnvironment::new().await?;
        env.fake_release()
            .await
            .name(FOO)
            .version(V1)
            .yanked(true)
            .create()
            .await?;
        env.fake_release()
            .await
            .name("foo-bar")
            .version(V1)
            .create()
            .await?;

        let response = env
            .web_app()
            .await
            .get(&format!("/-/og-image/{name}"))
            .await?;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        response.assert_cache_control(CachePolicy::NoCaching, env.config());
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn details_from_database() -> Result<()> {
        let env = TestEnvironment::new().await?;
        env.fake_release()
            .await
            .name(FOO)
            .version(V1)
            .create()
            .await?;
        let release_id = env
            .fake_release()
            .await
            .name(FOO)
            .version(V2)
            .description("some description")
            .create()
            .await?;

        let mut conn = env.async_conn().await?;
        let details = fetch_details(&mut conn, release_id).await?;
        assert_eq!(details.description.as_deref(), Some("some description"));
        assert_eq!(details.license.as_deref(), Some("MIT"));
        assert!(details.documentation_size.is_some());
        assert_eq!(details.release_count, 2);
        Ok(())
    }

    #[test]
    fn authors_without_teams_and_invalid_avatars() {
        const AVATAR: &str = "https://example.com/a.png";
        let owners = [
            ("team", AVATAR, OwnerKind::Team),
            ("valid", AVATAR, OwnerKind::User),
            ("empty", "", OwnerKind::User),
            ("relative", "a.png", OwnerKind::User),
            ("http", "http://example.com/a.png", OwnerKind::User),
        ]
        .map(|(login, avatar, kind)| CrateOwner {
            login: login.into(),
            avatar: avatar.into(),
            kind,
        });

        let authors: Vec<_> = authors_from_owners(&owners)
            .map(|author| (author.name, author.avatar.is_some()))
            .collect();
        assert_eq!(
            authors,
            [
                ("valid", true),
                ("empty", false),
                ("relative", false),
                ("http", false),
            ]
        );
    }

    /// The library only logs a warning for missing fonts.
    #[test_case("FiraSans-Regular.otf")]
    #[test_case("FiraSans-Medium.otf")]
    #[test_case("SourceSerif4-Regular.otf")]
    fn font_exists(font: &str) {
        let path = crate::handlers::statics::static_root_dir()
            .unwrap()
            .join("static/fonts")
            .join(font);
        assert!(std::fs::read(path).unwrap().starts_with(b"OTTO"));
    }
}
