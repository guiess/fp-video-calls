use crate::{
    app::AppCommand,
    capture::{self, CapturedFrame},
    codec::{self, AudioPlayer},
    input::InputInjector,
    net::{
        peer::{PeerEvent, PeerManager},
        signaling::{Event, Pairing, Result, Signaling},
        turn,
    },
    protocol::{ControlMessage, Permission, Transfer, CHUNK, MAX_FILE},
};
use serde_json::{json, Value};
use std::{io::Read, time::Duration};
use tokio::{
    sync::{mpsc, oneshot},
    time::{timeout, Instant},
};

const CONNECT: Duration = Duration::from_secs(15);
const HEARTBEAT_LIMIT: Duration = Duration::from_secs(30);
const PAIR_LIMIT: Duration = Duration::from_secs(370);
const SEND_LIMIT: Duration = Duration::from_secs(5);
const CHANNEL_CAPACITY: usize = 64;
const FPS: u32 = 15;

pub enum Update {
    Registered(String),
    Request(String),
    Pending(String),
    Joined(String),
    ControlRequested,
    Granted(bool),
    Frame(Vec<u8>),
    File(Vec<u8>),
    Error(&'static str),
}

/// One attempt owns its channels, media and permissions. Dropping it cancels all work.
pub struct Session {
    pub commands: mpsc::Sender<AppCommand>,
    pub events: mpsc::Receiver<Update>,
    _cancel: oneshot::Sender<()>,
}

struct Attempt {
    server: String,
    code: Option<String>,
    commands: mpsc::Receiver<AppCommand>,
    ui: mpsc::Sender<Update>,
}

impl Session {
    pub fn start(server: String, code: Option<String>) -> Self {
        let (commands, receiver) = mpsc::channel(CHANNEL_CAPACITY);
        let (ui, events) = mpsc::channel(CHANNEL_CAPACITY);
        let (_cancel, cancel) = oneshot::channel();
        let attempt = Attempt {
            server,
            code,
            commands: receiver,
            ui: ui.clone(),
        };
        std::thread::spawn(move || {
            let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                let _ = ui.try_send(Update::Error("Runtime unavailable"));
                return;
            };
            runtime.block_on(async {
                let error = attempt.run(cancel).await.err().unwrap_or("Session ended");
                let _ = ui.send(Update::Error(error)).await;
            });
        });
        Self {
            commands,
            events,
            _cancel,
        }
    }
}

impl Attempt {
    async fn run(mut self, mut cancel: oneshot::Receiver<()>) -> Result<()> {
        let mut socket = tokio::select! {
            _ = &mut cancel => return Ok(()),
            connected = timeout(CONNECT, Signaling::connect(&self.server)) =>
                connected.map_err(|_| "Connection timed out")??,
        };
        let result = tokio::select! {
            biased;
            _ = cancel => Ok(()),
            result = self.pair_and_stream(&mut socket) => result,
        };
        let _ = timeout(SEND_LIMIT, socket.close()).await;
        result
    }

    async fn pair_and_stream(&mut self, socket: &mut Signaling) -> Result<()> {
        let is_host = self.code.is_none();
        let user = timeout(PAIR_LIMIT, self.pair(socket))
            .await
            .map_err(|_| "Pairing expired")??;
        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        let servers = turn::servers(&self.server).await;
        let peer = PeerManager::new(servers, tx, is_host)
            .await
            .map_err(|_| "WebRTC unavailable")?;
        let link = Link {
            peer: &peer,
            code: self.code.as_deref().ok_or("Missing code")?,
            is_host,
        };
        let result = link
            .stream(
                socket,
                Channels {
                    commands: &mut self.commands,
                    ui: &self.ui,
                    peer: rx,
                    user,
                },
            )
            .await;
        let _ = timeout(SEND_LIMIT, peer.close()).await;
        result
    }

    async fn pair(&mut self, socket: &mut Signaling) -> Result<String> {
        let is_host = self.code.is_none();
        if !matches!(timeout(CONNECT, socket.next()).await, Ok(Event::Open)) {
            return Err("Connection failed");
        }
        socket.begin(self.code.as_deref()).await?;
        let mut pairing = Pairing::default();
        loop {
            let event = socket.next().await;
            let update = match event {
                Event::Registered(code) if is_host && self.code.is_none() => {
                    self.code = Some(code.clone());
                    Update::Registered(code)
                }
                Event::Request(id) if is_host && self.code.is_some() && pairing.request(&id) => {
                    self.decide(socket, &id).await?;
                    if !pairing.approve(&id) {
                        return Err("Approval expired");
                    }
                    continue;
                }
                Event::Pending(id) if !is_host && pairing.request(&id) && pairing.approve(&id) => {
                    Update::Pending(id)
                }
                Event::Joined { id, user } if pairing.join(&id) => return Ok(user),
                _ => return Err("Pairing declined, expired or unavailable"),
            };
            self.ui.send(update).await.map_err(|_| "Closed")?;
        }
    }

    async fn decide(&mut self, socket: &mut Signaling, id: &str) -> Result<()> {
        self.ui
            .send(Update::Request(id.into()))
            .await
            .map_err(|_| "Closed")?;
        let decision = tokio::select! {
            command = self.commands.recv() => command,
            _ = socket.next() => return Err("Request expired"),
            _ = tokio::time::sleep(Duration::from_secs(60)) => return Err("Request expired"),
        };
        let Some(AppCommand::Decide { request, allow }) = decision else {
            return Err("No approval");
        };
        if request != id {
            return Err("Stale approval");
        }
        socket
            .send("rc_decide", json!({"requestId":id, "allow":allow}))
            .await?;
        allow.then_some(()).ok_or("Sharing declined")
    }
}

struct Channels<'a> {
    commands: &'a mut mpsc::Receiver<AppCommand>,
    ui: &'a mpsc::Sender<Update>,
    peer: mpsc::Receiver<PeerEvent>,
    user: String,
}

struct Link<'a> {
    peer: &'a PeerManager,
    code: &'a str,
    is_host: bool,
}

#[derive(Default)]
struct Media {
    permission: Permission,
    input: Option<InputInjector>,
    player: Option<AudioPlayer>,
    transfer: Transfer,
    is_ready: bool,
    capture: Option<oneshot::Sender<()>>,
    audio: Option<oneshot::Sender<()>>,
}

impl Link<'_> {
    async fn stream(&self, socket: &mut Signaling, mut channels: Channels<'_>) -> Result<()> {
        if self.is_host {
            let offer = self.peer.create_offer().await.map_err(|_| "Offer failed")?;
            self.signal(socket, offer).await?;
        }
        let (frames, mut frame_rx) = mpsc::channel(2);
        let (audio, mut audio_rx) = mpsc::channel(8);
        let mut media = Media::default();
        let mut deadline = Instant::now() + HEARTBEAT_LIMIT;
        let setup_deadline = deadline;
        let mut readiness = crate::net::peer::Readiness::default();
        loop {
            tokio::select! {
                _ = tokio::time::sleep_until(setup_deadline), if !media.is_ready => return Err("Peer setup timed out"),
                _ = tokio::time::sleep_until(deadline) => return Err("Signaling lost"),
                event = socket.next() => match event {
                    Event::Alive => deadline = Instant::now() + HEARTBEAT_LIMIT,
                    Event::Signal(signal) => timeout(SEND_LIMIT, self.receive(socket, signal)).await.map_err(|_| "Handshake stalled")??,
                    _ => return Err("Session ended"),
                },
                Some(command) = channels.commands.recv() => timeout(SEND_LIMIT, self.command(&mut media, command)).await.map_err(|_| "Command stalled")??,
                Some(event) = channels.peer.recv() => match event {
                    PeerEvent::ChannelClosed => return Err("Peer channel closed"),
                    PeerEvent::ChannelOpen(label) if readiness.open(&label) => {
                        media.start(self.is_host, frames.clone(), audio.clone());
                        channels.ui.try_send(Update::Joined(channels.user.clone())).map_err(|_| "Display unavailable")?;
                    }
                    PeerEvent::LocalSignal { signal } => timeout(SEND_LIMIT, self.signal(socket, signal)).await.map_err(|_| "Signaling stalled")??,
                    _ => media.handle(event, channels.ui, self.is_host)?,
                },
                Some(frame) = frame_rx.recv() => timeout(SEND_LIMIT, self.screen(frame)).await.map_err(|_| "Screen stalled")??,
                Some(chunk) = audio_rx.recv() => timeout(SEND_LIMIT, self.peer.send_audio(&chunk.data)).await
                    .map_err(|_| "Audio stalled")?.map_err(|_| "Audio failed")?,
            }
        }
    }

    async fn signal(&self, socket: &Signaling, signal: Value) -> Result<()> {
        socket
            .send("rc_signal", json!({"code": self.code, "signal": signal}))
            .await
    }

    async fn receive(&self, socket: &Signaling, signal: Value) -> Result<()> {
        let response = self
            .peer
            .handle_signal(signal)
            .await
            .map_err(|_| "Invalid WebRTC signal")?;
        if let Some(answer) = response {
            self.signal(socket, answer).await?;
        }
        Ok(())
    }

    async fn command(&self, media: &mut Media, command: AppCommand) -> Result<()> {
        match command {
            AppCommand::GrantControl { granted } if self.is_host => {
                media.decide(granted)?;
                let kind = if granted {
                    "control_grant"
                } else {
                    "control_deny"
                };
                self.peer
                    .send_control(&json!({"type":kind}).to_string())
                    .await
                    .map_err(|_| "Permission delivery failed")?;
            }
            AppCommand::SetAudioMuted { muted } => {
                if let Some(player) = &mut media.player {
                    player.set_muted(muted);
                }
            }
            AppCommand::SendControl { message } if !self.is_host => self
                .peer
                .send_control(&message)
                .await
                .map_err(|_| "Control delivery failed")?,
            AppCommand::SendFile { path } if !self.is_host => self.send_file(path).await?,
            _ => return Err("Invalid session action"),
        }
        Ok(())
    }

    async fn send_file(&self, path: String) -> Result<()> {
        let mut data = Vec::new();
        let file = std::fs::File::open(path).map_err(|_| "Cannot open file")?;
        file.take(MAX_FILE as u64 + 1)
            .read_to_end(&mut data)
            .map_err(|_| "Cannot read file")?;
        if !(1..=MAX_FILE).contains(&data.len()) {
            return Err("Select a nonempty file up to 4 MiB");
        }
        self.peer
            .send_file_data(&(data.len() as u64).to_le_bytes())
            .await
            .map_err(|_| "File header failed")?;
        for chunk in data.chunks(CHUNK) {
            self.peer
                .send_file_data(chunk)
                .await
                .map_err(|_| "File transfer failed")?;
        }
        Ok(())
    }

    async fn screen(&self, frame: CapturedFrame) -> Result<()> {
        let mut payload = frame.width.to_le_bytes().to_vec();
        payload.extend(frame.height.to_le_bytes());
        payload.extend(frame.data);
        let id = rand::random::<u32>();
        let count = payload.len().div_ceil(CHUNK) as u32;
        for (index, chunk) in payload.chunks(CHUNK).enumerate() {
            let mut packet = id.to_le_bytes().to_vec();
            packet.extend((index as u32).to_le_bytes());
            packet.extend(count.to_le_bytes());
            packet.extend(chunk);
            self.peer
                .send_screen(&packet)
                .await
                .map_err(|_| "Screen transfer failed")?;
        }
        Ok(())
    }
}

impl Media {
    fn start(
        &mut self,
        is_host: bool,
        frames: mpsc::Sender<CapturedFrame>,
        audio: mpsc::Sender<codec::AudioChunk>,
    ) {
        self.is_ready = true;
        if !is_host {
            self.player = AudioPlayer::new();
            return;
        }
        let (stop, stopped) = oneshot::channel();
        self.capture = Some(stop);
        capture::start_capture_loop(frames, stopped, FPS, 0);
        let (stop, stopped) = oneshot::channel();
        self.audio = Some(stop);
        codec::start_audio_capture(audio, stopped);
    }

    fn decide(&mut self, grant: bool) -> Result<()> {
        if !grant {
            self.input = None;
            self.permission.revoke();
        } else if self.permission.grant() {
            self.input = Some(InputInjector::new()?);
        } else {
            return Err("No control request");
        }
        Ok(())
    }

    fn handle(&mut self, event: PeerEvent, ui: &mpsc::Sender<Update>, is_host: bool) -> Result<()> {
        let update = match event {
            PeerEvent::ConnectionState { state }
                if matches!(state.as_str(), "Failed" | "Disconnected" | "Closed") =>
            {
                return Err("Peer disconnected")
            }
            PeerEvent::ControlMessage { data } if self.is_ready => {
                self.control(ControlMessage::parse(&data)?, is_host)?
            }
            PeerEvent::ScreenData { data } if !is_host => Some(Update::Frame(data)),
            PeerEvent::FileMessage { data } if is_host => {
                self.transfer.receive(&data)?.map(Update::File)
            }
            PeerEvent::AudioData { data } if !is_host => {
                if let Some(player) = &self.player {
                    player.play(&data);
                }
                None
            }
            _ => None,
        };
        if let Some(update) = update {
            ui.try_send(update).map_err(|_| "Display queue full")?;
        }
        Ok(())
    }

    fn control(&mut self, message: ControlMessage, is_host: bool) -> Result<Option<Update>> {
        use ControlMessage::*;
        match message {
            ControlRequest if is_host && self.permission.request() => {
                Ok(Some(Update::ControlRequested))
            }
            ControlRevoke if is_host => {
                self.decide(false)?;
                Ok(Some(Update::Granted(false)))
            }
            ControlGrant if !is_host => Ok(Some(Update::Granted(true))),
            ControlDeny if !is_host => Ok(Some(Update::Granted(false))),
            _ if is_host && self.permission.is_granted() => {
                if let Some(input) = &mut self.input {
                    input.handle(&message);
                }
                Ok(None)
            }
            _ => Ok(None),
        }
    }
}
