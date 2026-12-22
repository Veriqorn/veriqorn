//! PostgreSQL connection pool.

use super::config::{DatabaseConfig, DatabaseTls};
use crate::postgres_transport::PostgresTls;
use deadpool_postgres::{
    Hook, HookError, Manager, ManagerConfig, Object, Pool, RecyclingMethod, Runtime,
};
use std::{error::Error, path::Path, time::Duration};
use tokio_postgres::{Config, NoTls, config::SslMode};
use tokio_rustls::rustls::{
    RootCertStore,
    pki_types::{CertificateDer, pem::PemObject},
};

/// The default of the `pg` driver that Bun uses.
const MAX_CONNECTIONS: usize = 10;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

pub type Connection = Object;

pub fn create_pool(database: &DatabaseConfig) -> Result<Pool, Box<dyn Error>> {
    let mut config = parse_url(&database.url)?;
    config
        .application_name("veriqorn-server")
        .connect_timeout(CONNECT_TIMEOUT)
        .ssl_mode(match database.tls {
            DatabaseTls::Off => SslMode::Disable,
            DatabaseTls::Verified | DatabaseTls::Unverified => SslMode::Require,
        });
    let manager_config = ManagerConfig {
        recycling_method: RecyclingMethod::Fast,
    };
    let manager = match database.tls {
        DatabaseTls::Off => Manager::from_config(config, NoTls, manager_config),
        DatabaseTls::Verified => {
            let tls = PostgresTls::from_roots(trusted_roots(database.ca_file.as_deref())?)?;
            Manager::from_config(config, tls, manager_config)
        }
        DatabaseTls::Unverified => {
            eprintln!(
                "DATABASE_SSL_REJECT_UNAUTHORIZED is off: the PostgreSQL certificate is not checked"
            );
            Manager::from_config(config, PostgresTls::without_verification()?, manager_config)
        }
    };
    // Columns are `timestamp without time zone` and hold UTC. A fixed session
    // zone keeps now() and the stored values on the same clock.
    let session = Hook::async_fn(|client, _| {
        Box::pin(async move {
            client
                .batch_execute("SET TIME ZONE 'UTC'")
                .await
                .map_err(HookError::Backend)
        })
    });
    Ok(Pool::builder(manager)
        .max_size(MAX_CONNECTIONS)
        .runtime(Runtime::Tokio1)
        .wait_timeout(Some(CONNECT_TIMEOUT))
        .create_timeout(Some(CONNECT_TIMEOUT))
        .recycle_timeout(Some(CONNECT_TIMEOUT))
        .post_create(session)
        .build()?)
}

/// The bundled Mozilla roots and the certificates of `ca_file`.
pub(super) fn trusted_roots(ca_file: Option<&Path>) -> Result<RootCertStore, Box<dyn Error>> {
    let mut roots = RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    if let Some(path) = ca_file {
        let unusable = |error: &dyn Error| format!("cannot use {}: {error}", path.display());
        let bundled = roots.len();
        for certificate in CertificateDer::pem_file_iter(path).map_err(|error| unusable(&error))? {
            let certificate = certificate.map_err(|error| unusable(&error))?;
            roots.add(certificate).map_err(|error| unusable(&error))?;
        }
        if roots.len() == bundled {
            return Err(format!("{} has no certificates", path.display()).into());
        }
    }
    Ok(roots)
}

/// Reads a connection URL the way Bun does: the last `@` ends the credentials,
/// so an unescaped password keeps working, and unknown parameters are ignored.
fn parse_url(url: &str) -> Result<Config, &'static str> {
    const INVALID: &str = "DATABASE_URL must look like postgresql://user:password@host:5432/name";
    let rest = url
        .strip_prefix("postgresql://")
        .or_else(|| url.strip_prefix("postgres://"))
        .ok_or(INVALID)?;
    let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
    let (credentials, address) = authority.rsplit_once('@').unwrap_or(("", authority));
    let (user, password) = credentials.split_once(':').unwrap_or((credentials, ""));
    let (host, port) = match address.strip_prefix('[') {
        Some(address) => {
            let (host, rest) = address.split_once(']').ok_or(INVALID)?;
            (host, rest.strip_prefix(':'))
        }
        None => match address.split_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (address, None),
        },
    };
    let database = path.split('?').next().unwrap_or_default();
    if host.is_empty() {
        return Err(INVALID);
    }

    let mut config = Config::new();
    config.host(host);
    if let Some(port) = port {
        config.port(port.parse().map_err(|_| INVALID)?);
    }
    for (value, set) in [
        (user, Config::user as fn(&mut Config, String) -> &mut Config),
        (password, |config, value| config.password(value)),
        (database, Config::dbname),
    ] {
        if !value.is_empty() {
            set(&mut config, percent_decode(value).ok_or(INVALID)?);
        }
    }
    Ok(config)
}

pub(super) fn percent_decode(value: &str) -> Option<String> {
    let mut decoded = Vec::with_capacity(value.len());
    let mut bytes = value.bytes();
    while let Some(byte) = bytes.next() {
        if byte == b'%' {
            let digits = [bytes.next()?, bytes.next()?];
            let digits = std::str::from_utf8(&digits).ok()?;
            decoded.push(u8::from_str_radix(digits, 16).ok()?);
        } else {
            decoded.push(byte);
        }
    }
    String::from_utf8(decoded).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio_postgres::config::Host;

    #[test]
    fn url_parsing_matches_the_bun_backend() {
        let config =
            parse_url("postgresql://app:p%40ss@w:rd#1@db.example.test:6432/test_ops?schema=public")
                .unwrap();
        assert_eq!(config.get_user(), Some("app"));
        assert_eq!(config.get_password(), Some(b"p@ss@w:rd#1".as_slice()));
        assert_eq!(config.get_hosts(), [Host::Tcp("db.example.test".into())]);
        assert_eq!(config.get_ports(), [6432]);
        assert_eq!(config.get_dbname(), Some("test_ops"));

        let config = parse_url("postgres://[::1]:5433/app").unwrap();
        assert_eq!(config.get_hosts(), [Host::Tcp("::1".into())]);
        assert_eq!(config.get_ports(), [5433]);
        assert!(config.get_password().is_none());

        for url in [
            "mysql://db/app",
            "postgresql:///app",
            "postgresql://u:%zz@db/app",
        ] {
            assert!(parse_url(url).is_err(), "{url}");
        }
    }
}
