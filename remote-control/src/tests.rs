use crate::net::signaling::{valid_code, valid_server, Pairing};
use crate::net::turn::parse_turn;
use crate::protocol::{valid_chunk, ControlMessage};
use serde_json::json;

#[test]
fn pointer_requires_real_movement_and_shortcuts_do_not_duplicate_text() {
    use crate::ui::remote_input::RemoteInput;
    use egui::{pos2, Event, Key, Modifiers, Rect};
    let rect = Rect::from_min_max(pos2(0., 0.), pos2(100., 100.));
    let mut input = RemoteInput::default();
    let moved = Event::PointerMoved(pos2(25., 75.));
    assert!(matches!(
        input.message(&moved, rect),
        Some(ControlMessage::MouseMove { x: 0.25, y: 0.75 })
    ));
    assert!(input.message(&moved, rect).is_none());
    let key = |pressed, modifiers| Event::Key {
        key: Key::A,
        physical_key: None,
        pressed,
        repeat: false,
        modifiers,
    };
    assert!(input.message(&key(true, Modifiers::NONE), rect).is_none());
    assert!(
        matches!(input.message(&Event::Text("a".into()),rect),Some(ControlMessage::Text{text}) if text=="a")
    );
    assert!(input.message(&key(false, Modifiers::NONE), rect).is_none());
    let ctrl = Modifiers {
        ctrl: true,
        command: true,
        ..Default::default()
    };
    let Some(ControlMessage::KeyDown { modifiers, .. }) = input.message(&key(true, ctrl), rect)
    else {
        panic!("missing shortcut")
    };
    assert!(modifiers.ctrl && !modifiers.meta);
    assert!(input.message(&Event::Text("a".into()), rect).is_none());
    assert!(matches!(
        input.message(&key(false, Modifiers::NONE), rect),
        Some(ControlMessage::KeyUp { .. })
    ));
    let punctuation = Event::Key {
        key: Key::Comma,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: Modifiers::NONE,
    };
    assert!(input.message(&punctuation, rect).is_none());
    for text in ["", "\0", "\n", &"a".repeat(129)] {
        assert!(ControlMessage::parse(&json!({"type":"text","text":text}).to_string()).is_err());
    }
}

#[tokio::test]
async fn screen_reassembly_preserves_order_across_backpressure() {
    use crate::protocol::Frames;
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    let mut frames = Frames::default();
    let reader = tokio::spawn(async move {
        for frame in 0u8..100 {
            let bytes: Vec<u8> = rx.recv().await.unwrap();
            assert_eq!(bytes, vec![frame; 320]);
        }
    });
    for frame in 0u32..100 {
        for index in 0u32..80 {
            let packet = [
                frame.to_le_bytes(),
                index.to_le_bytes(),
                80u32.to_le_bytes(),
                [frame as u8; 4],
            ]
            .concat();
            frames.deliver(&packet, &tx).await.unwrap();
        }
    }
    reader.await.unwrap();
    assert!(frames.deliver(&[0; 12], &tx).await.is_err());
    assert!(frames
        .deliver(&[0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 1], &tx)
        .await
        .is_err());
}

#[tokio::test]
async fn paused_ui_receives_the_last_decoded_frame_without_a_future_keyframe() {
    use crate::display::{decode_stream, LatestFrame};
    use openh264::{
        encoder::{Encoder, EncoderConfig, FrameType},
        formats::YUVBuffer,
        OpenH264API,
    };
    let latest = LatestFrame::default();
    let output = latest.clone();
    let (tx, rx) = tokio::sync::mpsc::channel(2);
    let worker = tokio::task::spawn_blocking(move || decode_stream(rx, output));
    let config = EncoderConfig::new()
        .scene_change_detect(false)
        .skip_frames(false);
    let mut encoder = Encoder::with_api_config(OpenH264API::from_source(), config).unwrap();
    let mut reference = openh264::decoder::Decoder::new().unwrap();
    let mut expected = vec![0; 64 * 64 * 4];
    for level in [20, 40, 60, 80, 100, 120, 140, 160, 180, 200] {
        let mut yuv = vec![128; 64 * 64 * 3 / 2];
        yuv[..64 * 64].fill(level);
        let bitstream = encoder.encode(&YUVBuffer::from_vec(yuv, 64, 64)).unwrap();
        if level == 200 {
            assert_eq!(bitstream.frame_type(), FrameType::P);
        }
        let encoded = bitstream.to_vec();
        if let Some(frame) = reference.decode(&encoded).unwrap() {
            frame.write_rgba8(&mut expected);
        }
        let mut packet = 64u32.to_le_bytes().repeat(2);
        packet.extend(encoded);
        tx.send(packet).await.unwrap();
    }
    drop(tx);
    assert_eq!(worker.await.unwrap().unwrap(), 10);
    let frame = latest.take().unwrap();
    assert_eq!(frame.size, [64, 64]);
    assert!(expected[0] > 140);
    assert!(frame.rgba == expected);
    assert!(latest.take().is_none());
}

#[test]
fn invalid_screen_header_terminates_decode_without_publishing() {
    use crate::display::{decode_stream, LatestFrame};
    for packet in [vec![], vec![0; 8], vec![255; 8]] {
        let latest = LatestFrame::default();
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        tx.try_send(packet).unwrap();
        drop(tx);
        assert!(decode_stream(rx, latest.clone()).is_err());
        assert!(latest.take().is_none());
    }
}

#[test]
fn local_file_selection_is_bounded_before_sending() {
    use crate::protocol::MAX_FILE;
    use crate::session::read_selection;
    for len in [0, 1, MAX_FILE, MAX_FILE + 1] {
        let result = read_selection(std::io::Cursor::new(vec![1u8; len]));
        assert_eq!(result.is_ok(), (1..=MAX_FILE).contains(&len));
    }
}

#[test]
fn host_consent_is_local_single_use_and_request_bound() {
    let mut host = Pairing::default();
    assert!(!host.join("first"));
    assert!(!host.approve("first"));
    assert!(host.request("first"));
    assert!(!host.request("second"));
    assert!(!host.approve("second"));
    assert!(!host.join("first"));
    assert!(host.approve("first"));
    assert!(!host.join("second"));
    assert!(host.join("first"));
    assert!(!host.join("first"));
    assert!(!Pairing::default().join("first"));
}

#[test]
fn validate_code_and_server_before_connecting() {
    assert!(valid_code("012-345-678"));
    for code in [
        "",
        "012-345-678\n",
        "０12-345-678",
        "123456789",
        "abc-123-456",
    ] {
        assert!(!valid_code(code));
    }
    assert!(valid_server("https://example.org"));
    assert!(valid_server("http://127.0.0.1:3000"));
    for url in [
        "http://example.org",
        "https://a@b.com",
        "https://a.com/?t",
        "https://a\n.com",
        "",
    ] {
        assert!(!valid_server(url));
    }
}

#[test]
fn turn_accepts_current_endpoint_response() {
    let urls = [
        "turns:turn.example.org:5349?transport=tcp",
        "turn:turn.example.org:3478?transport=udp",
    ];
    let payload = json!({"urls":urls,"username":"123:rc-user","credential":"example","ttl":3600});
    let ice = parse_turn(&payload).unwrap();
    assert_eq!(ice.urls, [urls[1]]);
    assert_eq!(ice.username, "123:rc-user");
    assert_eq!(ice.credential, "example");
}

#[test]
fn turn_rejects_incomplete_oversized_or_mixed_credentials() {
    for urls in [
        json!(null),
        json!([]),
        json!(["https://a"]),
        json!(["turn:a", 4]),
        json!(["turn:a\n"]),
        json!(vec!["turn:a"; 9]),
    ] {
        assert!(parse_turn(&json!({"urls":urls,"username":"u","credential":"p"})).is_err());
    }

    for credential in [json!(""), json!(null), json!("x".repeat(513)), json!("a\n")] {
        assert!(
            parse_turn(&json!({"urls":["turn:a"],"username":"u","credential":credential})).is_err()
        );
    }
    assert!(parse_turn(&json!({"iceServers":[]})).is_err());
}

#[test]
fn unsupported_only_turn_is_explicit() {
    for url in [
        "turns:relay:5349?transport=tcp",
        "turn:relay?transport=tcp",
        "turns:relay",
    ] {
        let payload = json!({"urls":[url],"username":"user","credential":"credential"});
        assert_eq!(
            parse_turn(&payload).unwrap_err(),
            "TURN requires a plain UDP relay"
        );
    }
}

#[test]
fn inbound_control_and_media_are_bounded() {
    assert!(ControlMessage::parse(r#"{"type":"mouse_move","x":0,"y":1}"#).is_ok());
    for message in [
        r#"{"type":"mouse_move","x":2,"y":1}"#,
        r#"{"type":"control_grant","extra":1}"#,
        r#"{"type":"key_up","key":"\n"}"#,
        r#"{"type":"file_offer","name":"bad"}"#,
        "null",
        "",
    ] {
        assert!(ControlMessage::parse(message).is_err());
    }

    assert!(valid_chunk(0, 1, 15000));
    assert!(!valid_chunk(1, 1, 1));
    assert!(!valid_chunk(0, u32::MAX as usize, 1));
    assert!(!valid_chunk(0, 1, 15001));
}

#[test]
fn ordered_transfer_rejects_excess_and_never_uses_remote_paths() {
    use crate::protocol::{Transfer, MAX_FILE};
    let mut file = Transfer::default();
    assert!(file.receive(b"../evil").is_err());
    assert!(file.receive(&(MAX_FILE as u64 + 1).to_le_bytes()).is_err());
    assert!(file.receive(&3u64.to_le_bytes()).unwrap().is_none());
    assert!(file.receive(b"ab").unwrap().is_none());
    assert_eq!(file.receive(b"c").unwrap(), Some(b"abc".to_vec()));
    assert!(file.receive(&1u64.to_le_bytes()).unwrap().is_none());
    assert!(file.receive(b"ab").is_err());
}

#[test]
fn control_is_independent_of_viewing_and_revocable() {
    use crate::protocol::Permission;
    let mut permission = Permission::default();
    assert!(!permission.grant());
    assert!(permission.request());
    assert!(!permission.is_granted());
    assert!(permission.grant());
    assert!(!permission.request());
    permission.revoke();
    assert!(!permission.is_granted());
    assert!(!permission.grant());
}

#[test]
fn signals_reject_unknown_fields_bad_indices_and_wrong_roles() {
    use crate::net::signaling::valid_signal;
    let offer = json!({"type":"offer", "sdp":"v=0\r\ns=-\r\n"});
    assert!(valid_signal(&offer, false));
    assert!(!valid_signal(&offer, true));
    let ice = json!({"type":"ice_candidate","candidate":"candidate:1 1 udp","sdpMid":null,"sdpMLineIndex":0});
    assert!(valid_signal(&ice, true));
    for (key, value) in [
        ("sdpMLineIndex", json!(65536)),
        ("candidate", json!("x\n")),
        ("other", json!(true)),
    ] {
        let mut data = ice.clone();
        data[key] = value;
        assert!(!valid_signal(&data, false));
    }
}

/// Local integration only. No desktop capture, OS input, credentials or external ICE.
#[tokio::test]
#[ignore = "requires Node 24 and server development dependencies"]
async fn socket_io_interop() {
    use std::{
        io::{BufRead, BufReader},
        process::{Command, Stdio},
        time::Duration,
    };
    struct Server(std::process::Child);
    impl Drop for Server {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let mut server = Server(
        Command::new("node")
            .current_dir("../server")
            .args([
                "--input-type=module",
                "-e",
                r#"
            import { Server } from 'socket.io';
            import { createServer } from 'node:http';
            import { createRemoteControl } from './remote-control.js';
            const http = createServer((req,res) => {
                if (!req.url.startsWith('/api/turn?userId=rc-')) return res.writeHead(404).end();
                res.setHeader('Content-Type','application/json');
                res.end(JSON.stringify({urls:['turn:127.0.0.1:3478?transport=udp',
                    'turns:127.0.0.1:5349?transport=tcp'],username:'synthetic',credential:'fixture'}));
            });
            new Server(http).on('connection', createRemoteControl());
            http.listen(0, '127.0.0.1', () => console.log(http.address().port));
            setTimeout(() => process.exit(1), 45000);
        "#,
            ])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut port = String::new();
    BufReader::new(server.0.stdout.take().unwrap())
        .read_line(&mut port)
        .unwrap();
    let url = format!("http://127.0.0.1:{}", port.trim().parse::<u16>().unwrap());
    tokio::time::timeout(Duration::from_secs(40), negotiate(&url))
        .await
        .unwrap();
}

async fn negotiate(url: &str) {
    use crate::net::signaling::{Event, Signaling};
    let servers = crate::net::turn::servers(url).await.unwrap();
    assert_eq!(servers[1].urls, ["turn:127.0.0.1:3478?transport=udp"]);
    let mut host = Signaling::connect(url).await.unwrap();
    assert!(matches!(host.next().await, Event::Open));
    host.begin(None).await.unwrap();
    let Event::Registered(code) = host.next().await else {
        panic!("registration")
    };
    let mut viewer = Signaling::connect(url).await.unwrap();
    assert!(matches!(viewer.next().await, Event::Open));
    viewer.begin(Some(&code)).await.unwrap();
    let Event::Request(request) = host.next().await else {
        panic!("request")
    };
    assert!(matches!(viewer.next().await, Event::Pending(id) if id == request));
    host.send("rc_decide", json!({"requestId":request,"allow":true}))
        .await
        .unwrap();
    assert!(matches!(viewer.next().await, Event::Joined{id,..} if id == request));
    assert!(matches!(host.next().await, Event::Joined{id,..} if id == request));
    let mut host = Endpoint::new(host, true).await;
    let mut viewer = Endpoint::new(viewer, false).await;
    let offer = host.peer.create_offer().await.unwrap();
    let answer = host.relay(&mut viewer, (&code, offer)).await.unwrap();
    assert_eq!(answer["type"], "answer");
    assert!(viewer.relay(&mut host, (&code, answer)).await.is_none());
    while !host.ready() || !viewer.ready() {
        tokio::select! {
            Some(event)=host.events.recv()=>host.progress(event,(&code,&mut viewer)).await,
            Some(event)=viewer.events.recv()=>viewer.progress(event,(&code,&mut host)).await,
        }
    }
    exchange(&mut host, &mut viewer).await;
    viewer.peer.close().await;
    viewer.socket.close().await;
    assert!(matches!(host.next().await, Event::Closed));
    host.peer.close().await;
    host.socket.close().await;
}

use crate::net::{
    peer::{PeerEvent, PeerManager, Readiness},
    signaling::{Event, Signaling},
};

struct Endpoint {
    peer: PeerManager,
    socket: Signaling,
    events: tokio::sync::mpsc::Receiver<PeerEvent>,
    channels: Readiness,
    is_open: bool,
    has_ice: bool,
}

impl Endpoint {
    async fn new(socket: Signaling, host: bool) -> Self {
        let (tx, events) = tokio::sync::mpsc::channel(64);
        let peer = PeerManager::new(vec![], tx, host).await.unwrap();
        Self {
            peer,
            socket,
            events,
            channels: Readiness::default(),
            is_open: false,
            has_ice: false,
        }
    }
    fn ready(&self) -> bool {
        self.is_open && self.has_ice
    }
    async fn next(&mut self) -> Event {
        loop {
            match self.socket.next().await {
                Event::Alive => continue,
                event => return event,
            }
        }
    }
    async fn relay(
        &self,
        other: &mut Self,
        (code, signal): (&str, serde_json::Value),
    ) -> Option<serde_json::Value> {
        self.socket
            .send("rc_signal", json!({"code":code,"signal":signal}))
            .await
            .unwrap();
        let Event::Signal(incoming) = other.next().await else {
            panic!("signal relay failed")
        };
        assert!(incoming == signal);
        other.peer.handle_signal(incoming).await.unwrap()
    }
    async fn progress(&mut self, event: PeerEvent, (code, other): (&str, &mut Self)) {
        match event {
            PeerEvent::ChannelOpen(label) => self.is_open |= self.channels.open(&label),
            PeerEvent::LocalSignal { signal } => {
                assert_eq!(signal["type"], "ice_candidate");
                assert!(self.relay(other, (code, signal)).await.is_none());
                self.has_ice = true;
            }
            PeerEvent::ConnectionState { .. } => {}
            _ => panic!("unexpected event during negotiation"),
        }
    }
    async fn packet(&mut self) -> PeerEvent {
        loop {
            match self.events.recv().await.unwrap() {
                PeerEvent::ChannelOpen(label) if label == "clipboard" => continue,
                PeerEvent::ConnectionState { .. } | PeerEvent::LocalSignal { .. } => continue,
                event => return event,
            }
        }
    }
}

async fn exchange(host: &mut Endpoint, viewer: &mut Endpoint) {
    use crate::protocol::{Transfer, CHUNK, MAX_FILE};
    host.peer.send_screen(&[1, 2, 3]).await.unwrap();
    assert!(matches!(viewer.packet().await, PeerEvent::ScreenData{data} if data==[1,2,3]));
    host.peer.send_audio(&[0xff, 0x9f, 0x80]).await.unwrap();
    assert!(matches!(viewer.packet().await,PeerEvent::AudioData{data} if data==[0xff,0x9f,0x80]));
    let invalid = std::io::Cursor::new(vec![0; MAX_FILE + 1]);
    assert!(crate::session::read_selection(invalid).is_err());
    viewer.peer.send_control("synthetic").await.unwrap();
    assert!(matches!(host.packet().await,PeerEvent::ControlMessage{data} if data=="synthetic"));
    let bytes = vec![42u8; MAX_FILE];
    let send = async {
        viewer
            .peer
            .send_file_data(&(MAX_FILE as u64).to_le_bytes())
            .await
            .unwrap();
        for chunk in bytes.chunks(CHUNK) {
            viewer.peer.send_file_data(chunk).await.unwrap();
        }
    };
    let receive = async {
        let mut file = Transfer::default();
        loop {
            let PeerEvent::FileMessage { data } = host.packet().await else {
                panic!("file interrupted")
            };
            if let Some(received) = file.receive(&data).unwrap() {
                assert!(received == bytes);
                break;
            }
        }
    };
    tokio::join!(send, receive);
}

#[test]
fn readiness_requires_all_distinct_channels() {
    use crate::net::peer::Readiness;
    let mut channels = Readiness::default();
    assert!(!channels.open("control"));
    assert!(!channels.open("control"));
    assert!(!channels.open("file"));
    assert!(!channels.open("unknown"));
    assert!(!channels.open("audio"));
    assert!(channels.open("screen"));
    assert!(!channels.open("screen"));
}

#[test]
fn windows_release_uses_locked_manifest_executable() {
    let script = include_str!("../build-release.ps1");
    let installer = include_str!("../wix/main.wxs");
    let binary = format!("release\\{}.exe", env!("CARGO_PKG_NAME"));
    assert_eq!(script.matches(&binary).count(), 2);
    assert_eq!(script.matches("cargo build --locked").count(), 2);
    assert!(installer.contains(&binary));
    assert!(installer.contains("Target=\"[#exe]\""));
}

#[test]
fn reported_dependency_floors() {
    let lock = include_str!("../Cargo.lock");
    for (name, floor) in [
        ("openh264-sys2", [0, 8, 0]),
        ("openssl", [0, 10, 79]),
        ("rustls-webpki", [0, 103, 13]),
    ] {
        let header = format!("name = \"{name}\"\nversion = \"");
        let version = lock.replace("\r\n", "\n");
        let found = version
            .split_once(&header)
            .unwrap()
            .1
            .split('"')
            .next()
            .unwrap();
        let numbers: Vec<u32> = found.split('.').map(|n| n.parse().unwrap()).collect();
        assert!(
            numbers.as_slice() >= floor.as_slice(),
            "{name} below minimum"
        );
    }
}
#[test]
fn window_icon_decodes_largest_frame_with_transparent_corners() {
    let icon = crate::app_icon();
    assert_eq!((icon.width, icon.height), (256, 256));
    let alpha = |x, y| icon.rgba[((y * icon.width + x) * 4 + 3) as usize];
    assert_eq!(alpha(0, 0), 0);
    assert_eq!(alpha(128, 128), 255);
}

#[test]
fn clipboard_shortcut_events_never_duplicate_regular_remote_input() {
    use crate::ui::remote_input::RemoteInput;
    let mut input = RemoteInput::default();
    let rect = egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(50., 50.));
    for key in [egui::Key::C, egui::Key::X, egui::Key::V] {
        for pressed in [true, false] {
            let event = egui::Event::Key { key, physical_key: None, repeat: false, pressed, modifiers: egui::Modifiers::CTRL };
            assert!(input.message(&event, rect).is_none());
        }
    }
    for event in [egui::Event::Copy, egui::Event::Cut, egui::Event::Paste("你好".into())] {
        assert!(input.message(&event, rect).is_none());
    }
}
