use rust_socketio::{
    asynchronous::{Client, ClientBuilder},
    Payload,
};
use serde_json::{json, Value};
use tokio::sync::mpsc;
use uuid::Uuid;

pub type Result<T> = std::result::Result<T, &'static str>;

/// Only a local approval for the pending request may authorize an incoming join.
#[derive(Default)]
pub struct Pairing {
    pending: Option<String>,
    approved: bool,
}

impl Pairing {
    pub fn request(&mut self, id: &str) -> bool {
        if self.pending.is_some() {
            return false;
        }
        self.pending = Some(id.into());
        true
    }

    pub fn approve(&mut self, id: &str) -> bool {
        if self.pending.as_deref() != Some(id) {
            return false;
        }
        self.approved = true;
        true
    }

    pub fn join(&mut self, id: &str) -> bool {
        if !self.approved || self.pending.as_deref() != Some(id) {
            return false;
        }
        *self = Self::default();
        true
    }
}

pub fn valid_code(code: &str) -> bool {
    code.len() == 11
        && code.bytes().enumerate().all(|(i, b)| match i {
            3 | 7 => b == b'-',
            _ => b.is_ascii_digit(),
        })
}

pub fn valid_server(server: &str) -> bool {
    if server.len() > 512 || !server.bytes().all(|b| b.is_ascii_graphic()) {
        return false;
    }
    let Ok(url) = reqwest::Url::parse(server) else {
        return false;
    };
    let local = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
    (url.scheme() == "https" || (local && url.scheme() == "http"))
        && server.trim_end_matches('/') == url.origin().ascii_serialization()
}

/// Messages are scoped to one transport, with no automatic reconnect.
pub enum Event {
    Open,
    Closed,
    Registered(String),
    Request(String),
    Pending(String),
    Joined { id: String, user: String },
    Signal(Value),
    Alive,
}

fn id(value: &Value) -> Option<String> {
    let text = value.as_str()?;
    let uuid = Uuid::parse_str(text).ok()?;
    (uuid.get_version_num() == 4 && uuid.to_string() == text).then(|| text.into())
}

/// Validate role and field bounds before the WebRTC parser or integer conversion.
pub fn valid_signal(data: &Value, is_host: bool) -> bool {
    let Some(fields) = data.as_object() else {
        return false;
    };
    match data["type"].as_str() {
        Some("ice_candidate") => fields.len() == 4 && valid_candidate(data),
        Some(kind) if kind == if is_host { "answer" } else { "offer" } => {
            fields.len() == 2
                && data["sdp"].as_str().is_some_and(|s| {
                    s.len() <= 65536
                        && (s.starts_with("v=0\r\n") || s.starts_with("v=0\n"))
                        && s.bytes().all(|b| matches!(b, b'\r' | b'\n' | b' '..=b'~'))
                })
        }
        _ => false,
    }
}

fn valid_candidate(data: &Value) -> bool {
    let (Some(mid), Some(index)) = (data.get("sdpMid"), data.get("sdpMLineIndex")) else {
        return false;
    };
    let valid_mid = mid.is_null()
        || mid.as_str().is_some_and(|s| {
            s.len() <= 64
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
        });
    let valid_index = index.is_null() || index.as_u64().is_some_and(|i| i <= u16::MAX.into());
    valid_mid
        && valid_index
        && data["candidate"].as_str().is_some_and(|s| {
            s.len() <= 2048
                && s.starts_with("candidate:")
                && s.bytes().all(|b| (b' '..=b'~').contains(&b))
        })
}

fn parse(name: &str, payload: Payload) -> Option<Event> {
    let Payload::Text(values) = payload else {
        return None;
    };
    let [data] = values.as_slice() else {
        return None;
    };
    match name {
        "rc_registered" => Some(Event::Registered(
            data["code"].as_str().filter(|s| valid_code(s))?.into(),
        )),
        "rc_request" => Some(Event::Request(id(&data["requestId"])?)),
        "rc_pending" => Some(Event::Pending(id(&data["requestId"])?)),
        "rc_peer_joined" => Some(Event::Joined {
            id: id(&data["requestId"])?,
            user: id(&data["userId"])?,
        }),
        "rc_signal" if data["signal"].is_object() => Some(Event::Signal(data["signal"].clone())),
        "rc_alive" => Some(Event::Alive),
        _ => None,
    }
}

pub struct Signaling {
    client: Client,
    events: mpsc::Receiver<Event>,
}

impl Signaling {
    /// Establish one account-free RC transport for one pairing attempt.
    pub async fn connect(server: &str) -> Result<Self> {
        if !valid_server(server) {
            return Err("Use an HTTPS server or HTTP loopback");
        }
        let (tx, events) = mpsc::channel(64);
        let mut builder = ClientBuilder::new(server)
            .reconnect(false)
            .reconnect_on_disconnect(false);
        for name in [
            "open",
            "close",
            "error",
            "rc_error",
            "rc_peer_left",
            "rc_registered",
            "rc_pending",
            "rc_request",
            "rc_peer_joined",
            "rc_signal",
            "rc_alive",
        ] {
            let sender = tx.clone();
            builder = builder.on(name, move |payload, _| {
                let tx = sender.clone();
                Box::pin(async move {
                    let event = if name == "open" {
                        Event::Open
                    } else {
                        parse(name, payload).unwrap_or(Event::Closed)
                    };
                    let _ = tx.send(event).await;
                })
            });
        }
        let client = builder
            .connect()
            .await
            .map_err(|_| "Signaling connection failed")?;
        Ok(Self { client, events })
    }

    pub async fn next(&mut self) -> Event {
        self.events.recv().await.unwrap_or(Event::Closed)
    }

    pub async fn begin(&self, code: Option<&str>) -> Result<()> {
        let id = Uuid::new_v4().to_string();
        match code {
            None => {
                self.send("rc_register", json!({"version":2,"userId":id}))
                    .await
            }
            Some(code) if valid_code(code) => {
                self.send("rc_connect", json!({"version":2,"userId":id,"code":code}))
                    .await
            }
            _ => Err("Invalid session code"),
        }
    }

    pub async fn send(&self, name: &str, payload: Value) -> Result<()> {
        self.client
            .emit(name, payload)
            .await
            .map_err(|_| "Signaling failed")
    }

    pub async fn close(&mut self) {
        self.events.close();
        let _ = self.client.disconnect().await;
    }
}
