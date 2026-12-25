//! An in-process fake of the Google endpoints the server signs with: the OAuth token endpoint, which takes a service
//! account's signed assertion for an access token, and Cloud KMS's `asymmetricSign`, which signs a SHA-256 digest
//! with a key only it holds.

use std::{
    collections::{HashMap, HashSet},
    net::SocketAddr,
    sync::{Arc, LazyLock, Mutex, MutexGuard},
};

use axum::{
    Form, Json, Router,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
};
use base64::Engine;
use jsonwebtoken::{Algorithm, Validation};
use serde::Deserialize;
use serde_json::json;

use crate::{APP_KEY, TestKey, bearer};

/// The fake service account's key, which signs its assertions to the token endpoint.
static ACCOUNT_KEY: LazyLock<TestKey> = LazyLock::new(TestKey::generate);

pub const CLIENT_EMAIL: &str = "signer@fake-project.iam.gserviceaccount.com";
const SCOPE: &str = "https://www.googleapis.com/auth/cloudkms";
const GRANT_TYPE: &str = "urn:ietf:params:oauth:grant-type:jwt-bearer";

#[derive(Default)]
struct World {
    /// Key version name → the key's PKCS #8 DER.
    keys: HashMap<String, Vec<u8>>,
    /// The access tokens handed out.
    tokens: HashSet<String>,
    token_calls: usize,
    sign_calls: usize,
    /// The status the next signing request fails with, before it is looked at.
    failing_sign: Option<StatusCode>,
}

#[derive(Clone)]
pub struct FakeKms {
    world: Arc<Mutex<World>>,
    pub url: String,
}

impl FakeKms {
    pub async fn start() -> Self {
        let listener = tokio::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
            .await
            .expect("bind the fake KMS");
        let url = format!("http://{}", listener.local_addr().expect("local address"));
        let fake = Self {
            world: Arc::default(),
            url,
        };
        let app = Router::new()
            .route("/token", post(token))
            .route("/v1/{*name}", post(asymmetric_sign))
            .with_state(fake.clone());
        tokio::spawn(async move { axum::serve(listener, app).await });
        fake
    }

    fn world(&self) -> MutexGuard<'_, World> {
        self.world.lock().expect("fake KMS lock")
    }

    /// The fake service account's JSON key, as `KMS_CREDENTIALS` holds one: its `token_uri` is this fake.
    pub fn credentials_json(&self) -> String {
        json!({
            "type": "service_account",
            "client_email": CLIENT_EMAIL,
            "private_key": ACCOUNT_KEY.pem,
            "token_uri": self.token_uri(),
        })
        .to_string()
    }

    fn token_uri(&self) -> String {
        format!("{}/token", self.url)
    }

    /// Holds the fake Apps' key (`app_private_key`) under the key version `name`, so that what it signs with it is
    /// what the fake GitHub accepts.
    pub fn register_app_key(&self, name: &str) {
        self.world().keys.insert(name.into(), APP_KEY.der.clone());
    }

    /// How many signing requests arrived, failed ones included.
    pub fn sign_calls(&self) -> usize {
        self.world().sign_calls
    }

    /// How many access tokens were asked for.
    pub fn token_calls(&self) -> usize {
        self.world().token_calls
    }

    /// Fails the next signing request with `status`, as an outage would.
    pub fn fail_next_sign(&self, status: StatusCode) {
        self.world().failing_sign = Some(status);
    }
}

/// An error as Google's APIs answer one.
fn google_error(status: StatusCode, message: &str) -> Response {
    (
        status,
        Json(json!({ "error": { "code": status.as_u16(), "message": message } })),
    )
        .into_response()
}

#[derive(Deserialize)]
struct TokenRequest {
    grant_type: String,
    assertion: String,
}

/// The JWT-bearer grant: an assertion signed with the service account's key, for this endpoint and the KMS scope.
async fn token(State(fake): State<FakeKms>, Form(request): Form<TokenRequest>) -> Response {
    #[derive(Deserialize)]
    struct Claims {
        scope: String,
    }
    let mut validation = Validation::new(Algorithm::RS256);
    validation.set_audience(&[fake.token_uri()]);
    validation.set_issuer(&[CLIENT_EMAIL]);
    let claims =
        jsonwebtoken::decode::<Claims>(&request.assertion, &ACCOUNT_KEY.public(), &validation);
    let mut w = fake.world();
    w.token_calls += 1;
    if request.grant_type != GRANT_TYPE || !claims.is_ok_and(|c| c.claims.scope == SCOPE) {
        return (
            StatusCode::BAD_REQUEST,
            Json(
                json!({ "error": "invalid_grant", "error_description": "Invalid JWT Signature." }),
            ),
        )
            .into_response();
    }
    let access_token = format!("ya29.fake-{}", w.token_calls);
    w.tokens.insert(access_token.clone());
    Json(json!({ "access_token": access_token, "expires_in": 3600, "token_type": "Bearer" }))
        .into_response()
}

#[derive(Deserialize)]
struct SignRequest {
    digest: Digest,
}

#[derive(Deserialize)]
struct Digest {
    sha256: String,
}

/// `POST /v1/{key version}:asymmetricSign`: PKCS #1 v1.5 over the given SHA-256 digest.
async fn asymmetric_sign(
    State(fake): State<FakeKms>,
    Path(path): Path<String>,
    headers: HeaderMap,
    Json(request): Json<SignRequest>,
) -> Response {
    let mut w = fake.world();
    w.sign_calls += 1;
    if let Some(status) = w.failing_sign.take() {
        return google_error(status, "The service is currently unavailable.");
    }
    if !bearer(&headers).is_some_and(|token| w.tokens.contains(token)) {
        return google_error(
            StatusCode::UNAUTHORIZED,
            "Request had invalid authentication credentials.",
        );
    }
    let Some(name) = path.strip_suffix(":asymmetricSign") else {
        return google_error(StatusCode::NOT_FOUND, "Not found.");
    };
    let Some(der) = w.keys.get(name) else {
        return google_error(
            StatusCode::NOT_FOUND,
            &format!("CryptoKeyVersion {name} not found."),
        );
    };
    let base64 = base64::engine::general_purpose::STANDARD;
    let Some(digest) = base64
        .decode(&request.digest.sha256)
        .ok()
        .filter(|d| d.len() == 32)
    else {
        return google_error(StatusCode::BAD_REQUEST, "digest.sha256 is not 32 bytes.");
    };
    Json(json!({ "name": name, "signature": base64.encode(sign_digest(der, &digest)) }))
        .into_response()
}

/// Signs a SHA-256 digest as KMS's `RSA_SIGN_PKCS1_*_SHA256` keys do: the RS256 signature of what it is the digest
/// of.
fn sign_digest(pkcs8: &[u8], sha256: &[u8]) -> Vec<u8> {
    use aws_lc_rs::{
        digest::{self, Digest},
        rsa::KeyPair,
        signature::RSA_PKCS1_SHA256,
    };
    let pair = KeyPair::from_pkcs8(pkcs8).expect("a test key");
    let digest = Digest::import_less_safe(sha256, &digest::SHA256).expect("a SHA-256 digest");
    let mut signature = vec![0; pair.public_modulus_len()];
    pair.sign_digest(&RSA_PKCS1_SHA256, &digest, &mut signature)
        .expect("sign the digest");
    signature
}

#[cfg(test)]
mod tests {
    use super::*;
    use jsonwebtoken::{EncodingKey, Header};
    use serde_json::Value;
    use sha2::{Digest as _, Sha256};

    const KEY: &str = "projects/p/locations/l/keyRings/r/cryptoKeys/k/cryptoKeyVersions/1";

    async fn access_token(fake: &FakeKms, assertion_key: &TestKey) -> reqwest::Response {
        let now = crate::now();
        let assertion = jsonwebtoken::encode(
            &Header::new(Algorithm::RS256),
            &json!({ "iss": CLIENT_EMAIL, "scope": SCOPE, "aud": fake.token_uri(), "iat": now, "exp": now + 3600 }),
            &EncodingKey::from_rsa_pem(assertion_key.pem.as_bytes()).expect("the test key"),
        )
        .expect("sign the assertion");
        reqwest::Client::new()
            .post(fake.token_uri())
            .header("content-type", "application/x-www-form-urlencoded")
            .body(format!(
                "grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Ajwt-bearer&assertion={assertion}"
            ))
            .send()
            .await
            .expect("the fake answers")
    }

    async fn sign(fake: &FakeKms, name: &str, token: &str, digest: &[u8]) -> reqwest::Response {
        let sha256 = base64::engine::general_purpose::STANDARD.encode(digest);
        reqwest::Client::new()
            .post(format!("{}/v1/{name}:asymmetricSign", fake.url))
            .bearer_auth(token)
            .json(&json!({ "digest": { "sha256": sha256 } }))
            .send()
            .await
            .expect("the fake answers")
    }

    #[tokio::test]
    async fn fake_kms_signature_verifies_with_the_public_key() {
        let fake = FakeKms::start().await;
        fake.register_app_key(KEY);
        let answer: Value = access_token(&fake, &ACCOUNT_KEY)
            .await
            .json()
            .await
            .unwrap();
        let token = answer["access_token"].as_str().unwrap();

        let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
        let input = format!(
            "{}.{}",
            b64.encode(r#"{"alg":"RS256","typ":"JWT"}"#),
            b64.encode(json!({ "iss": "1", "exp": crate::now() + 600 }).to_string())
        );
        let response = sign(&fake, KEY, token, &Sha256::digest(input.as_bytes())).await;
        assert_eq!(response.status(), 200);
        let answer: Value = response.json().await.unwrap();
        let signature = base64::engine::general_purpose::STANDARD
            .decode(answer["signature"].as_str().unwrap())
            .unwrap();
        let jwt = format!("{input}.{}", b64.encode(signature));
        let mut validation = Validation::new(Algorithm::RS256);
        validation.validate_aud = false;
        jsonwebtoken::decode::<Value>(&jwt, &APP_KEY.public(), &validation)
            .expect("the App key's public half checks the signature");
        assert_eq!((fake.token_calls(), fake.sign_calls()), (1, 1));
    }

    #[tokio::test]
    async fn fake_kms_refuses_what_google_would() {
        let fake = FakeKms::start().await;
        fake.register_app_key(KEY);
        let forged = access_token(&fake, &APP_KEY).await;
        assert_eq!(
            forged.status(),
            400,
            "an assertion not signed by the account"
        );
        let answer: Value = access_token(&fake, &ACCOUNT_KEY)
            .await
            .json()
            .await
            .unwrap();
        let token = answer["access_token"].as_str().unwrap();
        let digest = [7; 32];
        for (name, token, status) in [
            (KEY, "ya29.made-up", 401),
            (
                "projects/p/locations/l/keyRings/r/cryptoKeys/other/cryptoKeyVersions/1",
                token,
                404,
            ),
        ] {
            assert_eq!(
                sign(&fake, name, token, &digest).await.status(),
                status,
                "{name}"
            );
        }
        fake.fail_next_sign(StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(sign(&fake, KEY, token, &digest).await.status(), 503);
        assert_eq!(sign(&fake, KEY, token, &digest).await.status(), 200);
    }
}
