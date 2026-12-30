use crate::net::signaling::{valid_code, valid_server, Pairing};
use crate::net::turn::parse_turn;
use crate::protocol::{valid_chunk, ControlMessage};
use serde_json::json;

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
    assert_eq!(ice.urls, urls);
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
            const http = createServer();
            new Server(http).on('connection', createRemoteControl());
            http.listen(0, '127.0.0.1', () => console.log(http.address().port));
            setTimeout(() => process.exit(1), 20000);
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
    tokio::time::timeout(Duration::from_secs(15), negotiate(&url))
        .await
        .unwrap();
}

async fn negotiate(url: &str) {
    use crate::net::{
        peer::PeerManager,
        signaling::{Event, Signaling},
    };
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
    let (tx, mut rx) = tokio::sync::mpsc::channel(64);
    let peer = PeerManager::new(vec![], tx, true).await.unwrap();
    let offer = peer.create_offer().await.unwrap();
    host.send("rc_signal", json!({"code":code,"signal":offer}))
        .await
        .unwrap();
    assert!(matches!(viewer.next().await, Event::Signal(s) if s == offer));
    while let Some(event) = rx.recv().await {
        if let crate::net::peer::PeerEvent::LocalSignal { signal } = event {
            host.send("rc_signal", json!({"code":code,"signal":signal}))
                .await
                .unwrap();
            assert!(matches!(viewer.next().await, Event::Signal(s) if s == signal));
            break;
        }
    }
    peer.close().await;
    viewer.close().await;
    assert!(matches!(host.next().await, Event::Closed));
    host.close().await;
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
}
