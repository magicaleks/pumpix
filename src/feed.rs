//! Live pump.fun events from a Yellowstone gRPC stream.

use std::collections::HashMap;
use std::io;
use std::pin::pin;
use std::time::Duration;

use serde::de::IgnoredAny;
use serde::Deserialize;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tokio_stream::StreamExt;
use tonic::codegen::http::uri::PathAndQuery;
use tonic::transport::{Channel, ClientTlsConfig};
use tonic::{Request, Streaming};
use tonic_prost::ProstCodec;

use crate::engine::event::{Place, Trade};
use crate::http::BoxError;
use crate::key::Key;
use crate::pump::events::{error_code, events, Logged, PROGRAM};
use crate::run::now_ms;
use crate::solana::Signature;

const PING: Duration = Duration::from_secs(10);
const RECONNECT: Duration = Duration::from_secs(1);
/// How long a stream that carries many trades a second may bring nothing.
const SILENCE: Duration = Duration::from_secs(5);
const COMMITMENT_PROCESSED: i32 = 0;

#[derive(Clone, PartialEq, Debug)]
pub enum Update {
    Logged(Logged),
    /// The stream was interrupted or came back: what happened in between is lost.
    Gap {
        time: f64,
    },
    /// Comes right after what the transaction logged.
    Landed(Landed),
}

/// A transaction of our wallet in a block.
#[derive(Clone, PartialEq, Debug)]
pub struct Landed {
    pub signature: Signature,
    pub slot: u64,
    /// The code of a program's own error, if it was one.
    pub result: Result<(), Option<u32>>,
    pub fee: u64,
    /// Change of the wallet's balance, lamports, fee included.
    pub change: i64,
    pub trades: Vec<Trade>,
    /// When it was received, Unix ms.
    pub time: f64,
}

impl Landed {
    /// `meta` is that of a transaction whose fee our wallet paid.
    pub(crate) fn new(signature: Signature, place: Place, time: f64, meta: &Meta) -> io::Result<Self> {
        let (Some(&before), Some(&after)) = (meta.pre_balances.first(), meta.post_balances.first()) else {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "a transaction without balances"));
        };
        let trades = meta.logged(place, time)?.into_iter().filter_map(|logged| match logged {
            Logged::Trade(trade) => Some(trade),
            Logged::Created { .. } => None,
        });
        Ok(Self {
            signature,
            slot: place.slot,
            result: if meta.err.is_none() { Ok(()) } else { Err(error_code(&meta.log_messages)) },
            fee: meta.fee,
            change: after as i64 - before as i64,
            trades: trades.collect(),
            time,
        })
    }
}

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
    #[prost(bytes = "vec", tag = "1")]
    signature: Vec<u8>,
    #[prost(message, optional, tag = "3")]
    transaction: Option<Transaction>,
    #[prost(message, optional, tag = "4")]
    meta: Option<Meta>,
    #[prost(uint64, tag = "5")]
    index: u64,
}

#[derive(Clone, PartialEq, prost::Message)]
struct Transaction {
    #[prost(message, optional, tag = "2")]
    message: Option<Message>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct Message {
    #[prost(bytes = "vec", repeated, tag = "2")]
    account_keys: Vec<Vec<u8>>,
}

/// Also the `meta` of the RPC method `getTransaction`.
#[derive(Clone, PartialEq, prost::Message, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Meta {
    #[prost(message, optional, tag = "1")]
    err: Option<TransactionError>,
    #[prost(uint64, tag = "2")]
    fee: u64,
    #[prost(uint64, repeated, tag = "3")]
    pre_balances: Vec<u64>,
    #[prost(uint64, repeated, tag = "4")]
    post_balances: Vec<u64>,
    #[prost(string, repeated, tag = "6")]
    log_messages: Vec<String>,
}

#[derive(Clone, PartialEq, prost::Message, Deserialize)]
#[serde(from = "IgnoredAny")]
struct TransactionError {}

impl From<IgnoredAny> for TransactionError {
    fn from(_: IgnoredAny) -> Self {
        Self {}
    }
}

impl Meta {
    /// Nothing for a failed transaction: what it logged did not happen.
    fn logged(&self, place: Place, time: f64) -> io::Result<Vec<Logged>> {
        let mut logged = Vec::new();
        if self.err.is_none() {
            events(&self.log_messages, place, time, &mut logged)?;
        }
        Ok(logged)
    }
}

/// Appends what the transaction logged and, if `wallet` paid its fee, how it landed.
fn read(update: UpdateTransaction, wallet: Option<Key>, time: f64, updates: &mut Vec<Update>) -> io::Result<()> {
    let Some(info) = update.transaction else { return Ok(()) };
    let Some(meta) = info.meta else { return Ok(()) };
    let place = Place { slot: update.slot, tx: info.index as u32 };
    updates.extend(meta.logged(place, time)?.into_iter().map(Update::Logged));
    let message = info.transaction.and_then(|t| t.message);
    let payer = message.as_ref().and_then(|m| m.account_keys.first());
    if wallet.is_some_and(|w| payer.is_some_and(|p| *p == w.0)) {
        let signature = info.signature.try_into().map_err(|s: Vec<u8>| {
            io::Error::new(io::ErrorKind::InvalidData, format!("a signature of {} bytes", s.len()))
        })?;
        updates.push(Update::Landed(Landed::new(signature, place, time, &meta)?));
    }
    Ok(())
}

/// The sender keeps the request side open and carries pings.
async fn subscribe(
    endpoint: &str,
    token: &str,
    wallet: Option<Key>,
) -> Result<(mpsc::Sender<SubscribeRequest>, Streaming<SubscribeUpdate>), BoxError> {
    let channel = Channel::from_shared(endpoint.to_string())?
        .tls_config(ClientTlsConfig::new().with_webpki_roots())?
        .tcp_nodelay(true)
        .connect()
        .await?;
    let mut grpc = tonic::client::Grpc::new(channel);

    let filter =
        TransactionsFilter { vote: Some(false), failed: Some(false), account_include: vec![PROGRAM.to_string()] };
    let mut transactions = HashMap::from([("pump".to_string(), filter)]);
    if let Some(wallet) = wallet {
        let filter = TransactionsFilter { vote: Some(false), failed: None, account_include: vec![wallet.to_string()] };
        transactions.insert("wallet".to_string(), filter);
    }
    let (requests, rx) = mpsc::channel(4);
    requests.try_send(SubscribeRequest { transactions, commitment: Some(COMMITMENT_PROCESSED), ping: None })?;

    let mut request = Request::new(ReceiverStream::new(rx));
    request.metadata_mut().insert("x-token", token.parse()?);
    grpc.ready().await?;
    let path = PathAndQuery::from_static("/geyser.Geyser/Subscribe");
    let updates = grpc.streaming(request, path, ProstCodec::default()).await?.into_inner();
    Ok((requests, updates))
}

/// Passes updates on until the connection fails and returns why; `Err` is a decode error.
async fn stream(
    endpoint: &str,
    token: &str,
    wallet: Option<Key>,
    updates: &mpsc::UnboundedSender<Update>,
) -> io::Result<BoxError> {
    let (requests, messages) = match tokio::time::timeout(SILENCE, subscribe(endpoint, token, wallet)).await {
        Ok(Ok(subscription)) => subscription,
        Ok(Err(e)) => return Ok(e),
        Err(_) => return Ok(format!("no subscription in {SILENCE:?}").into()),
    };
    eprintln!("[feed] subscribed to {endpoint}");
    // Fails only without a receiver, which `run` watches for.
    let _ = updates.send(Update::Gap { time: now_ms() });

    let mut messages = pin!(messages.timeout(SILENCE));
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
            message = messages.next() => {
                let message = match message {
                    Some(Ok(Ok(message))) => message,
                    Some(Ok(Err(e))) => break e.into(),
                    Some(Err(_)) => break format!("silent for {SILENCE:?}").into(),
                    None => break "closed by the server".into(),
                };
                let Some(tx) = message.transaction else { continue };
                read(tx, wallet, now_ms(), &mut decoded)?;
                for update in decoded.drain(..) {
                    let _ = updates.send(update);
                }
            }
        }
    };
    let _ = updates.send(Update::Gap { time: now_ms() });
    Ok(lost)
}

/// Sends pump.fun events and the transactions `wallet` paid for until the receiver is gone,
/// reconnecting as needed. Fails on a transaction it cannot decode.
pub async fn run(
    endpoint: String,
    token: String,
    wallet: Option<Key>,
    updates: mpsc::UnboundedSender<Update>,
) -> io::Result<()> {
    let reconnect = async {
        loop {
            let lost = stream(&endpoint, &token, wallet, &updates).await?;
            eprintln!("[feed] stream lost: {lost}");
            tokio::time::sleep(RECONNECT).await;
        }
    };
    tokio::select! {
        result = reconnect => result,
        _ = updates.closed() => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use prost::encoding::{encode_key, encode_varint, WireType};
    use prost::Message as _;

    use super::*;
    use crate::pump::events::tests::trade_logs;

    const WALLET: Key = Key([7; 32]);
    const OTHER: Key = Key([8; 32]);

    fn field(tag: u32, body: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        encode_key(tag, WireType::LengthDelimited, &mut out);
        encode_varint(body.len() as u64, &mut out);
        out.extend(body);
        out
    }

    fn number(tag: u32, value: u64) -> Vec<u8> {
        let mut out = Vec::new();
        encode_key(tag, WireType::Varint, &mut out);
        encode_varint(value, &mut out);
        out
    }

    fn balances(tag: u32, lamports: [u64; 2]) -> Vec<u8> {
        let mut packed = Vec::new();
        lamports.iter().for_each(|&l| encode_varint(l, &mut packed));
        field(tag, &packed)
    }

    /// What is told of a transaction of `keys` to a feed of `WALLET`.
    fn told(keys: [Key; 2], failed: bool, logs: &[String]) -> Vec<Update> {
        let error = if failed { field(1, &field(1, &[8, 0, 0, 0])) } else { Vec::new() };
        let logs: Vec<u8> = logs.iter().flat_map(|l| field(6, l.as_bytes())).collect();
        let meta = [error, number(2, 5000), balances(3, [900_000, 1]), balances(4, [250_000, 1]), logs].concat();
        let message = [field(2, &keys[0].0), field(2, &keys[1].0), field(3, &[1; 32])].concat();
        let transaction = [field(1, &[9; 64]), field(2, &message)].concat();
        let info = [field(1, &[9; 64]), field(3, &transaction), field(4, &meta), number(5, 3)].concat();
        let update = [field(1, b"wallet"), field(4, &[field(1, &info), number(2, 11)].concat())].concat();
        let update = SubscribeUpdate::decode(&update[..]).unwrap();
        let mut updates = Vec::new();
        read(update.transaction.unwrap(), Some(WALLET), 1.0, &mut updates).unwrap();
        updates
    }

    fn landed(result: Result<(), Option<u32>>, trades: Vec<Trade>) -> Update {
        Update::Landed(Landed { signature: [9; 64], slot: 11, result, fee: 5000, change: -650_000, trades, time: 1.0 })
    }

    #[test]
    fn our_transaction_comes_after_its_trades_and_holds_them() {
        let updates = told([WALLET, OTHER], false, &trade_logs());
        let Update::Logged(Logged::Trade(trade)) = updates[0] else { panic!("no trade in {updates:?}") };
        assert_eq!(trade.place, Place { slot: 11, tx: 3 });
        assert_eq!(updates[1..], [landed(Ok(()), vec![trade])]);
    }

    #[test]
    fn our_failed_transaction_has_a_code_and_no_trades() {
        let mut logs = trade_logs().to_vec();
        logs.push(format!("Program {PROGRAM} failed: custom program error: 0x1772"));
        assert_eq!(told([WALLET, OTHER], true, &logs), [landed(Err(Some(6002)), vec![])]);
    }

    #[test]
    fn a_transaction_that_only_mentions_our_wallet_is_not_ours() {
        assert_eq!(told([OTHER, WALLET], true, &trade_logs()), []);
        assert!(matches!(told([OTHER, WALLET], false, &trade_logs())[..], [Update::Logged(_)]));
    }
}
