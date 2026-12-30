use super::tests::{copy, endpoint, messages, pair};
use super::*;

#[test]
fn admitted_paste_cannot_rebind_after_off_on_or_disconnect() {
    let (mut left, _, access) = endpoint("left");
    let (mut right, _, _) = endpoint("right");
    pair(&mut left, &mut right);
    let request = PasteRequest {
        admission: access.admit_paste().unwrap(),
        text: Some("old text".into()),
        token: 7,
    };
    access.set_enabled(false);
    access.set_enabled(true);
    assert!(messages(left.paste_request(request)).is_empty());
    let request = PasteRequest {
        admission: access.admit_paste().unwrap(),
        text: Some("disconnected".into()),
        token: 7,
    };
    access.close();
    assert!(messages(left.paste_request(request)).is_empty());
}

#[test]
fn native_read_admission_is_closed_and_inflight_completion_is_not_reported_as_success() {
    let (mut left, _, access) = endpoint("left");
    let (mut right, _, _) = endpoint("right");
    pair(&mut left, &mut right);
    let admission = access.admit_paste().unwrap();
    let result = access.native(&admission, || {
        access.set_enabled(false);
        assert!(access.has_pending_operations());
        Ok("discarded")
    });
    assert!(result.is_err());
    assert!(!access.has_pending_operations());
    let calls = std::cell::Cell::new(0);
    assert!(access
        .native(&admission, || {
            calls.set(1);
            Ok(())
        })
        .is_err());
    assert_eq!(calls.get(), 0);
}

#[test]
fn revision_bound_read_does_not_export_same_change_twice() {
    let (mut left, desktop, _) = endpoint("left");
    let (mut right, _, _) = endpoint("right");
    pair(&mut left, &mut right);
    copy(&desktop, "first");
    desktop.0.lock().unwrap().copy_during_read = Some("newer".into());
    let updates = messages(left.poll());
    assert_eq!(updates.len(), 1);
    assert!(matches!(&updates[0], Wire::Text {text, ..} if text == "newer"));
    assert!(left.poll().is_empty());
}

#[test]
fn genuine_identical_copy_after_native_write_is_not_suppressed() {
    let (mut left, desktop, _) = endpoint("left");
    let (mut right, remote, _) = endpoint("right");
    pair(&mut left, &mut right);
    copy(&desktop, "same");
    remote.0.lock().unwrap().copy_after_write = Some("same".into());
    right.receive(messages(left.poll()).remove(0));
    let updates = messages(right.poll());
    assert_eq!(updates.len(), 1);
    assert!(matches!(&updates[0], Wire::Text {text, ..} if text == "same"));
    assert!(right.poll().is_empty());
}

#[test]
fn unavailable_clipboard_capability_preserves_remote_own_clipboard_paste() {
    let access = Access::default();
    access.activate();
    assert_eq!(
        access.paste_route(&access.admit_paste().unwrap()),
        PasteRoute::RemoteOnly
    );
    access.clipboard_unavailable();
    assert_eq!(
        access.paste_route(&access.admit_paste().unwrap()),
        PasteRoute::RemoteOnly
    );
    assert!(access.is_active());
    access.close();
    assert!(access.admit_paste().is_none());
}

#[test]
fn required_notices_remain_observable_without_an_event_queue_slot() {
    let access = Access::default();
    access.report("Clipboard queue busy");
    access.report("Clipboard rate limited");
    let (revision, message) = access.notice_since(0).unwrap();
    assert_eq!(message, "Clipboard rate limited");
    assert!(revision >= 2);
    assert!(access.notice_since(revision).is_none());
}

#[test]
fn receive_budget_bounds_flood_before_parsing_and_recovers_next_window() {
    let now = std::time::Instant::now();
    let mut budget = ReceiveBudget::new(now);
    let accepted = (0..1000).filter(|_| budget.admit(now, 1024)).count();
    assert!(accepted > 0 && accepted < 1000);
    assert!(!budget.admit(now, 131_073));
    assert!(budget.admit(now + std::time::Duration::from_secs(2), 1024));
}

#[tokio::test]
async fn awaited_send_is_cancelled_without_claiming_retraction() {
    let (mut left, desktop, access) = endpoint("left");
    let (mut right, _, _) = endpoint("right");
    pair(&mut left, &mut right);
    copy(&desktop, "in flight");
    let wire = messages(left.poll()).remove(0);
    let admission = access.admit_paste().unwrap();
    let progress = SendProgress::default();
    let future = guarded_send(&access, &admission, &wire, &progress, async {
        progress.started();
        access.set_enabled(false);
        std::future::pending::<Result<(), std::io::Error>>().await
    });
    assert_eq!(future.await, Delivery::Uncertain);
}
