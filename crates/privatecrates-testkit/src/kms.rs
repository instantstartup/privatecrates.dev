//! An in-process fake of the Google endpoints the server signs and decrypts with: the OAuth token endpoint, which
//! takes a service account's signed assertion for an access token, and Cloud KMS's `asymmetricSign`, which signs a
//! SHA-256 digest with a key only it holds, `publicKey`, which gives that key's public half, and `decrypt`, which
//! gives back what it encrypted.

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
use base64::{Engine, engine::general_purpose::STANDARD};
use bytes::Bytes;
use jsonwebtoken::{Algorithm, Validation};
use serde::Deserialize;
use serde_json::json;

use crate::{APP_KEY, TestKey, bearer, pem};

/// The fake service account's key, which signs its assertions to the token endpoint.
static ACCOUNT_KEY: LazyLock<TestKey> = LazyLock::new(TestKey::generate);

/// The EC P-256 key [`FakeKms::register_ec_key`] holds, PKCS #8 DER; generated once per test run.
static EC_KEY: LazyLock<Vec<u8>> = LazyLock::new(|| {
    use aws_lc_rs::signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair};
    EcdsaKeyPair::generate(&ECDSA_P256_SHA256_ASN1_SIGNING)
        .and_then(|pair| pair.to_pkcs8v1())
        .expect("generate a test P-256 key")
        .as_ref()
        .to_vec()
});

/// The private key [`FakeKms::register_ec_key`] holds, PKCS #8 PEM-encoded, for a server that signs registry tokens
/// itself rather than through KMS.
pub fn registry_token_private_key() -> String {
    pem("PRIVATE KEY", &EC_KEY)
}

/// A key version the fake holds: which of the test run's keys, and so how it signs.
#[derive(Clone, Copy)]
enum KeyKind {
    /// The fake Apps' RSA key, `RSA_SIGN_PKCS1_2048_SHA256`.
    App,
    /// [`EC_KEY`], `EC_SIGN_P256_SHA256`.
    Ec,
}

impl KeyKind {
    fn algorithm(self) -> &'static str {
        match self {
            Self::App => "RSA_SIGN_PKCS1_2048_SHA256",
            Self::Ec => "EC_SIGN_P256_SHA256",
        }
    }

    /// The public half, a SubjectPublicKeyInfo PEM as KMS gives it.
    fn public_pem(self) -> String {
        use aws_lc_rs::{
            encoding::{AsDer, PublicKeyX509Der},
            rsa::KeyPair,
            signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair, KeyPair as _},
        };
        let der: PublicKeyX509Der<'static> = match self {
            Self::App => KeyPair::from_pkcs8(&APP_KEY.der)
                .expect("a test key")
                .public_key()
                .as_der(),
            Self::Ec => EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &EC_KEY)
                .expect("a test key")
                .public_key()
                .as_der(),
        }
        .expect("encode a public key");
        pem("PUBLIC KEY", der.as_ref())
    }

    /// Signs a SHA-256 digest as KMS does: PKCS #1 v1.5 for the RSA key, a DER-encoded ECDSA signature for the EC one.
    fn sign_digest(self, sha256: &[u8]) -> Vec<u8> {
        use aws_lc_rs::{
            digest::{self, Digest},
            rsa::KeyPair,
            signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair, RSA_PKCS1_SHA256},
        };
        let digest = Digest::import_less_safe(sha256, &digest::SHA256).expect("a SHA-256 digest");
        match self {
            Self::App => {
                let pair = KeyPair::from_pkcs8(&APP_KEY.der).expect("a test key");
                let mut signature = vec![0; pair.public_modulus_len()];
                pair.sign_digest(&RSA_PKCS1_SHA256, &digest, &mut signature)
                    .expect("sign the digest");
                signature
            }
            Self::Ec => EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &EC_KEY)
                .expect("a test key")
                .sign_digest(&digest)
                .expect("sign the digest")
                .as_ref()
                .to_vec(),
        }
    }
}

pub const CLIENT_EMAIL: &str = "signer@fake-project.iam.gserviceaccount.com";
const SCOPE: &str = "https://www.googleapis.com/auth/cloudkms";
const GRANT_TYPE: &str = "urn:ietf:params:oauth:grant-type:jwt-bearer";

#[derive(Default)]
struct World {
    /// Key version name → which key it is.
    keys: HashMap<String, KeyKind>,
    /// The access tokens handed out.
    tokens: HashSet<String>,
    /// (key name, ciphertext) → the plaintext [`FakeKms::wrap`] encrypted.
    wrapped: HashMap<(String, Vec<u8>), Vec<u8>>,
    token_calls: usize,
    sign_calls: usize,
    decrypt_calls: usize,
    public_key_calls: usize,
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
            .route("/v1/{*name}", post(key_call).get(public_key))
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
        self.world().keys.insert(name.into(), KeyKind::App);
    }

    /// Holds an EC P-256 key under the key version `name`, generated once per test run: its private half is
    /// [`registry_token_private_key`].
    pub fn register_ec_key(&self, name: &str) {
        self.world().keys.insert(name.into(), KeyKind::Ec);
    }

    /// Encrypts `plaintext` under the key `name`: the base64 ciphertext, as `SESSION_KEY_WRAPPED` holds one, which
    /// only a decrypt under that key opens.
    pub fn wrap(&self, name: &str, plaintext: &[u8]) -> String {
        let mut ciphertext = vec![0; 64];
        aws_lc_rs::rand::fill(&mut ciphertext).expect("random bytes");
        let encoded = STANDARD.encode(&ciphertext);
        self.world()
            .wrapped
            .insert((name.into(), ciphertext), plaintext.to_vec());
        encoded
    }

    /// How many decrypt requests arrived, failed ones included.
    pub fn decrypt_calls(&self) -> usize {
        self.world().decrypt_calls
    }

    /// How many signing requests arrived, failed ones included.
    pub fn sign_calls(&self) -> usize {
        self.world().sign_calls
    }

    /// How many requests for a key's public half arrived, failed ones included.
    pub fn public_key_calls(&self) -> usize {
        self.world().public_key_calls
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

/// `POST /v1/{name}:{verb}`, to the verb's handler.
async fn key_call(
    State(fake): State<FakeKms>,
    Path(path): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Some(name) = path.strip_suffix(":asymmetricSign") {
        asymmetric_sign(&fake, name, &headers, &body)
    } else if let Some(name) = path.strip_suffix(":decrypt") {
        decrypt(&fake, name, &headers, &body)
    } else {
        google_error(StatusCode::NOT_FOUND, "Not found.")
    }
}

/// `GET /v1/{key version}/publicKey`: the key's public half and its algorithm.
async fn public_key(
    State(fake): State<FakeKms>,
    Path(path): Path<String>,
    headers: HeaderMap,
) -> Response {
    let mut w = fake.world();
    w.public_key_calls += 1;
    let Some(name) = path.strip_suffix("/publicKey") else {
        return google_error(StatusCode::NOT_FOUND, "Not found.");
    };
    if !bearer(&headers).is_some_and(|token| w.tokens.contains(token)) {
        return unauthenticated();
    }
    let Some(kind) = w.keys.get(name).copied() else {
        return google_error(
            StatusCode::NOT_FOUND,
            &format!("CryptoKeyVersion {name} not found."),
        );
    };
    Json(json!({ "name": name, "algorithm": kind.algorithm(), "pem": kind.public_pem() }))
        .into_response()
}

fn unauthenticated() -> Response {
    google_error(
        StatusCode::UNAUTHORIZED,
        "Request had invalid authentication credentials.",
    )
}

#[derive(Deserialize)]
struct SignRequest {
    digest: Digest,
}

#[derive(Deserialize)]
struct Digest {
    sha256: String,
}

/// `POST /v1/{key version}:asymmetricSign`: the given SHA-256 digest signed with the key, as [`KeyKind::sign_digest`].
fn asymmetric_sign(fake: &FakeKms, name: &str, headers: &HeaderMap, body: &[u8]) -> Response {
    let mut w = fake.world();
    w.sign_calls += 1;
    if let Some(status) = w.failing_sign.take() {
        return google_error(status, "The service is currently unavailable.");
    }
    if !bearer(headers).is_some_and(|token| w.tokens.contains(token)) {
        return unauthenticated();
    }
    let Ok(request) = serde_json::from_slice::<SignRequest>(body) else {
        return google_error(StatusCode::BAD_REQUEST, "Invalid JSON payload received.");
    };
    let Some(kind) = w.keys.get(name).copied() else {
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
    Json(json!({ "name": name, "signature": base64.encode(kind.sign_digest(&digest)) }))
        .into_response()
}

#[derive(Deserialize)]
struct DecryptRequest {
    ciphertext: String,
}

/// `POST /v1/{key}:decrypt`: what [`FakeKms::wrap`] encrypted under this key, and nothing else.
fn decrypt(fake: &FakeKms, name: &str, headers: &HeaderMap, body: &[u8]) -> Response {
    let mut w = fake.world();
    w.decrypt_calls += 1;
    if !bearer(headers).is_some_and(|token| w.tokens.contains(token)) {
        return unauthenticated();
    }
    let plaintext = serde_json::from_slice::<DecryptRequest>(body)
        .ok()
        .and_then(|request| STANDARD.decode(request.ciphertext).ok())
        .and_then(|ciphertext| w.wrapped.get(&(name.to_owned(), ciphertext)));
    match plaintext {
        Some(plaintext) => Json(json!({ "plaintext": STANDARD.encode(plaintext) })).into_response(),
        None => google_error(
            StatusCode::BAD_REQUEST,
            "Decryption failed: the ciphertext is invalid.",
        ),
    }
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

    async fn public_key(fake: &FakeKms, name: &str, token: &str) -> reqwest::Response {
        reqwest::Client::new()
            .get(format!("{}/v1/{name}/publicKey", fake.url))
            .bearer_auth(token)
            .send()
            .await
            .expect("the fake answers")
    }

    #[tokio::test]
    async fn fake_kms_ec_signature_verifies_with_its_public_key() {
        use aws_lc_rs::signature::{ECDSA_P256_SHA256_ASN1, UnparsedPublicKey};
        const APP: &str = "projects/p/locations/l/keyRings/r/cryptoKeys/app/cryptoKeyVersions/1";
        let fake = FakeKms::start().await;
        fake.register_ec_key(KEY);
        fake.register_app_key(APP);
        let answer: Value = access_token(&fake, &ACCOUNT_KEY)
            .await
            .json()
            .await
            .unwrap();
        let token = answer["access_token"].as_str().unwrap();

        let input = "eyJhbGciOiJFUzI1NiJ9.e30";
        let response = sign(&fake, KEY, token, &Sha256::digest(input.as_bytes())).await;
        assert_eq!(response.status(), 200);
        let answer: Value = response.json().await.unwrap();
        let signature = STANDARD
            .decode(answer["signature"].as_str().unwrap())
            .unwrap();

        let answer: Value = public_key(&fake, KEY, token).await.json().await.unwrap();
        assert_eq!(answer["algorithm"], "EC_SIGN_P256_SHA256");
        let pem = answer["pem"].as_str().unwrap();
        jsonwebtoken::DecodingKey::from_ec_pem(pem.as_bytes()).expect("an EC public key PEM");
        let spki: String = pem.lines().filter(|l| !l.starts_with("-----")).collect();
        UnparsedPublicKey::new(&ECDSA_P256_SHA256_ASN1, STANDARD.decode(spki).unwrap())
            .verify(input.as_bytes(), &signature)
            .expect("the DER signature checks with the fetched public half");

        let answer: Value = public_key(&fake, APP, token).await.json().await.unwrap();
        assert_eq!(answer["algorithm"], "RSA_SIGN_PKCS1_2048_SHA256");
        jsonwebtoken::DecodingKey::from_rsa_pem(answer["pem"].as_str().unwrap().as_bytes())
            .expect("an RSA public key PEM");
        assert_eq!(public_key(&fake, KEY, "ya29.made-up").await.status(), 401);
        assert_eq!(fake.public_key_calls(), 3);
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

    #[tokio::test]
    async fn fake_kms_decrypts_only_what_it_wrapped() {
        const SESSION_KEY: &str = "projects/p/locations/l/keyRings/r/cryptoKeys/session";
        const OTHER_KEY: &str = "projects/p/locations/l/keyRings/r/cryptoKeys/other";
        let fake = FakeKms::start().await;
        let wrapped = fake.wrap(SESSION_KEY, b"the session key");
        let answer: Value = access_token(&fake, &ACCOUNT_KEY)
            .await
            .json()
            .await
            .unwrap();
        let token = answer["access_token"].as_str().unwrap();
        let decrypt = |name: &str, token: &str| {
            reqwest::Client::new()
                .post(format!("{}/v1/{name}:decrypt", fake.url))
                .bearer_auth(token)
                .json(&json!({ "ciphertext": wrapped }))
                .send()
        };

        let response = decrypt(SESSION_KEY, token).await.unwrap();
        assert_eq!(response.status(), 200);
        let answer: Value = response.json().await.unwrap();
        let plaintext = STANDARD
            .decode(answer["plaintext"].as_str().unwrap())
            .unwrap();
        assert_eq!(plaintext, b"the session key");
        for (name, token, status) in [(OTHER_KEY, token, 400), (SESSION_KEY, "ya29.made-up", 401)] {
            assert_eq!(
                decrypt(name, token).await.unwrap().status(),
                status,
                "{name} {token}"
            );
        }
        assert_eq!(fake.decrypt_calls(), 3);
    }
}
