use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use ring::hmac;
use serde::Deserialize;

pub(crate) struct SessionPolicy {
    key: hmac::Key,
    issuer: String,
    audience: String,
}

impl SessionPolicy {
    pub(crate) fn new(secret: &str, issuer: String, audience: String) -> Self {
        Self {
            key: hmac::Key::new(hmac::HMAC_SHA256, secret.as_bytes()),
            issuer,
            audience,
        }
    }

    /// Signs an encoded claims object as a compact HS256 token.
    pub(crate) fn sign(&self, claims: &str) -> String {
        let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"HS256"}"#);
        let payload = URL_SAFE_NO_PAD.encode(claims);
        let signed = format!("{header}.{payload}");
        let signature = URL_SAFE_NO_PAD.encode(hmac::sign(&self.key, signed.as_bytes()).as_ref());
        format!("{signed}.{signature}")
    }

    /// Returns the account and its session version, or `None` for a token this
    /// installation did not issue or no longer accepts.
    pub(crate) fn verify(&self, token: &str, now: u64) -> Option<(i32, i32)> {
        let (signed, signature) = token.rsplit_once('.')?;
        let (header, payload) = signed.split_once('.')?;
        let header = URL_SAFE_NO_PAD.decode(header).ok()?;
        let header: JwtHeader = serde_json::from_slice(&header).ok()?;
        if header.alg != "HS256" {
            return None;
        }
        let signature = URL_SAFE_NO_PAD.decode(signature).ok()?;
        hmac::verify(&self.key, signed.as_bytes(), &signature).ok()?;

        let payload = URL_SAFE_NO_PAD.decode(payload).ok()?;
        let claims: JwtClaims = serde_json::from_slice(&payload).ok()?;
        let audience_matches = match &claims.aud {
            Audience::Single(audience) => audience == &self.audience,
            Audience::Multiple(audiences) => {
                audiences.iter().any(|audience| audience == &self.audience)
            }
        };
        if claims.iss != self.issuer || !audience_matches || claims.exp <= now {
            return None;
        }
        if claims.nbf.is_some_and(|not_before| not_before > now) {
            return None;
        }
        // Subjects are canonical integers.
        let account = claims.sub.parse::<i32>().ok()?;
        if account <= 0 || account.to_string() != claims.sub {
            return None;
        }
        Some((account, claims.sv.unwrap_or(0)))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct JwtHeader {
    alg: String,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Audience {
    Single(String),
    Multiple(Vec<String>),
}

#[derive(Deserialize)]
struct JwtClaims {
    sub: String,
    iss: String,
    aud: Audience,
    exp: u64,
    #[serde(rename = "iat")]
    _issued_at: u64,
    #[serde(default, deserialize_with = "not_before")]
    nbf: Option<u64>,
    sv: Option<i32>,
}

fn not_before<'de, D: serde::Deserializer<'de>>(input: D) -> Result<Option<u64>, D::Error> {
    u64::deserialize(input).map(Some)
}
