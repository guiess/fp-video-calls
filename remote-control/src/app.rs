use eframe::egui;

use crate::i18n::{Lang, T};
use crate::session::{Session, Update};
use crate::ui::client_view::{self, ClientState};
use crate::ui::host_view::{self, HostState};
use crate::ui::remote_input::RemoteInput;
use crate::ui::paste_intent::PasteBridge;
use crate::clipboard::{Admission, PasteRequest, PasteRoute};
use std::{path::PathBuf, sync::mpsc};

enum DialogResult {
    Cancelled,
    Selected(Vec<u8>),
    Save(PathBuf),
    Saved,
    Failed(&'static str),
}

#[test]
fn picker_waits_for_remote_release_even_if_denial_arrives_first() {
    let mut app = App::new();
    app.mode = Mode::Client;
    app.join("viewer".into());
    app.set_control(true);
    let rect = egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(10., 10.));
    let arrow = |pressed| egui::Event::Key {
        key: egui::Key::ArrowUp,
        physical_key: None,
        repeat: false,
        pressed,
        modifiers: egui::Modifiers::CTRL,
    };
    assert!(app.remote_input.message(&arrow(true), rect).is_some());
    app.choose_file();
    assert!(app.dialog.is_none());
    assert!(!app.can_forward());
    app.set_control(false);
    assert!(app.dialog.is_none());
    assert_eq!(app.release, Release::ForPicker);
    assert!(app.confirm_release());
    assert!(!app.confirm_release());
    assert!(app.remote_input.message(&arrow(false), rect).is_none());
    app.set_control(true);
    app.choose_file();
    app.stop();
    assert!(!app.confirm_release());
}

#[test]
fn session_failure_cancels_pending_picker_without_release_confirmation() {
    let mut app = App::new();
    app.mode = Mode::Client;
    app.join("host".into());
    app.set_control(true);
    app.choose_file();
    assert_eq!(app.release, Release::ForPicker);
    app.fail("Peer channel closed");
    assert!(matches!(app.client_state, ClientState::Error(_)));
    assert!(!app.confirm_release());
    assert!(app.dialog.is_none());
}

#[test]
fn picker_failure_is_nonfatal_and_pending_control_blocks_save() {
    let mut app = App::new();
    app.mode = Mode::Client;
    app.join("peer".into());
    let (tx, rx) = mpsc::channel();
    app.dialog = Some(rx);
    tx.send(DialogResult::Failed("Select a nonempty file up to 4 MiB"))
        .unwrap();
    app.poll_dialog();
    assert!(matches!(app.client_state, ClientState::Connected { .. }));
    assert!(app.notice.is_some() && !app.is_sending);
    app.mode = Mode::Host;
    app.join("peer".into());
    app.changing_control = true;
    assert!(!app.can_save());
    app.set_control(true);
    assert!(!app.can_save());
    app.changing_control = true;
    assert!(!app.can_save());
    app.set_control(false);
    assert!(app.can_save());
}

fn select_file() -> DialogResult {
    let Some(path) = rfd::FileDialog::new().pick_file() else {
        return DialogResult::Cancelled;
    };
    let result = std::fs::File::open(path)
        .map_err(|_| "Cannot open file")
        .and_then(crate::session::read_selection);
    match result {
        Ok(bytes) => DialogResult::Selected(bytes),
        Err(message) => DialogResult::Failed(message),
    }
}

fn save_file(path: PathBuf, bytes: Vec<u8>) -> DialogResult {
    use std::io::Write;
    match std::fs::File::create_new(path).and_then(|mut file| file.write_all(&bytes)) {
        Ok(()) => DialogResult::Saved,
        Err(_) => DialogResult::Failed("Cannot save file; choose a new filename"),
    }
}

#[derive(Debug, PartialEq)]
enum Release {
    Idle,
    Manual,
    ForPicker,
}

/// Top-level app mode.
#[derive(Debug, Clone, PartialEq)]
enum Mode {
    /// Choosing between Share and Connect.
    Home,
    /// Sharing screen (host).
    Host,
    /// Viewing remote screen (client/viewer).
    Client,
}

/// Commands from the UI thread to the async signaling task.
pub enum AppCommand {
    ClipboardEnabled,
    Paste(PasteRequest),
    Copy { cut: bool },
    Decide {
        request: String,
        allow: bool,
    },
    /// Send a control message via DataChannel
    SendControl {
        message: String,
    },
    /// Grant or deny control to a requesting viewer
    GrantControl {
        granted: bool,
    },
    /// Send a file to the remote peer
    SendFile(Vec<u8>),
    FileHandled,
    /// Mute/unmute audio playback
    SetAudioMuted {
        muted: bool,
    },
}

pub struct App {
    mode: Mode,
    lang: Lang,
    host_state: HostState,
    client_state: ClientState,
    code_input: String,
    server_url: String,
    session: Option<Session>,
    incoming_file: Option<Vec<u8>>,
    dialog: Option<mpsc::Receiver<DialogResult>>,
    notice: Option<&'static str>,
    is_sending: bool,
    changing_control: bool,
    release: Release,
    remote_input: RemoteInput,
    paste_bridge: PasteBridge,
    notice_revision: u64,

    // Screen rendering (viewer side)
    screen_texture: Option<egui::TextureHandle>,

    // Control state
    control_pending_request: bool, // host: viewer requested control, waiting for approval
}

impl App {
    #[cfg(test)]
    pub fn new() -> Self {
        Self::with_bridge(PasteBridge::default())
    }
    pub fn with_bridge(paste_bridge: PasteBridge) -> Self {
        Self {
            mode: Mode::Home,
            lang: Lang::default(),
            host_state: HostState::Idle,
            client_state: ClientState::Idle,
            code_input: String::new(),
            server_url: "https://app-voice-video-server.azurewebsites.net".to_string(),
            session: None,
            incoming_file: None,
            screen_texture: None,
            release: Release::Idle,
            dialog: None,
            notice: None,
            is_sending: false,
            changing_control: false,
            remote_input: RemoteInput::default(),
            paste_bridge,
            notice_revision: 0,
            control_pending_request: false,
        }
    }

    fn clipboard_toolbar(&mut self, ui: &mut egui::Ui) {
        let is_connected = matches!(self.host_state, HostState::Connected { .. })
            || matches!(self.client_state, ClientState::Connected { .. });
        let Some(session) = &self.session else { return; };
        if !is_connected { return; }
        let access = session.clipboard.clone();
        ui.horizontal(|ui| {
            ui.label(access.label());
            let label = T::clipboard_toggle(self.lang, access.preference());
            if ui.button(label).clicked() {
                access.set_enabled(!access.preference());
                self.send(AppCommand::ClipboardEnabled);
            }
        });
    }

    fn send(&mut self, command: AppCommand) {
        if let Some(session) = &self.session {
            if session.commands.try_send(command).is_err() {
                self.fail("Session queue unavailable");
            }
        }
    }
    fn paste_intent(&mut self, admission: Admission, text: Option<&str>) {
        let Some(session) = &self.session else {return;};
        let text = if session.clipboard.paste_route(&admission) == PasteRoute::Shared {
            if text.is_some_and(|text| text.len() > crate::clipboard::MAX_TEXT) {
                session.clipboard.report(crate::clipboard::ClipboardError::TooLarge.notice());
                return;
            }
            text.map(str::to_owned)
        } else {None};
        let token = admission.input_token;
        self.send(AppCommand::Paste(PasteRequest {admission, text, token}));
    }

    fn stop(&mut self) {
        self.paste_bridge.set_target(None, false);
        self.notice_revision = 0;
        self.session = None;
        self.control_pending_request = false;
        self.incoming_file = None;
        self.screen_texture = None;
        self.release = Release::Idle;
        self.dialog = None;
        self.notice = None;
        self.is_sending = false;
        self.changing_control = false;
        self.remote_input = RemoteInput::default();
        self.code_input.clear();
    }

    fn poll_events(&mut self, ctx: &egui::Context) {
        let mut open_picker = false;
        while let Some(session) = &mut self.session {
            let event = match session.events.try_recv() {
                Ok(event) => event,
                Err(tokio::sync::mpsc::error::TryRecvError::Empty) => break,
                Err(_) => Update::Error("Session closed"),
            };
            match event {
                Update::Registered(code) => self.host_state = HostState::WaitingForViewers { code },
                Update::Request(id) => self.host_state = HostState::Request(id),
                Update::Pending(id) => self.client_state = ClientState::Pending(id),
                Update::Joined(id) => self.join(id),
                Update::Sent => self.is_sending = false,
                Update::ControlRequested => self.control_pending_request = true,
                Update::Granted(granted) => self.set_control(granted),
                Update::Released => open_picker |= self.confirm_release(),
                Update::File(bytes) => {
                    self.incoming_file.get_or_insert(bytes);
                }
                Update::Error(message) => self.fail(message),
            }
        }
        if open_picker && self.session.is_some() && !self.can_forward() {
            self.dialog(select_file);
        }
        if let Some(frame) = self.session.as_ref().and_then(|s| s.screen.take()) {
            let image = egui::ColorImage::from_rgba_unmultiplied(frame.size, &frame.rgba);
            self.screen_texture =
                Some(ctx.load_texture("remote_screen", image, egui::TextureOptions::LINEAR));
        }
        self.poll_dialog();
        if let Some(session) = &self.session {
            if let Some((revision, message)) = session.clipboard.notice_since(self.notice_revision) {
                self.notice_revision = revision;
                self.notice = Some(message);
            }
        }
    }

    fn fail(&mut self, message: &str) {
        self.stop();
        match self.mode {
            Mode::Host => self.host_state = HostState::Error(message.into()),
            Mode::Client => self.client_state = ClientState::Error(message.into()),
            Mode::Home => {}
        }
    }

    fn join(&mut self, id: String) {
        match self.mode {
            Mode::Host => {
                self.host_state = HostState::Connected {
                    viewer_id: id,
                    control_granted: false,
                }
            }
            Mode::Client => {
                self.client_state = ClientState::Connected {
                    host_id: id,
                    control_active: false,
                    control_requested: false,
                    audio_muted: false,
                }
            }
            Mode::Home => {}
        }
    }

    fn set_control(&mut self, granted: bool) {
        self.changing_control = false;
        self.remote_input = RemoteInput::default();
        self.control_pending_request = false;
        if let HostState::Connected {
            control_granted, ..
        } = &mut self.host_state
        {
            *control_granted = granted;
        }
        if let ClientState::Connected {
            control_active,
            control_requested,
            ..
        } = &mut self.client_state
        {
            *control_active = granted;
            *control_requested = false;
        }
    }

    fn can_forward(&self) -> bool {
        self.release == Release::Idle
            && self.dialog.is_none()
            && matches!(
                self.client_state,
                ClientState::Connected {
                    control_active: true,
                    ..
                }
            )
    }

    fn release_control(&mut self, reason: Release) {
        if !self.can_forward() {
            return;
        }
        self.release = reason;
        self.send(AppCommand::SendControl {
            message: r#"{"type":"control_revoke"}"#.into(),
        });
    }

    fn confirm_release(&mut self) -> bool {
        let reason = std::mem::replace(&mut self.release, Release::Idle);
        if reason == Release::Idle {
            return false;
        }
        self.set_control(false);
        reason == Release::ForPicker
    }

    fn choose_file(&mut self) {
        if self.is_sending || self.dialog.is_some() || self.release != Release::Idle {
            return;
        }
        match self.client_state {
            ClientState::Connected {
                control_active: true,
                ..
            } => self.release_control(Release::ForPicker),
            ClientState::Connected {
                control_requested: false,
                ..
            } => self.dialog(select_file),
            _ => {}
        }
    }

    fn dialog(&mut self, task: impl FnOnce() -> DialogResult + Send + 'static) {
        if self.dialog.is_some() {
            return;
        }
        self.notice = None;
        let (tx, rx) = mpsc::channel();
        self.dialog = Some(rx);
        std::thread::spawn(move || {
            let _ = tx.send(task());
        });
    }

    fn poll_dialog(&mut self) {
        let Some(rx) = &self.dialog else { return };
        let result = match rx.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(_) => DialogResult::Failed("File dialog unavailable"),
        };
        self.dialog = None;
        match result {
            DialogResult::Selected(bytes) => {
                self.is_sending = true;
                self.send(AppCommand::SendFile(bytes));
            }
            DialogResult::Save(path) if self.can_save() => {
                if let Some(bytes) = self.incoming_file.take() {
                    self.dialog(move || save_file(path, bytes));
                }
            }
            DialogResult::Saved => self.send(AppCommand::FileHandled),
            DialogResult::Failed(message) => {
                self.notice = Some(message);
                if self.mode == Mode::Host && self.incoming_file.is_none() {
                    self.send(AppCommand::FileHandled);
                }
            }
            _ => {}
        }
    }

    fn can_save(&self) -> bool {
        self.dialog.is_none()
            && !self.changing_control
            && matches!(
                self.host_state,
                HostState::Connected {
                    control_granted: false,
                    ..
                }
            )
    }

    fn file_prompt(&mut self, ui: &mut egui::Ui) {
        if !self.can_save() {
            return;
        }
        let Some(bytes) = &self.incoming_file else {
            return;
        };
        ui.label(format!(
            "{} ({} bytes)",
            T::incoming_file(self.lang),
            bytes.len()
        ));
        if ui.button(T::allow(self.lang)).clicked() {
            self.dialog(|| {
                rfd::FileDialog::new()
                    .set_file_name("transfer.bin")
                    .save_file()
                    .map(DialogResult::Save)
                    .unwrap_or(DialogResult::Cancelled)
            });
        } else if ui.button(T::deny(self.lang)).clicked() {
            self.incoming_file = None;
            self.send(AppCommand::FileHandled);
        }
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // Poll signaling events
        self.poll_events(ctx);
        if self.mode == Mode::Host
            && self.session.is_some()
            && ctx.input(|i| i.key_pressed(egui::Key::Escape))
        {
            self.stop();
            self.host_state = HostState::Idle;
            self.mode = Mode::Home;
        }

        // Request repaint to keep polling
        ctx.request_repaint();

        egui::CentralPanel::default().show(ctx, |ui| {
            if let Some(message)=self.notice {ui.label(message);}
            self.clipboard_toolbar(ui);
            match self.mode {
                Mode::Home => {
                    let l = self.lang;
                    ui.vertical_centered(|ui| {
                        ui.add_space(40.0);
                        ui.label(
                            egui::RichText::new(T::app_title(l))
                                .size(32.0)
                                .strong(),
                        );
                        ui.add_space(8.0);
                        ui.label(T::app_subtitle(l));
                        ui.add_space(32.0);

                        // Language selector
                        ui.horizontal(|ui| {
                            ui.label(T::language(l));
                            for &lang in Lang::ALL {
                                if ui.selectable_label(self.lang == lang, lang.label()).clicked() {
                                    self.lang = lang;
                                }
                            }
                        });
                        ui.add_space(16.0);

                        // Server URL input
                        ui.horizontal(|ui| {
                            ui.label(T::server(l));
                            ui.add(egui::TextEdit::singleline(&mut self.server_url).char_limit(512));
                        });
                        ui.add_space(24.0);

                        ui.columns(2, |cols| {
                            cols[0].vertical_centered(|ui| {
                                if ui
                                    .button(egui::RichText::new(T::share_my_screen(l)).size(18.0))
                                    .clicked()
                                {
                                    self.mode = Mode::Host;
                                    self.host_state = HostState::Connecting;
                                    self.session = Some(Session::start(self.server_url.clone(), None));
                                }
                                ui.add_space(8.0);
                                ui.label(T::share_description(l));
                            });
                            cols[1].vertical_centered(|ui| {
                                if ui
                                    .button(egui::RichText::new(T::connect_to_remote(l)).size(18.0))
                                    .clicked()
                                {
                                    self.mode = Mode::Client;
                                    self.client_state = ClientState::Idle;
                                }
                                ui.add_space(8.0);
                                ui.label(T::connect_description(l));
                            });
                        });
                    });
                }

                Mode::Host => {
                    let l = self.lang;
                    self.file_prompt(ui);
                    if matches!(self.host_state, HostState::Idle | HostState::Error(_)) {
                        if ui.button(T::back(l)).clicked() {
                            self.mode = Mode::Home;
                            self.host_state = HostState::Idle;
                        }
                    }

                    // Control approval prompt
                    if self.control_pending_request && self.dialog.is_none() && !self.changing_control {
                        ui.add_space(8.0);
                        ui.horizontal(|ui| {
                            ui.label(egui::RichText::new(T::viewer_requests_control(l)).color(egui::Color32::from_rgb(234, 179, 8)).strong());
                            if ui.button(T::allow(l)).clicked() {
                                self.control_pending_request = false;
                                self.changing_control=true;
                                self.send(AppCommand::GrantControl { granted: true });
                            }
                            if ui.button(T::deny(l)).clicked() {
                                self.control_pending_request = false;
                                self.changing_control=true;
                                self.send(AppCommand::GrantControl { granted: false });
                            }
                        });
                    }

                    let action = host_view::render(ui, &self.host_state, l);
                    match action {
                        host_view::HostAction::Start => {
                            self.host_state = HostState::Connecting;
                            self.session = Some(Session::start(self.server_url.clone(), None));
                        }
                        host_view::HostAction::Decide { request, allow } => {
                            self.send(AppCommand::Decide { request, allow });
                            self.host_state = HostState::Connecting;
                        }
                        host_view::HostAction::Stop => {
                            self.stop();
                            self.host_state = HostState::Idle;
                            self.mode = Mode::Home;
                        }
                        host_view::HostAction::ToggleControl => {
                            if !self.changing_control {
                                self.changing_control=true;
                                self.send(AppCommand::GrantControl { granted: false });
                            }
                        }
                        host_view::HostAction::None => {}
                    }
                }

                Mode::Client => {
                    let l = self.lang;
                    if matches!(self.client_state, ClientState::Idle | ClientState::Error(_)) {
                        if ui.button(T::back(l)).clicked() {
                            self.mode = Mode::Home;
                            self.client_state = ClientState::Idle;
                            self.code_input.clear();
                        }
                    }

                    let action = client_view::render(ui, &self.client_state, &mut self.code_input, l);

                    // Display remote screen + capture input when control is active
                    let is_control_active = self.can_forward();

                    if matches!(self.client_state, ClientState::Connected { .. }) {
                        if let Some(tex) = &self.screen_texture {
                            ui.add_space(8.0);
                            let available = ui.available_size();
                            let tex_size = tex.size_vec2();
                            let scale = (available.x / tex_size.x).min(available.y / tex_size.y);
                            let display_size = egui::vec2(tex_size.x * scale, tex_size.y * scale);

                            let (rect, _) = ui.allocate_exact_size(display_size, egui::Sense::click_and_drag());
                            ui.painter().image(tex.id(), rect, egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)), egui::Color32::WHITE);

                            // Capture input on the screen area when control is active
                            if is_control_active {
                                ui.input(|i| {
                                    for event in &i.events {
                                        if PasteBridge::is_marker(event) {
                                            if let Some(admission) = self.paste_bridge.event(event) {self.paste_intent(admission, None);}
                                            continue;
                                        }
                                        match event {
                                            egui::Event::Copy => { self.send(AppCommand::Copy { cut: false }); continue; }
                                            egui::Event::Cut => { self.send(AppCommand::Copy { cut: true }); continue; }
                                            egui::Event::Paste(text) => {
                                                if let Some(admission) = self.session.as_ref().and_then(|session| session.clipboard.admit_paste()) {
                                                    self.paste_intent(admission, Some(text));
                                                }
                                                continue;
                                            }
                                            _ => {}
                                        }
                                        if let Some(msg)=self.remote_input.message(event,rect) {
                                            if let Ok(message)=serde_json::to_string(&msg) {
                                                self.send(AppCommand::SendControl {message});
                                            }
                                        }
                                    }
                                });

                                // Scroll
                                let scroll = ui.input(|i| i.smooth_scroll_delta);
                                if scroll.y.abs() > 0.1 || scroll.x.abs() > 0.1 {
                                    if let Some(pos) = ui.input(|i| i.pointer.hover_pos()) {
                                        if rect.contains(pos) {
                                            let nx = ((pos.x - rect.min.x) / rect.width()).clamp(0.0, 1.0) as f64;
                                            let ny = ((pos.y - rect.min.y) / rect.height()).clamp(0.0, 1.0) as f64;
                                            let msg = serde_json::json!({"type": "scroll", "x": nx, "y": ny, "dx": scroll.x as f64, "dy": scroll.y as f64});
                                            self.send(AppCommand::SendControl { message: msg.to_string() });
                                        }
                                    }
                                }

                            }
                        }
                    }

                    match action {
                        client_view::ClientAction::Connect => {
                            self.client_state = ClientState::Connecting;
                            self.session = Some(Session::start(self.server_url.clone(), Some(std::mem::take(&mut self.code_input))));
                        }
                        client_view::ClientAction::Disconnect => {
                            self.stop();
                            self.client_state = ClientState::Idle;
                            self.code_input.clear();
                            self.screen_texture = None;
                        }
                        client_view::ClientAction::RequestControl => {
                            if self.release!=Release::Idle || self.dialog.is_some() {return;}
                            let msg = serde_json::json!({"type": "control_request"});
                            self.send(AppCommand::SendControl { message: msg.to_string() });
                            if let ClientState::Connected { host_id, audio_muted, .. } = &self.client_state {
                                self.client_state = ClientState::Connected {
                                    host_id: host_id.clone(),
                                    control_active: false,
                                    control_requested: true,
                                    audio_muted: *audio_muted,
                                };
                            }
                        }
                        client_view::ClientAction::ReleaseControl => self.release_control(Release::Manual),
                        client_view::ClientAction::ToggleAudio => {
                            if let ClientState::Connected { host_id, control_active, control_requested, audio_muted } = &self.client_state {
                                let new_muted = !audio_muted;
                                self.client_state = ClientState::Connected {
                                    host_id: host_id.clone(),
                                    control_active: *control_active,
                                    control_requested: *control_requested,
                                    audio_muted: new_muted,
                                };
                                self.send(AppCommand::SetAudioMuted { muted: new_muted });
                            }
                        }
                        client_view::ClientAction::SendFile => self.choose_file(),
                        client_view::ClientAction::None => {}
                    }
                }
            }
        });
        let is_enabled = self.mode == Mode::Client && self.can_forward() && self.screen_texture.is_some() && ctx.input(|input| input.focused);
        self.paste_bridge.set_target(self.session.as_ref().map(|session| session.clipboard.clone()), is_enabled);
    }
}
