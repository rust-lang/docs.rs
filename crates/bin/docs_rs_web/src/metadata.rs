use docs_rs_types::{BuildId, KrateName, ReqVersion, Version};
use serde::Serialize;

/// MetaData used in header
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct MetaData {
    pub(crate) name: KrateName,
    /// The exact version of the release being shown.
    pub(crate) version: Version,
    /// The version identifier in the request that was used to request this page.
    /// This might be any of the variants of `ReqVersion`, but
    /// due to a canonicalization step, it is either an Exact version, or `/latest/`
    /// most of the time.
    pub(crate) req_version: ReqVersion,
    pub(crate) description: Option<String>,
    pub(crate) target_name: Option<String>,
    pub(crate) rustdoc_status: Option<bool>,
    pub(crate) default_target: Option<String>,
    pub(crate) doc_targets: Option<Vec<String>>,
    pub(crate) yanked: Option<bool>,
    /// CSS file to use depending on the rustdoc version used to generate this version of this
    /// crate.
    pub(crate) rustdoc_css_file: Option<&'static str>,
    /// The latest successful build.
    pub(crate) latest_build_id: Option<BuildId>,
}

#[cfg(test)]
mod tests {
    use crate::testing::TestEnvironment;

    use super::*;
    use crate::match_release::match_version;
    use anyhow::Result;
    use docs_rs_test_fakes::FakeBuild;
    use docs_rs_types::{
        BuildStatus,
        testing::{FOO, V0_1},
    };
    use serde_json::json;

    #[test]
    fn serialize_metadata() {
        let mut metadata = MetaData {
            name: "serde".parse().unwrap(),
            version: "1.0.0".parse().unwrap(),
            req_version: ReqVersion::Latest,
            description: Some("serde does stuff".to_string()),
            target_name: None,
            rustdoc_status: Some(true),
            default_target: Some("x86_64-unknown-linux-gnu".to_string()),
            doc_targets: Some(vec![
                "x86_64-unknown-linux-gnu".to_string(),
                "arm64-unknown-linux-gnu".to_string(),
            ]),
            yanked: Some(false),
            rustdoc_css_file: Some("rustdoc.css"),
            latest_build_id: Some(BuildId(42)),
        };

        let correct_json = json!({
            "name": "serde",
            "version": "1.0.0",
            "req_version": "latest",
            "description": "serde does stuff",
            "target_name": null,
            "rustdoc_status": true,
            "default_target": "x86_64-unknown-linux-gnu",
            "doc_targets": [
                "x86_64-unknown-linux-gnu",
                "arm64-unknown-linux-gnu",
            ],
            "yanked": false,
            "rustdoc_css_file": "rustdoc.css",
            "latest_build_id": 42,
        });

        assert_eq!(correct_json, serde_json::to_value(&metadata).unwrap());

        metadata.target_name = Some("serde_lib_name".to_string());
        let correct_json = json!({
            "name": "serde",
            "version": "1.0.0",
            "req_version": "latest",
            "description": "serde does stuff",
            "target_name": "serde_lib_name",
            "rustdoc_status": true,
            "default_target": "x86_64-unknown-linux-gnu",
            "doc_targets": [
                "x86_64-unknown-linux-gnu",
                "arm64-unknown-linux-gnu",
            ],
            "yanked": false,
            "rustdoc_css_file": "rustdoc.css",
            "latest_build_id": 42,
        });

        assert_eq!(correct_json, serde_json::to_value(&metadata).unwrap());

        metadata.description = None;
        let correct_json = json!({
            "name": "serde",
            "version": "1.0.0",
            "req_version": "latest",
            "description": null,
            "target_name": "serde_lib_name",
            "rustdoc_status": true,
            "default_target": "x86_64-unknown-linux-gnu",
            "doc_targets": [
                "x86_64-unknown-linux-gnu",
                "arm64-unknown-linux-gnu",
            ],
            "yanked": false,
            "rustdoc_css_file": "rustdoc.css",
            "latest_build_id": 42,
        });

        assert_eq!(correct_json, serde_json::to_value(&metadata).unwrap());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn metadata_from_matched_release() -> Result<()> {
        let env = TestEnvironment::new().await?;

        env.fake_release()
            .await
            .name("foo")
            .version("0.1.0")
            .create()
            .await?;

        let mut conn = env.async_conn().await?;
        let matched = match_version(&mut conn, &FOO, &ReqVersion::Latest).await?;
        let metadata = matched.metadata();
        assert!(metadata.latest_build_id.is_some());
        assert_eq!(
            metadata,
            MetaData {
                name: "foo".parse().unwrap(),
                version: "0.1.0".parse().unwrap(),
                req_version: ReqVersion::Latest,
                description: Some("Fake package".to_string()),
                target_name: Some("foo".to_string()),
                rustdoc_status: Some(true),
                default_target: Some("x86_64-unknown-linux-gnu".to_string()),
                doc_targets: Some(vec!["x86_64-unknown-linux-gnu".to_string()]),
                yanked: Some(false),
                rustdoc_css_file: Some("rustdoc.css"),
                latest_build_id: metadata.latest_build_id,
            },
        );
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn metadata_ignores_later_failed_build() -> Result<()> {
        let env = TestEnvironment::new().await?;

        env.fake_release()
            .await
            .name("foo")
            .version("0.1.0")
            .builds(vec![
                FakeBuild::default().rustc_version_date(2021, 1, 1),
                FakeBuild::default()
                    .rustc_version_date(2026, 1, 1)
                    .build_status(BuildStatus::Failure),
            ])
            .create()
            .await?;

        let mut conn = env.async_conn().await?;
        let matched = match_version(&mut conn, &FOO, &ReqVersion::Latest).await?;
        let metadata = matched.metadata();

        // the failed build has a newer rustc, which would pick another CSS file
        assert_eq!(metadata.rustdoc_css_file, Some("rustdoc.css"));
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn metadata_from_matched_release_without_successful_build() -> Result<()> {
        let env = TestEnvironment::new().await?;

        env.fake_release()
            .await
            .name("foo")
            .version("0.1.0")
            .builds(vec![
                FakeBuild::default().build_status(BuildStatus::InProgress),
            ])
            .create()
            .await?;

        let mut conn = env.async_conn().await?;
        let matched = match_version(&mut conn, &FOO, &ReqVersion::Exact(V0_1.clone())).await?;
        let metadata = matched.metadata();
        assert_eq!(metadata.latest_build_id, None);
        assert_eq!(metadata.rustdoc_css_file, None);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn metadata_without_rustc_version_has_no_css_file() -> Result<()> {
        let env = TestEnvironment::new().await?;

        env.fake_release()
            .await
            .name("foo")
            .version("0.1.0")
            .builds(vec![FakeBuild::default().without_rustc_version()])
            .create()
            .await?;

        let mut conn = env.async_conn().await?;
        let matched = match_version(&mut conn, &FOO, &ReqVersion::Exact(V0_1.clone())).await?;
        let metadata = matched.metadata();
        assert_eq!(metadata.rustdoc_css_file, None);
        Ok(())
    }
}
