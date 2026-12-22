//! Storage settings that come from the environment.

use super::s3::{Endpoint, Network};
use crate::server::config::{ConfigError, invalid, is_true};
use base64::{
    Engine,
    alphabet::URL_SAFE,
    engine::{GeneralPurpose, general_purpose::NO_PAD},
};
use tokio_rustls::TlsConnector;

pub struct StorageConfig {
    /// The MinIO that is installed together with the server.
    pub installation: Option<InstallationMinio>,
    /// Encrypts the credentials of the connections that administrators add.
    pub encryption_key: Option<[u8; 32]>,
    /// Larger attachments never stay in PostgreSQL while a storage is active.
    pub inline_max_bytes: usize,
    /// Trusts the roots of `NODE_EXTRA_CA_CERTS`, too.
    pub network: Network,
}

pub struct InstallationMinio {
    pub endpoint: Endpoint,
    pub access_key: String,
    pub secret_key: String,
}

impl StorageConfig {
    pub fn from_lookup(
        lookup: impl Fn(&str) -> Option<String>,
        trust: TlsConnector,
    ) -> Result<Self, ConfigError> {
        let text = |name: &str| {
            lookup(name)
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
        };
        // Bun takes the MinIO of the installation as enabled by default and then
        // does not start without one. Here the credentials decide.
        let enabled = lookup("MINIO_ENABLED").map(|value| is_true(&value));
        let installation = match (text("MINIO_ACCESS_KEY"), text("MINIO_SECRET_KEY")) {
            _ if enabled == Some(false) => None,
            (Some(access_key), Some(secret_key)) => Some(InstallationMinio {
                endpoint: Endpoint {
                    tls: text("MINIO_USE_SSL").is_some_and(|value| is_true(&value)),
                    host: match text("MINIO_ENDPOINT") {
                        Some(value) => Endpoint::parse_host(&value).ok_or_else(|| {
                            invalid(
                                "MINIO_ENDPOINT must be a host name without a scheme, a port or a path",
                            )
                        })?,
                        None => "localhost".into(),
                    },
                    port: match text("MINIO_PORT") {
                        Some(value) => value
                            .parse()
                            .map_err(|_| invalid("MINIO_PORT must be a port number"))?,
                        None => 9000,
                    },
                },
                access_key,
                secret_key,
            }),
            (None, None) if enabled.is_none() => None,
            _ => {
                return Err(invalid(
                    "MINIO_ACCESS_KEY and MINIO_SECRET_KEY are required unless MINIO_ENABLED is false",
                ));
            }
        };
        Ok(Self {
            installation,
            encryption_key: text("VERIQORN_STORAGE_ENCRYPTION_KEY")
                .map(|value| {
                    encryption_key(&value).ok_or_else(|| {
                        invalid(
                            "VERIQORN_STORAGE_ENCRYPTION_KEY must be 32 bytes in base64, such as the output of `openssl rand -base64 32`",
                        )
                    })
                })
                .transpose()?,
            inline_max_bytes: match text("ALLURE_ATTACHMENT_INLINE_MAX_BYTES") {
                Some(value) => value.parse().map_err(|_| {
                    invalid("ALLURE_ATTACHMENT_INLINE_MAX_BYTES must be a number of bytes")
                })?,
                None => 256 * 1024,
            },
            network: Network::new(trust),
        })
    }
}

/// Reads the key as `Buffer.from(value, "base64url")` does: both alphabets are
/// good, foreign characters are skipped and `=` ends the value. A key that Bun
/// accepts must work here, or the stored credentials are lost.
fn encryption_key(value: &str) -> Option<[u8; 32]> {
    const LENIENT: GeneralPurpose =
        GeneralPurpose::new(&URL_SAFE, NO_PAD.with_decode_allow_trailing_bits(true));
    let digits: String = value
        .chars()
        .take_while(|c| *c != '=')
        .filter_map(|c| match c {
            '+' => Some('-'),
            '/' => Some('_'),
            '-' | '_' => Some(c),
            _ => c.is_ascii_alphanumeric().then_some(c),
        })
        .collect();
    LENIENT.decode(digits).ok()?.try_into().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::outbound;

    fn load(values: &[(&str, &str)]) -> Result<StorageConfig, ConfigError> {
        let lookup = |name: &str| {
            let found = values.iter().find(|(key, _)| *key == name);
            found.map(|(_, value)| (*value).to_owned())
        };
        StorageConfig::from_lookup(lookup, outbound::trust(None).unwrap())
    }

    #[test]
    fn the_installation_minio_needs_credentials() {
        let keys = [("MINIO_ACCESS_KEY", "a"), ("MINIO_SECRET_KEY", "b")];
        let minio = load(&keys).unwrap().installation.unwrap();
        assert_eq!(minio.endpoint.origin(), "http://localhost:9000");
        let off = [keys[0], keys[1], ("MINIO_ENABLED", "false")];
        assert!(load(&off).unwrap().installation.is_none());
        assert!(load(&[]).unwrap().installation.is_none());
        assert!(load(&[("MINIO_ENABLED", "true")]).is_err());
        assert!(load(&keys[..1]).is_err());
        assert!(load(&[keys[0], keys[1], ("MINIO_PORT", "x")]).is_err());
    }

    #[test]
    fn a_wrong_address_stops_the_start() {
        let minio = |host| {
            load(&[
                ("MINIO_ACCESS_KEY", "a"),
                ("MINIO_SECRET_KEY", "b"),
                ("MINIO_ENDPOINT", host),
            ])
            .map(|config| config.installation.unwrap().endpoint.host)
            .map_err(|error| error.to_string())
        };
        for (host, read) in [
            ("MinIO", "minio"),
            ("10.0.0.7", "10.0.0.7"),
            ("[::1]", "::1"),
        ] {
            assert_eq!(minio(host).as_deref(), Ok(read));
        }
        for host in ["http://minio", "minio:9000", "minio/path", "::1", "a b"] {
            assert!(
                minio(host).unwrap_err().contains("MINIO_ENDPOINT"),
                "{host}"
            );
        }
    }

    #[test]
    fn encryption_keys_are_read_as_in_bun() {
        let expected: [u8; 32] = std::array::from_fn(|index| 251 - index as u8 * 3);
        let standard = "+/j18u/s6ebj4N3a19TRzsvIxcK/vLm2s7CtqqekoZ4=";
        assert_eq!(encryption_key(standard), Some(expected));
        let url_safe = "-_j18u_s6ebj4N3a19TRzsvIxcK_vLm2s7CtqqekoZ4";
        assert_eq!(encryption_key(url_safe), Some(expected));
        // Trailing bits and white space do not matter.
        assert_eq!(
            encryption_key(&url_safe.replace("oZ4", "o\nZ5")),
            Some(expected)
        );
        for wrong in ["", "AAAA", &"A".repeat(44), &"ab".repeat(32)] {
            assert!(encryption_key(wrong).is_none(), "{wrong}");
        }
    }
}
