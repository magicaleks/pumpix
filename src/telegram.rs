use std::time::Duration;

use serde_json::json;
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};
use tokio::time::timeout;

use crate::http::Client;

const HOST: &str = "api.telegram.org";
const WAIT: Duration = Duration::from_secs(10);

/// Messages to one chat. A failed delivery goes to stderr and is not repeated.
pub struct Telegram(Option<UnboundedSender<String>>);

impl Telegram {
    /// Needs a running tokio runtime.
    pub fn start(token: &str, chat: String) -> Self {
        let (messages, queue) = unbounded_channel();
        tokio::spawn(deliver(format!("/bot{token}/sendMessage"), chat, queue));
        Self(Some(messages))
    }

    /// Sends nothing, for a backtest.
    pub fn off() -> Self {
        Self(None)
    }

    /// Returns at once: the message is delivered in the background.
    pub fn send(&self, text: String) {
        if let Some(messages) = &self.0 {
            messages.send(text).expect("the delivery task lives as long as its sender");
        }
    }
}

async fn deliver(path: String, chat: String, mut queue: UnboundedReceiver<String>) {
    let mut client = Client::new(HOST);
    while let Some(text) = queue.recv().await {
        let body = json!({ "chat_id": chat, "text": text }).to_string();
        match timeout(WAIT, client.post(&path, body)).await {
            Ok(Ok((200, _))) => {}
            Ok(Ok((status, reply))) => eprintln!("[telegram] HTTP {status}: {}", String::from_utf8_lossy(&reply)),
            Ok(Err(e)) => eprintln!("[telegram] {e}"),
            Err(_) => {
                eprintln!("[telegram] no answer in {WAIT:?}");
                client = Client::new(HOST);
            }
        }
    }
}
