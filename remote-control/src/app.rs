use eframe::egui;
use tracing::warn;

use crate::i18n::{Lang, T};
use crate::session::{Session, Update};
use crate::ui::client_view::{self, ClientState};
use crate::ui::host_view::{self, HostState};
use crate::ui::remote_input::RemoteInput;
use std::{path::PathBuf, sync::mpsc};

enum DialogResult {
    Cancelled,
    Selected(Vec<u8>),
    Save(PathBuf),
    Saved,
    Failed(&'static str),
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
#[derive(Debug)]
pub enum AppCommand {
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
    remote_input: RemoteInput,

    // Screen rendering (viewer side)
    screen_texture: Option<egui::TextureHandle>,
    h264_decoder: Option<openh264::decoder::Decoder>,

    // Control state
    control_pending_request: bool, // host: viewer requested control, waiting for approval
}

impl App {
    pub fn new() -> Self {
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
            h264_decoder: None,
            dialog: None,
            notice: None,
            is_sending: false,
            changing_control: false,
            remote_input: RemoteInput::default(),
            control_pending_request: false,
        }
    }

    fn send(&mut self, command: AppCommand) {
        if let Some(session) = &self.session {
            if session.commands.try_send(command).is_err() {
                self.fail("Session queue unavailable");
            }
        }
    }

    fn stop(&mut self) {
        self.session = None;
        self.control_pending_request = false;
        self.incoming_file = None;
        self.screen_texture = None;
        self.h264_decoder = None;
        self.dialog = None;
        self.notice = None;
        self.is_sending = false;
        self.changing_control = false;
        self.remote_input = RemoteInput::default();
        self.code_input.clear();
    }

    fn poll_events(&mut self, ctx: &egui::Context) {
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
                Update::File(bytes) => {
                    self.incoming_file.get_or_insert(bytes);
                }
                Update::Error(message) => self.fail(message),
            }
        }
        if let Some(frame) = self.session.as_mut().and_then(|s| s.screen.try_recv().ok()) {
            self.handle_encoded_frame(ctx, &frame);
        }
        self.poll_dialog();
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

    fn handle_encoded_frame(&mut self, ctx: &egui::Context, payload: &[u8]) {
        if payload.len() < 8 {
            return;
        }
        let _width = u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]);
        let _height = u32::from_le_bytes([payload[4], payload[5], payload[6], payload[7]]);
        let h264_data = &payload[8..];

        // Lazy-init decoder
        if self.h264_decoder.is_none() {
            match openh264::decoder::Decoder::new() {
                Ok(d) => self.h264_decoder = Some(d),
                Err(e) => {
                    warn!("[app] failed to create H.264 decoder: {}", e);
                    return;
                }
            }
        }

        let decoder = self.h264_decoder.as_mut().unwrap();

        // Decode — feed entire bitstream (may contain SPS+PPS+IDR or just P-slice)
        match decoder.decode(h264_data) {
            Ok(Some(yuv_frame)) => {
                use openh264::formats::YUVSource;
                let (w, h) = yuv_frame.dimensions();
                const MAX_DIMENSION: usize = 8192;
                if w > MAX_DIMENSION || h > MAX_DIMENSION {
                    return;
                }
                let mut rgba = vec![0u8; w * h * 4];
                yuv_frame.write_rgba8(&mut rgba);

                let color_image = egui::ColorImage::from_rgba_unmultiplied([w, h], &rgba);
                self.screen_texture = Some(ctx.load_texture(
                    "remote_screen",
                    color_image,
                    egui::TextureOptions::LINEAR,
                ));
            }
            Ok(None) => {}
            Err(e) => {
                warn!("[app] H.264 decode error: {}", e);
            }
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
                    let is_control_active = matches!(
                        self.client_state,
                        ClientState::Connected { control_active: true, .. }
                    );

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
                            if is_control_active && self.dialog.is_none() {
                                ui.input(|i| {
                                    for event in &i.events {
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
                        client_view::ClientAction::ReleaseControl => {
                            self.remote_input=RemoteInput::default();
                            let msg = serde_json::json!({"type": "control_revoke"});
                            self.send(AppCommand::SendControl { message: msg.to_string() });
                            if let ClientState::Connected { host_id, audio_muted, .. } = &self.client_state {
                                self.client_state = ClientState::Connected {
                                    host_id: host_id.clone(),
                                    control_active: false,
                                    control_requested: false,
                                    audio_muted: *audio_muted,
                                };
                            }
                        }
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
                        client_view::ClientAction::SendFile => {
                            if !self.is_sending {self.dialog(select_file);}
                        }
                        client_view::ClientAction::None => {}
                    }
                }
            }
        });
    }
}
