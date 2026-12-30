use super::*;
use std::sync::{Arc, Mutex};

#[derive(Default)]
pub(super) struct Desktop {
    revision: u64,
    text: Option<String>,
    files: Vec<std::path::PathBuf>,
    received: Option<u128>,
    reads: usize,
    writes: usize,
    failure: Option<ClipboardError>,
    pub(super) copy_during_read: Option<String>,
    pub(super) copy_after_write: Option<String>,
}

#[derive(Clone, Default)]
pub(super) struct Fake(pub(super) Arc<Mutex<Desktop>>);

impl ClipboardAdapter for Fake {
    fn revision(&mut self) -> ClipboardResult<u64> {
        let desktop = self.0.lock().unwrap();
        desktop.failure.map_or(Ok(desktop.revision), Err)
    }
    fn read(&mut self) -> ClipboardResult<ClipboardSnapshot> {
        let mut desktop = self.0.lock().unwrap();
        desktop.reads += 1;
        if let Some(text) = desktop.copy_during_read.take() {
            desktop.revision += 1;
            desktop.text = Some(text);
        }
        desktop.failure.map_or(
            Ok(ClipboardSnapshot {
                revision: desktop.revision,
                text: desktop.text.clone(),
                files: desktop.files.clone(),
            }),
            Err,
        )
    }
    fn write_files(
        &mut self,
        _access: Access,
        _ticket: Admission,
        id: u128,
    ) -> ClipboardResult<u64> {
        let mut desktop = self.0.lock().unwrap();
        desktop.received = Some(id);
        desktop.text = None;
        desktop.revision += 1;
        Ok(desktop.revision)
    }
    fn received_files(&self) -> Option<u128> {
        self.0.lock().unwrap().received
    }
    fn write(&mut self, text: &str) -> ClipboardResult<u64> {
        let mut desktop = self.0.lock().unwrap();
        if let Some(error) = desktop.failure {
            return Err(error);
        }
        desktop.writes += 1;
        desktop.received = None;
        desktop.files.clear();
        desktop.revision += 1;
        desktop.text = Some(text.into());
        let revision = desktop.revision;
        if let Some(text) = desktop.copy_after_write.take() {
            desktop.revision += 1;
            desktop.text = Some(text);
        }
        Ok(revision)
    }
}

pub(super) fn copy(desktop: &Fake, text: &str) {
    let mut desktop = desktop.0.lock().unwrap();
    desktop.revision += 1;
    desktop.files.clear();
    desktop.received = None;
    desktop.text = Some(text.into());
}

pub(super) fn endpoint(id: &str) -> (Engine<Fake>, Fake, Access) {
    let desktop = Fake::default();
    let access = Access::default();
    (
        Engine::new(id.into(), desktop.clone(), access.clone()),
        desktop,
        access,
    )
}

pub(super) fn pair(left: &mut Engine<Fake>, right: &mut Engine<Fake>) {
    left.access.activate();
    right.access.activate();
    left.receive(right.status());
    right.receive(left.status());
    left.poll();
    right.poll();
}

pub(super) fn messages(outputs: Vec<Output>) -> Vec<Wire> {
    outputs
        .into_iter()
        .filter_map(|output| match output {
            Output::Send(message) | Output::SendScoped { message, .. } => Some(message),
            _ => None,
        })
        .collect()
}

#[test]
fn approval_and_pairing_establish_baseline_without_export_or_overwrite() {
    let (mut left, desktop, access) = endpoint("left");
    copy(&desktop, "private before approval");
    assert!(left.poll().is_empty());
    access.activate();
    assert!(left.poll().is_empty());
    assert_eq!(desktop.0.lock().unwrap().reads, 0);
    let (mut right, remote, _) = endpoint("right");
    copy(&remote, "other clipboard");
    pair(&mut left, &mut right);
    assert!(left.poll().is_empty());
    assert_eq!(
        remote.0.lock().unwrap().text.as_deref(),
        Some("other clipboard")
    );
    assert_eq!(desktop.0.lock().unwrap().reads, 0);
}

#[test]
fn unicode_both_directions_and_identical_new_copies_do_not_echo() {
    let (mut left, desktop, _) = endpoint("left");
    let (mut right, remote, _) = endpoint("right");
    pair(&mut left, &mut right);
    for text in ["你好\n🦀 café", "你好\n🦀 café"] {
        copy(&desktop, text);
        let packets = messages(left.poll());
        assert_eq!(packets.len(), 1);
        right.receive(packets.into_iter().next().unwrap());
        assert!(right.poll().is_empty());
    }
    assert_eq!(remote.0.lock().unwrap().writes, 2);
    copy(&remote, "ответ\n🙂");
    left.receive(messages(right.poll()).remove(0));
    assert_eq!(desktop.0.lock().unwrap().text.as_deref(), Some("ответ\n🙂"));
    assert!(left.poll().is_empty());
}

#[test]
fn either_side_off_stale_generation_disconnect_and_reenable_never_replay() {
    let (mut left, desktop, access) = endpoint("left");
    let (mut right, remote, remote_access) = endpoint("right");
    pair(&mut left, &mut right);
    copy(&desktop, "queued");
    let stale = messages(left.poll()).remove(0);
    remote_access.set_enabled(false);
    right.receive(stale.clone());
    assert_eq!(remote.0.lock().unwrap().writes, 0);
    left.receive(right.status());
    assert!(left.poll().is_empty());
    remote_access.set_enabled(true);
    left.receive(right.status());
    right.receive(left.status());
    left.poll();
    right.poll();
    right.receive(stale.clone());
    assert_eq!(remote.0.lock().unwrap().writes, 0);
    access.close();
    copy(&desktop, "after disconnect");
    assert!(left.poll().is_empty());
    assert_eq!(
        desktop.0.lock().unwrap().text.as_deref(),
        Some("after disconnect")
    );
    remote_access.close();
    right.receive(stale);
    assert_eq!(remote.0.lock().unwrap().writes, 0);
}

#[test]
fn invalid_oversized_and_os_errors_are_explicit_nonfatal_not_truncated() {
    assert!(Wire::parse(&" ".repeat(131_073)).is_err());
    for data in [
        "null",
        "{}",
        r#"{"type":"hello","session":"","generation":1,"enabled":true}"#,
    ] {
        assert!(Wire::parse(data).is_err());
    }
    let (mut left, desktop, _) = endpoint("left");
    let (mut right, remote, _) = endpoint("right");
    pair(&mut left, &mut right);
    copy(&desktop, &"🙂".repeat(4097));
    assert!(left
        .poll()
        .iter()
        .any(|o| matches!(o, Output::Notice(ClipboardError::TooLarge))));
    copy(&desktop, &"a".repeat(16_384));
    let packet = messages(left.poll()).remove(0);
    remote.0.lock().unwrap().failure = Some(ClipboardError::Busy);
    assert!(right
        .receive(packet)
        .iter()
        .any(|o| matches!(o, Output::Notice(ClipboardError::Busy))));
    assert_eq!(remote.0.lock().unwrap().writes, 0);
    desktop.0.lock().unwrap().failure = Some(ClipboardError::Unavailable);
    assert!(left
        .poll()
        .iter()
        .any(|o| matches!(o, Output::Notice(ClipboardError::Unavailable))));
}

#[test]
fn paste_completion_requires_write_success_and_current_access_and_input_token() {
    let (mut left, desktop, _) = endpoint("left");
    let (mut right, remote, access) = endpoint("right");
    pair(&mut left, &mut right);
    copy(&desktop, "paste 🦀");
    let packet = messages(left.paste("paste 🦀".into(), 7)).remove(0);
    let outputs = right.receive(packet.clone());
    assert_eq!(remote.0.lock().unwrap().text.as_deref(), Some("paste 🦀"));
    let epoch = outputs
        .iter()
        .find_map(|o| match o {
            Output::Applied {
                token: 7, epoch, ..
            } => Some(*epoch),
            _ => None,
        })
        .unwrap();
    assert!(access.can_paste(epoch, 7, 7));
    let input_actions = std::cell::Cell::new(0);
    access
        .with_paste((epoch, 7, 7), || {
            input_actions.set(input_actions.get() + 1);
            Ok(())
        })
        .unwrap();
    assert_eq!(input_actions.get(), 1);
    assert!(!access.can_paste(epoch, 7, 8));
    access.set_enabled(false);
    assert!(!access.can_paste(epoch, 7, 7));
    access
        .with_paste((epoch, 7, 7), || {
            input_actions.set(input_actions.get() + 1);
            Ok(())
        })
        .unwrap();
    assert_eq!(input_actions.get(), 1);
    access.set_enabled(true);
    assert!(!access.can_paste(epoch, 7, 7));
    remote.0.lock().unwrap().failure = Some(ClipboardError::Busy);
    assert!(!right
        .receive(packet)
        .iter()
        .any(|o| matches!(o, Output::Applied { .. })));
}

#[test]
fn delayed_sender_updates_wrong_sessions_and_nontext_are_ignored() {
    let (mut left, desktop, _) = endpoint("left");
    let (mut right, remote, _) = endpoint("right");
    pair(&mut left, &mut right);
    copy(&desktop, "first");
    let old = messages(left.poll()).remove(0);
    copy(&desktop, "second");
    right.receive(messages(left.poll()).remove(0));
    right.receive(old.clone());
    assert_eq!(remote.0.lock().unwrap().text.as_deref(), Some("second"));
    let (mut stranger, _, _) = endpoint("stranger");
    stranger.access.activate();
    stranger.receive(right.status());
    right.receive(messages(stranger.paste("wrong peer".into(), 1)).remove(0));
    assert_eq!(remote.0.lock().unwrap().writes, 1);
    desktop.0.lock().unwrap().text = None;
    desktop.0.lock().unwrap().revision += 1;
    assert!(left.poll().is_empty());
}

#[tokio::test]
async fn two_real_webrtc_peers_exchange_unicode_paste_and_off_without_os_access() {
    use crate::net::peer::{PeerEvent, PeerManager};
    use tokio::{
        sync::mpsc,
        time::{timeout, Duration},
    };
    let (left_tx, mut left_rx) = mpsc::channel(64);
    let (right_tx, mut right_rx) = mpsc::channel(64);
    let (mut left, desktop, access) = endpoint("left");
    let (mut right, remote, remote_access) = endpoint("right");
    access.activate();
    remote_access.activate();
    let left_peer = PeerManager::new_with_access((vec![], left_tx, true), access.clone())
        .await
        .unwrap();
    let right_peer = PeerManager::new_with_access((vec![], right_tx, false), remote_access.clone())
        .await
        .unwrap();
    let offer = left_peer.create_offer().await.unwrap();
    let answer = right_peer.handle_signal(offer).await.unwrap().unwrap();
    left_peer.handle_signal(answer).await.unwrap();
    timeout(Duration::from_secs(15), async {
        let (mut left_open, mut right_open) = (0, 0);
        while left_open < 5 || right_open < 5 {
            tokio::select! {
                Some(event) = left_rx.recv() => match event {
                    PeerEvent::LocalSignal {signal} => { right_peer.handle_signal(signal).await.unwrap(); }
                    PeerEvent::ChannelOpen(_) => left_open += 1,
                    _ => {}
                },
                Some(event) = right_rx.recv() => match event {
                    PeerEvent::LocalSignal {signal} => { left_peer.handle_signal(signal).await.unwrap(); }
                    PeerEvent::ChannelOpen(_) => right_open += 1,
                    _ => {}
                },
            }
        }
    }).await.unwrap();
    async fn deliver(
        peer: &PeerManager,
        receiver: &mut mpsc::Receiver<PeerEvent>,
        message: Wire,
    ) -> Wire {
        peer.send_clipboard(&message.encode().unwrap())
            .await
            .unwrap();
        timeout(Duration::from_secs(5), async {
            loop {
                if let Some(PeerEvent::ClipboardMessage { data }) = receiver.recv().await {
                    return Wire::parse(&data).unwrap();
                }
            }
        })
        .await
        .unwrap()
    }
    right.receive(deliver(&left_peer, &mut right_rx, left.status()).await);
    left.receive(deliver(&right_peer, &mut left_rx, right.status()).await);
    crate::explorer::exercise(&access, &remote_access).await;
    crate::explorer::exercise(&remote_access, &access).await;
    {
        let mut source = desktop.0.lock().unwrap();
        source.files.push("C:\\synthetic\\not-disclosed".into());
        source.revision += 1;
    }
    let offer = messages(left.poll()).remove(0);
    assert!(!offer.encode().unwrap().contains("not-disclosed"));
    right.receive(deliver(&left_peer, &mut right_rx, offer).await);
    assert!(remote.0.lock().unwrap().received.is_some());
    assert!(right.poll().is_empty());
    let request = PasteRequest {
        admission: remote_access.admit_paste().unwrap(),
        text: None,
        token: 7,
    };
    let message = messages(right.paste_request(request)).remove(0);
    let result = left.receive(deliver(&right_peer, &mut left_rx, message).await);
    assert!(matches!(&result[..], [Output::Applied { token: 7, .. }]));
    assert_eq!(desktop.0.lock().unwrap().writes, 0);
    copy(&desktop, "cross-PC\n你好 🦀");
    let outputs =
        right.receive(deliver(&left_peer, &mut right_rx, messages(left.poll()).remove(0)).await);
    assert!(!outputs.iter().any(|o| matches!(o, Output::Notice(_))));
    assert_eq!(
        remote.0.lock().unwrap().text.as_deref(),
        Some("cross-PC\n你好 🦀")
    );
    assert!(right.poll().is_empty());
    let packet = messages(right.paste("ответ 🙂".into(), 9)).remove(0);
    let outputs = left.receive(deliver(&right_peer, &mut left_rx, packet).await);
    assert_eq!(desktop.0.lock().unwrap().text.as_deref(), Some("ответ 🙂"));
    assert!(outputs
        .iter()
        .any(|o| matches!(o, Output::Applied { token: 9, .. })));
    remote_access.set_enabled(false);
    left.receive(deliver(&right_peer, &mut left_rx, right.status()).await);
    copy(&desktop, "not shared");
    assert!(left.poll().is_empty());
    left_peer
        .send_control(r#"{"type":"control_request"}"#)
        .await
        .unwrap();
    timeout(Duration::from_secs(5), async {
        loop {
            if let Some(PeerEvent::ControlMessage { data }) = right_rx.recv().await {
                assert!(matches!(
                    crate::protocol::ControlMessage::parse(&data),
                    Ok(crate::protocol::ControlMessage::ControlRequest)
                ));
                break;
            }
        }
    })
    .await
    .unwrap();
    left_peer.close().await;
    right_peer.close().await;
}

#[test]
fn observed_peer_off_blocks_older_queued_hello_and_text_before_worker_drains() {
    let (mut left, desktop, _) = endpoint("left");
    let (mut right, remote, access) = endpoint("right");
    pair(&mut left, &mut right);
    copy(&desktop, "late clipboard");
    let packet = messages(left.poll()).remove(0);
    access.observe_peer(2);
    right.receive(Wire::Hello {
        session: "left".into(),
        generation: 1,
        enabled: true,
    });
    right.receive(packet);
    assert_eq!(remote.0.lock().unwrap().writes, 0);
    assert!(!access.is_enabled());
}

#[test]
fn simultaneous_copies_preserve_sender_order_without_feedback() {
    let (mut left, desktop, _) = endpoint("left");
    let (mut right, remote, _) = endpoint("right");
    pair(&mut left, &mut right);
    copy(&desktop, "left");
    copy(&remote, "right");
    let left_packet = messages(left.poll()).remove(0);
    let right_packet = messages(right.poll()).remove(0);
    left.receive(right_packet);
    right.receive(left_packet);
    assert_eq!(desktop.0.lock().unwrap().text.as_deref(), Some("right"));
    assert_eq!(remote.0.lock().unwrap().text.as_deref(), Some("left"));
    assert!(left.poll().is_empty() && right.poll().is_empty());
}

#[tokio::test]
async fn later_clipboard_updates_wait_until_paste_input_consumes_written_text() {
    let (mut left, desktop, _) = endpoint("left");
    let (mut right, remote, access) = endpoint("right");
    pair(&mut left, &mut right);
    let paste = messages(left.paste("paste first".into(), 7)).remove(0);
    copy(&desktop, "later clipboard");
    let later = messages(left.poll()).remove(0);
    let (sender, mut receiver) = tokio::sync::mpsc::channel(8);
    let worker_access = access.clone();
    let worker = std::thread::spawn(move || {
        for output in right.receive(paste) {
            assert!(deliver_output(&worker_access, output, &sender));
        }
        right.receive(later);
    });
    let Output::Ready {
        token,
        epoch,
        completed,
        ..
    } = receiver.recv().await.unwrap()
    else {
        panic!("paste readiness");
    };
    assert!(access.can_paste(epoch, token, 7));
    assert_eq!(
        remote.0.lock().unwrap().text.as_deref(),
        Some("paste first")
    );
    completed.send(true).unwrap();
    worker.join().unwrap();
    assert_eq!(
        remote.0.lock().unwrap().text.as_deref(),
        Some("later clipboard")
    );
}

#[tokio::test]
async fn expired_paste_completion_cannot_inject_after_later_updates() {
    let (mut left, _, _) = endpoint("left");
    let (mut right, _, access) = endpoint("right");
    pair(&mut left, &mut right);
    let paste = messages(left.paste("expired".into(), 7)).remove(0);
    let (sender, mut receiver) = tokio::sync::mpsc::channel(8);
    let worker_access = access.clone();
    let worker = std::thread::spawn(move || {
        for output in right.receive(paste) {
            assert!(deliver_output(&worker_access, output, &sender));
        }
    });
    let Output::Ready {
        token,
        epoch,
        completed,
        ..
    } = receiver.recv().await.unwrap()
    else {
        panic!("paste readiness");
    };
    let notice = receiver.recv().await.unwrap();
    assert!(matches!(notice, Output::Notice(ClipboardError::Busy)));
    assert!(!access.can_paste(epoch, token, 7));
    assert!(completed.send(true).is_err());
    worker.join().unwrap();
}

#[test]
fn hostile_text_and_wire_are_rejected_and_busy_failure_reaches_sender() {
    for text in ["\0", "\u{1b}", "\u{7}"] {
        assert!(validate_text(text).is_err());
    }
    assert!(validate_text("\r\n\t🙂e\u{301}").is_ok());
    assert!(Wire::parse(&format!(
        r#"{{"type":"hello","session":"{}","generation":1,"enabled":true}}"#,
        "x".repeat(65)
    ))
    .is_err());
    assert!(
        Wire::parse(r#"{"type":"hello","session":"peer","generation":0,"enabled":true}"#).is_err()
    );
    assert!(Wire::parse(
        r#"{"type":"hello","session":"peer","generation":1,"enabled":true,"extra":true}"#
    )
    .is_err());
    let (mut left, desktop, _) = endpoint("left");
    let (mut right, remote, _) = endpoint("right");
    pair(&mut left, &mut right);
    copy(&desktop, "read failure");
    desktop.0.lock().unwrap().failure = Some(ClipboardError::Busy);
    assert!(messages(left.poll()).is_empty());
    desktop.0.lock().unwrap().failure = None;
    let packet = messages(left.poll()).remove(0);
    remote.0.lock().unwrap().failure = Some(ClipboardError::Busy);
    let response = messages(right.receive(packet)).remove(0);
    assert!(left
        .receive(response)
        .iter()
        .any(|o| matches!(o, Output::Notice(ClipboardError::Busy))));
}
