//! One kept-alive HTTP/2 connection to a host.

use std::error::Error;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::client::conn::http2::{Builder, SendRequest};
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use rustls::pki_types::ServerName;
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

pub type BoxError = Box<dyn Error + Send + Sync>;

const KEEP_ALIVE: Duration = Duration::from_secs(5);

static TLS: LazyLock<TlsConnector> = LazyLock::new(|| {
    let roots = rustls::RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
    // Deprecated only for the lack of post-quantum algorithms, which the servers here do not ask for.
    #[expect(deprecated)]
    let provider = rustls::crypto::ring::default_provider();
    let mut config = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()
        .expect("ring supports the default protocol versions")
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = vec![b"h2".to_vec()];
    TlsConnector::from(Arc::new(config))
});

pub struct Client {
    host: &'static str,
    connection: Option<SendRequest<Full<Bytes>>>,
}

impl Client {
    pub fn new(host: &'static str) -> Self {
        Self { host, connection: None }
    }

    async fn connect(&self) -> Result<SendRequest<Full<Bytes>>, BoxError> {
        let tcp = TcpStream::connect((self.host, 443)).await?;
        tcp.set_nodelay(true)?;
        let tls = TLS.connect(ServerName::try_from(self.host)?, tcp).await?;
        let mut builder = Builder::new(TokioExecutor::new());
        builder.timer(TokioTimer::new()).keep_alive_interval(KEEP_ALIVE).keep_alive_timeout(KEEP_ALIVE);
        let (send, connection) = builder.keep_alive_while_idle(true).handshake(TokioIo::new(tls)).await?;
        tokio::spawn(connection);
        Ok(send)
    }

    /// Posts JSON over the open connection or a new one; gives the status and body of the reply.
    pub async fn post(&mut self, path: &str, body: String) -> Result<(u16, Bytes), BoxError> {
        let send = match self.connection.take().filter(|c| !c.is_closed()) {
            Some(send) => send,
            None => self.connect().await?,
        };
        let request = hyper::Request::post(format!("https://{}{path}", self.host))
            .header("content-type", "application/json")
            .body(Full::new(body.into()))?;
        let response = self.connection.insert(send).send_request(request).await?;
        let status = response.status().as_u16();
        Ok((status, response.into_body().collect().await?.to_bytes()))
    }
}
