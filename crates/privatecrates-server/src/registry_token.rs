//! Read-only registry tokens (`pcr_…`), which an Actions OIDC token is exchanged for (SPEC §6.4): ES256 JWTs, signed
//! by a Cloud KMS key in deployments and by a local key in development, and verified here with the key's public half.

use apollo_errors::Error;
use aws_lc_rs::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair as _};
use base64::Engine;
use jsonwebtoken::{Algorithm, DecodingKey, EncodingKey, Header, Validation, errors::ErrorKind};
use miette::Diagnostic;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{
    config::SigningKey,
    github::now_secs,
    kms::{self, Kms, KmsError, KmsKeyVersion},
};

/// Read-only registry tokens (`pcr_…`): signed by us, verified without storage, valid for one hour.
pub struct RegistryTokens {
    signer: TokenSigner,
    decoding: DecodingKey,
    issuer: String,
}

enum TokenSigner {
    Local(EncodingKey),
    Kms(Box<Kms>, KmsKeyVersion),
}

pub const REGISTRY_TOKEN_PREFIX: &str = "pcr_";
const REGISTRY_TOKEN_TTL: u64 = 60 * 60;
/// KMS's name for the one kind of key that signs ES256.
const KMS_ALGORITHM: &str = "EC_SIGN_P256_SHA256";

/// Setting up or using the registry-token signing key failed. Holds no key, token or signature.
#[derive(Debug, Error, Diagnostic)]
pub enum RegistryTokenError {
    #[error("Cloud KMS failed")]
    #[diagnostic(code(registry_token::kms))]
    Kms {
        #[from]
        source: KmsError,
    },
    #[error("the key is not an EC P-256 private key in PKCS #8 PEM")]
    #[diagnostic(code(registry_token::key))]
    Key {
        #[source]
        source: jsonwebtoken::errors::Error,
    },
    #[error(
        "the KMS key version is {found}, not EC_SIGN_P256_SHA256; name a key version created with EC_SIGN_P256_SHA256"
    )]
    #[diagnostic(code(registry_token::wrong_algorithm))]
    WrongAlgorithm { found: String },
}

impl From<jsonwebtoken::errors::Error> for RegistryTokenError {
    fn from(source: jsonwebtoken::errors::Error) -> Self {
        Self::Key { source }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RegistryClaims {
    /// The URL of the server that issued the token; only that server accepts it.
    iss: String,
    /// The tenant slug.
    aud: String,
    /// The GitHub repository ID the token was issued to.
    sub: String,
    pub org_id: u64,
    pub scope: String,
    iat: u64,
    pub exp: u64,
    /// The login and user ID of the account that started the workflow run. Absent from tokens issued before tokens
    /// carried it.
    #[serde(default)]
    actor: Option<String>,
    #[serde(default)]
    actor_id: Option<u64>,
}

impl RegistryClaims {
    pub fn repository_id(&self) -> Option<u64> {
        self.sub.parse().ok()
    }

    /// The run's actor, login and user ID: `None` when the token names none.
    pub fn actor(&self) -> Option<(&str, u64)> {
        Some((self.actor.as_deref()?, self.actor_id?))
    }
}

impl RegistryTokens {
    /// Tokens signed with `key`, naming `issuer`, this server's URL, as the server that issued them. A key in KMS has
    /// its public half fetched once, over `http`; a KMS failure is returned, never retried.
    pub async fn connect(
        key: &SigningKey,
        issuer: String,
        http: &reqwest::Client,
    ) -> Result<Self, RegistryTokenError> {
        let (signer, decoding) = match key {
            SigningKey::Pem(pem) => {
                let encoding = EncodingKey::from_ec_pem(pem)?;
                let pair =
                    EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, encoding.as_bytes())
                        .map_err(|_| {
                            jsonwebtoken::errors::Error::from(ErrorKind::InvalidEcdsaKey)
                        })?;
                let decoding = DecodingKey::from_ec_der(pair.public_key().as_ref());
                (TokenSigner::Local(encoding), decoding)
            }
            SigningKey::Kms { version, kms } => {
                let kms = Kms::new(http.clone(), kms.api.clone(), kms.credentials.clone());
                let public = kms.get_public_key(version, now_secs()).await?;
                if public.algorithm != KMS_ALGORITHM {
                    return Err(RegistryTokenError::WrongAlgorithm {
                        found: public.algorithm,
                    });
                }
                let decoding = DecodingKey::from_ec_pem(public.pem.as_bytes())?;
                (TokenSigner::Kms(Box::new(kms), version.clone()), decoding)
            }
        };
        Ok(Self {
            signer,
            decoding,
            issuer,
        })
    }

    /// A token for a workflow run in `repository_id`, started by `actor` (login and user ID), and when it expires.
    pub async fn issue(
        &self,
        slug: &str,
        org_id: u64,
        repository_id: u64,
        (actor, actor_id): (&str, u64),
    ) -> Result<(String, u64), RegistryTokenError> {
        let now = now_secs();
        let exp = now + REGISTRY_TOKEN_TTL;
        let claims = RegistryClaims {
            iss: self.issuer.clone(),
            aud: slug.into(),
            sub: repository_id.to_string(),
            org_id,
            scope: "read".into(),
            iat: now,
            exp,
            actor: Some(actor.into()),
            actor_id: Some(actor_id),
        };
        let header = Header::new(Algorithm::ES256);
        let jwt = match &self.signer {
            TokenSigner::Local(key) => jsonwebtoken::encode(&header, &claims, key)?,
            TokenSigner::Kms(kms, version) => {
                let input = kms::jwt_signing_input(&header, &claims)?;
                let digest: [u8; 32] = Sha256::digest(input.as_bytes()).into();
                let der = kms.asymmetric_sign(version, digest, now).await?;
                let signature = ecdsa_der_to_jose(&der).ok_or(KmsError::Malformed {
                    reason: "the signature is not a P-256 ECDSA signature",
                })?;
                let base64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
                format!("{input}.{}", base64.encode(signature))
            }
        };
        Ok((format!("{REGISTRY_TOKEN_PREFIX}{jwt}"), exp))
    }

    /// Verifies a registry token for this tenant. Only ES256 is accepted, whatever the token's header names.
    pub fn verify(&self, token: &str, slug: &str) -> Option<RegistryClaims> {
        let jwt = token.strip_prefix(REGISTRY_TOKEN_PREFIX)?;
        let mut validation = Validation::new(Algorithm::ES256);
        validation.set_issuer(&[&self.issuer]);
        validation.set_audience(&[slug]);
        validation.leeway = 0;
        jsonwebtoken::decode::<RegistryClaims>(jwt, &self.decoding, &validation)
            .ok()
            .map(|d| d.claims)
            .filter(|c| c.scope == "read")
    }
}

/// An ECDSA P-256 signature as KMS gives it, DER's `SEQUENCE { INTEGER r, INTEGER s }`, as ES256 wants it: r then s,
/// 32 bytes each, big-endian. `None` for anything else: another tag, a long-form or non-minimal length, a negative or
/// non-minimal integer, one longer than 32 bytes, or trailing bytes.
fn ecdsa_der_to_jose(der: &[u8]) -> Option<[u8; 64]> {
    let (sequence, rest) = der_element(der, 0x30)?;
    let (r, sequence) = der_element(sequence, 0x02)?;
    let (s, sequence) = der_element(sequence, 0x02)?;
    if !rest.is_empty() || !sequence.is_empty() {
        return None;
    }
    let mut jose = [0; 64];
    jose[..32].copy_from_slice(&scalar(r)?);
    jose[32..].copy_from_slice(&scalar(s)?);
    Some(jose)
}

/// The contents of the DER element of tag `tag` that `der` starts with, and what follows it. Only short-form lengths
/// are read: a P-256 signature's longest element, its sequence, holds at most 70 bytes.
fn der_element(der: &[u8], tag: u8) -> Option<(&[u8], &[u8])> {
    let [found, len, rest @ ..] = der else {
        return None;
    };
    if *found != tag || *len >= 0x80 {
        return None;
    }
    rest.split_at_checked(usize::from(*len))
}

/// A DER INTEGER's contents, a non-negative integer of at most 32 bytes, left-padded to 32.
fn scalar(integer: &[u8]) -> Option<[u8; 32]> {
    let digits = match integer {
        [] => return None,
        // A leading zero is only there to keep the next byte's top bit from reading as a sign.
        [0, next, ..] if next & 0x80 == 0 => return None,
        [0, digits @ ..] => digits,
        [first, ..] if first & 0x80 != 0 => return None,
        digits => digits,
    };
    let mut padded = [0; 32];
    padded
        .get_mut(32usize.checked_sub(digits.len())?..)?
        .copy_from_slice(digits);
    Some(padded)
}

#[cfg(test)]
mod tests {
    use super::*;
    use aws_lc_rs::{
        rand::SystemRandom,
        signature::{ECDSA_P256_SHA256_ASN1_SIGNING, ECDSA_P256_SHA256_FIXED, UnparsedPublicKey},
    };

    const ISSUER: &str = "https://privatecrates.dev";

    async fn tokens(issuer: &str) -> RegistryTokens {
        let pem = privatecrates_testkit::kms::registry_token_private_key();
        RegistryTokens::connect(
            &SigningKey::Pem(pem.into_bytes()),
            issuer.into(),
            &reqwest::Client::new(),
        )
        .await
        .unwrap()
    }

    /// Claims as [`RegistryTokens::issue`] writes them, without an actor.
    fn claims_without_actor() -> serde_json::Value {
        let now = now_secs();
        serde_json::json!({
            "iss": ISSUER,
            "aud": "acme",
            "sub": "5",
            "org_id": 100,
            "scope": "read",
            "iat": now,
            "exp": now + REGISTRY_TOKEN_TTL,
        })
    }

    fn local_key(tokens: &RegistryTokens) -> &EncodingKey {
        match &tokens.signer {
            TokenSigner::Local(key) => key,
            TokenSigner::Kms(..) => unreachable!("a PEM key signs locally"),
        }
    }

    #[tokio::test]
    async fn registry_tokens_are_bound_to_their_tenant() {
        let tokens = tokens(ISSUER).await;
        let (token, _) = tokens.issue("acme", 100, 5, ("alice", 7)).await.unwrap();
        assert!(token.starts_with("pcr_"));
        let claims = tokens.verify(&token, "acme").unwrap();
        assert_eq!(claims.repository_id(), Some(5));
        assert_eq!(claims.org_id, 100);
        assert_eq!(claims.actor(), Some(("alice", 7)));
        assert!(tokens.verify(&token, "other").is_none());
        assert!(tokens.verify(&token[4..], "acme").is_none());
    }

    #[tokio::test]
    async fn a_registry_token_from_another_server_is_refused() {
        let ours = tokens(ISSUER).await;
        let theirs = tokens("https://dev.privatecrates.dev").await;
        let (token, _) = ours.issue("acme", 100, 5, ("alice", 7)).await.unwrap();
        assert!(ours.verify(&token, "acme").is_some());
        assert!(theirs.verify(&token, "acme").is_none());
    }

    #[tokio::test]
    async fn a_registry_token_without_an_actor_verifies_and_names_none() {
        let tokens = tokens(ISSUER).await;
        let jwt = jsonwebtoken::encode(
            &Header::new(Algorithm::ES256),
            &claims_without_actor(),
            local_key(&tokens),
        )
        .unwrap();
        let claims = tokens
            .verify(&format!("{REGISTRY_TOKEN_PREFIX}{jwt}"), "acme")
            .unwrap();
        assert_eq!(claims.repository_id(), Some(5));
        assert_eq!(claims.actor(), None);
    }

    /// Signed by another P-256 key, or HS256 with the public key as the secret: neither verifies.
    #[tokio::test]
    async fn a_registry_token_not_signed_by_our_key_is_refused() {
        let tokens = tokens(ISSUER).await;
        let other = EcdsaKeyPair::generate(&ECDSA_P256_SHA256_FIXED_SIGNING)
            .and_then(|pair| pair.to_pkcs8v1())
            .unwrap();
        let ours = EcdsaKeyPair::from_pkcs8(
            &ECDSA_P256_SHA256_FIXED_SIGNING,
            local_key(&tokens).as_bytes(),
        )
        .unwrap();
        for (header, key) in [
            (
                Header::new(Algorithm::ES256),
                EncodingKey::from_ec_der(other.as_ref()),
            ),
            (
                Header::new(Algorithm::HS256),
                EncodingKey::from_secret(ours.public_key().as_ref()).unwrap(),
            ),
        ] {
            let jwt = jsonwebtoken::encode(&header, &claims_without_actor(), &key).unwrap();
            assert!(
                tokens
                    .verify(&format!("{REGISTRY_TOKEN_PREFIX}{jwt}"), "acme")
                    .is_none(),
                "{:?}",
                header.alg
            );
        }
    }

    #[tokio::test]
    async fn a_key_that_is_not_p256_is_refused() {
        let rsa = privatecrates_testkit::app_private_key();
        let refused = RegistryTokens::connect(
            &SigningKey::Pem(rsa.as_bytes().to_vec()),
            ISSUER.into(),
            &reqwest::Client::new(),
        )
        .await;
        assert!(matches!(refused, Err(RegistryTokenError::Key { .. })));
    }

    /// `value`, a big-endian unsigned integer, as a DER INTEGER: the fewest bytes, with a zero before a top bit.
    fn der_integer(value: &[u8]) -> Vec<u8> {
        let digits: Vec<u8> = value.iter().copied().skip_while(|b| *b == 0).collect();
        let mut contents = match digits.first() {
            None => vec![0],
            Some(first) if first & 0x80 != 0 => vec![0],
            Some(_) => vec![],
        };
        contents.extend(digits);
        let mut der = vec![0x02, contents.len() as u8];
        der.extend(contents);
        der
    }

    fn der_signature(r: &[u8], s: &[u8]) -> Vec<u8> {
        let body = [der_integer(r), der_integer(s)].concat();
        let mut der = vec![0x30, body.len() as u8];
        der.extend(body);
        der
    }

    /// Over random r and s, some with leading zero bytes and some with the top bit set, the DER signature reads back
    /// as r then s.
    #[test]
    fn der_signatures_read_back_as_r_then_s() {
        let seed: u64 = 0x0e5_256;
        println!("seed {seed:#x}");
        let mut state = seed;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let mut scalar = || {
            let mut value = [0u8; 32];
            value.iter_mut().for_each(|b| *b = next() as u8);
            let zeros = (next() % 34) as usize;
            value[..zeros.min(32)].fill(0);
            value
        };
        for _ in 0..5000 {
            let (r, s) = (scalar(), scalar());
            let jose = ecdsa_der_to_jose(&der_signature(&r, &s));
            assert_eq!(
                jose,
                Some([r, s].concat().try_into().unwrap()),
                "seed {seed:#x}: {r:?} {s:?}"
            );
        }
    }

    /// What aws-lc-rs signs in DER verifies, once read, as the fixed-size signature ES256 carries.
    #[test]
    fn a_der_signature_verifies_once_read() {
        let pkcs8 = EcdsaKeyPair::generate(&ECDSA_P256_SHA256_ASN1_SIGNING)
            .and_then(|pair| pair.to_pkcs8v1())
            .unwrap();
        let pair =
            EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, pkcs8.as_ref()).unwrap();
        let public = UnparsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, pair.public_key().as_ref());
        for i in 0..200u32 {
            let message = i.to_be_bytes();
            let der = pair.sign(&SystemRandom::new(), &message).unwrap();
            let jose = ecdsa_der_to_jose(der.as_ref()).expect("a DER signature");
            public
                .verify(&message, &jose)
                .expect("the fixed signature verifies");
        }
    }

    #[test]
    fn malformed_der_signatures_are_refused() {
        let one = [1u8; 32];
        let valid = der_signature(&one, &one);
        let integer = der_integer(&one);
        let with = |prefix: &[u8], parts: &[&[u8]]| -> Vec<u8> {
            let body = parts.concat();
            [prefix, &[body.len() as u8], &body].concat()
        };
        let thirty_three = [[0x01].as_slice(), &[0xff; 32]].concat();
        for (case, der) in [
            ("empty", vec![]),
            ("trailing bytes", [valid.as_slice(), &[0]].concat()),
            (
                "a third integer",
                with(&[0x30], &[&integer, &integer, &integer]),
            ),
            ("one integer", with(&[0x30], &[&integer])),
            (
                "a SET, not a SEQUENCE",
                with(&[0x31], &[&integer, &integer]),
            ),
            (
                "a BIT STRING, not an INTEGER",
                with(&[0x30], &[&[0x03, 1, 1], &integer]),
            ),
            (
                "a long-form length",
                [&[0x30, 0x81, valid.len() as u8 - 2], &valid[2..]].concat(),
            ),
            (
                "a length past the end",
                [&[0x30, valid.len() as u8], &valid[2..]].concat(),
            ),
            ("an empty integer", with(&[0x30], &[&[0x02, 0], &integer])),
            (
                "33 bytes without a sign zero",
                with(&[0x30], &[&with(&[0x02], &[&thirty_three]), &integer]),
            ),
            (
                "33 bytes after the sign zero",
                with(&[0x30], &[&with(&[0x02], &[&[0], &[0xff; 33]]), &integer]),
            ),
            (
                "a needless leading zero",
                with(&[0x30], &[&[0x02, 2, 0, 1], &integer]),
            ),
            (
                "a negative integer",
                with(&[0x30], &[&[0x02, 1, 0x80], &integer]),
            ),
        ] {
            assert_eq!(ecdsa_der_to_jose(&der), None, "{case}");
        }
        assert!(ecdsa_der_to_jose(&valid).is_some());
    }
}
