//! Accepts connections from stations, with or without TLS.

use std::{io, net::SocketAddr, path::Path, sync::Arc, time::Duration};

use anyhow::Context;
use axum::{
    extract::connect_info::Connected,
    serve::{self, IncomingStream},
};
use rustls::{
    RootCertStore, ServerConfig,
    crypto::aws_lc_rs,
    pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject},
    server::WebPkiClientVerifier,
};
use tokio::{
    net::{TcpListener, TcpStream},
    task::JoinSet,
    time::timeout,
};
use tokio_rustls::{TlsAcceptor, server::TlsStream};
use tokio_util::either::Either;
use x509_parser::{certificate::X509Certificate, prelude::FromDer};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_HANDSHAKES: usize = 1024;

/// Who is at the other end of a connection.
#[derive(Debug, Clone)]
pub struct Peer {
    pub address: SocketAddr,
    /// The common name in the client certificate, which was verified. `None` without one.
    pub certificate: Option<Arc<str>>,
}

type Stream = Either<TcpStream, Box<TlsStream<TcpStream>>>;

pub struct Listener {
    tcp: TcpListener,
    tls: Option<TlsAcceptor>,
    handshakes: JoinSet<io::Result<(Stream, Peer)>>,
}

impl Listener {
    pub fn new(tcp: TcpListener, tls: Option<TlsAcceptor>) -> Self {
        Self {
            tcp,
            tls,
            handshakes: JoinSet::new(),
        }
    }
}

impl serve::Listener for Listener {
    type Io = Stream;
    type Addr = Peer;

    /// Handshakes run next to each other, or one slow station would keep the others out.
    async fn accept(&mut self) -> (Stream, Peer) {
        loop {
            tokio::select! {
                (stream, address) = serve::Listener::accept(&mut self.tcp),
                    if self.handshakes.len() < MAX_HANDSHAKES =>
                {
                    // Messages are small, and each one waits for the answer to the one before.
                    let _ = stream.set_nodelay(true);
                    match &self.tls {
                        Some(tls) => {
                            self.handshakes.spawn(handshake(tls.clone(), stream, address));
                        }
                        None => {
                            let peer = Peer { address, certificate: None };
                            return (Either::Left(stream), peer);
                        }
                    }
                }
                Some(Ok(done)) = self.handshakes.join_next() => match done {
                    Ok(connection) => return connection,
                    Err(error) => tracing::debug!(%error, "TLS handshake failed"),
                },
            }
        }
    }

    fn local_addr(&self) -> io::Result<Peer> {
        Ok(Peer {
            address: self.tcp.local_addr()?,
            certificate: None,
        })
    }
}

impl Connected<IncomingStream<'_, Listener>> for Peer {
    fn connect_info(stream: IncomingStream<'_, Listener>) -> Self {
        stream.remote_addr().clone()
    }
}

async fn handshake(
    tls: TlsAcceptor,
    stream: TcpStream,
    address: SocketAddr,
) -> io::Result<(Stream, Peer)> {
    let stream = timeout(HANDSHAKE_TIMEOUT, tls.accept(stream)).await??;
    let certificates = stream.get_ref().1.peer_certificates();
    let certificate = match certificates.and_then(<[_]>::first) {
        Some(certificate) => Some(common_name(certificate).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "the client certificate has no common name",
            )
        })?),
        None => None,
    };
    let peer = Peer {
        address,
        certificate,
    };
    Ok((Either::Right(Box::new(stream)), peer))
}

fn common_name(certificate: &CertificateDer<'_>) -> Option<Arc<str>> {
    let (_, certificate) = X509Certificate::from_der(certificate).ok()?;
    let name = certificate.subject().iter_common_name().next()?;
    Some(name.as_str().ok()?.into())
}

/// Reads the server certificate and, if stations may identify themselves with a certificate, the
/// authorities that issue those.
pub fn tls(
    certificate: &Path,
    key: &Path,
    client_authorities: Option<&Path>,
) -> anyhow::Result<TlsAcceptor> {
    let chain = certificates(certificate)?;
    let key = PrivateKeyDer::from_pem_file(key)
        .with_context(|| format!("no private key in {}", key.display()))?;
    let provider = Arc::new(aws_lc_rs::default_provider());
    let config = ServerConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()?;
    let config = match client_authorities {
        Some(path) => {
            let mut authorities = RootCertStore::empty();
            for certificate in certificates(path)? {
                authorities.add(certificate)?;
            }
            // Stations without a certificate still have their key.
            let verifier =
                WebPkiClientVerifier::builder_with_provider(authorities.into(), provider)
                    .allow_unauthenticated()
                    .build()?;
            config.with_client_cert_verifier(verifier)
        }
        None => config.with_no_client_auth(),
    };
    let mut config = config.with_single_cert(chain, key)?;
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(TlsAcceptor::from(Arc::new(config)))
}

fn certificates(path: &Path) -> anyhow::Result<Vec<CertificateDer<'static>>> {
    let certificates = CertificateDer::pem_file_iter(path)
        .and_then(Iterator::collect::<Result<Vec<_>, _>>)
        .with_context(|| format!("cannot read certificates from {}", path.display()))?;
    anyhow::ensure!(
        !certificates.is_empty(),
        "no certificate in {}",
        path.display()
    );
    Ok(certificates)
}
