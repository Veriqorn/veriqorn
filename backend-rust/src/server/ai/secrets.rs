//! The credentials in the AI settings.
//!
//! The Bun backend keeps them in `settings` as plain text and sends them to the
//! browser. This server still reads such rows, but it writes a credential only
//! encrypted and never sends it back: `apiKey` becomes `apiKeyEncrypted` in the
//! database and `apiKeyConfigured` in a response. The encryption is the one Bun
//! uses for the credentials of the object storage.
//!
//! A client that saves an entry without its credential, or with an empty one,
//! keeps the stored credential as long as the entry still names the same
//! destination. `null` removes it.

use crate::server::{error::HttpError, state::ServerState};
use axum::http::StatusCode;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use ring::{
    aead::{AES_256_GCM, Aad, LessSafeKey, NONCE_LEN, Nonce, UnboundKey},
    rand::{SecureRandom, SystemRandom},
};
use serde_json::{Map, Value};

type Entry = Map<String, Value>;

pub const LLM_CONNECTION: &str = "aiLlmConnection";
pub const REPOSITORIES: &str = "aiAnalysisRepositories";
/// Both hold evidence connectors: the first is written by the settings page.
pub const CONNECTORS: [&str; 2] = ["aiConnectors", "aiAnalysisEvidenceConnectors"];

/// The fields of a setting that hold credentials.
fn secret_fields(setting: &str) -> Option<&'static [&'static str]> {
    match setting {
        LLM_CONNECTION => Some(&["apiKey"]),
        REPOSITORIES => Some(&["authToken", "authPassword"]),
        "aiEvidenceConnectors" => Some(&["authToken", "apiKey"]),
        _ if CONNECTORS.contains(&setting) => Some(&["authToken", "apiKey"]),
        _ => None,
    }
}

/// Whether the setting holds credentials. `setting` is a name without a project.
pub fn covers(setting: &str) -> bool {
    secret_fields(setting).is_some()
}

fn sealed_name(field: &str) -> String {
    format!("{field}Encrypted")
}

fn flag_name(field: &str) -> String {
    format!("{field}Configured")
}

/// The objects of a setting: the connection itself, the entries of a list or
/// those of `{"connectors": […]}`.
fn entries<'a>(setting: &str, value: &'a mut Value) -> Option<Vec<&'a mut Value>> {
    if setting == LLM_CONNECTION {
        return value.is_object().then(|| vec![value]);
    }
    let list = match value {
        Value::Array(list) => list,
        Value::Object(object) => object.get_mut("connectors")?.as_array_mut()?,
        _ => return None,
    };
    list.iter()
        .all(Value::is_object)
        .then(|| list.iter_mut().collect())
}

/// Where the credential goes. It stays with the entry only while this is the
/// same, so nobody can send a stored credential to another server.
pub fn destination(entry: &Entry) -> String {
    let text = |names: &[&str]| {
        let value = names.iter().find_map(|name| entry.get(*name)?.as_str());
        value.unwrap_or_default().trim().to_owned()
    };
    let url = text(&["endpointUrl", "url", "baseUrl"]);
    format!(
        "{}\n{}\n{}",
        text(&["id"]),
        text(&["provider", "type"]).to_ascii_lowercase(),
        url.trim_end_matches('/')
    )
}

fn invalid() -> HttpError {
    HttpError::bad_request("SETTING_VALIDATION", "Invalid value of an AI setting")
}

/// What a client may see of a stored setting.
pub fn hide(setting: &str, raw: &str) -> Value {
    let mut value: Value = serde_json::from_str(raw).unwrap_or_default();
    let Some(entries) = entries(setting, &mut value) else {
        return Value::Null;
    };
    let fields = secret_fields(setting).unwrap_or_default();
    for entry in entries.into_iter().filter_map(Value::as_object_mut) {
        for field in fields {
            let plain = entry.remove(*field);
            let sealed = entry.remove(&sealed_name(field));
            let plain = plain.is_some_and(|value| value.as_str().is_some_and(|v| !v.is_empty()));
            if plain || sealed.is_some() {
                entry.insert(flag_name(field), true.into());
            }
        }
    }
    value
}

/// The entries of a stored setting without their credentials. Those need not be
/// readable.
pub fn without_credentials(setting: &str, raw: &str) -> Vec<Entry> {
    let mut value = hide(setting, raw);
    let entries = entries(setting, &mut value).unwrap_or_default().into_iter();
    entries
        .filter_map(|entry| match entry.take() {
            Value::Object(entry) => Some(entry),
            _ => None,
        })
        .collect()
}

pub struct Sealer(Option<LessSafeKey>);

impl Sealer {
    pub fn new(state: &ServerState) -> Self {
        Self::with_key(state.config.storage.encryption_key)
    }

    fn with_key(key: Option<[u8; 32]>) -> Self {
        Self(
            key.and_then(|key| UnboundKey::new(&AES_256_GCM, &key).ok())
                .map(LessSafeKey::new),
        )
    }

    /// The value to store when a client sends `value` for a setting that
    /// [`covers`] names. `previous` is the stored text.
    pub fn store(
        &self,
        setting: &str,
        value: &Value,
        previous: Option<&str>,
    ) -> Result<Value, HttpError> {
        let mut value = match value {
            Value::String(raw) => serde_json::from_str(raw).map_err(|_| invalid())?,
            other => other.clone(),
        };
        if value.is_null() {
            return Ok(value);
        }
        let mut previous: Value = previous
            .and_then(|raw| serde_json::from_str(raw).ok())
            .unwrap_or_default();
        let previous = entries(setting, &mut previous).unwrap_or_default();
        let previous: Vec<&Entry> = previous
            .iter()
            .filter_map(|entry| entry.as_object())
            .collect();
        let fields = secret_fields(setting).unwrap_or_default();
        for entry in entries(setting, &mut value).ok_or_else(invalid)? {
            let entry = entry.as_object_mut().ok_or_else(invalid)?;
            let target = destination(entry);
            let stored = previous.iter().find(|old| destination(old) == target);
            for field in fields {
                let sealed = sealed_name(field);
                entry.remove(&sealed);
                entry.remove(&flag_name(field));
                let context = format!("{setting}\n{field}\n{target}");
                match entry.remove(*field) {
                    Some(Value::Null) => {}
                    Some(Value::String(text)) if !text.trim().is_empty() => {
                        entry.insert(sealed, self.seal(&context, text.trim())?.into());
                    }
                    None | Some(Value::String(_)) => {
                        let Some(stored) = stored else { continue };
                        if let Some(kept) = stored.get(&sealed) {
                            entry.insert(sealed, kept.clone());
                        } else if let Some(Value::String(plain)) = stored.get(*field)
                            && !plain.is_empty()
                        {
                            // A row of Bun. Without an encryption key it stays
                            // as it is, so other fields can still be changed.
                            if self.0.is_some() {
                                entry.insert(sealed, self.seal(&context, plain)?.into());
                            } else {
                                entry.insert((*field).to_owned(), plain.clone().into());
                            }
                        }
                    }
                    Some(_) => return Err(invalid()),
                }
            }
        }
        Ok(value)
    }

    /// Parses a stored setting and puts the credentials back into their fields.
    /// The result stays on the server.
    pub fn reveal(&self, setting: &str, raw: &str) -> Result<Vec<Entry>, HttpError> {
        let mut value: Value = serde_json::from_str(raw).unwrap_or_default();
        let fields = secret_fields(setting).unwrap_or_default();
        let mut revealed = Vec::new();
        for entry in entries(setting, &mut value).unwrap_or_default() {
            let Value::Object(mut entry) = entry.take() else {
                continue;
            };
            let target = destination(&entry);
            for field in fields {
                if let Some(sealed) = entry.remove(&sealed_name(field)) {
                    let context = format!("{setting}\n{field}\n{target}");
                    let text = sealed
                        .as_str()
                        .and_then(|sealed| self.open(&context, sealed));
                    let text = text.ok_or_else(|| {
                        unavailable(
                            "AI_CREDENTIALS_UNAVAILABLE",
                            "Stored AI credentials cannot be decrypted; check the backend encryption key",
                        )
                    })?;
                    entry.insert((*field).to_owned(), text.into());
                }
            }
            revealed.push(entry);
        }
        Ok(revealed)
    }

    /// `v1:<nonce>:<ciphertext>:<tag>` in base64url, AES-256-GCM. The context is
    /// authenticated, so the text opens only for the same entry.
    fn seal(&self, context: &str, text: &str) -> Result<String, HttpError> {
        let key = self.0.as_ref().ok_or_else(|| {
            unavailable(
                "AI_ENCRYPTION_KEY_REQUIRED",
                "Configure VERIQORN_STORAGE_ENCRYPTION_KEY with a 32-byte base64url key on the backend before saving AI credentials",
            )
        })?;
        let mut nonce = [0; NONCE_LEN];
        SystemRandom::new()
            .fill(&mut nonce)
            .map_err(HttpError::internal)?;
        let mut data = text.as_bytes().to_vec();
        let tag = key
            .seal_in_place_separate_tag(
                Nonce::assume_unique_for_key(nonce),
                Aad::from(context),
                &mut data,
            )
            .map_err(HttpError::internal)?;
        let [nonce, data, tag] =
            [&nonce[..], &data, tag.as_ref()].map(|part| URL_SAFE_NO_PAD.encode(part));
        Ok(format!("v1:{nonce}:{data}:{tag}"))
    }

    fn open(&self, context: &str, sealed: &str) -> Option<String> {
        let parts: Vec<&str> = sealed.split(':').collect();
        let ["v1", nonce, data, tag] = parts[..] else {
            return None;
        };
        let nonce = URL_SAFE_NO_PAD.decode(nonce).ok()?.try_into().ok()?;
        let mut data = URL_SAFE_NO_PAD.decode(data).ok()?;
        data.extend(URL_SAFE_NO_PAD.decode(tag).ok()?);
        let nonce = Nonce::assume_unique_for_key(nonce);
        let text = self
            .0
            .as_ref()?
            .open_in_place(nonce, Aad::from(context), &mut data)
            .ok()?;
        String::from_utf8(text.to_vec()).ok()
    }
}

fn unavailable(code: &'static str, message: &'static str) -> HttpError {
    HttpError::new(StatusCode::SERVICE_UNAVAILABLE, code, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const KEY: Option<[u8; 32]> = Some([7; 32]);

    #[test]
    fn a_key_is_stored_encrypted_and_stays_with_its_destination() {
        let sealer = Sealer::with_key(KEY);
        let input =
            json!({"provider": "openai", "model": "m", "apiKey": "test-key-1", "endpointUrl": ""});
        let stored = sealer
            .store(LLM_CONNECTION, &input, None)
            .unwrap()
            .to_string();
        assert!(
            !stored.contains("test-key-1") && !stored.contains("\"apiKey\""),
            "{stored}"
        );
        let key = |raw: &str| {
            sealer.reveal(LLM_CONNECTION, raw).unwrap()[0]
                .get("apiKey")
                .cloned()
        };
        assert_eq!(key(&stored), Some(json!("test-key-1")));
        assert_eq!(
            hide(LLM_CONNECTION, &stored),
            json!({"provider": "openai", "model": "m", "endpointUrl": "", "apiKeyConfigured": true})
        );

        // The page saves what it read, with an empty key.
        let save = |change: Value| {
            sealer
                .store(LLM_CONNECTION, &change, Some(&stored))
                .unwrap()
                .to_string()
        };
        let kept = save(
            json!({"provider": "openai", "model": "n", "apiKey": "", "apiKeyConfigured": true}),
        );
        assert_eq!(key(&kept), Some(json!("test-key-1")));
        assert!(!kept.contains("Configured"));
        for change in [
            json!({"provider": "custom", "model": "m", "apiKey": ""}),
            json!({"provider": "openai", "model": "m", "endpointUrl": "https://other.example.test"}),
            json!({"provider": "openai", "model": "m", "apiKey": null}),
        ] {
            assert_eq!(key(&save(change)), None);
        }

        // Another key, another entry or no key cannot open it.
        let moved = stored.replace("\"endpointUrl\":\"\"", "\"endpointUrl\":\"https://x.test\"");
        for (sealer, raw) in [
            (Sealer::with_key(Some([8; 32])), stored.as_str()),
            (Sealer::with_key(None), stored.as_str()),
            (Sealer::with_key(KEY), moved.as_str()),
        ] {
            let error = sealer.reveal(LLM_CONNECTION, raw).unwrap_err();
            assert_eq!(error.code, "AI_CREDENTIALS_UNAVAILABLE");
        }
    }

    #[test]
    fn rows_of_bun_work_and_are_encrypted_with_the_next_change() {
        let bun = r#"[{"id":"a","type":"sentry","url":"https://s.example.test","authToken":"test-token","enabled":true}]"#;
        let change = json!([{"id": "a", "type": "sentry", "url": "https://s.example.test", "enabled": false}]);
        let setting = CONNECTORS[0];
        assert_eq!(hide(setting, bun)[0]["authTokenConfigured"], true);
        assert!(!hide(setting, bun).to_string().contains("test-token"));
        for (key, encrypted) in [(KEY, true), (None, false)] {
            let sealer = Sealer::with_key(key);
            assert_eq!(
                sealer.reveal(setting, bun).unwrap()[0]["authToken"],
                "test-token"
            );
            let stored = sealer
                .store(setting, &change, Some(bun))
                .unwrap()
                .to_string();
            assert_eq!(stored.contains("test-token"), !encrypted);
            let revealed = sealer.reveal(setting, &stored).unwrap();
            assert_eq!(revealed[0]["authToken"], "test-token");
            assert_eq!(revealed[0]["enabled"], false);
        }
        let fresh =
            json!([{"id": "b", "url": "https://s.example.test", "authToken": "test-token"}]);
        let refused = Sealer::with_key(None)
            .store(setting, &fresh, None)
            .unwrap_err();
        assert_eq!(refused.code, "AI_ENCRYPTION_KEY_REQUIRED");
    }

    #[test]
    fn values_of_another_shape_are_refused_and_not_shown() {
        let sealer = Sealer::with_key(KEY);
        for value in [
            json!("test-key"),
            json!(["test-key"]),
            json!({"apiKey": 1}),
            json!(1),
        ] {
            assert!(
                sealer.store(LLM_CONNECTION, &value, None).is_err(),
                "{value}"
            );
        }
        assert_eq!(hide(LLM_CONNECTION, "test-key"), Value::Null);
        assert_eq!(hide(CONNECTORS[0], r#"["test-key"]"#), Value::Null);
        let text = json!(r#"{"provider":"ollama","model":"m"}"#);
        let stored = sealer.store(LLM_CONNECTION, &text, None).unwrap();
        assert_eq!(stored, json!({"provider": "ollama", "model": "m"}));
    }
}
