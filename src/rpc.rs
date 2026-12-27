//! JSON-RPC calls to a Solana node.

use std::collections::HashMap;
use std::net::SocketAddr;

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use hyper::Uri;
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::cursor::Cursor;
use crate::engine::event::Place;
use crate::feed::{Landed, Meta};
use crate::http::{BoxError, Client};
use crate::key::Key;
use crate::run::now_ms;
use crate::solana::{Signature, TOKEN, TOKEN_2022};

const COMMITMENT: &str = "confirmed";
/// Mint, owner and amount, with which the accounts of both token programs begin.
const TOKEN_ACCOUNT_HEAD: usize = 72;

pub struct Rpc {
    client: Client,
    /// Holds the API key, so no error tells it.
    path: String,
}

#[derive(Deserialize)]
struct Answer<T> {
    context: Context,
    value: T,
}

#[derive(Deserialize)]
struct Context {
    slot: u64,
}

pub struct Blockhash {
    pub hash: [u8; 32],
    pub last_valid_block_height: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LatestBlockhash {
    blockhash: Key,
    last_valid_block_height: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EpochInfo {
    pub absolute_slot: u64,
    pub block_height: u64,
}

pub struct Statuses {
    /// The slot at which the node looked for the signatures.
    pub slot: u64,
    /// In the order of the signatures, `None` for one the node does not know.
    pub statuses: Vec<Option<Status>>,
}

#[derive(Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    pub slot: u64,
    pub confirmation_status: Confirmation,
}

#[derive(Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "lowercase")]
pub enum Confirmation {
    /// The block may still be dropped.
    Processed,
    Confirmed,
    Finalized,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Transaction {
    slot: u64,
    /// Agave before 4.0 omits it.
    #[serde(default)]
    transaction_index: u32,
    meta: Meta,
}

#[derive(Deserialize)]
struct RawAccount {
    owner: Key,
    lamports: u64,
    /// The data and the name of its encoding.
    data: (String, String),
}

pub struct Account {
    pub owner: Key,
    pub lamports: u64,
    pub data: Vec<u8>,
}

#[derive(Deserialize)]
struct Keyed {
    pubkey: Key,
    account: RawAccount,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub struct TokenAccount {
    pub address: Key,
    pub token_program: Key,
    pub mint: Key,
    pub tokens: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Node {
    pubkey: Key,
    tpu_quic: Option<SocketAddr>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Simulation {
    pub err: Option<Value>,
    /// This and the rest are `None` when the transaction was refused before execution.
    pub logs: Option<Vec<String>>,
    pub units_consumed: Option<u64>,
    pub loaded_accounts_data_size: Option<u32>,
}

impl Rpc {
    pub fn new(url: &str) -> Result<Self, BoxError> {
        let url: Uri = url.parse()?;
        let (Some("https"), Some(host), Some(path)) = (url.scheme_str(), url.authority(), url.path_and_query()) else {
            return Err("the RPC URL does not start with https://".into());
        };
        Ok(Self { client: Client::new(host.clone()), path: path.to_string() })
    }

    async fn call<T: DeserializeOwned>(&self, method: &str, params: Value) -> Result<T, BoxError> {
        let body = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params }).to_string();
        let (status, reply) = self.client.post(&self.path, body).await.map_err(|e| format!("{method}: {e}"))?;
        result(&reply).map_err(|e| format!("{method}: HTTP {status}: {e}").into())
    }

    pub async fn latest_blockhash(&self) -> Result<Blockhash, BoxError> {
        let answer: Answer<LatestBlockhash> =
            self.call("getLatestBlockhash", json!([{ "commitment": COMMITMENT }])).await?;
        let LatestBlockhash { blockhash, last_valid_block_height } = answer.value;
        Ok(Blockhash { hash: blockhash.0, last_valid_block_height })
    }

    pub async fn epoch_info(&self) -> Result<EpochInfo, BoxError> {
        self.call("getEpochInfo", json!([{ "commitment": COMMITMENT }])).await
    }

    /// Takes 256 signatures at most.
    pub async fn signature_statuses(&self, signatures: &[Signature]) -> Result<Statuses, BoxError> {
        let signatures: Vec<String> = signatures.iter().map(|s| bs58::encode(s).into_string()).collect();
        let answer: Answer<Vec<Option<Status>>> =
            self.call("getSignatureStatuses", json!([signatures, { "searchTransactionHistory": true }])).await?;
        Ok(Statuses { slot: answer.context.slot, statuses: answer.value })
    }

    /// A transaction whose fee our wallet paid, `None` until it is confirmed.
    pub async fn transaction(&self, signature: &Signature) -> Result<Option<Landed>, BoxError> {
        let config = json!({ "encoding": "base64", "commitment": COMMITMENT, "maxSupportedTransactionVersion": 0 });
        let params = json!([bs58::encode(signature).into_string(), config]);
        let transaction: Option<Transaction> = self.call("getTransaction", params).await?;
        Ok(transaction.map(|t| landed(*signature, &t, now_ms())).transpose()?)
    }

    pub async fn balance(&self, key: &Key) -> Result<u64, BoxError> {
        let answer: Answer<u64> = self.call("getBalance", json!([key, { "commitment": COMMITMENT }])).await?;
        Ok(answer.value)
    }

    /// Accounts of both token programs.
    pub async fn token_accounts(&self, owner: &Key) -> Result<Vec<TokenAccount>, BoxError> {
        let config = json!({
            "encoding": "base64",
            "commitment": COMMITMENT,
            "dataSlice": { "offset": 0, "length": TOKEN_ACCOUNT_HEAD },
        });
        let of = |program: Key| {
            self.call::<Answer<Vec<Keyed>>>("getTokenAccountsByOwner", json!([owner, { "programId": program }, config]))
        };
        let (old, new) = tokio::try_join!(of(TOKEN), of(TOKEN_2022))?;
        old.value.into_iter().chain(new.value).map(token_account).collect()
    }

    pub async fn account(&self, key: &Key) -> Result<Option<Account>, BoxError> {
        let config = json!({ "encoding": "base64", "commitment": COMMITMENT });
        let answer: Answer<Option<RawAccount>> = self.call("getAccountInfo", json!([key, config])).await?;
        let Some(RawAccount { owner, lamports, data }) = answer.value else { return Ok(None) };
        Ok(Some(Account { owner, lamports, data: STANDARD.decode(data.0)? }))
    }

    pub async fn slot(&self) -> Result<u64, BoxError> {
        self.call("getSlot", json!([{ "commitment": COMMITMENT }])).await
    }

    /// Leaders of `count` slots from `first` on, 5000 at most.
    pub async fn slot_leaders(&self, first: u64, count: u64) -> Result<Vec<Key>, BoxError> {
        self.call("getSlotLeaders", json!([first, count])).await
    }

    /// Where validators take transactions over QUIC.
    pub async fn tpus(&self) -> Result<HashMap<Key, SocketAddr>, BoxError> {
        let nodes: Vec<Node> = self.call("getClusterNodes", json!([])).await?;
        Ok(nodes.into_iter().filter_map(|n| Some((n.pubkey, n.tpu_quic?))).collect())
    }

    /// Runs a signed transaction without sending it.
    pub async fn simulate(&self, tx: &[u8]) -> Result<Simulation, BoxError> {
        let config = json!({ "encoding": "base64", "commitment": COMMITMENT, "sigVerify": true });
        let answer: Answer<Simulation> = self.call("simulateTransaction", json!([STANDARD.encode(tx), config])).await?;
        Ok(answer.value)
    }
}

fn result<T: DeserializeOwned>(reply: &[u8]) -> Result<T, BoxError> {
    let mut reply: Value = serde_json::from_slice(reply)?;
    if let Some(error) = reply.get("error") {
        return Err(error.to_string().into());
    }
    let result = reply.get_mut("result").ok_or("no result")?;
    Ok(serde_json::from_value(result.take())?)
}

fn landed(signature: Signature, transaction: &Transaction, time: f64) -> std::io::Result<Landed> {
    let place = Place { slot: transaction.slot, tx: transaction.transaction_index };
    Landed::new(signature, place, time, &transaction.meta)
}

fn token_account(Keyed { pubkey, account }: Keyed) -> Result<TokenAccount, BoxError> {
    let data = STANDARD.decode(account.data.0)?;
    let mut c = Cursor(&data);
    let mint = Key(c.take()?);
    c.skip(32)?;
    Ok(TokenAccount { address: pubkey, token_program: account.owner, mint, tokens: c.u64()? })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_error_of_the_node_is_told_with_its_text() {
        let reply = br#"{"jsonrpc":"2.0","error":{"code":-32602,"message":"Invalid slot range"},"id":1}"#;
        assert!(result::<u64>(reply).unwrap_err().to_string().contains("Invalid slot range"));
    }

    #[test]
    fn a_reply_without_a_result_is_not_an_absent_transaction() {
        assert!(result::<Option<Transaction>>(br#"{"jsonrpc":"2.0","result":null,"id":1}"#).unwrap().is_none());
        assert!(result::<Option<Transaction>>(br#"{"jsonrpc":"2.0","id":1}"#).is_err());
    }

    #[test]
    fn a_status_is_told_from_an_unknown_signature() {
        let reply = br#"{"jsonrpc":"2.0","result":{"context":{"apiVersion":"4.3.2","slot":82},"value":[
            {"slot":48,"confirmations":0,"err":null,"status":{"Ok":null},"confirmationStatus":"processed"},null]},"id":1}"#;
        let answer: Answer<Vec<Option<Status>>> = result(reply).unwrap();
        assert_eq!(answer.context.slot, 82);
        assert_eq!(answer.value, [Some(Status { slot: 48, confirmation_status: Confirmation::Processed }), None]);
    }

    #[test]
    fn a_failed_transaction_gives_its_code_and_what_it_took() {
        let reply = br#"{"jsonrpc":"2.0","result":{"blockTime":1763747336,"meta":{
            "err":{"InstructionError":[2,{"Custom":6002}]},"fee":5000,"innerInstructions":[],
            "logMessages":["Program A invoke [1]","Program A failed: custom program error: 0x1772"],
            "postBalances":[995000,1],"preBalances":[1000000,1],"status":{"Err":{"InstructionError":[2,{"Custom":6002}]}}},
            "slot":7,"transaction":["AA==","base64"],"transactionIndex":19,"version":"legacy"},"id":1}"#;
        let transaction: Option<Transaction> = result(reply).unwrap();
        let landed = landed([9; 64], &transaction.unwrap(), 1.0).unwrap();
        let expected = Landed {
            signature: [9; 64],
            slot: 7,
            result: Err(Some(6002)),
            fee: 5000,
            change: -5000,
            trades: vec![],
            time: 1.0,
        };
        assert_eq!(landed, expected);
    }

    #[test]
    fn an_error_given_as_text_fails_a_transaction_too() {
        let meta = |err: &str| {
            let meta = format!(r#"{{"err":{err},"fee":5,"preBalances":[9],"postBalances":[4],"logMessages":[]}}"#);
            Landed::new([9; 64], Place::default(), 1.0, &serde_json::from_str(&meta).unwrap()).unwrap().result
        };
        assert_eq!(meta(r#""ProgramAccountNotFound""#), Err(None));
        assert_eq!(meta("null"), Ok(()));
    }

    #[test]
    fn a_token_account_gives_its_mint_and_amount() {
        let data = [&[1; 32][..], &[2; 32], &5u64.to_le_bytes()].concat();
        let reply = json!({ "jsonrpc": "2.0", "id": 1, "result": { "context": { "slot": 1 }, "value": [{
            "pubkey": Key([3; 32]),
            "account": {
                "data": [STANDARD.encode(data), "base64"], "executable": false, "lamports": 2039280,
                "owner": TOKEN_2022, "rentEpoch": 18446744073709551615u64, "space": 170,
            },
        }] } });
        let mut answer: Answer<Vec<Keyed>> = result(reply.to_string().as_bytes()).unwrap();
        let account = token_account(answer.value.remove(0)).unwrap();
        assert_eq!((account.address, account.mint, account.tokens), (Key([3; 32]), Key([1; 32]), 5));
        assert_eq!(account.token_program, TOKEN_2022);
    }

    #[test]
    fn a_node_may_have_no_tpu() {
        let node = |tpu| {
            let node = format!(r#"{{"pubkey":"{TOKEN}","gossip":"10.239.6.48:8001","tpu":null,"tpuQuic":{tpu}}}"#);
            serde_json::from_str::<Node>(&node).unwrap().tpu_quic
        };
        assert_eq!(node(r#""10.239.6.48:8862""#), Some(SocketAddr::from(([10, 239, 6, 48], 8862))));
        assert_eq!(node("null"), None);
    }

    #[test]
    fn only_an_https_url_is_taken_and_its_key_is_kept_out_of_the_error() {
        assert_eq!(Rpc::new("https://node.example?api-key=secret").unwrap().path, "/?api-key=secret");
        let error = Rpc::new("http://node.example/?api-key=secret").err().unwrap().to_string();
        assert!(!error.contains("secret"));
    }
}
