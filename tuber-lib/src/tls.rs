//! TLS for `https://` addresses: a proxy in front of tuber speaks it, tuber
//! itself doesn't.

use std::io;
use std::sync::Arc;
use tokio::net::TcpStream;
use tokio_rustls::client::TlsStream;
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, ServerName};
use tokio_rustls::rustls::{self, crypto, ClientConfig, RootCertStore};
use tokio_rustls::TlsConnector;

/// Names a PEM file of the certificate authorities to trust instead of the
/// public ones, as it does for OpenSSL and curl: for a proxy whose certificate
/// comes from a private authority, such as Caddy's `tls internal`.
const CA_FILE_VAR: &str = "SSL_CERT_FILE";

/// Start TLS on `tcp`, checking the certificate is `host`'s.
pub(crate) async fn connect(tcp: TcpStream, host: &str) -> io::Result<TlsStream<TcpStream>> {
    let ca_file = std::env::var_os(CA_FILE_VAR).filter(|f| !f.is_empty());
    connect_trusting(tcp, host, roots(ca_file.as_deref())?).await
}

/// The authorities in `ca_file`, or the public ones.
fn roots(ca_file: Option<&std::ffi::OsStr>) -> io::Result<RootCertStore> {
    let mut roots = RootCertStore::empty();
    let Some(file) = ca_file else {
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        return Ok(roots);
    };
    let bad = |why: String| {
        io::Error::new(io::ErrorKind::InvalidInput, format!("{CA_FILE_VAR} {}: {why}", file.display()))
    };
    let certs = CertificateDer::pem_file_iter(file)
        .and_then(|certs| certs.collect::<Result<Vec<_>, _>>())
        .map_err(|e| bad(e.to_string()))?;
    // A system's bundle can hold an old certificate rustls won't take.
    let (added, _) = roots.add_parsable_certificates(certs);
    match added {
        0 => Err(bad("no certificates in it".into())),
        _ => Ok(roots),
    }
}

async fn connect_trusting(tcp: TcpStream, host: &str, roots: RootCertStore) -> io::Result<TlsStream<TcpStream>> {
    // Named, rather than the process's default, which a program using this
    // crate may have set, or have two of.
    let mut config = ClientConfig::builder_with_provider(Arc::new(crypto::aws_lc_rs::default_provider()))
        .with_safe_default_protocol_versions()
        .map_err(io::Error::other)?
        .with_root_certificates(roots)
        .with_no_client_auth();
    // Only HTTP/1.1 has `Upgrade`. A proxy that chose HTTP/2 would drop it.
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    let host = host.trim_start_matches('[').trim_end_matches(']');
    let name = ServerName::try_from(host.to_string())
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    TlsConnector::from(Arc::new(config)).connect(name, tcp).await.map_err(explained)
}

/// `e`, with what to do about the two failures an address or a setting causes.
fn explained(e: io::Error) -> io::Error {
    let hint = match e.get_ref().and_then(|inner| inner.downcast_ref::<rustls::Error>()) {
        Some(rustls::Error::InvalidMessage(_)) => "it may not speak TLS, so try http://".to_string(),
        Some(rustls::Error::InvalidCertificate(rustls::CertificateError::UnknownIssuer)) => {
            format!("to trust a private authority, name its certificate in {CA_FILE_VAR}")
        }
        _ => return e,
    };
    io::Error::new(e.kind(), format!("{e} ({hint})"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio_rustls::rustls::pki_types::PrivateKeyDer;
    use tokio_rustls::rustls::ServerConfig;
    use tokio_rustls::TlsAcceptor;

    /// A one-connection TLS server for `localhost` that would rather speak
    /// HTTP/2, as Caddy would, and says which protocol was agreed on. Also the
    /// certificate to trust for it, as PEM.
    async fn serve() -> (TcpStream, String) {
        let cert = rcgen::generate_simple_self_signed(["localhost".to_string()]).unwrap();
        let key = PrivateKeyDer::try_from(cert.signing_key.serialize_der()).unwrap();
        let mut config = ServerConfig::builder_with_provider(Arc::new(crypto::aws_lc_rs::default_provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![cert.cert.der().clone()], key)
            .unwrap();
        config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            if let Ok(mut tls) = TlsAcceptor::from(Arc::new(config)).accept(tcp).await {
                let agreed = tls.get_ref().1.alpn_protocol().unwrap_or(b"none").to_vec();
                tls.write_all(&agreed).await.unwrap();
                tls.shutdown().await.unwrap();
            }
        });
        (TcpStream::connect(addr).await.unwrap(), cert.cert.pem())
    }

    fn trusting(pem: &str) -> RootCertStore {
        let mut roots = RootCertStore::empty();
        roots.add(CertificateDer::from_pem_slice(pem.as_bytes()).unwrap()).unwrap();
        roots
    }

    #[tokio::test]
    async fn only_http_1_1_is_offered_as_http_2_has_no_upgrade() {
        let (tcp, ca) = serve().await;
        let mut tls = connect_trusting(tcp, "localhost", trusting(&ca)).await.unwrap();
        let mut agreed = String::new();
        tls.read_to_string(&mut agreed).await.unwrap();
        assert_eq!(agreed, "http/1.1");
    }

    #[tokio::test]
    async fn a_certificate_must_be_trusted_and_the_hosts_own() {
        let (tcp, _) = serve().await;
        let err = connect_trusting(tcp, "localhost", roots(None).unwrap()).await.unwrap_err();
        assert!(err.to_string().contains(CA_FILE_VAR), "{err}");
        let (tcp, ca) = serve().await;
        assert!(connect_trusting(tcp, "q.example.com", trusting(&ca)).await.is_err(), "another host's");
    }

    #[test]
    fn a_ca_file_that_holds_none_is_an_error_that_names_it() {
        for file in ["/no/such/ca.pem", concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml")] {
            let err = roots(Some(file.as_ref())).unwrap_err().to_string();
            assert!(err.contains(file) && err.contains(CA_FILE_VAR), "{err}");
        }
    }
}
