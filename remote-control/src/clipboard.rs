//! Session-scoped clipboard sharing. OS access lives on a dedicated worker.
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const MAX_TEXT: usize = 16 * 1024;
pub const MAX_WIRE: usize = 128 * 1024;
const QUEUE_CAPACITY: usize = 8;
const POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(100);
const PASTE_LIMIT: std::time::Duration = std::time::Duration::from_millis(500);
const BEST_EFFORT_HOLD: Duration = Duration::from_millis(100);
const SEND_LIMIT: Duration = Duration::from_millis(250);
const RECEIVE_WINDOW: Duration = Duration::from_secs(1);
const MAX_RECEIVE_MESSAGES: usize = 32;
const MAX_RECEIVE_BYTES: usize = 256 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClipboardError {
    TooLarge,
    FilesTooLarge,
    Invalid,
    Busy,
    Unavailable,
    QueueFull,
    Cancelled,
}

impl ClipboardError {
    pub fn notice(self) -> &'static str {
        match self {
            Self::TooLarge => "Clipboard text exceeds 16 KiB or packet exceeds 128 KiB; not shared",
            Self::FilesTooLarge => "Clipboard selection exceeds 100 MiB; files not transferred",
            Self::Invalid => "Invalid clipboard message; not applied",
            Self::Busy => "Clipboard busy; clipboard action was not completed",
            Self::Unavailable => "Clipboard unavailable; clipboard action was not completed",
            Self::QueueFull => "Clipboard queue busy; clipboard action was not completed",
            Self::Cancelled => "Clipboard action cancelled: session or sharing state changed",
        }
    }
}

pub(crate) type ClipboardResult<T> = Result<T, ClipboardError>;

/// A revision changes for every genuine copy, including identical text. Writes return their revision.
pub(crate) trait ClipboardAdapter {
    fn revision(&mut self) -> ClipboardResult<u64>;
    fn read(&mut self) -> ClipboardResult<ClipboardSnapshot>;
    fn write(&mut self, text: &str) -> ClipboardResult<u64>;
    fn write_files(
        &mut self,
        _access: Access,
        _ticket: Admission,
        _offer: u128,
    ) -> ClipboardResult<u64> {
        Err(ClipboardError::Unavailable)
    }
    fn received_files(&self) -> Option<u128> {
        None
    }
    fn idle(&mut self) {}
}

pub(crate) struct ClipboardSnapshot {
    pub revision: u64,
    pub text: Option<String>,
    pub files: Vec<std::path::PathBuf>,
}

#[derive(Clone)]
pub struct Admission {
    session: Arc<str>,
    epoch: u64,
    generation: u64,
    peer_generation: u64,
    pub id: u64,
    pub input_token: u64,
}

pub struct PasteRequest {
    pub admission: Admission,
    pub text: Option<String>,
    pub token: u64,
}

#[derive(Debug, PartialEq)]
pub enum PasteRoute {
    Shared,
    RemoteOnly,
    Cancelled,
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
    terminal: bool,
    unavailable: bool,
    native_operations: usize,
    next_paste: u64,
    notice: Option<&'static str>,
    notice_revision: u64,
    input_token: u64,
}

impl State {
    fn is_enabled(self) -> bool {
        self.active && self.enabled && self.peer_enabled && !self.unavailable
    }
    fn can_paste(self, (epoch, token, current): (u64, u64, u64)) -> bool {
        self.is_enabled() && self.epoch == epoch && token != 0 && token == current
    }
}

/// Closing this gate waits only for an already-started OS operation; queued operations lose access.
#[derive(Clone)]
pub struct Access(
    Arc<Mutex<State>>,
    Arc<str>,
    Arc<tokio::sync::Notify>,
    Arc<Mutex<Option<String>>>,
    Arc<Mutex<crate::explorer::Files>>,
);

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
                terminal: false,
                unavailable: false,
                native_operations: 0,
                next_paste: 0,
                notice: None,
                notice_revision: 0,
                input_token: 0,
            })),
            uuid::Uuid::new_v4().to_string().into(),
            Arc::new(tokio::sync::Notify::new()),
            Arc::new(Mutex::new(None)),
            Arc::default(),
        )
    }
}

impl Access {
    pub fn files(&self) -> &Mutex<crate::explorer::Files> {
        &self.4
    }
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
        let mut state = self.0.lock().unwrap();
        if !state.terminal {
            state.active = true;
        }
    }
    pub fn close(&self) {
        let mut state = self.0.lock().unwrap();
        state.active = false;
        state.terminal = true;
        state.epoch += 1;
        self.2.notify_waiters();
    }
    fn invalidate(&self) {
        self.0.lock().unwrap().epoch += 1;
        self.2.notify_waiters();
    }
    pub fn set_enabled(&self, enabled: bool) {
        let mut state = self.0.lock().unwrap();
        if state.enabled != enabled {
            state.enabled = enabled;
            state.generation += 1;
            state.epoch += 1;
            self.2.notify_waiters();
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
    pub fn label(&self) -> &'static str {
        let state = self.state();
        if state.native_operations > 0 && !state.is_enabled() {
            return "Clipboard: stopping admitted OS operation";
        }
        if !state.enabled {
            "Clipboard: Off"
        } else if !state.active || !state.has_peer || state.unavailable {
            "Clipboard: Unavailable (matching client required)"
        } else if !state.peer_enabled {
            "Clipboard: Off on other PC"
        } else if self.files().lock().unwrap().ready() {
            "Clipboard: On (text and files)"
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
            self.2.notify_waiters();
        }
    }
    /// One bounded pending notice survives full event queues; never contains clipboard text.
    pub fn report(&self, message: &'static str) {
        let mut state = self.0.lock().unwrap();
        state.notice = Some(message);
        state.notice_revision = state.notice_revision.saturating_add(1);
    }
    pub fn notice_since(&self, revision: u64) -> Option<(u64, &'static str)> {
        let state = self.state();
        state
            .notice
            .filter(|_| state.notice_revision > revision)
            .map(|message| (state.notice_revision, message))
    }
    pub fn is_active(&self) -> bool {
        self.state().active
    }
    pub fn clipboard_unavailable(&self) {
        let mut state = self.0.lock().unwrap();
        state.unavailable = true;
        state.peer_enabled = false;
        state.epoch += 1;
        self.2.notify_waiters();
    }
    pub fn admit_paste(&self) -> Option<Admission> {
        let mut state = self.0.lock().unwrap();
        if !state.active || state.terminal {
            return None;
        }
        state.next_paste = state.next_paste.checked_add(1)?;
        Some(self.admission(*state, state.next_paste))
    }
    pub fn snapshot(&self) -> Admission {
        self.admission(self.state(), 0)
    }
    fn admission(&self, state: State, id: u64) -> Admission {
        Admission {
            session: self.1.clone(),
            epoch: state.epoch,
            generation: state.generation,
            peer_generation: state.peer_generation,
            id,
            input_token: state.input_token,
        }
    }
    pub fn is_current(&self, ticket: &Admission) -> bool {
        let state = self.state();
        state.active
            && ticket.session == self.1
            && ticket.epoch == state.epoch
            && ticket.generation == state.generation
            && ticket.peer_generation == state.peer_generation
            && (ticket.id == 0 || ticket.input_token == state.input_token)
    }
    pub fn paste_route(&self, ticket: &Admission) -> PasteRoute {
        if !self.is_current(ticket) {
            PasteRoute::Cancelled
        } else if self.is_enabled() {
            PasteRoute::Shared
        } else {
            PasteRoute::RemoteOnly
        }
    }
    #[cfg(test)]
    pub fn has_pending_operations(&self) -> bool {
        self.state().native_operations > 0
    }
    pub fn same_instance(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
    pub fn set_control(&self, token: u64) {
        self.0.lock().unwrap().input_token = token;
        self.2.notify_waiters();
    }
    /// Revocation closes admission immediately. Already admitted OS calls drain off the UI thread.
    fn native<T>(
        &self,
        ticket: &Admission,
        action: impl FnOnce() -> ClipboardResult<T>,
    ) -> ClipboardResult<T> {
        {
            let mut state = self.0.lock().unwrap();
            if !state.is_enabled() || state.epoch != ticket.epoch || ticket.session != self.1 {
                return Err(ClipboardError::Cancelled);
            }
            state.native_operations += 1;
        }
        let permit = NativePermit(self.clone());
        let result = action();
        drop(permit);
        if !self.is_current(ticket) {
            return Err(ClipboardError::Cancelled);
        }
        result
    }
    pub fn observe_hello(&self, session: &str, generation: u64, enabled: bool) -> bool {
        let mut peer = self.3.lock().unwrap();
        if peer.as_ref().is_some_and(|id| id != session) {
            return false;
        }
        let state = self.state();
        if generation < state.peer_generation {
            return false;
        }
        if generation == state.peer_generation && peer.is_some() {
            return true;
        }
        *peer = Some(session.into());
        self.observe_peer(generation);
        if !enabled {
            self.0.lock().unwrap().peer_enabled = false;
        }
        true
    }
}

struct NativePermit(Access);
impl Drop for NativePermit {
    fn drop(&mut self) {
        self.0 .0.lock().unwrap().native_operations -= 1;
        self.0 .2.notify_waiters();
    }
}

pub struct ReceiveBudget {
    deadline: Instant,
    messages: usize,
    bytes: usize,
}
impl ReceiveBudget {
    pub fn new(now: Instant) -> Self {
        Self {
            deadline: now + RECEIVE_WINDOW,
            messages: 0,
            bytes: 0,
        }
    }
    pub fn admit(&mut self, now: Instant, size: usize) -> bool {
        if now >= self.deadline {
            *self = Self::new(now);
        }
        if size == 0
            || size > MAX_WIRE
            || self.messages >= MAX_RECEIVE_MESSAGES
            || size > MAX_RECEIVE_BYTES.saturating_sub(self.bytes)
        {
            return false;
        }
        self.messages += 1;
        self.bytes += size;
        true
    }
}

#[derive(Default)]
pub struct SendProgress(AtomicU8);
impl SendProgress {
    pub fn started(&self) {
        self.0.store(1, Ordering::SeqCst);
    }
}
#[derive(Debug, PartialEq)]
pub enum Delivery {
    NotSubmitted,
    Submitted,
    Uncertain,
}

pub async fn guarded_send<F>(
    access: &Access,
    ticket: &Admission,
    message: &Wire,
    progress: &SendProgress,
    send: F,
) -> Delivery
where
    F: std::future::Future<Output = Result<(), std::io::Error>>,
{
    tokio::pin!(send);
    let deadline = tokio::time::sleep(SEND_LIMIT);
    tokio::pin!(deadline);
    loop {
        let changed = access.2.notified();
        tokio::pin!(changed);
        changed.as_mut().enable();
        if !access.is_current(ticket) || !access.allows(message) {
            break;
        }
        tokio::select! { biased;
            _ = &mut changed => continue,
            result = &mut send => return if result.is_ok() { Delivery::Submitted } else { cancelled_send(progress) },
            _ = &mut deadline => break,
        }
    }
    cancelled_send(progress)
}
fn cancelled_send(progress: &SendProgress) -> Delivery {
    if progress.0.load(Ordering::SeqCst) == 0 {
        Delivery::NotSubmitted
    } else {
        Delivery::Uncertain
    }
}
impl Access {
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
        #[serde(default, skip_serializing_if = "Option::is_none")]
        file_offer: Option<String>,
        token: u64,
        #[serde(default)]
        id: u64,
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
    Submitted {
        session: String,
        to: String,
        sender_generation: u64,
        generation: u64,
        id: u64,
        submitted: bool,
    },
}

fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
}

pub(crate) fn validate_text(text: &str) -> ClipboardResult<()> {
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
                file_offer,
                token,
                id,
                ..
            } => {
                validate_text(text)?;
                if let Some(offer) = file_offer {
                    if !text.is_empty() || uuid::Uuid::parse_str(offer).is_err() {
                        return Err(ClipboardError::Invalid);
                    }
                }
                valid_id(session)
                    && valid_id(to)
                    && *generation > 0
                    && *sender_generation > 0
                    && *sequence > 0
                    && ((*token == 0 && *id == 0) || (*token > 0 && *id > 0))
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
            Self::Submitted {
                session,
                to,
                sender_generation,
                generation,
                id,
                ..
            } => {
                valid_id(session)
                    && valid_id(to)
                    && *generation > 0
                    && *sender_generation > 0
                    && *id > 0
            }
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
    SendScoped {
        message: Wire,
        admission: Admission,
    },
    Applied {
        token: u64,
        epoch: u64,
        id: u64,
    },
    Ready {
        token: u64,
        epoch: u64,
        completed: std::sync::mpsc::SyncSender<bool>,
    },
    Submission {
        id: u64,
        submitted: bool,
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
    initial_revision: Option<u64>,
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
            initial_revision: None,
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
        let access = self.access.clone();
        let admission = access.snapshot();
        let revision = access.native(&admission, || self.adapter.revision())?;
        if self.epoch != state.epoch || self.baseline.is_none() {
            self.epoch = state.epoch;
            self.baseline = Some(revision);
            self.initial_revision = Some(revision);
            return Ok(None);
        }
        if self.baseline == Some(revision) {
            return Ok(None);
        }
        let snapshot = access.native(&admission, || self.adapter.read())?;
        self.baseline = Some(snapshot.revision);
        self.snapshot_message(snapshot, (0, 0), state, admission)
    }
    fn snapshot_message(
        &mut self,
        snapshot: ClipboardSnapshot,
        action: (u64, u64),
        state: State,
        ticket: Admission,
    ) -> ClipboardResult<Option<Wire>> {
        let offer = if !snapshot.files.is_empty() {
            if self.epoch != state.epoch
                || self
                    .initial_revision
                    .is_none_or(|initial| initial == snapshot.revision)
            {
                return Err(ClipboardError::Cancelled);
            }
            self.access
                .files()
                .lock()
                .unwrap()
                .offer(ticket, snapshot.revision, snapshot.files)?
        } else if let Some(id) = self
            .adapter
            .received_files()
            .filter(|_| action.0 != 0 && snapshot.text.is_none())
        {
            // Ctrl+V inside the viewer after copying on the host refers back to the original selection.
            id
        } else {
            return snapshot
                .text
                .map(|text| self.text(text, action, state))
                .transpose();
        };
        let mut message = self.text(String::new(), action, state)?;
        if let Wire::Text { file_offer, .. } = &mut message {
            *file_offer = Some(uuid::Uuid::from_u128(offer).to_string());
        }
        Ok(Some(message))
    }
    fn text(
        &mut self,
        text: String,
        (token, id): (u64, u64),
        state: State,
    ) -> ClipboardResult<Wire> {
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
            file_offer: None,
            token,
            id,
        })
    }
    #[cfg(test)]
    fn paste(&mut self, text: String, token: u64) -> Vec<Output> {
        let Some(admission) = self.access.admit_paste() else {
            return vec![];
        };
        self.paste_request(PasteRequest {
            admission,
            text: Some(text),
            token,
        })
    }
    fn paste_request(&mut self, request: PasteRequest) -> Vec<Output> {
        let request_admission = request.admission.clone();
        let id = request.admission.id;
        match self.prepare_paste(request) {
            Ok(message) => vec![Output::SendScoped {
                message,
                admission: request_admission,
            }],
            Err(error) => vec![
                Output::Notice(error),
                Output::Submission {
                    id,
                    submitted: false,
                },
            ],
        }
    }
    fn prepare_paste(&mut self, request: PasteRequest) -> ClipboardResult<Wire> {
        if self.access.paste_route(&request.admission) != PasteRoute::Shared || request.token == 0 {
            return Err(ClipboardError::Cancelled);
        }
        let access = self.access.clone();
        let text = match request.text {
            Some(text) => text,
            None => {
                let snapshot = access.native(&request.admission, || self.adapter.read())?;
                self.baseline = Some(snapshot.revision);
                return self
                    .snapshot_message(
                        snapshot,
                        (request.token, request.admission.id),
                        access.state(),
                        request.admission,
                    )?
                    .ok_or(ClipboardError::Unavailable);
            }
        };
        if !access.is_current(&request.admission) {
            return Err(ClipboardError::Cancelled);
        }
        self.text(text, (request.token, request.admission.id), access.state())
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
            Wire::Submitted {
                session,
                to,
                sender_generation,
                generation,
                id,
                submitted,
            } if self.is_peer(&session)
                && to == self.id
                && generation == self.access.state().generation
                && sender_generation == self.access.state().peer_generation =>
            {
                vec![Output::Submission { id, submitted }]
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
            file_offer,
            token,
            id,
        } = message
        else {
            return vec![];
        };
        let access = self.access.clone();
        let state = access.state();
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
        let admission = access.snapshot();
        if admission.epoch != state.epoch {
            return vec![];
        }
        match access.native(&admission, || match file_offer {
            Some(offer) => {
                let offer = uuid::Uuid::parse_str(&offer)
                    .map_err(|_| ClipboardError::Invalid)?
                    .as_u128();
                let original = access
                    .files()
                    .lock()
                    .unwrap()
                    .original_revision(&access, offer);
                if let Some(revision) = original {
                    if token == 0 || self.adapter.revision()? != revision {
                        return Err(ClipboardError::Cancelled);
                    }
                    Ok(revision)
                } else {
                    self.adapter
                        .write_files(access.clone(), admission.clone(), offer)
                }
            }
            None => self.adapter.write(&text),
        }) {
            Ok(revision) => {
                self.baseline = Some(revision);
                self.epoch = state.epoch;
                if token == 0 {
                    vec![]
                } else {
                    vec![Output::Applied {
                        token,
                        epoch: state.epoch,
                        id,
                    }]
                }
            }
            Err(error) => {
                let mut outputs = vec![
                    Output::Notice(error),
                    Output::Send(Wire::Failure {
                        session: self.id.clone(),
                        to: self.peer.as_ref().unwrap().0.clone(),
                        sender_generation: state.generation,
                        generation: sender_generation,
                        error,
                    }),
                ];
                outputs.extend(self.submitted(id, false).map(Output::Send));
                outputs
            }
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
    fn submitted(&self, id: u64, submitted: bool) -> Option<Wire> {
        if id == 0 {
            return None;
        }
        let (to, generation) = self.peer.as_ref()?;
        Some(Wire::Submitted {
            session: self.id.clone(),
            to: to.clone(),
            sender_generation: self.access.state().generation,
            generation: *generation,
            id,
            submitted,
        })
    }
}

pub enum Command {
    Receive { message: Wire, admission: Admission },
    Paste(PasteRequest),
    Control { token: u64, admission: Admission },
}

pub struct Worker {
    pub commands: std::sync::mpsc::SyncSender<Command>,
    pub events: tokio::sync::mpsc::Receiver<Output>,
    coalesced: Arc<Mutex<Option<(Wire, Admission)>>>,
}

impl Worker {
    /// Start only after the existing pairing approval and core channel readiness.
    pub fn start(access: Access) -> Self {
        let (commands, incoming) = std::sync::mpsc::sync_channel(QUEUE_CAPACITY);
        let (outgoing, events) = tokio::sync::mpsc::channel(QUEUE_CAPACITY);
        let coalesced = Arc::new(Mutex::new(None));
        let pending = coalesced.clone();
        std::thread::spawn(move || {
            let engine = Engine::new(
                access.1.to_string(),
                crate::clipboard_windows::Desktop::default(),
                access.clone(),
            );
            run_engine(engine, (incoming, outgoing), pending);
        });
        Self {
            commands,
            events,
            coalesced,
        }
    }
    pub fn send(&self, command: Command) -> ClipboardResult<()> {
        match self.commands.try_send(command) {
            Ok(()) => Ok(()),
            Err(std::sync::mpsc::TrySendError::Full(Command::Receive {
                message: message @ Wire::Text { token: 0, .. },
                admission,
            })) => {
                let mut latest = self.coalesced.lock().unwrap();
                if let Some((
                    Wire::Text {
                        sequence: previous, ..
                    },
                    _,
                )) = &*latest
                {
                    if matches!(&message, Wire::Text {sequence, ..} if sequence <= previous) {
                        return Ok(());
                    }
                }
                *latest = Some((message, admission));
                Ok(())
            }
            Err(_) => Err(ClipboardError::QueueFull),
        }
    }
}

fn run_engine<A: ClipboardAdapter>(
    mut engine: Engine<A>,
    channels: (
        std::sync::mpsc::Receiver<Command>,
        tokio::sync::mpsc::Sender<Output>,
    ),
    coalesced: Arc<Mutex<Option<(Wire, Admission)>>>,
) {
    let (commands, events) = channels;
    let access = engine.access.clone();
    let mut last_notice = None;
    let mut next_poll = Instant::now();
    while access.state().active {
        engine.adapter.idle();
        let mut outputs =
            match commands.recv_timeout(next_poll.saturating_duration_since(Instant::now())) {
                Ok(Command::Receive { message, admission }) if access.is_current(&admission) => {
                    engine.receive(message)
                }
                Ok(Command::Paste(request)) => engine.paste_request(request),
                Ok(Command::Control { token, admission }) if access.is_current(&admission) => {
                    engine.control_token = token;
                    engine
                        .control(token)
                        .map(Output::Send)
                        .into_iter()
                        .collect()
                }
                Ok(_) | Err(std::sync::mpsc::RecvTimeoutError::Timeout) => vec![],
                Err(_) => break,
            };
        if Instant::now() >= next_poll {
            next_poll = Instant::now() + POLL_INTERVAL;
            outputs.extend(engine.poll());
            if let Some((message, admission)) = coalesced.lock().unwrap().take() {
                if access.is_current(&admission) {
                    outputs.extend(engine.receive(message));
                }
            }
        }
        for output in outputs {
            if let Output::Notice(error) = &output {
                if last_notice == Some(*error) {
                    continue;
                }
                last_notice = Some(*error);
                access.report(error.notice());
            } else {
                last_notice = None;
            }
            let paste_id = if let Output::Applied { id, .. } = &output {
                Some(*id)
            } else {
                None
            };
            let result = deliver_with_idle((&access, &events), output, || engine.adapter.idle());
            let Some(submitted) = result else {
                return;
            };
            if let Some(id) = paste_id {
                if let Some(message) = engine.submitted(id, submitted) {
                    emit(&access, &events, Output::Send(message));
                }
            }
        }
    }
}

#[cfg(test)]
fn deliver_output(
    access: &Access,
    output: Output,
    events: &tokio::sync::mpsc::Sender<Output>,
) -> bool {
    deliver_with_idle((access, events), output, || {}).is_some()
}

fn emit(access: &Access, events: &tokio::sync::mpsc::Sender<Output>, output: Output) -> bool {
    match events.try_send(output) {
        Ok(()) => true,
        Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
            access.report(ClipboardError::QueueFull.notice());
            true
        }
        Err(_) => false,
    }
}

fn deliver_with_idle(
    (access, events): (&Access, &tokio::sync::mpsc::Sender<Output>),
    output: Output,
    mut idle: impl FnMut(),
) -> Option<bool> {
    if let Output::Applied { token, epoch, .. } = output {
        let (completed, confirmation) = std::sync::mpsc::sync_channel(1);
        if events
            .try_send(Output::Ready {
                token,
                epoch,
                completed,
            })
            .is_err()
        {
            access.report(ClipboardError::QueueFull.notice());
            return Some(false);
        }
        let deadline = Instant::now() + PASTE_LIMIT;
        let submitted = loop {
            idle();
            if !access.is_active() || access.state().epoch != epoch || Instant::now() >= deadline {
                break None;
            }
            match confirmation.recv_timeout(Duration::from_millis(10)) {
                Ok(result) => break Some(result),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                Err(_) => break None,
            }
        };
        if submitted.is_none() {
            access.invalidate();
            access.report(ClipboardError::Busy.notice());
            emit(access, events, Output::Notice(ClipboardError::Busy));
            return Some(false);
        }
        // Input submission is not application consumption; this window is best effort only.
        let deadline = Instant::now() + BEST_EFFORT_HOLD;
        while submitted == Some(true) && access.state().epoch == epoch && Instant::now() < deadline
        {
            idle();
            std::thread::sleep(Duration::from_millis(10));
        }
        submitted
    } else {
        emit(access, events, output).then_some(false)
    }
}

#[cfg(test)]
#[path = "clipboard_corrective_tests.rs"]
mod corrective_tests;
#[cfg(test)]
#[path = "clipboard_tests.rs"]
mod tests;
