//! `veriqorn-server --healthcheck`. The image has neither a shell nor an HTTP
//! client, so Docker asks the binary itself.

use super::config;
use std::{
    error::Error,
    io::{Read, Write},
    net::{Ipv4Addr, SocketAddr, TcpStream},
    time::Duration,
};

const TIMEOUT: Duration = Duration::from_secs(3);

/// Asks the server in this container whether it answers.
pub fn healthcheck() -> Result<(), Box<dyn Error>> {
    let port = config::port(std::env::var("PORT").ok())?;
    probe((Ipv4Addr::LOCALHOST, port).into())
}

fn probe(address: SocketAddr) -> Result<(), Box<dyn Error>> {
    let mut server = TcpStream::connect_timeout(&address, TIMEOUT)?;
    server.set_read_timeout(Some(TIMEOUT))?;
    server.set_write_timeout(Some(TIMEOUT))?;
    server.write_all(b"GET /healthz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")?;
    let mut status = [0; 12];
    server.read_exact(&mut status)?;
    if &status != b"HTTP/1.1 200" {
        return Err(format!("/healthz answered {}", String::from_utf8_lossy(&status)).into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{net::TcpListener, thread};

    fn answering(reply: &'static str) -> SocketAddr {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let address = listener.local_addr().unwrap();
        thread::spawn(move || {
            let (mut client, _) = listener.accept().unwrap();
            let mut request = [0; 1024];
            let _ = client.read(&mut request);
            let _ = client.write_all(reply.as_bytes());
        });
        address
    }

    #[test]
    fn only_a_server_that_answers_200_is_healthy() {
        assert!(probe(answering("HTTP/1.1 200 OK\r\n\r\n")).is_ok());
        assert!(probe(answering("HTTP/1.1 503 Service Unavailable\r\n\r\n")).is_err());
        assert!(probe(answering("")).is_err());
    }
}
