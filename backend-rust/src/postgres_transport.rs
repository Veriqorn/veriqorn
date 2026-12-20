use std::{
    error::Error,
    future::Future,
    io,
    net::IpAddr,
    path::Path,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    sync::watch,
};
use tokio_postgres::{
    Client, Config, NoTls,
    config::{Host, SslMode},
    tls::{ChannelBinding, MakeTlsConnect, TlsConnect, TlsStream},
};
use tokio_rustls::{
    TlsConnector,
    client::TlsStream as RustlsStream,
    rustls::{
        ClientConfig, RootCertStore,
        crypto::ring::default_provider,
        pki_types::{CertificateDer, ServerName, pem::PemObject},
    },
};

#[derive(Clone)]
pub struct PostgresTls(TlsConnector);

impl PostgresTls {
    pub fn from_ca_file(path: &Path) -> Result<Self, Box<dyn Error>> {
        let mut roots = RootCertStore::empty();
        for cert in CertificateDer::pem_file_iter(path)? {
            roots.add(cert?)?;
        }
        if roots.is_empty() {
            return Err("RUST_POSTGRES_CA_FILE contains no certificates".into());
        }
        let config = ClientConfig::builder_with_provider(Arc::new(default_provider()))
            .with_safe_default_protocol_versions()?
            .with_root_certificates(roots)
            .with_no_client_auth();
        Ok(Self(TlsConnector::from(Arc::new(config))))
    }
}

pub struct PostgresHandshake {
    connector: TlsConnector,
    server_name: ServerName<'static>,
}

impl<S: AsyncRead + AsyncWrite + Unpin + Send + 'static> MakeTlsConnect<S> for PostgresTls {
    type Stream = PostgresTlsStream<S>;
    type TlsConnect = PostgresHandshake;
    type Error = io::Error;

    fn make_tls_connect(&mut self, host: &str) -> Result<Self::TlsConnect, Self::Error> {
        let server_name = ServerName::try_from(host.to_owned()).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidInput, "Invalid PostgreSQL TLS host")
        })?;
        Ok(PostgresHandshake {
            connector: self.0.clone(),
            server_name,
        })
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin + Send + 'static> TlsConnect<S> for PostgresHandshake {
    type Stream = PostgresTlsStream<S>;
    type Error = io::Error;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Stream, Self::Error>> + Send>>;

    fn connect(self, stream: S) -> Self::Future {
        Box::pin(async move {
            self.connector
                .connect(self.server_name, stream)
                .await
                .map(PostgresTlsStream)
        })
    }
}

pub struct PostgresTlsStream<S>(RustlsStream<S>);

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncRead for PostgresTlsStream<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_read(cx, buffer)
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncWrite for PostgresTlsStream<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.0).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_shutdown(cx)
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> TlsStream for PostgresTlsStream<S> {
    fn channel_binding(&self) -> ChannelBinding {
        ChannelBinding::none()
    }
}

fn validate_transport(config: &Config, tls: bool) -> Result<(), &'static str> {
    if tls {
        if config.get_ssl_mode() != SslMode::Require
            || config.get_hosts().is_empty()
            || config
                .get_hosts()
                .iter()
                .any(|host| !matches!(host, Host::Tcp(_)))
        {
            return Err("Verified PostgreSQL TLS requires sslmode=require and explicit TCP hosts");
        }
    } else {
        let local = config.get_hosts().iter().all(|host| match host {
            Host::Tcp(host) => {
                host == "localhost" || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
            }
            #[cfg(unix)]
            Host::Unix(_) => true,
        });
        if !local
            || config
                .get_hostaddrs()
                .iter()
                .any(|address| !address.is_loopback())
        {
            return Err("PostgreSQL requires verified TLS outside loopback");
        }
    }
    Ok(())
}

fn drive(
    connection: impl Future<Output = Result<(), tokio_postgres::Error>> + Send + 'static,
    name: &'static str,
    stopped: Option<watch::Sender<bool>>,
) {
    tokio::spawn(async move {
        if let Err(error) = connection.await {
            eprintln!("{name} PostgreSQL connection stopped: {error}");
        }
        if let Some(stopped) = stopped {
            let _ = stopped.send(true);
        }
    });
}

pub async fn connect(
    url: &str,
    tls: Option<&PostgresTls>,
    name: &'static str,
    stopped: Option<watch::Sender<bool>>,
) -> Result<Client, Box<dyn Error>> {
    let config = url.parse::<Config>()?;
    validate_transport(&config, tls.is_some())?;
    let timeout = Duration::from_secs(5);
    if let Some(tls) = tls {
        let (client, connection) =
            tokio::time::timeout(timeout, config.connect(tls.clone())).await??;
        drive(connection, name, stopped);
        Ok(client)
    } else {
        let (client, connection) = tokio::time::timeout(timeout, config.connect(NoTls)).await??;
        drive(connection, name, stopped);
        Ok(client)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transport_requires_explicit_verification_for_remote_hosts() {
        let check = |options: &str, tls| validate_transport(&options.parse().unwrap(), tls);
        assert!(check("host=127.0.0.1", false).is_ok());
        assert!(check("host=postgres", false).is_err());
        assert!(check("host=localhost hostaddr=192.0.2.1", false).is_err());
        assert!(check("host=postgres sslmode=prefer", true).is_err());
        assert!(check("host=postgres sslmode=disable", true).is_err());
        assert!(check("sslmode=require", true).is_err());
        assert!(check("host=postgres sslmode=require", true).is_ok());
    }
}
