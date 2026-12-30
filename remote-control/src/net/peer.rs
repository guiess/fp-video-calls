use std::sync::Arc;
use tokio::sync::mpsc;
use tracing::{info, warn};
use webrtc::api::media_engine::MediaEngine;
use webrtc::api::APIBuilder;
use webrtc::data_channel::data_channel_message::DataChannelMessage;
use webrtc::data_channel::RTCDataChannel;
use webrtc::ice_transport::ice_server::RTCIceServer;
use webrtc::peer_connection::configuration::RTCConfiguration;
use webrtc::peer_connection::peer_connection_state::RTCPeerConnectionState;
use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;
use webrtc::peer_connection::RTCPeerConnection;
use crate::clipboard::{Access, Admission, Wire, ReceiveBudget, SendProgress};

/// Events emitted by the peer connection layer.
#[derive(Debug, Clone)]
pub enum PeerEvent {
    LocalSignal { signal: serde_json::Value },
    ControlMessage { data: String },
    ClipboardMessage { data: String },
    ClipboardNotice(&'static str),
    ClipboardClosed,
    FileMessage { data: Vec<u8> },
    ScreenData { data: Vec<u8> },
    AudioData { data: Vec<u8> },
    ConnectionState { state: String },
    ChannelOpen(String),
    ChannelClosed,
}

/// Capture must wait for every channel, not just the first SCTP open callback.
#[derive(Default)]
pub struct Readiness(std::collections::HashSet<String>);

impl Readiness {
    pub fn open(&mut self, label: &str) -> bool {
        const LABELS: [&str; 4] = ["control", "screen", "file", "audio"];
        LABELS.contains(&label) && self.0.insert(label.into()) && self.0.len() == LABELS.len()
    }
}

/// Manages a WebRTC peer connection with DataChannels.
pub struct PeerManager {
    pc: Arc<RTCPeerConnection>,
    event_tx: mpsc::Sender<PeerEvent>,
    control_dc: Arc<std::sync::Mutex<Option<Arc<RTCDataChannel>>>>,
    screen_dc: Arc<std::sync::Mutex<Option<Arc<RTCDataChannel>>>>,
    file_dc: Arc<std::sync::Mutex<Option<Arc<RTCDataChannel>>>>,
    audio_dc: Arc<std::sync::Mutex<Option<Arc<RTCDataChannel>>>>,
    clipboard_dc: Arc<std::sync::Mutex<Option<Arc<RTCDataChannel>>>>,
    is_host: bool,
    clipboard_access: Access,
    clipboard_budget: Arc<std::sync::Mutex<ReceiveBudget>>,
}

impl PeerManager {
    #[cfg(test)]
    pub async fn new(servers: Vec<RTCIceServer>, events: mpsc::Sender<PeerEvent>, is_host: bool) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        let access = Access::default();
        access.activate();
        Self::new_with_access((servers, events, is_host), access).await
    }
    /// Create a new peer connection.
    pub async fn new_with_access(
        (ice_servers, event_tx, is_host): (Vec<RTCIceServer>, mpsc::Sender<PeerEvent>, bool),
        clipboard_access: Access,
    ) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        let clipboard_budget = Arc::new(std::sync::Mutex::new(ReceiveBudget::new(std::time::Instant::now())));
        let mut media_engine = MediaEngine::default();
        media_engine.register_default_codecs()?;

        let api = APIBuilder::new().with_media_engine(media_engine).build();

        let config = RTCConfiguration {
            ice_servers,
            ..Default::default()
        };

        let pc = Arc::new(api.new_peer_connection(config).await?);

        // Monitor connection state
        let tx_state = event_tx.clone();
        let connection_access = clipboard_access.clone();
        pc.on_peer_connection_state_change(Box::new(move |state: RTCPeerConnectionState| {
            let tx = tx_state.clone();
            if matches!(state, RTCPeerConnectionState::Disconnected | RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed) {connection_access.close();}
            Box::pin(async move {
                let state_str = format!("{:?}", state);
                info!("[webrtc] connection state: {}", state_str);
                let _ = tx
                    .send(PeerEvent::ConnectionState { state: state_str })
                    .await;
            })
        }));

        // ICE candidate gathering
        let tx_ice = event_tx.clone();
        pc.on_ice_candidate(Box::new(move |candidate| {
            let tx = tx_ice.clone();
            Box::pin(async move {
                if let Some(c) = candidate {
                    if let Ok(json) = c.to_json() {
                        let signal = serde_json::json!({
                            "type": "ice_candidate",
                            "candidate": json.candidate,
                            "sdpMid": json.sdp_mid,
                            "sdpMLineIndex": json.sdp_mline_index,
                        });
                        let _ = tx.send(PeerEvent::LocalSignal { signal }).await;
                    }
                }
            })
        }));

        // Shared DataChannel storage — viewer stores incoming channels here
        let control_dc: Arc<std::sync::Mutex<Option<Arc<RTCDataChannel>>>> =
            Arc::new(std::sync::Mutex::new(None));
        let screen_dc: Arc<std::sync::Mutex<Option<Arc<RTCDataChannel>>>> =
            Arc::new(std::sync::Mutex::new(None));
        let file_dc: Arc<std::sync::Mutex<Option<Arc<RTCDataChannel>>>> =
            Arc::new(std::sync::Mutex::new(None));
        let audio_dc: Arc<std::sync::Mutex<Option<Arc<RTCDataChannel>>>> =
            Arc::new(std::sync::Mutex::new(None));
        let clipboard_dc = Arc::new(std::sync::Mutex::new(None));

        // Handle incoming DataChannels (viewer side receives channels created by host)
        let tx_dc = event_tx.clone();
        let ctrl_dc_cb = control_dc.clone();
        let scrn_dc_cb = screen_dc.clone();
        let file_dc_cb = file_dc.clone();
        let aud_dc_cb = audio_dc.clone();
        let clipboard_cb = clipboard_dc.clone();
        let channel_access = clipboard_access.clone();
        let channel_budget = clipboard_budget.clone();
        pc.on_data_channel(Box::new(move |dc: Arc<RTCDataChannel>| {
            let tx = tx_dc.clone();
            let label = dc.label().to_string();
            let ctrl = ctrl_dc_cb.clone();
            let scrn = scrn_dc_cb.clone();
            let file = file_dc_cb.clone();
            let aud = aud_dc_cb.clone();
            let clipboard = clipboard_cb.clone();
            let access = channel_access.clone();
            let budget = channel_budget.clone();
            let dc_ref = dc.clone();
            Box::pin(async move {
                if !is_host && label == "clipboard-files-v1" {
                    crate::explorer::bind(&dc, access).await;
                    return;
                }
                if is_host || !matches!(label.as_str(), "control" | "file" | "screen" | "audio" | "clipboard") {
                    let _ = dc.close().await;
                    return;
                }
                Self::bind_data_channel(&dc, &label, (tx, access, budget)).await;
                // Store the channel so the viewer can also send on it
                match label.as_str() {
                    "control" => {
                        *ctrl.lock().unwrap() = Some(dc_ref);
                    }
                    "screen" => {
                        *scrn.lock().unwrap() = Some(dc_ref);
                    }
                    "file" => {
                        *file.lock().unwrap() = Some(dc_ref);
                    }
                    "audio" => {
                        *aud.lock().unwrap() = Some(dc_ref);
                    }
                    "clipboard" => { *clipboard.lock().unwrap() = Some(dc_ref); }
                    _ => {}
                }
            })
        }));

        let mut mgr = Self {
            pc,
            event_tx,
            control_dc,
            screen_dc,
            file_dc,
            audio_dc,
            clipboard_dc,
            is_host,
            clipboard_access,
            clipboard_budget,
        };

        // Host creates DataChannels; viewer receives them via on_data_channel
        if is_host {
            mgr.create_data_channels().await?;
        }

        Ok(mgr)
    }

    /// Create the DataChannels (host side).
    async fn create_data_channels(
        &mut self,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let control = self.pc.create_data_channel("control", None).await?;
        let screen = self.pc.create_data_channel("screen", None).await?;
        let file = self.pc.create_data_channel("file", None).await?;
        let audio = self.pc.create_data_channel("audio", None).await?;
        let clipboard = self.pc.create_data_channel("clipboard", None).await?;
        let explorer = self.pc.create_data_channel("clipboard-files-v1", None).await?;
        crate::explorer::bind(&explorer, self.clipboard_access.clone()).await;
        info!("[webrtc] created media, control and clipboard channels");

        for (channel, label) in [(&control,"control"),(&screen,"screen"),(&file,"file"),(&audio,"audio"),(&clipboard,"clipboard")] {
            Self::bind_data_channel(channel, label, (self.event_tx.clone(), self.clipboard_access.clone(), self.clipboard_budget.clone())).await;
        }

        *self.control_dc.lock().unwrap() = Some(control);
        *self.screen_dc.lock().unwrap() = Some(screen);
        *self.file_dc.lock().unwrap() = Some(file);
        *self.audio_dc.lock().unwrap() = Some(audio);
        *self.clipboard_dc.lock().unwrap() = Some(clipboard);
        Ok(())
    }

    /// Bind event handlers to a DataChannel.
    async fn bind_data_channel(dc: &Arc<RTCDataChannel>, label: &str, (tx, access, budget): (mpsc::Sender<PeerEvent>, Access, Arc<std::sync::Mutex<ReceiveBudget>>)) {
        let label_open = label.to_string();
        let tx_open = tx.clone();
        dc.on_open(Box::new(move || {
            let label = label_open.clone();
            let tx = tx_open.clone();
            Box::pin(async move {
                info!("[webrtc] data channel '{}' opened", label);
                let _ = tx.send(PeerEvent::ChannelOpen(label)).await;
            })
        }));
        let closed = tx.clone();
        let is_clipboard = label == "clipboard";
        let close_access = access.clone();
        dc.on_close(Box::new(move || {
            let tx = closed.clone();
            if is_clipboard {close_access.clipboard_unavailable();} else {close_access.close();}
            Box::pin(async move {
                let event = if is_clipboard { PeerEvent::ClipboardClosed } else { PeerEvent::ChannelClosed };
                let _ = tx.send(event).await;
            })
        }));

        let label_msg = label.to_string();
        let tx_msg = tx.clone();
        dc.on_message(Box::new(move |msg: DataChannelMessage| {
            let label = label_msg.clone();
            let tx = tx_msg.clone();
            let access = access.clone();
            let budget = budget.clone();
            Box::pin(async move {
                match label.as_str() {
                    "clipboard" => {
                        if !access.is_active() {return;}
                        if !budget.lock().unwrap().admit(std::time::Instant::now(), msg.data.len()) {
                            access.report("Clipboard receive rate/byte limit exceeded; update ignored");
                            return;
                        }
                        if msg.data.len() <= 1024 {
                            if let Ok(text) = std::str::from_utf8(&msg.data) {
                                if let Ok(Wire::Hello {session,generation,enabled}) = Wire::parse(text) {
                                    if !access.observe_hello(&session,generation,enabled) {return;}
                                }
                            }
                        }
                        let event = Self::clipboard_event(&msg.data);
                        if tx.try_send(event).is_err() {access.report("Clipboard receive queue busy; update ignored");}
                    }
                    "control" if msg.data.len() <= 1024 => {
                        if let Ok(text) = String::from_utf8(msg.data.to_vec()) {
                            let _ = tx.send(PeerEvent::ControlMessage { data: text }).await;
                        }
                    }
                    "screen" if msg.data.len() <= crate::protocol::CHUNK + 12 => {
                        let _ = tx
                            .send(PeerEvent::ScreenData {
                                data: msg.data.to_vec(),
                            })
                            .await;
                    }
                    "file" if msg.data.len() <= crate::protocol::CHUNK => {
                        let _ = tx
                            .send(PeerEvent::FileMessage {
                                data: msg.data.to_vec(),
                            })
                            .await;
                    }
                    "audio" if msg.data.len() <= crate::protocol::CHUNK => {
                        let _ = tx
                            .send(PeerEvent::AudioData {
                                data: msg.data.to_vec(),
                            })
                            .await;
                    }
                    _ => {}
                }
            })
        }));
    }

    /// Create an SDP offer (host side).
    pub async fn create_offer(
        &self,
    ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
        let offer = self.pc.create_offer(None).await?;
        self.pc.set_local_description(offer.clone()).await?;
        let signal = serde_json::json!({
            "type": "offer",
            "sdp": offer.sdp,
        });
        Ok(signal)
    }

    /// Create an SDP answer (viewer side).
    pub async fn create_answer(
        &self,
    ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
        let answer = self.pc.create_answer(None).await?;
        self.pc.set_local_description(answer.clone()).await?;
        let signal = serde_json::json!({
            "type": "answer",
            "sdp": answer.sdp,
        });
        Ok(signal)
    }

    /// Handle an incoming signaling message (offer/answer/ICE).
    pub async fn handle_signal(
        &self,
        signal: serde_json::Value,
    ) -> Result<Option<serde_json::Value>, Box<dyn std::error::Error + Send + Sync>> {
        if !super::signaling::valid_signal(&signal, self.is_host) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "Invalid peer signal",
            )
            .into());
        }
        let sig_type = signal.get("type").and_then(|t| t.as_str()).unwrap_or("");

        match sig_type {
            "offer" if !self.is_host => {
                let sdp = signal.get("sdp").and_then(|s| s.as_str()).unwrap_or("");
                let offer = RTCSessionDescription::offer(sdp.to_string())?;
                self.pc.set_remote_description(offer).await?;
                let answer = self.create_answer().await?;
                Ok(Some(answer))
            }
            "answer" if self.is_host => {
                let sdp = signal.get("sdp").and_then(|s| s.as_str()).unwrap_or("");
                let answer = RTCSessionDescription::answer(sdp.to_string())?;
                self.pc.set_remote_description(answer).await?;
                Ok(None)
            }
            "ice_candidate" => {
                let candidate = signal
                    .get("candidate")
                    .and_then(|c| c.as_str())
                    .unwrap_or("");
                let sdp_mid = signal
                    .get("sdpMid")
                    .and_then(|m| m.as_str())
                    .map(|s| s.to_string());
                let sdp_mline_index = signal
                    .get("sdpMLineIndex")
                    .and_then(|i| i.as_u64())
                    .map(|i| i as u16);

                let ice = webrtc::ice_transport::ice_candidate::RTCIceCandidateInit {
                    candidate: candidate.to_string(),
                    sdp_mid,
                    sdp_mline_index,
                    username_fragment: None,
                };
                self.pc.add_ice_candidate(ice).await?;
                Ok(None)
            }
            _ => Err(
                std::io::Error::new(std::io::ErrorKind::InvalidData, "Unexpected signal").into(),
            ),
        }
    }

    /// Send a text message on the control DataChannel.
    pub async fn send_control(
        &self,
        msg: &str,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let dc = self.control_dc.lock().unwrap().clone();
        if let Some(dc) = dc {
            dc.send_text(msg.to_string()).await?;
        }
        Ok(())
    }

    /// Send binary data on the screen DataChannel.
    #[cfg(test)]
    pub async fn send_clipboard(&self, message: &str) -> Result<(), std::io::Error> {
        let wire = Wire::parse(message).map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput,"Invalid clipboard test packet"))?;
        self.send_clipboard_scoped(message, (&self.clipboard_access.snapshot(), &wire, &SendProgress::default()), false).await
    }

    pub async fn send_clipboard_scoped(&self, message: &str, (ticket, wire, progress): (&Admission, &Wire, &SendProgress), is_guarded: bool) -> Result<(), std::io::Error> {
        use std::io::{Error, ErrorKind};
        if is_guarded && (!self.clipboard_access.is_current(ticket) || !self.clipboard_access.allows(wire)) {
            return Err(Error::new(ErrorKind::Interrupted, "Clipboard action revoked before submission"));
        }
        if message.len() > crate::clipboard::MAX_WIRE {
            return Err(Error::new(ErrorKind::InvalidInput, "Clipboard packet too large"));
        }
        let channel = self.clipboard_dc.lock().unwrap().clone()
            .ok_or_else(|| Error::new(ErrorKind::NotConnected, "Clipboard channel unavailable"))?;
        if channel.buffered_amount().await > crate::clipboard::MAX_WIRE {
            return Err(Error::new(ErrorKind::WouldBlock, "Clipboard channel busy"));
        }
        if is_guarded && (!self.clipboard_access.is_current(ticket) || !self.clipboard_access.allows(wire)) {
            return Err(Error::new(ErrorKind::Interrupted,"Clipboard action revoked before submission"));
        }
        progress.started();
        channel.send_text(message.to_owned()).await
            .map_err(|_| Error::new(ErrorKind::BrokenPipe, "Clipboard delivery failed"))?;
        Ok(())
    }

    /// Send binary data on the screen DataChannel.
    pub async fn send_screen(
        &self,
        data: &[u8],
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let dc = self.screen_dc.lock().unwrap().clone();
        if let Some(dc) = dc {
            dc.send(&bytes::Bytes::copy_from_slice(data)).await?;
        }

        Ok(())
    }

    /// Send binary data on the file DataChannel.
    pub async fn send_file_data(
        &self,
        data: &[u8],
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let dc = self.file_dc.lock().unwrap().clone();
        if let Some(dc) = dc {
            dc.send(&bytes::Bytes::copy_from_slice(data)).await?;
        }
        Ok(())
    }

    /// Send audio data on the audio DataChannel.
    pub async fn send_audio(
        &self,
        data: &[u8],
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let dc = self.audio_dc.lock().unwrap().clone();
        if let Some(dc) = dc {
            dc.send(&bytes::Bytes::copy_from_slice(data)).await?;
        }
        Ok(())
    }

    /// Close the peer connection.
    pub async fn close(&self) {
        if self.pc.close().await.is_err() {
            warn!("[webrtc] close failed");
        }
    }

    fn clipboard_event(data: &[u8]) -> PeerEvent {
        if data.len() > crate::clipboard::MAX_WIRE {
            return PeerEvent::ClipboardNotice("Clipboard packet exceeds 128 KiB; not applied");
        }
        match std::str::from_utf8(data) {
            Ok(data) => PeerEvent::ClipboardMessage { data: data.into() },
            Err(_) => PeerEvent::ClipboardNotice("Invalid clipboard encoding; not applied"),
        }
    }
}
