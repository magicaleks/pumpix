//! Direct sending of transactions to the validators that lead the coming slots.

use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use quinn::crypto::rustls::QuicClientConfig;
use quinn::{ClientConfig, Connection, Endpoint, TransportConfig};
use ring::rand::SystemRandom;
use ring::signature::{Ed25519KeyPair, KeyPair};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};
use tokio::task::JoinSet;
use tokio::time::{sleep, timeout, MissedTickBehavior};

use crate::http::{BoxError, CRYPTO};
use crate::rpc::Rpc;

/// A leader keeps four slots: this reaches at least the current one and the next.
const SEND_SLOTS: usize = 8;
/// Slots ahead whose leaders are kept connected.
const WARM_SLOTS: usize = 64;
const SCHEDULE_SLOTS: u64 = 5000;
/// Well within the time that `SCHEDULE_SLOTS` take.
const REFRESH: Duration = Duration::from_secs(300);
const RETRY: Duration = Duration::from_secs(10);
/// Validators take at most eight new connections a minute from one address.
const WARM: Duration = Duration::from_secs(8);
/// For a leader to take a transaction.
const WAIT: Duration = Duration::from_secs(2);
/// Ends a handshake or a connection.
const SILENCE: Duration = Duration::from_secs(3);
/// Often enough that `SILENCE` means a dead connection.
const KEEP_ALIVE: Duration = Duration::from_secs(1);

/// TPUs of the leaders of the slots from `first` on, `None` for a leader that gives none.
#[derive(Default)]
struct Route {
    first: u64,
    tpus: Vec<Option<SocketAddr>>,
}

impl Route {
    /// Distinct TPUs of `count` slots from `slot` on.
    fn ahead(&self, slot: u64, count: usize) -> Vec<SocketAddr> {
        let mut tpus = Vec::new();
        for tpu in self.tpus.iter().skip((slot - self.first) as usize).take(count).flatten() {
            if !tpus.contains(tpu) {
                tpus.push(*tpu);
            }
        }
        tpus
    }
}

pub struct Tpu {
    endpoint: Endpoint,
    /// The latest slot known, never before the first of the route.
    slot: AtomicU64,
    route: RwLock<Route>,
    connections: Mutex<HashMap<SocketAddr, Connection>>,
}

impl Tpu {
    /// Reads the leader schedule.
    pub async fn start(rpc: &Rpc) -> Result<Arc<Self>, BoxError> {
        let tpu = Arc::new(Self {
            endpoint: endpoint()?,
            slot: AtomicU64::new(0),
            route: RwLock::default(),
            connections: Mutex::default(),
        });
        tpu.refresh(rpc).await?;
        Ok(tpu)
    }

    /// Keeps the leader schedule fresh and the coming leaders connected, without end.
    pub async fn serve(self: Arc<Self>, rpc: Arc<Rpc>) {
        tokio::join!(self.keep_fresh(&rpc), self.keep_warm());
    }

    /// Takes a slot the chain has reached.
    pub fn seen(&self, slot: u64) {
        self.slot.fetch_max(slot, Ordering::Relaxed);
    }

    async fn refresh(&self, rpc: &Rpc) -> Result<(), BoxError> {
        let first = rpc.slot().await?;
        let (leaders, tpus) = tokio::try_join!(rpc.slot_leaders(first, SCHEDULE_SLOTS), rpc.tpus())?;
        self.seen(first);
        let tpus = leaders.iter().map(|l| tpus.get(l).copied()).collect();
        *self.route.write().expect("no holder of the route panics") = Route { first, tpus };
        Ok(())
    }

    async fn keep_fresh(&self, rpc: &Rpc) {
        let mut wait = REFRESH;
        loop {
            sleep(wait).await;
            wait = match self.refresh(rpc).await {
                Ok(()) => REFRESH,
                Err(e) => {
                    eprintln!("[tpu] leader schedule: {e}");
                    RETRY
                }
            };
        }
    }

    async fn keep_warm(self: &Arc<Self>) {
        let mut round = tokio::time::interval(WARM);
        round.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            round.tick().await;
            let tpus = self.ahead(WARM_SLOTS);
            self.connections.lock().expect("no holder of connections panics").retain(|tpu, _| tpus.contains(tpu));
            let mut dials = JoinSet::new();
            for tpu in tpus {
                let this = self.clone();
                dials.spawn(async move { this.connection(tpu).await });
            }
            let dials = dials.join_all().await;
            if dials.iter().all(Result::is_err) {
                eprintln!("[tpu] none of the {} coming leaders is connected", dials.len());
            }
        }
    }

    fn ahead(&self, count: usize) -> Vec<SocketAddr> {
        let route = self.route.read().expect("no holder of the route panics");
        route.ahead(self.slot.load(Ordering::Relaxed), count)
    }

    /// The open connection or a new one.
    async fn connection(&self, tpu: SocketAddr) -> Result<Connection, BoxError> {
        let connections = || self.connections.lock().expect("no holder of connections panics");
        if let Some(open) = connections().get(&tpu).filter(|c| c.close_reason().is_none()) {
            return Ok(open.clone());
        }
        // A name of its own keeps the TLS session of one validator from being offered to another.
        let connection = self.endpoint.connect(tpu, &format!("{}.{}.sol", tpu.ip(), tpu.port()))?.await?;
        connections().insert(tpu, connection.clone());
        Ok(connection)
    }

    async fn deliver(&self, tpu: SocketAddr, tx: &[u8]) -> Result<(), BoxError> {
        let mut stream = self.connection(tpu).await?.open_uni().await?;
        stream.write_all(tx).await?;
        stream.finish()?;
        match stream.stopped().await? {
            Some(code) => Err(format!("refused with code {code}").into()),
            None => Ok(()),
        }
    }

    /// Gives a transaction to the leaders of the coming slots. Returns when the first of them has
    /// received it, while the rest are still being sent to; fails if none has.
    pub async fn send(self: &Arc<Self>, tx: &[u8]) -> Result<(), BoxError> {
        let mut deliveries = JoinSet::new();
        for tpu in self.ahead(SEND_SLOTS) {
            let (this, tx) = (self.clone(), tx.to_vec());
            deliveries.spawn(async move {
                match timeout(WAIT, this.deliver(tpu, &tx)).await {
                    Ok(result) => result.map_err(|e| format!("{tpu}: {e}")),
                    Err(_) => Err(format!("{tpu}: not taken in {WAIT:?}")),
                }
            });
        }
        if deliveries.is_empty() {
            return Err("no TPU is known for the coming slots".into());
        }
        let mut failed = Vec::new();
        while let Some(delivery) = deliveries.join_next().await {
            match delivery.expect("a delivery does not panic") {
                Ok(()) => {
                    deliveries.detach_all();
                    return Ok(());
                }
                Err(e) => failed.push(e),
            }
        }
        Err(format!("no leader took the transaction: {}", failed.join("; ")).into())
    }
}

fn endpoint() -> Result<Endpoint, BoxError> {
    let (certificate, key) = identity()?;
    let mut tls = rustls::ClientConfig::builder_with_provider(CRYPTO.clone())
        .with_safe_default_protocol_versions()?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(AnyServer))
        .with_client_auth_cert(vec![certificate], key.into())?;
    tls.alpn_protocols = vec![b"solana-tpu".to_vec()];
    let mut transport = TransportConfig::default();
    transport.max_idle_timeout(Some(SILENCE.try_into()?)).keep_alive_interval(Some(KEEP_ALIVE));
    let mut config = ClientConfig::new(Arc::new(QuicClientConfig::try_from(tls)?));
    config.transport_config(Arc::new(transport));
    let mut endpoint = Endpoint::client((Ipv4Addr::UNSPECIFIED, 0).into())?;
    endpoint.set_default_client_config(config);
    Ok(endpoint)
}

/// A new key and its self-signed certificate. Validators demand one but look only at the key.
fn identity() -> Result<(CertificateDer<'static>, PrivatePkcs8KeyDer<'static>), BoxError> {
    /// Version 3, serial number 1, Ed25519, issuer `CN=client`, validity, the same subject and
    /// the head of the public key, which ends the signed part.
    const SIGNED: &[u8] = b"\
        \x30\x81\x83\
        \xa0\x03\x02\x01\x02\
        \x02\x01\x01\
        \x30\x05\x06\x03\x2b\x65\x70\
        \x30\x11\x31\x0f\x30\x0d\x06\x03\x55\x04\x03\x0c\x06client\
        \x30\x20\x17\x0d700101000000Z\x18\x0f40960101000000Z\
        \x30\x11\x31\x0f\x30\x0d\x06\x03\x55\x04\x03\x0c\x06client\
        \x30\x2a\x30\x05\x06\x03\x2b\x65\x70\x03\x21\x00";
    /// Ed25519 and the head of the signature.
    const SIGNATURE: &[u8] = b"\x30\x05\x06\x03\x2b\x65\x70\x03\x41\x00";

    let key = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new())?;
    let pair = Ed25519KeyPair::from_pkcs8(key.as_ref())?;
    let signed = [SIGNED, pair.public_key().as_ref()].concat();
    let certificate = [b"\x30\x81\xd0", &signed[..], SIGNATURE, pair.sign(&signed).as_ref()].concat();
    Ok((certificate.into(), key.as_ref().to_vec().into()))
}

/// Validators sign their own certificates.
#[derive(Debug)]
struct AnyServer;

impl ServerCertVerifier for AnyServer {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        CRYPTO.signature_verification_algorithms.supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_nearest_leaders_are_taken_once_each_and_those_without_a_tpu_are_passed_over() {
        let tpu = |port| Some(SocketAddr::from(([10, 0, 0, 1], port)));
        let route = Route { first: 100, tpus: vec![tpu(1), tpu(1), tpu(2), tpu(2), None, None, tpu(1), tpu(3)] };
        let ports = |slot, count| route.ahead(slot, count).iter().map(|t| t.port()).collect::<Vec<_>>();
        assert_eq!(ports(100, 2), [1]);
        assert_eq!(ports(101, 2), [1, 2]);
        assert_eq!(ports(103, 5), [2, 1, 3]);
        assert_eq!(ports(104, 2), [0; 0]);
        assert_eq!(ports(200, 4), [0; 0]);
    }

    #[tokio::test]
    async fn the_certificate_fits_its_key() {
        endpoint().unwrap();
    }
}
