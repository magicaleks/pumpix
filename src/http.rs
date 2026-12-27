//! HTTP/2 over TLS.

use std::error::Error;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::client::conn::http2::{Builder, SendRequest};
use hyper::http::uri::Authority;
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::ServerName;
use tokio::net::TcpStream;
use tokio::sync::Mutex;
use tokio::time::timeout;
use tokio_rustls::TlsConnector;

pub type BoxError = Box<dyn Error + Send + Sync>;

const KEEP_ALIVE: Duration = Duration::from_secs(5);
const WAIT: Duration = Duration::from_secs(10);

pub static CRYPTO: LazyLock<Arc<CryptoProvider>> = LazyLock::new(|| {
    // Deprecated only for the lack of post-quantum algorithms, which the servers here do not ask for.
    #[expect(deprecated)]
    let provider = rustls::crypto::ring::default_provider();
    Arc::new(provider)
});

static TLS: LazyLock<TlsConnector> = LazyLock::new(|| {
    let roots = rustls::RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
    let mut config = rustls::ClientConfig::builder_with_provider(CRYPTO.clone())
        .with_safe_default_protocol_versions()
        .expect("ring supports the default protocol versions")
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = vec![b"h2".to_vec()];
    TlsConnector::from(Arc::new(config))
});

/// One kept-alive connection to a host, shared by concurrent requests.
pub struct Client {
    host: Authority,
    connection: Mutex<Option<SendRequest<Full<Bytes>>>>,
}

impl Client {
    pub fn new(host: Authority) -> Self {
        Self { host, connection: Mutex::new(None) }
    }

    /// The open connection or a new one.
    async fn connect(&self) -> Result<SendRequest<Full<Bytes>>, BoxError> {
        let mut connection = self.connection.lock().await;
        if let Some(open) = connection.as_ref().filter(|c| !c.is_closed()) {
            return Ok(open.clone());
        }
        let tcp = TcpStream::connect((self.host.host(), self.host.port_u16().unwrap_or(443))).await?;
        tcp.set_nodelay(true)?;
        let tls = TLS.connect(ServerName::try_from(self.host.host().to_string())?, tcp).await?;
        let mut builder = Builder::new(TokioExecutor::new());
        builder.timer(TokioTimer::new()).keep_alive_interval(KEEP_ALIVE).keep_alive_timeout(KEEP_ALIVE);
        let (send, driver) = builder.keep_alive_while_idle(true).handshake(TokioIo::new(tls)).await?;
        tokio::spawn(driver);
        Ok(connection.insert(send).clone())
    }

    /// Posts JSON; gives the status and body of the reply.
    pub async fn post(&self, path: &str, body: String) -> Result<(u16, Bytes), BoxError> {
        let exchange = async {
            let request = hyper::Request::post(format!("https://{}{path}", self.host))
                .header("content-type", "application/json")
                .body(Full::new(body.into()))?;
            let response = self.connect().await?.send_request(request).await?;
            let status = response.status().as_u16();
            Ok((status, response.into_body().collect().await?.to_bytes()))
        };
        timeout(WAIT, exchange).await.map_err(|_| format!("no answer in {WAIT:?}"))?
    }
}
