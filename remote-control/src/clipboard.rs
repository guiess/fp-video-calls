//! Session-scoped text sharing. OS access lives on one bounded worker, never the UI/runtime.
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex};

pub const MAX_TEXT: usize = 16 * 1024;
pub const MAX_WIRE: usize = 128 * 1024;
const QUEUE_CAPACITY: usize = 8;
const POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(100);
const PASTE_LIMIT: std::time::Duration = std::time::Duration::from_millis(500);

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClipboardError {
    TooLarge,
    Invalid,
    Busy,
    Unavailable,
    QueueFull,
}

impl ClipboardError {
    pub fn notice(self) -> &'static str {
        match self {
            Self::TooLarge => "Clipboard text exceeds 16 KiB or packet exceeds 128 KiB; not shared",
            Self::Invalid => "Invalid clipboard message; not applied",
            Self::Busy => "Clipboard busy; clipboard action was not completed",
            Self::Unavailable => "Clipboard unavailable; clipboard action was not completed",
            Self::QueueFull => "Clipboard queue busy; clipboard action was not completed",
        }
    }
}

type ClipboardResult<T> = Result<T, ClipboardError>;

/// A revision changes for every genuine copy, including identical text. Writes return their revision.
trait ClipboardAdapter {
    fn revision(&mut self) -> ClipboardResult<u64>;
    fn read(&mut self) -> ClipboardResult<Option<String>>;
    fn write(&mut self, text: &str) -> ClipboardResult<u64>;
}

#[derive(Clone, Copy)]
struct State {
    active: bool,
    enabled: bool,
    peer_enabled: bool,
    has_peer: bool,
    peer_generation: u64,
    generation: u64,
    epoch: u64,
}

impl State {
    fn is_enabled(self) -> bool {
        self.active && self.enabled && self.peer_enabled
    }
    fn can_paste(self, (epoch, token, current): (u64, u64, u64)) -> bool {
        self.is_enabled() && self.epoch == epoch && token != 0 && token == current
    }
}

/// Closing this gate waits only for an already-started OS operation; queued operations lose access.
#[derive(Clone)]
pub struct Access(Arc<Mutex<State>>, Arc<str>);

impl Default for Access {
    fn default() -> Self {
        Self(
            Arc::new(Mutex::new(State {
                active: false,
                enabled: true,
                peer_enabled: false,
                has_peer: false,
                peer_generation: 0,
                generation: 1,
                epoch: 1,
            })),
            uuid::Uuid::new_v4().to_string().into(),
        )
    }
}

impl Access {
    fn state(&self) -> State {
        *self.0.lock().unwrap()
    }
    pub fn status(&self) -> Wire {
        let state = self.state();
        Wire::Hello {
            session: self.1.to_string(),
            generation: state.generation,
            enabled: state.enabled,
        }
    }
    pub fn activate(&self) {
        self.0.lock().unwrap().active = true;
    }
    pub fn close(&self) {
        let mut state = self.0.lock().unwrap();
        state.active = false;
        state.epoch += 1;
    }
    fn invalidate(&self) {
        self.0.lock().unwrap().epoch += 1;
    }
    pub fn set_enabled(&self, enabled: bool) {
        let mut state = self.0.lock().unwrap();
        if state.enabled != enabled {
            state.enabled = enabled;
            state.generation += 1;
            state.epoch += 1;
        }
    }
    fn peer(&self, generation: u64, enabled: bool) {
        let mut state = self.0.lock().unwrap();
        if generation < state.peer_generation {
            return;
        }
        state.peer_generation = generation;
        state.peer_enabled = enabled;
        state.has_peer = true;
        state.epoch += 1;
    }
    pub fn is_enabled(&self) -> bool {
        self.state().is_enabled()
    }
    pub fn preference(&self) -> bool {
        self.state().enabled
    }
    pub fn is_disabled(&self) -> bool {
        let state = self.state();
        !state.enabled || (state.has_peer && !state.peer_enabled)
    }
    pub fn label(&self) -> &'static str {
        let state = self.state();
        if !state.enabled {
            "Clipboard: Off"
        } else if !state.active || !state.has_peer {
            "Clipboard: Unavailable (matching client required)"
        } else if !state.peer_enabled {
            "Clipboard: Off on other PC"
        } else {
            "Clipboard: On (text only)"
        }
    }
    pub fn observe_peer(&self, generation: u64) {
        let mut state = self.0.lock().unwrap();
        if generation > state.peer_generation {
            state.peer_generation = generation;
            state.peer_enabled = false;
            state.has_peer = true;
            state.epoch += 1;
        }
    }
    pub fn allows(&self, message: &Wire) -> bool {
        let state = self.state();
        match message {
            Wire::Text {
                sender_generation,
                generation,
                ..
            } => {
                state.is_enabled()
                    && *sender_generation == state.generation
                    && *generation == state.peer_generation
            }
            Wire::Hello {
                generation,
                enabled,
                ..
            } => state.active && *generation == state.generation && *enabled == state.enabled,
            _ => state.active,
        }
    }
    #[cfg(test)]
    pub fn can_paste(&self, epoch: u64, token: u64, current: u64) -> bool {
        self.state().can_paste((epoch, token, current))
    }
    /// Consume successfully written text before revocation or worker timeout can invalidate it.
    pub fn with_paste(
        &self,
        ticket: (u64, u64, u64),
        action: impl FnOnce() -> Result<(), &'static str>,
    ) -> Result<(), &'static str> {
        let state = self.0.lock().unwrap();
        if state.can_paste(ticket) {
            action()
        } else {
            Ok(())
        }
    }
}

/// Optional reliable ordered channel protocol; existing input packet limits remain unchanged.
#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Wire {
    Hello {
        session: String,
        generation: u64,
        enabled: bool,
    },
    Text {
        session: String,
        to: String,
        sender_generation: u64,
        generation: u64,
        sequence: u64,
        text: String,
        token: u64,
    },
    Control {
        session: String,
        to: String,
        sender_generation: u64,
        generation: u64,
        token: u64,
    },
    Failure {
        session: String,
        to: String,
        sender_generation: u64,
        generation: u64,
        error: ClipboardError,
    },
}

fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
}

fn validate_text(text: &str) -> ClipboardResult<()> {
    if text.len() > MAX_TEXT {
        return Err(ClipboardError::TooLarge);
    }
    if text
        .chars()
        .any(|c| c.is_control() && !matches!(c, '\r' | '\n' | '\t'))
    {
        return Err(ClipboardError::Invalid);
    }
    Ok(())
}

impl Wire {
    pub fn parse(data: &str) -> ClipboardResult<Self> {
        if data.len() > MAX_WIRE {
            return Err(ClipboardError::TooLarge);
        }
        let message: Self = serde_json::from_str(data).map_err(|_| ClipboardError::Invalid)?;
        message.validate()?;
        Ok(message)
    }
    fn validate(&self) -> ClipboardResult<()> {
        let is_valid = match self {
            Self::Hello {
                session,
                generation,
                ..
            } => valid_id(session) && *generation > 0,
            Self::Text {
                session,
                to,
                generation,
                sender_generation,
                sequence,
                text,
                ..
            } => {
                validate_text(text)?;
                valid_id(session)
                    && valid_id(to)
                    && *generation > 0
                    && *sender_generation > 0
                    && *sequence > 0
            }
            Self::Control {
                session,
                to,
                sender_generation,
                generation,
                ..
            }
            | Self::Failure {
                session,
                to,
                sender_generation,
                generation,
                ..
            } => valid_id(session) && valid_id(to) && *generation > 0 && *sender_generation > 0,
        };
        is_valid.then_some(()).ok_or(ClipboardError::Invalid)
    }
    pub fn encode(&self) -> ClipboardResult<String> {
        self.validate()?;
        let data = serde_json::to_string(self).map_err(|_| ClipboardError::Invalid)?;
        if data.len() > MAX_WIRE {
            return Err(ClipboardError::TooLarge);
        }
        Ok(data)
    }
}

pub enum Output {
    Send(Wire),
    Applied {
        token: u64,
        epoch: u64,
    },
    Ready {
        token: u64,
        epoch: u64,
        completed: std::sync::mpsc::SyncSender<()>,
    },
    Control(u64),
    Notice(ClipboardError),
}

struct Engine<A> {
    id: String,
    adapter: A,
    access: Access,
    peer: Option<(String, u64)>,
    baseline: Option<u64>,
    epoch: u64,
    sequence: u64,
    received: u64,
    control_token: u64,
}

impl<A: ClipboardAdapter> Engine<A> {
    fn new(id: String, adapter: A, access: Access) -> Self {
        Self {
            id,
            adapter,
            access,
            peer: None,
            baseline: None,
            epoch: 0,
            sequence: 0,
            received: 0,
            control_token: 0,
        }
    }
    #[cfg(test)]
    fn status(&self) -> Wire {
        let state = self.access.state();
        Wire::Hello {
            session: self.id.clone(),
            generation: state.generation,
            enabled: state.enabled,
        }
    }
    fn poll(&mut self) -> Vec<Output> {
        let access = self.access.clone();
        let state = access.state();
        if !state.is_enabled() {
            self.baseline = None;
            return vec![];
        }
        match self.poll_enabled(state) {
            Ok(Some(message)) if access.state().epoch == state.epoch && access.is_enabled() => {
                vec![Output::Send(message)]
            }
            Ok(Some(_)) => vec![],
            Ok(None) => vec![],
            Err(error) => vec![Output::Notice(error)],
        }
    }
    fn poll_enabled(&mut self, state: State) -> ClipboardResult<Option<Wire>> {
        let revision = self.adapter.revision()?;
        if self.epoch != state.epoch || self.baseline.is_none() {
            self.epoch = state.epoch;
            self.baseline = Some(revision);
            return Ok(None);
        }
        if self.baseline == Some(revision) {
            return Ok(None);
        }
        let text = self.adapter.read()?;
        self.baseline = Some(revision);
        text.map(|text| self.text(text, 0, state)).transpose()
    }
    fn text(&mut self, text: String, token: u64, state: State) -> ClipboardResult<Wire> {
        validate_text(&text)?;
        let (to, generation) = self.peer.clone().ok_or(ClipboardError::Unavailable)?;
        self.sequence += 1;
        Ok(Wire::Text {
            session: self.id.clone(),
            to,
            sender_generation: state.generation,
            generation,
            sequence: self.sequence,
            text,
            token,
        })
    }
    fn paste(&mut self, text: String, token: u64) -> Vec<Output> {
        let state = self.access.state();
        if !state.is_enabled() || token == 0 {
            return vec![Output::Notice(ClipboardError::Unavailable)];
        }
        match self.text(text, token, state) {
            Ok(message) => vec![Output::Send(message)],
            Err(error) => vec![Output::Notice(error)],
        }
    }
    fn receive(&mut self, message: Wire) -> Vec<Output> {
        if !self.access.state().active {
            return vec![];
        }
        if let Err(error) = message.validate() {
            return vec![Output::Notice(error)];
        }
        match message {
            Wire::Hello {
                session,
                generation,
                enabled,
            } => self.hello(session, generation, enabled),
            Wire::Control {
                session,
                to,
                sender_generation,
                generation,
                token,
            } if to == self.id
                && self.is_peer(&session)
                && generation == self.access.state().generation
                && sender_generation == self.access.state().peer_generation =>
            {
                vec![Output::Control(token)]
            }
            Wire::Failure {
                session,
                to,
                sender_generation,
                generation,
                error,
            } if self.is_peer(&session)
                && to == self.id
                && generation == self.access.state().generation
                && sender_generation == self.access.state().peer_generation =>
            {
                vec![Output::Notice(error)]
            }
            message @ Wire::Text { .. } => self.apply(message),
            _ => vec![],
        }
    }
    fn is_peer(&self, id: &str) -> bool {
        self.peer.as_ref().is_some_and(|(peer, _)| peer == id)
    }
    fn hello(&mut self, session: String, generation: u64, enabled: bool) -> Vec<Output> {
        if generation < self.access.state().peer_generation {
            return vec![];
        }
        if let Some((peer, previous)) = &self.peer {
            if *peer != session || generation <= *previous {
                return vec![];
            }
        }
        self.peer = Some((session, generation));
        self.access.peer(generation, enabled);
        let mut outputs = self.poll();
        if self.control_token != 0 {
            outputs.extend(self.control(self.control_token).map(Output::Send));
        }
        outputs
    }
    fn apply(&mut self, message: Wire) -> Vec<Output> {
        let Wire::Text {
            session,
            to,
            sender_generation,
            generation,
            sequence,
            text,
            token,
        } = message
        else {
            return vec![];
        };
        let access = self.access.clone();
        let state = access.0.lock().unwrap();
        if !state.is_enabled()
            || to != self.id
            || generation != state.generation
            || sender_generation != state.peer_generation
            || self.peer.as_ref() != Some(&(session, sender_generation))
            || sequence <= self.received
        {
            return vec![];
        }
        self.received = sequence;
        match self.adapter.write(&text) {
            Ok(revision) => {
                self.baseline = Some(revision);
                self.epoch = state.epoch;
                if token == 0 {
                    vec![]
                } else {
                    vec![Output::Applied {
                        token,
                        epoch: state.epoch,
                    }]
                }
            }
            Err(error) => vec![
                Output::Notice(error),
                Output::Send(Wire::Failure {
                    session: self.id.clone(),
                    to: self.peer.as_ref().unwrap().0.clone(),
                    sender_generation: state.generation,
                    generation: sender_generation,
                    error,
                }),
            ],
        }
    }
    fn control(&self, token: u64) -> Option<Wire> {
        let (to, generation) = self.peer.as_ref()?;
        Some(Wire::Control {
            session: self.id.clone(),
            to: to.clone(),
            sender_generation: self.access.state().generation,
            generation: *generation,
            token,
        })
    }
}

pub enum Command {
    Receive(Wire),
    Paste { text: String, token: u64 },
    Control(u64),
}

pub struct Worker {
    pub commands: std::sync::mpsc::SyncSender<Command>,
    pub events: tokio::sync::mpsc::Receiver<Output>,
}

impl Worker {
    /// Start only after the existing pairing approval and core channel readiness.
    pub fn start(access: Access) -> Self {
        let (commands, incoming) = std::sync::mpsc::sync_channel(QUEUE_CAPACITY);
        let (outgoing, events) = tokio::sync::mpsc::channel(QUEUE_CAPACITY);
        std::thread::spawn(move || run_worker(access, incoming, outgoing));
        Self { commands, events }
    }
    pub fn send(&self, command: Command) -> ClipboardResult<()> {
        self.commands
            .try_send(command)
            .map_err(|_| ClipboardError::QueueFull)
    }
}

fn run_worker(
    access: Access,
    commands: std::sync::mpsc::Receiver<Command>,
    events: tokio::sync::mpsc::Sender<Output>,
) {
    let mut engine = Engine::new(access.1.to_string(), Desktop, access.clone());
    let mut last_notice = None;
    while access.state().active {
        let outputs = match commands.recv_timeout(POLL_INTERVAL) {
            Ok(Command::Receive(message)) => engine.receive(message),
            Ok(Command::Paste { text, token }) => engine.paste(text, token),
            Ok(Command::Control(token)) => {
                engine.control_token = token;
                engine
                    .control(token)
                    .map(Output::Send)
                    .into_iter()
                    .collect()
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => engine.poll(),
            Err(_) => break,
        };
        for output in outputs {
            if let Output::Notice(error) = &output {
                if last_notice == Some(*error) {
                    continue;
                }
                last_notice = Some(*error);
            } else {
                last_notice = None;
            }
            if !deliver_output(&access, output, &events) {
                return;
            }
        }
    }
}

fn deliver_output(
    access: &Access,
    output: Output,
    events: &tokio::sync::mpsc::Sender<Output>,
) -> bool {
    if let Output::Applied { token, epoch } = output {
        let (completed, confirmation) = std::sync::mpsc::sync_channel(1);
        if events
            .blocking_send(Output::Ready {
                token,
                epoch,
                completed,
            })
            .is_err()
        {
            return false;
        }
        // No later remote clipboard write may overtake the input action consuming this text.
        if confirmation.recv_timeout(PASTE_LIMIT).is_err() {
            access.invalidate();
            return events
                .blocking_send(Output::Notice(ClipboardError::Busy))
                .is_ok();
        }
        true
    } else {
        events.blocking_send(output).is_ok()
    }
}

#[derive(Default)]
struct Desktop;

#[cfg(windows)]
mod windows {
    use super::*;
    use std::ffi::c_void;
    #[link(name = "user32")]
    extern "system" {
        fn GetClipboardSequenceNumber() -> u32;
        fn OpenClipboard(window: *mut c_void) -> i32;
        fn CloseClipboard() -> i32;
        fn GetClipboardData(format: u32) -> *mut c_void;
        fn IsClipboardFormatAvailable(format: u32) -> i32;
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GlobalSize(memory: *mut c_void) -> usize;
        fn GlobalLock(memory: *mut c_void) -> *mut c_void;
        fn GlobalUnlock(memory: *mut c_void) -> i32;
    }
    const UNICODE_TEXT: u32 = 13;
    // UTF-16 storage may use twice the UTF-8 byte cap, plus the terminator.
    const MAX_OS_TEXT: usize = MAX_TEXT * 2 + 2;
    struct Opened;
    impl Drop for Opened {
        fn drop(&mut self) {
            unsafe {
                CloseClipboard();
            }
        }
    }
    struct Locked(*mut c_void);
    impl Drop for Locked {
        fn drop(&mut self) {
            unsafe {
                GlobalUnlock(self.0);
            }
        }
    }
    fn read_bounded_text() -> ClipboardResult<Option<String>> {
        unsafe {
            if IsClipboardFormatAvailable(UNICODE_TEXT) == 0 {
                return Ok(None);
            }
            if OpenClipboard(std::ptr::null_mut()) == 0 {
                return Err(ClipboardError::Busy);
            }
            let _opened = Opened;
            let data = GetClipboardData(UNICODE_TEXT);
            let size = GlobalSize(data);
            if data.is_null() || size == 0 {
                return Err(ClipboardError::Unavailable);
            }
            if size > MAX_OS_TEXT {
                return Err(ClipboardError::TooLarge);
            }
            if size % 2 != 0 {
                return Err(ClipboardError::Unavailable);
            }
            let pointer = GlobalLock(data);
            if pointer.is_null() {
                return Err(ClipboardError::Unavailable);
            }
            let _locked = Locked(data);
            let units = std::slice::from_raw_parts(pointer.cast::<u16>(), size / 2);
            let end = units
                .iter()
                .position(|unit| *unit == 0)
                .ok_or(ClipboardError::Invalid)?;
            let text = String::from_utf16(&units[..end]).map_err(|_| ClipboardError::Invalid)?;
            validate_text(&text)?;
            Ok(Some(text))
        }
    }
    impl ClipboardAdapter for Desktop {
        fn revision(&mut self) -> ClipboardResult<u64> {
            let revision = unsafe { GetClipboardSequenceNumber() };
            if revision == 0 {
                return Err(ClipboardError::Unavailable);
            }
            Ok(revision.into())
        }
        fn read(&mut self) -> ClipboardResult<Option<String>> {
            // Read under one OS lock: a second unbounded arboard read would race format/size checks.
            read_bounded_text()
        }
        fn write(&mut self, text: &str) -> ClipboardResult<u64> {
            validate_text(text)?;
            arboard::Clipboard::new()
                .map_err(|_| ClipboardError::Unavailable)?
                .set_text(text)
                .map_err(|_| ClipboardError::Busy)?;
            self.revision()
        }
    }
}

#[cfg(not(windows))]
impl ClipboardAdapter for Desktop {
    fn revision(&mut self) -> ClipboardResult<u64> {
        Err(ClipboardError::Unavailable)
    }
    fn read(&mut self) -> ClipboardResult<Option<String>> {
        Err(ClipboardError::Unavailable)
    }
    fn write(&mut self, _: &str) -> ClipboardResult<u64> {
        Err(ClipboardError::Unavailable)
    }
}

#[cfg(test)]
#[path = "clipboard_tests.rs"]
mod tests;
