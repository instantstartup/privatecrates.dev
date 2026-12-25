//! The Apps' JWTs signed by Cloud KMS, as a deployment that holds neither App's private key signs them.

use http::StatusCode;
use privatecrates_server::{
    config::{AppKey, Config, KmsConfig},
    github::{AppKind, GitHubError},
    kms::{KmsCredentials, KmsKeyVersion},
    tenant::DiscoveryError,
};
use privatecrates_testkit::kms::FakeKms;

use crate::common::{Harness, error_code};

const READER_KEY: &str =
    "projects/p/locations/europe-west1/keyRings/apps/cryptoKeys/reader/cryptoKeyVersions/1";
const STORAGE_KEY: &str =
    "projects/p/locations/europe-west1/keyRings/apps/cryptoKeys/storage/cryptoKeyVersions/1";

/// Both Apps' keys held by the fake KMS, and named in the config in place of their PEMs.
fn signed_by(kms: &FakeKms, config: &mut Config) {
    let settings = KmsConfig {
        api: kms.url.parse().unwrap(),
        credentials: KmsCredentials::parse(&kms.credentials_json()).unwrap(),
    };
    for (app, name) in [
        (&mut config.reader_app, READER_KEY),
        (&mut config.storage_app, STORAGE_KEY),
    ] {
        kms.register_app_key(name);
        app.key = AppKey::Kms {
            version: KmsKeyVersion::parse(name).unwrap(),
            kms: Box::new(settings.clone()),
        };
    }
}

/// Discovery runs on JWTs the fake GitHub checks against the Apps' public key, signed by KMS alone.
#[tokio::test]
async fn app_calls_are_signed_by_kms() {
    let kms = FakeKms::start().await;
    let (h, discovered) = Harness::start_prepared(|_, config| signed_by(&kms, config)).await;
    discovered.unwrap();

    for app in [&h.state.config.reader_app, &h.state.config.storage_app] {
        assert!(matches!(app.key, AppKey::Kms { .. }), "no PEM is held");
    }
    assert_eq!(h.state.tenants.status(), Ok(()));
    assert!(kms.sign_calls() >= 1);
    let installations = h.state.gh.installations(AppKind::Reader).await.unwrap();
    assert!(!installations.is_empty());
}

/// An App's JWT is signed once and sent again while fresh, and each App's access token is fetched once.
#[tokio::test]
async fn an_app_jwt_is_signed_once_for_many_calls() {
    let kms = FakeKms::start().await;
    let h = Harness::start_undiscovered(|_, config| signed_by(&kms, config)).await;

    for (app, signed) in [(AppKind::Reader, 1), (AppKind::Storage, 2)] {
        for _ in 0..10 {
            h.state.gh.installations(app).await.unwrap();
        }
        assert_eq!(kms.sign_calls(), signed, "{app}");
        assert_eq!(kms.token_calls(), signed, "{app}");
    }
}

/// KMS failing is GitHub being unavailable to us: the registries answer 503 until a discovery gets through.
#[tokio::test]
async fn kms_failing_answers_unavailable() {
    let kms = FakeKms::start().await;
    kms.fail_next_sign(StatusCode::SERVICE_UNAVAILABLE);
    let (h, discovered) = Harness::start_prepared(|_, config| signed_by(&kms, config)).await;

    match &discovered {
        Err(DiscoveryError::GitHub {
            source: source @ GitHubError::Kms { .. },
        }) => assert!(source.is_unavailable(), "{source:?}"),
        other => panic!("{other:?}"),
    }
    let repo = h.repo("story-engine");
    let member = h.fake.add_user("alice", "ghu_", &[(repo, false)]);
    let response = h
        .client
        .get(h.url("/index/config.json"))
        .header("Authorization", &member)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 503);
    assert_eq!(error_code(response).await, "github::app_unavailable");

    h.state.discover().await.unwrap();
    assert_eq!(h.state.tenants.status(), Ok(()));
}
