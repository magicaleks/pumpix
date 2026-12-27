//! Live pump.fun events from a Yellowstone gRPC stream.

use std::collections::HashMap;
use std::io;
use std::pin::pin;
use std::time::Duration;

use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tokio_stream::StreamExt;
use tonic::codegen::http::uri::PathAndQuery;
use tonic::transport::{Channel, ClientTlsConfig};
use tonic::{Request, Streaming};
use tonic_prost::ProstCodec;

use crate::engine::event::{Event, Place};
use crate::http::BoxError;
use crate::pump::events::{events as decode, PROGRAM};
use crate::run::now_ms;

const PING: Duration = Duration::from_secs(10);
const RECONNECT: Duration = Duration::from_secs(1);
/// How long a stream that carries many trades a second may bring nothing.
const SILENCE: Duration = Duration::from_secs(5);
const COMMITMENT_PROCESSED: i32 = 0;

/// The part of Yellowstone `geyser.proto` in use. Tags follow the proto; fields left out are
/// skipped on decode.
#[derive(Clone, PartialEq, prost::Message)]
struct SubscribeRequest {
    #[prost(map = "string, message", tag = "3")]
    transactions: HashMap<String, TransactionsFilter>,
    #[prost(int32, optional, tag = "6")]
    commitment: Option<i32>,
    #[prost(message, optional, tag = "9")]
    ping: Option<Ping>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct TransactionsFilter {
    #[prost(bool, optional, tag = "1")]
    vote: Option<bool>,
    #[prost(bool, optional, tag = "2")]
    failed: Option<bool>,
    #[prost(string, repeated, tag = "3")]
    account_include: Vec<String>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct Ping {
    #[prost(int32, tag = "1")]
    id: i32,
}

#[derive(Clone, PartialEq, prost::Message)]
struct SubscribeUpdate {
    #[prost(message, optional, tag = "4")]
    transaction: Option<UpdateTransaction>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct UpdateTransaction {
    #[prost(message, optional, tag = "1")]
    transaction: Option<TransactionInfo>,
    #[prost(uint64, tag = "2")]
    slot: u64,
}

#[derive(Clone, PartialEq, prost::Message)]
struct TransactionInfo {
    #[prost(message, optional, tag = "4")]
    meta: Option<Meta>,
    #[prost(uint64, tag = "5")]
    index: u64,
}

#[derive(Clone, PartialEq, prost::Message)]
struct Meta {
    #[prost(string, repeated, tag = "6")]
    log_messages: Vec<String>,
}

/// The sender keeps the request side open and carries pings.
async fn subscribe(
    endpoint: &str,
    token: &str,
) -> Result<(mpsc::Sender<SubscribeRequest>, Streaming<SubscribeUpdate>), BoxError> {
    let channel = Channel::from_shared(endpoint.to_string())?
        .tls_config(ClientTlsConfig::new().with_webpki_roots())?
        .tcp_nodelay(true)
        .connect()
        .await?;
    let mut grpc = tonic::client::Grpc::new(channel);

    let filter =
        TransactionsFilter { vote: Some(false), failed: Some(false), account_include: vec![PROGRAM.to_string()] };
    let (requests, rx) = mpsc::channel(4);
    requests.try_send(SubscribeRequest {
        transactions: HashMap::from([("pump".to_string(), filter)]),
        commitment: Some(COMMITMENT_PROCESSED),
        ping: None,
    })?;

    let mut request = Request::new(ReceiverStream::new(rx));
    request.metadata_mut().insert("x-token", token.parse()?);
    grpc.ready().await?;
    let path = PathAndQuery::from_static("/geyser.Geyser/Subscribe");
    let updates = grpc.streaming(request, path, ProstCodec::default()).await?.into_inner();
    Ok((requests, updates))
}

/// Passes events on until the connection fails and returns why; `Err` is a decode error.
async fn stream(endpoint: &str, token: &str, events: &mpsc::UnboundedSender<Event>) -> io::Result<BoxError> {
    let (requests, updates) = match tokio::time::timeout(SILENCE, subscribe(endpoint, token)).await {
        Ok(Ok(subscription)) => subscription,
        Ok(Err(e)) => return Ok(e),
        Err(_) => return Ok(format!("no subscription in {SILENCE:?}").into()),
    };
    eprintln!("[feed] subscribed to {endpoint}");
    // Fails only without a receiver, which `run` watches for.
    let _ = events.send(Event::Gap { time: now_ms() });

    let mut updates = pin!(updates.timeout(SILENCE));
    let mut ping = tokio::time::interval(PING);
    let mut decoded = Vec::new();
    let lost: BoxError = loop {
        tokio::select! {
            _ = ping.tick() => {
                let request = SubscribeRequest { ping: Some(Ping { id: 1 }), ..Default::default() };
                if let Err(e) = requests.try_send(request) {
                    break e.into();
                }
            }
            update = updates.next() => {
                let update = match update {
                    Some(Ok(Ok(update))) => update,
                    Some(Ok(Err(e))) => break e.into(),
                    Some(Err(_)) => break format!("silent for {SILENCE:?}").into(),
                    None => break "closed by the server".into(),
                };
                let time = now_ms();
                let Some(tx) = update.transaction else { continue };
                let Some(info) = tx.transaction else { continue };
                let Some(meta) = info.meta else { continue };
                let place = Place { slot: tx.slot, tx: info.index as u32 };
                decode(&meta.log_messages, place, time, &mut decoded)?;
                for event in decoded.drain(..) {
                    let _ = events.send(event);
                }
            }
        }
    };
    let _ = events.send(Event::Gap { time: now_ms() });
    Ok(lost)
}

/// Sends pump.fun events until the receiver is gone, reconnecting as needed. Fails on an
/// event it cannot decode.
pub async fn run(endpoint: String, token: String, events: mpsc::UnboundedSender<Event>) -> io::Result<()> {
    let reconnect = async {
        loop {
            let lost = stream(&endpoint, &token, &events).await?;
            eprintln!("[feed] stream lost: {lost}");
            tokio::time::sleep(RECONNECT).await;
        }
    };
    tokio::select! {
        result = reconnect => result,
        _ = events.closed() => Ok(()),
    }
}
