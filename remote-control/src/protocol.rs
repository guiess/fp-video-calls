use serde::{Deserialize, Serialize};

/// Messages sent over the "control" DataChannel (reliable/ordered).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", deny_unknown_fields)]
pub enum ControlMessage {
    // --- Permission flow ---
    #[serde(rename = "control_request")]
    ControlRequest,
    #[serde(rename = "control_grant")]
    ControlGrant,
    #[serde(rename = "control_deny")]
    ControlDeny,
    #[serde(rename = "control_revoke")]
    ControlRevoke,

    // --- Mouse ---
    #[serde(rename = "mouse_move")]
    MouseMove { x: f64, y: f64 },
    #[serde(rename = "mouse_down")]
    MouseDown { x: f64, y: f64, button: MouseButton },
    #[serde(rename = "mouse_up")]
    MouseUp { x: f64, y: f64, button: MouseButton },
    #[serde(rename = "scroll")]
    Scroll { x: f64, y: f64, dx: f64, dy: f64 },

    // --- Keyboard ---
    #[serde(rename = "text")]
    Text { text: String },
    #[serde(rename = "key_down")]
    KeyDown { key: String, modifiers: Modifiers },
    #[serde(rename = "key_up")]
    KeyUp { key: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MouseButton {
    Left,
    Right,
    Middle,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Modifiers {
    #[serde(default)]
    pub ctrl: bool,
    #[serde(default)]
    pub shift: bool,
    #[serde(default)]
    pub alt: bool,
    #[serde(default)]
    pub meta: bool,
}

pub const CHUNK: usize = 15_000;
pub const MAX_FILE: usize = 4 * 1024 * 1024;
const MAX_CHUNKS: usize = 512;
const MAX_CONTROL: usize = 1024;
const MAX_SCROLL: f64 = 1024.0;

pub fn valid_chunk(index: usize, count: usize, size: usize) -> bool {
    index < count && count <= MAX_CHUNKS && (1..=CHUNK).contains(&size)
}

impl ControlMessage {
    /// Reject unknown fields, malformed input and out-of-range OS operations.
    pub fn parse(data: &str) -> Result<Self, &'static str> {
        if data.len() > MAX_CONTROL {
            return Err("Control packet too large");
        }
        let msg: Self = serde_json::from_str(data).map_err(|_| "Invalid control packet")?;
        let point = |x: &f64, y: &f64| (0.0..=1.0).contains(x) && (0.0..=1.0).contains(y);
        let valid = match &msg {
            Self::MouseMove { x, y }
            | Self::MouseDown { x, y, .. }
            | Self::MouseUp { x, y, .. } => point(x, y),
            Self::Scroll { x, y, dx, dy } => {
                point(x, y) && dx.abs() <= MAX_SCROLL && dy.abs() <= MAX_SCROLL
            }
            Self::Text { text } => {
                (1..=128).contains(&text.len()) && !text.chars().any(char::is_control)
            }
            Self::KeyUp { key } | Self::KeyDown { key, .. } => {
                (1..=32).contains(&key.len()) && !key.chars().any(char::is_control)
            }
            _ => serde_json::from_str::<serde_json::Value>(data)
                .ok()
                .is_some_and(|v| v.as_object().is_some_and(|o| o.len() == 1)),
        };
        valid.then_some(msg).ok_or("Invalid control parameters")
    }
}

#[derive(Default, PartialEq)]
pub enum Permission {
    #[default]
    Off,
    Requested,
    Granted,
}

impl Permission {
    pub fn request(&mut self) -> bool {
        if *self != Self::Off {
            return false;
        }
        *self = Self::Requested;
        true
    }
    pub fn grant(&mut self) -> bool {
        if *self != Self::Requested {
            return false;
        }
        *self = Self::Granted;
        true
    }
    pub fn is_granted(&self) -> bool {
        *self == Self::Granted
    }
    pub fn revoke(&mut self) {
        *self = Self::Off;
    }
}

/// An ordered file channel carries only a length and bytes, never a remote path.
#[derive(Default)]
pub struct Transfer {
    size: usize,
    bytes: Vec<u8>,
}

/// Preserve the ordered H.264 reference sequence even when the decoder is busy.
#[derive(Default)]
pub struct Frames {
    id: u32,
    next: usize,
    count: usize,
    bytes: Vec<u8>,
}

impl Frames {
    pub async fn deliver(
        &mut self,
        packet: &[u8],
        screen: &tokio::sync::mpsc::Sender<Vec<u8>>,
    ) -> Result<(), &'static str> {
        let Some((header, body)) = packet.split_at_checked(12) else {
            return Err("Short screen header");
        };
        let number =
            |offset: usize| u32::from_le_bytes(header[offset..offset + 4].try_into().unwrap());
        let (id, index, count) = (number(0), number(4) as usize, number(8) as usize);
        if !valid_chunk(index, count, body.len()) {
            return Err("Invalid screen chunk");
        }
        if index == 0 {
            *self = Self {
                id,
                count,
                ..Self::default()
            };
        }
        if (id, index, count) != (self.id, self.next, self.count) {
            return Err("Unexpected screen chunk");
        }
        self.bytes.extend_from_slice(body);
        self.next += 1;
        if self.next == count {
            screen
                .send(std::mem::take(&mut self.bytes))
                .await
                .map_err(|_| "Screen decoder closed")?;
        }
        Ok(())
    }
}

impl Transfer {
    pub fn receive(&mut self, data: &[u8]) -> Result<Option<Vec<u8>>, &'static str> {
        if self.size == 0 {
            let size = u64::from_le_bytes(data.try_into().map_err(|_| "Invalid file header")?);
            if !(1..=MAX_FILE as u64).contains(&size) {
                return Err("Invalid file length");
            }
            self.size = size as usize;
            return Ok(None);
        }
        if data.is_empty() || data.len() > CHUNK || self.bytes.len() + data.len() > self.size {
            return Err("Invalid file chunk");
        }
        self.bytes.extend_from_slice(data);
        if self.bytes.len() < self.size {
            return Ok(None);
        }
        self.size = 0;
        Ok(Some(std::mem::take(&mut self.bytes)))
    }
}
