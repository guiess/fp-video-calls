use crate::{
    app::AppCommand,
    clipboard::{Access, Admission, Command as ClipboardCommand, Output as ClipboardOutput, Wire, Worker, PasteRoute, guarded_send, SendProgress, Delivery},
    ordered_input::{InputOrder, InputStep},
    capture::{self, CapturedFrame},
    codec::{self, AudioPlayer},
    display::{decode_stream, LatestFrame},
    input::{InputControl, InputInjector},
    net::{
        peer::{PeerEvent, PeerManager},
        signaling::{Event, Pairing, Result, Signaling},
        turn,
    },
    protocol::{ControlMessage, Frames, Permission, Transfer, CHUNK, MAX_FILE},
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
const DISPLAY_FRAMES: usize = 2;

async fn wait_for_stop(mut pressed: impl FnMut() -> bool) {
    const CHORD_INTERVAL: Duration = Duration::from_millis(50);
    while !pressed() {
        tokio::time::sleep(CHORD_INTERVAL).await;
    }
}

fn stop_chord() -> bool {
    #[cfg(windows)]
    {
        use winapi::um::winuser::{GetAsyncKeyState, VK_CONTROL, VK_F10, VK_MENU};
        // Only check the emergency chord while hosting, even if the UI is minimized.
        [VK_F10, VK_CONTROL, VK_MENU]
            .into_iter()
            .all(|key| unsafe { GetAsyncKeyState(key) < 0 })
    }
    #[cfg(not(windows))]
    false
}

#[tokio::test]
async fn emergency_stop_does_not_depend_on_window_repaints() {
    let mut polls = 0;
    wait_for_stop(|| {
        polls += 1;
        polls == 2
    })
    .await;
    assert_eq!(polls, 2);
}

#[cfg(test)]
struct TestInput(Result<()>);

#[cfg(test)]
impl crate::input::InputControl for TestInput {
    fn release_all(&mut self) -> Result<()> {
        self.0
    }
    fn handle(&mut self, _: &ControlMessage) -> Result<()> {
        panic!("unexpected input during release")
    }
}

#[test]
fn failed_cleanup_blocks_both_revoke_ack_and_local_control_off_confirmation() {
    for viewer_requested in [true, false] {
        let (ui, mut events) = mpsc::channel(4);
        let mut media = Media {
            is_ready: true,
            input: Some(Box::new(TestInput(Err("Input release failed")))),
            ..Default::default()
        };
        assert!(media.permission.request() && media.permission.grant());
        if viewer_requested {
            let revoke = PeerEvent::ControlMessage {
                data: r#"{"type":"control_revoke"}"#.into(),
            };
            assert_eq!(media.handle(revoke, &ui, true), Err("Input release failed"));
        } else {
            assert_eq!(
                media.confirm_control(false, &ui),
                Err("Input release failed")
            );
        }
        assert!(events.try_recv().is_err());
        assert!(!media.permission.is_granted());
        assert!(media.input.is_none());
    }
}

#[test]
fn viewer_release_ack_is_sent_only_after_host_revocation() {
    let (ui, mut events) = mpsc::channel(4);
    let mut media = Media {
        is_ready: true,
        input: Some(Box::new(TestInput(Ok(())))),
        ..Default::default()
    };
    assert!(media.permission.request() && media.permission.grant());
    let revoke = || PeerEvent::ControlMessage {
        data: r#"{"type":"control_revoke"}"#.into(),
    };
    assert_eq!(media.handle(revoke(), &ui, true).unwrap(), Reply::Released);
    assert!(media.input.is_none());
    assert!(!media.permission.is_granted());
    assert!(matches!(events.try_recv(), Ok(Update::Granted(false))));
    assert_eq!(media.handle(revoke(), &ui, false).unwrap(), Reply::None);
    assert!(matches!(events.try_recv(), Ok(Update::Released)));
}

#[test]
fn pending_file_stays_bound_to_first_approval_and_revoke_is_confirmed() {
    let mut media = Media::default();
    let (tx, mut rx) = mpsc::channel(4);
    let send = |media: &mut Media, value| {
        for data in [1u64.to_le_bytes().to_vec(), vec![value]] {
            media
                .handle(PeerEvent::FileMessage { data }, &tx, true)
                .unwrap();
        }
    };
    send(&mut media, 1);
    send(&mut media, 2);
    assert!(matches!(rx.try_recv(),Ok(Update::File(data)) if data==[1]));
    assert!(rx.try_recv().is_err());
    media.file_pending = false;
    send(&mut media, 3);
    assert!(matches!(rx.try_recv(),Ok(Update::File(data)) if data==[3]));
    assert!(media.permission.request());
    assert!(media.permission.grant());
    media.confirm_control(false, &tx).unwrap();
    assert!(!media.permission.is_granted());
    assert!(matches!(rx.try_recv(), Ok(Update::Granted(false))));
}

#[tokio::test]
async fn file_deadline_is_per_progress_not_total_and_can_be_cancelled() {
    let data = vec![0; CHUNK * 4];
    let limit = Duration::from_millis(150);
    let start = Instant::now();
    send_chunks(&data, limit, |_| async {
        tokio::time::sleep(Duration::from_millis(45)).await;
        Ok(())
    })
    .await
    .unwrap();
    assert!(start.elapsed() > limit);
    let stalled = |_| std::future::pending::<Result<()>>();
    assert!(send_chunks(&data, Duration::from_millis(5), stalled)
        .await
        .is_err());
    assert!(
        timeout(Duration::from_millis(5), send_chunks(&data, limit, stalled))
            .await
            .is_err()
    );
}

#[derive(Debug, PartialEq)]
enum Reply {
    None,
    Released,
}

pub enum Update {
    Registered(String),
    Request(String),
    Pending(String),
    Joined(String),
    ControlRequested,
    Granted(bool),
    Released,
    File(Vec<u8>),
    Sent,
    Error(&'static str),
}

/// One attempt owns its channels, media and permissions. Dropping it cancels all work.
pub struct Session {
    pub commands: mpsc::Sender<AppCommand>,
    pub events: mpsc::Receiver<Update>,
    pub screen: LatestFrame,
    pub clipboard: Access,
    cancel: Option<oneshot::Sender<()>>,
    stopped: std::sync::mpsc::Receiver<()>,
}

struct Attempt {
    server: String,
    code: Option<String>,
    commands: mpsc::Receiver<AppCommand>,
    ui: mpsc::Sender<Update>,
    screen: LatestFrame,
    clipboard: Access,
}

impl Drop for Session {
    fn drop(&mut self) {
        self.clipboard.close();
        self.events.close();
        self.cancel.take();
        // Do not let process exit race the injection guard's release on the worker.
        let _ = self.stopped.recv_timeout(Duration::from_secs(1));
    }
}

impl Session {
    pub fn start(server: String, code: Option<String>) -> Self {
        let (commands, receiver) = mpsc::channel(CHANNEL_CAPACITY);
        let (ui, events) = mpsc::channel(CHANNEL_CAPACITY);
        let (stop, cancel) = oneshot::channel();
        let (finished, stopped) = std::sync::mpsc::sync_channel(1);
        let screen = LatestFrame::default();
        let clipboard = Access::default();
        let attempt = Attempt {
            server,
            code,
            commands: receiver,
            ui: ui.clone(),
            screen: screen.clone(),
            clipboard: clipboard.clone(),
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
                let error = attempt
                    .run(cancel, finished)
                    .await
                    .err()
                    .unwrap_or("Session ended");
                let _ = ui.send(Update::Error(error)).await;
            });
        });
        Self {
            commands,
            events,
            screen,
            clipboard,
            cancel: Some(stop),
            stopped,
        }
    }
}

impl Attempt {
    async fn run(
        mut self,
        mut cancel: oneshot::Receiver<()>,
        finished: std::sync::mpsc::SyncSender<()>,
    ) -> Result<()> {
        let mut socket = tokio::select! {
            _ = &mut cancel => return Ok(()),
            connected = timeout(CONNECT, Signaling::connect(&self.server)) =>
                connected.map_err(|_| "Connection timed out")??,
        };
        let is_host = self.code.is_none();
        let result = tokio::select! {
            biased;
            _ = cancel => Ok(()),
            _ = wait_for_stop(stop_chord), if is_host => Err("Sharing stopped locally"),
            result = self.pair_and_stream(&mut socket) => result,
        };
        self.clipboard.close();
        let _ = finished.send(());
        let _ = timeout(SEND_LIMIT, socket.close()).await;
        result
    }

    async fn pair_and_stream(&mut self, socket: &mut Signaling) -> Result<()> {
        let is_host = self.code.is_none();
        let user = timeout(PAIR_LIMIT, self.pair(socket))
            .await
            .map_err(|_| "Pairing expired")??;
        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        let servers = turn::servers(&self.server).await?;
        let peer = PeerManager::new_with_access((servers, tx, is_host), self.clipboard.clone())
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
                    screen: &self.screen,
                    peer: rx,
                    user,
                    clipboard: &self.clipboard,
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
    screen: &'a LatestFrame,
    peer: mpsc::Receiver<PeerEvent>,
    user: String,
    clipboard: &'a Access,
}

struct Link<'a> {
    peer: &'a PeerManager,
    code: &'a str,
    is_host: bool,
}

#[derive(Default)]
struct Media {
    permission: Permission,
    input: Option<Box<dyn InputControl>>,
    player: Option<AudioPlayer>,
    transfer: Transfer,
    file_pending: bool,
    frames: Frames,
    is_ready: bool,
    audio: Option<oneshot::Sender<()>>,
    control_token: u64,
    next_control_token: u64,
    viewer_control: bool,
}

struct ClipboardLink {
    access: Access,
    worker: Option<Worker>,
    is_open: bool,
    order: InputOrder,
    peer_session: Option<(String, u64, bool)>,
    is_closed: bool,
}

impl ClipboardLink {
    fn new(access: Access) -> Self {
        Self { access, worker: None, is_open: false, order: InputOrder::default(), peer_session: None, is_closed: false }
    }
    fn start(&mut self) {
        self.access.activate();
        if self.is_closed { return; }
        self.worker = Some(Worker::start(self.access.clone()));
    }
    fn queue(&self, command: ClipboardCommand) -> bool {
        let result = self.worker.as_ref().ok_or(crate::clipboard::ClipboardError::Unavailable)
            .and_then(|worker| worker.send(command));
        if let Err(error) = result { self.access.report(error.notice()); }
        result.is_ok()
    }
    fn control(&self, token: u64) {
        self.access.set_control(token);
        if self.is_open {
            self.queue(ClipboardCommand::Control {token, admission:self.access.snapshot()});
        }
    }
    async fn next(&mut self) -> Option<ClipboardOutput> {
        match &mut self.worker {
            Some(worker) => worker.events.recv().await,
            None => std::future::pending().await,
        }
    }
    fn accept(&mut self, message: &Wire) -> bool {
            match message {
                Wire::Hello {session, generation, enabled} => {
                    if let Some((previous, number, preference)) = &self.peer_session {
                        if session != previous || generation < number { return false; }
                        if generation == number { return enabled == preference; }
                    }
                    self.peer_session = Some((session.clone(), *generation, *enabled));
                    self.access.observe_peer(*generation);
                    true
                }
                Wire::Text {session, sender_generation, ..} =>
                    self.peer_session.as_ref().is_some_and(|(peer, generation, _)| peer == session && generation == sender_generation),
                Wire::Submitted {session, sender_generation, ..} | Wire::Control {session, sender_generation, ..} | Wire::Failure {session, sender_generation, ..} =>
                    self.peer_session.as_ref().is_some_and(|(peer, generation, _)| peer == session && generation == sender_generation),
        }
    }
}

impl Drop for ClipboardLink {
    fn drop(&mut self) { self.access.close(); }
}

impl Link<'_> {
    async fn stream(&self, socket: &mut Signaling, mut channels: Channels<'_>) -> Result<()> {
        if self.is_host {
            let offer = self.peer.create_offer().await.map_err(|_| "Offer failed")?;
            self.signal(socket, offer).await?;
        }
        let (frames, frame_rx) = mpsc::channel(DISPLAY_FRAMES);
        let (encoded, packets) = mpsc::channel(DISPLAY_FRAMES);
        if !self.is_host {
            let latest = channels.screen.clone();
            tokio::task::spawn_blocking(move || decode_stream(packets, latest));
        }
        let mut capture = Some(frames);
        let (files, incoming) = mpsc::channel(1);
        let transfers = self.transfers(incoming, channels.ui);
        let screenshots = self.screens(frame_rx);
        tokio::pin!(transfers, screenshots);
        let (audio, mut audio_rx) = mpsc::channel(8);
        let mut media = Media::default();
        let mut deadline = Instant::now() + HEARTBEAT_LIMIT;
        let setup_deadline = deadline;
        let mut readiness = crate::net::peer::Readiness::default();
        let mut clipboard = ClipboardLink::new(channels.clipboard.clone());
        let mut clipboard_tick = tokio::time::interval(Duration::from_secs(1));
        loop {
            let now = std::time::Instant::now();
            if clipboard.order.expire(now) {
                clipboard.access.report("Paste submission timed out; result unknown");
            }
            tokio::select! {
                _ = std::future::ready(()), if clipboard.order.has_ready() => {
                    if let Some(step) = clipboard.order.take_next(now) {
                        self.ordered_input(step, &mut clipboard).await?;
                    }
                }
                _ = tokio::time::sleep_until(setup_deadline), if !media.is_ready => return Err("Peer setup timed out"),
                _ = tokio::time::sleep_until(deadline) => return Err("Signaling lost"),
                _ = encoded.closed(), if !self.is_host => return Err("Screen decoder failed"),
                event = socket.next() => match event {
                    Event::Alive => deadline = Instant::now() + HEARTBEAT_LIMIT,
                    Event::Signal(signal) => timeout(SEND_LIMIT, self.receive(socket, signal)).await.map_err(|_| "Handshake stalled")??,
                    _ => return Err("Session ended"),
                },
                result=&mut transfers => return result,
                result=&mut screenshots, if self.is_host => return result,
                _ = clipboard_tick.tick(), if media.is_ready && clipboard.is_open => {
                    self.clipboard_send(clipboard.access.status(), &clipboard.access, clipboard.access.snapshot()).await;
                    if self.is_host {
                        clipboard.control(media.control_token);
                    }
                },
                Some(output) = clipboard.next() => {
                    self.clipboard_output(output, &mut clipboard, (&mut media, channels.ui)).await;
                },
                Some(command) = channels.commands.recv() => match command {
                    AppCommand::ClipboardEnabled => {
                        if clipboard.is_open && media.is_ready {
                            self.clipboard_send(clipboard.access.status(), &clipboard.access, clipboard.access.snapshot()).await;
                        }
                    }
                    AppCommand::SendControl {ref message} if !self.is_host && matches!(ControlMessage::parse(message), Ok(ControlMessage::ControlRevoke)) => {
                        clipboard.order.revoke();
                        timeout(SEND_LIMIT, self.command(&mut media, command)).await.map_err(|_| "Command stalled")??;
                    }
                    AppCommand::Paste(_) | AppCommand::Copy {..} | AppCommand::SendControl {..} if !self.is_host && media.viewer_control => {
                        let step = match command {
                            AppCommand::Paste(request) => InputStep::Paste(request),
                            AppCommand::Copy {cut} => InputStep::Copy(cut),
                            AppCommand::SendControl {message} => InputStep::Control(message),
                            _ => unreachable!(),
                        };
                        if let Some(step) = clipboard.order.accept(step, std::time::Instant::now())? {
                            self.ordered_input(step, &mut clipboard).await?;
                        }
                    }
                    AppCommand::Copy {..} | AppCommand::Paste(_) => {}
                    AppCommand::SendFile(data) if !self.is_host => files.try_send(data).map_err(|_|"Transfer unavailable")?,
                    AppCommand::FileHandled if self.is_host => media.file_pending=false,
                    AppCommand::GrantControl{granted} if self.is_host => {
                        media.confirm_control(granted,channels.ui)?;
                        timeout(SEND_LIMIT,self.permission(granted)).await.map_err(|_|"Control stalled")??;
                        clipboard.control(media.control_token);
                    }
                    _ => timeout(SEND_LIMIT, self.command(&mut media, command)).await.map_err(|_| "Command stalled")??,
                },
                Some(event) = channels.peer.recv() => match event {
                    PeerEvent::ChannelClosed => return Err("Peer channel closed"),
                    PeerEvent::ClipboardClosed => {
                        clipboard.access.clipboard_unavailable();
                        clipboard.is_open = false;
                        clipboard.is_closed = true;
                        clipboard.access.report("Clipboard unavailable; core remote control remains connected");
                    }
                    PeerEvent::ClipboardNotice(message) => clipboard.access.report(message),
                    PeerEvent::ChannelOpen(label) if label == "clipboard" => { clipboard.is_open = true; }
                    PeerEvent::ClipboardMessage {data} if media.is_ready => {
                        self.clipboard_receive(&data, &mut clipboard, (&media, channels.ui));
                    }
                    PeerEvent::ChannelOpen(label) if readiness.open(&label) => {
                        media.start(self.is_host, capture.take().ok_or("Capture already running")?, audio.clone());
                        channels.ui.try_send(Update::Joined(channels.user.clone())).map_err(|_| "Display unavailable")?;
                        clipboard.start();
                    }
                    PeerEvent::LocalSignal { signal } => timeout(SEND_LIMIT, self.signal(socket, signal)).await.map_err(|_| "Signaling stalled")??,
                    PeerEvent::ScreenData {data} if !self.is_host => {
                        timeout(SEND_LIMIT, media.frames.deliver(&data,&encoded)).await.map_err(|_| "Screen decoder stalled")??;
                    }
                    _ => {
                        if media.handle(event, channels.ui, self.is_host)? == Reply::Released {
                            clipboard.control(0);
                            timeout(SEND_LIMIT, self.acknowledge_release()).await.map_err(|_|"Control release stalled")??;
                        }
                        if !media.viewer_control && !self.is_host {clipboard.order.revoke();}
                    }
                },
                Some(chunk) = audio_rx.recv() => timeout(SEND_LIMIT, self.peer.send_audio(&chunk.data)).await
                    .map_err(|_| "Audio stalled")?.map_err(|_| "Audio failed")?,
            }
        }
    }

    async fn ordered_input(&self, step: InputStep, clipboard: &mut ClipboardLink) -> Result<()> {
        match step {
            InputStep::Control(message) => timeout(SEND_LIMIT, self.peer.send_control(&message)).await
                .map_err(|_|"Command stalled")?.map_err(|_|"Control delivery failed")?,
            InputStep::Copy(cut) => self.shortcut(if cut {"X"} else {"C"}).await?,
            InputStep::Paste(request) => {
                let id = request.admission.id;
                match clipboard.access.paste_route(&request.admission) {
                    PasteRoute::Shared => if clipboard.queue(ClipboardCommand::Paste(request)) {return Ok(());},
                    PasteRoute::RemoteOnly => self.shortcut("V").await?,
                    PasteRoute::Cancelled => clipboard.access.report("Clipboard paste cancelled"),
                }
                clipboard.order.complete(id);
            }
        }
        Ok(())
    }

    fn clipboard_receive(&self, data: &str, clipboard: &mut ClipboardLink, context: (&Media, &mpsc::Sender<Update>)) {
        let (media, _) = context;
        let message = match Wire::parse(data) {
            Ok(message) => message,
            Err(error) => { clipboard.access.report(error.notice()); return; }
        };
        if !clipboard.accept(&message) { return; }
        if let Wire::Text { token, .. } = &message {
            if *token != 0 && (!self.is_host || *token != media.control_token || !media.permission.is_granted()) {
                clipboard.access.report("Clipboard paste cancelled: input control is not current");
                return;
            }
        }
        clipboard.queue(ClipboardCommand::Receive {message, admission:clipboard.access.snapshot()});
    }

    async fn clipboard_output(&self, output: ClipboardOutput, clipboard: &mut ClipboardLink, context: (&mut Media, &mpsc::Sender<Update>)) {
        let (media, _) = context;
        match output {
            ClipboardOutput::Send(message) if clipboard.is_open && clipboard.access.allows(&message) => {
                self.clipboard_send(message, &clipboard.access, clipboard.access.snapshot()).await;
            }
            ClipboardOutput::SendScoped {message, admission} => {
                let id = admission.id;
                if self.clipboard_send(message, &clipboard.access, admission).await == Delivery::NotSubmitted {
                    clipboard.order.complete(id);
                }
            }
            ClipboardOutput::Submission {id, submitted} if !self.is_host => {
                if clipboard.order.complete(id) && !submitted {
                    clipboard.access.report("Remote paste was not submitted");
                }
            }
            ClipboardOutput::Ready { token, epoch, completed } => {
                let mut submitted = false;
                if self.is_host && media.permission.is_granted() {
                    if let Some(input) = &mut media.input {
                        if clipboard.access.with_paste((epoch, token, media.control_token), || {
                            tap_shortcut(input.as_mut(), "V")?;
                            submitted = true;
                            Ok(())
                        }).is_err() {
                            clipboard.access.report("Remote clipboard paste input failed");
                        }
                    }
                }
                let _ = completed.try_send(submitted);
            }
            ClipboardOutput::Control(token) if !self.is_host => clipboard.access.set_control(token),
            ClipboardOutput::Notice(error) => clipboard.access.report(error.notice()),
            _ => {}
        }
    }

    async fn clipboard_send(&self, message: Wire, access: &Access, ticket: Admission) -> Delivery {
        let data = match message.encode() {
            Ok(data) => data,
            Err(error) => { access.report(error.notice()); return Delivery::NotSubmitted; }
        };
        let progress = SendProgress::default();
        let send = self.peer.send_clipboard_scoped(&data, (&ticket, &message, &progress), true);
        let result = guarded_send(access, &ticket, &message, &progress, send).await;
        match result {
            Delivery::NotSubmitted => access.report("Clipboard delivery unavailable; action not sent"),
            Delivery::Uncertain => access.report("Clipboard delivery unconfirmed"),
            Delivery::Submitted => {}
        }
        result
    }

    async fn shortcut(&self, key: &str) -> Result<()> {
        for message in shortcut_messages(key) {
            let data = serde_json::to_string(&message).map_err(|_| "Invalid shortcut")?;
            timeout(SEND_LIMIT, self.peer.send_control(&data)).await
                .map_err(|_| "Shortcut stalled")?.map_err(|_| "Shortcut delivery failed")?;
        }
        Ok(())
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

    async fn acknowledge_release(&self) -> Result<()> {
        // This echo follows injector disposal on the same reliable, ordered control channel.
        self.peer
            .send_control(r#"{"type":"control_revoke"}"#)
            .await
            .map_err(|_| "Control release confirmation failed")
    }

    async fn permission(&self, granted: bool) -> Result<()> {
        let kind = if granted {
            "control_grant"
        } else {
            "control_deny"
        };
        self.peer
            .send_control(&json!({"type":kind}).to_string())
            .await
            .map_err(|_| "Permission delivery failed")
    }

    async fn command(&self, media: &mut Media, command: AppCommand) -> Result<()> {
        match command {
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
            _ => return Err("Invalid session action"),
        }
        Ok(())
    }

    async fn transfers(
        &self,
        mut files: mpsc::Receiver<Vec<u8>>,
        ui: &mpsc::Sender<Update>,
    ) -> Result<()> {
        while let Some(data) = files.recv().await {
            send_chunks(&data, SEND_LIMIT, |packet| async move {
                self.peer
                    .send_file_data(&packet)
                    .await
                    .map_err(|_| "File transfer failed")
            })
            .await?;
            ui.send(Update::Sent).await.map_err(|_| "Session closed")?;
        }
        Ok(())
    }

    async fn screens(&self, mut frames: mpsc::Receiver<CapturedFrame>) -> Result<()> {
        while let Some(frame) = frames.recv().await {
            timeout(SEND_LIMIT, self.screen(frame))
                .await
                .map_err(|_| "Screen stalled")??;
        }
        Err("Screen capture failed")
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

/// Validate before sending any file header. Local errors never abort an established session.
pub fn read_selection(file: impl Read) -> Result<Vec<u8>> {
    let mut data = Vec::new();
    file.take(MAX_FILE as u64 + 1)
        .read_to_end(&mut data)
        .map_err(|_| "Cannot read file")?;
    if !(1..=MAX_FILE).contains(&data.len()) {
        return Err("Select a nonempty file up to 4 MiB");
    }
    Ok(data)
}

async fn send_chunks<F: std::future::Future<Output = Result<()>>>(
    data: &[u8],
    limit: Duration,
    mut send: impl FnMut(Vec<u8>) -> F,
) -> Result<()> {
    let header = (data.len() as u64).to_le_bytes();
    for chunk in std::iter::once(header.as_slice()).chain(data.chunks(CHUNK)) {
        timeout(limit, send(chunk.to_vec()))
            .await
            .map_err(|_| "File transfer stalled")??;
        tokio::task::yield_now().await;
    }
    Ok(())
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
        capture::start_capture_loop(frames);
        let (stop, stopped) = oneshot::channel();
        self.audio = Some(stop);
        codec::start_audio_capture(audio, stopped);
    }

    fn confirm_control(&mut self, grant: bool, ui: &mpsc::Sender<Update>) -> Result<()> {
        self.decide(grant)?;
        ui.try_send(Update::Granted(grant))
            .map_err(|_| "Control state unavailable")
    }

    fn decide(&mut self, grant: bool) -> Result<()> {
        if !grant {
            self.control_token = 0;
            self.permission.revoke();
            if let Some(mut input) = self.input.take() {
                input.release_all()?;
            }
        } else if self.permission.grant() {
            self.input = Some(Box::new(InputInjector::new()?));
            self.next_control_token += 1;
            self.control_token = self.next_control_token;
        } else {
            return Err("No control request");
        }
        Ok(())
    }

    fn handle(
        &mut self,
        event: PeerEvent,
        ui: &mpsc::Sender<Update>,
        is_host: bool,
    ) -> Result<Reply> {
        let update = match event {
            PeerEvent::ConnectionState { state }
                if matches!(state.as_str(), "Failed" | "Disconnected" | "Closed") =>
            {
                return Err("Peer disconnected")
            }
            PeerEvent::ControlMessage { data } if self.is_ready => {
                let message = ControlMessage::parse(&data)?;
                if is_host && matches!(message, ControlMessage::ControlRevoke) {
                    self.confirm_control(false, ui)?;
                    return Ok(Reply::Released);
                }
                self.control(message, is_host)?
            }
            PeerEvent::FileMessage { data } if is_host => self
                .transfer
                .receive(&data)?
                .filter(|_| !self.file_pending)
                .map(|bytes| {
                    self.file_pending = true;
                    Update::File(bytes)
                }),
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
        Ok(Reply::None)
    }

    fn control(&mut self, message: ControlMessage, is_host: bool) -> Result<Option<Update>> {
        use ControlMessage::*;
        match message {
            ControlRequest if is_host && self.permission.request() => {
                Ok(Some(Update::ControlRequested))
            }
            ControlRevoke if !is_host => { self.viewer_control = false; Ok(Some(Update::Released)) }
            ControlGrant if !is_host => { self.viewer_control = true; Ok(Some(Update::Granted(true))) }
            ControlDeny if !is_host => { self.viewer_control = false; Ok(Some(Update::Granted(false))) }
            _ if is_host && self.permission.is_granted() => {
                if let Some(input) = &mut self.input {
                    input.handle(&message)?;
                }

                Ok(None)
            }
            _ => Ok(None),
        }
    }
}

fn shortcut_messages(key: &str) -> [ControlMessage; 2] {
    [
        ControlMessage::KeyDown { key: key.into(), modifiers: crate::protocol::Modifiers {ctrl: true, ..Default::default()} },
        ControlMessage::KeyUp {key: key.into()},
    ]
}

fn tap_shortcut(input: &mut dyn InputControl, key: &str) -> Result<()> {
    let [down, up] = shortcut_messages(key);
    let pressed = input.handle(&down);
    let released = input.handle(&up);
    pressed.and(released)
}
