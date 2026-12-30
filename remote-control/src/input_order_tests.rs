use crate::ordered_input::{InputOrder, InputStep};
use std::time::{Duration, Instant};

fn paste(id: u64) -> InputStep {
    let access = crate::clipboard::Access::default();
    access.activate();
    let mut admission = access.admit_paste().unwrap();
    admission.id = id;
    InputStep::Paste(crate::clipboard::PasteRequest {
        admission,
        text: None,
        token: 1,
    })
}

#[test]
fn enter_text_copy_and_second_paste_wait_for_correlated_first_result() {
    let now = Instant::now();
    let mut order = InputOrder::default();
    assert!(matches!(
        order.accept(paste(1), now),
        Ok(Some(InputStep::Paste(_)))
    ));
    for input in [
        InputStep::Control("enter".into()),
        InputStep::Control("text".into()),
        InputStep::Copy(false),
        paste(2),
    ] {
        assert!(order.accept(input, now).unwrap().is_none());
    }
    assert!(!order.complete(9));
    assert!(order.take_next(now).is_none());
    assert!(order.complete(1));
    assert!(matches!(order.take_next(now), Some(InputStep::Control(key)) if key=="enter"));
    assert!(matches!(order.take_next(now), Some(InputStep::Control(key)) if key=="text"));
    assert!(matches!(order.take_next(now), Some(InputStep::Copy(false))));
    assert!(matches!(order.take_next(now), Some(InputStep::Paste(req)) if req.admission.id==2));
    assert!(order.take_next(now).is_none());
}

#[test]
fn failure_and_timeout_release_order_but_revoke_clears_everything() {
    let now = Instant::now();
    let mut order = InputOrder::default();
    order.accept(paste(1), now).unwrap();
    order
        .accept(InputStep::Control("after failure".into()), now)
        .unwrap();
    assert!(order.complete(1));
    assert!(order.take_next(now).is_some());
    order.accept(paste(2), now).unwrap();
    order.accept(InputStep::Copy(true), now).unwrap();
    assert!(order.expire(now + Duration::from_secs(30)));
    assert!(matches!(order.take_next(now), Some(InputStep::Copy(true))));
    order.accept(paste(3), now).unwrap();
    order
        .accept(InputStep::Control("never sent".into()), now)
        .unwrap();
    order.revoke();
    assert!(!order.complete(3));
    assert!(order.take_next(now).is_none());
}

#[test]
fn native_paste_marker_preserves_event_order_without_reading_local_clipboard() {
    use crate::{clipboard::Access, ui::paste_intent::PasteBridge};
    let access = Access::default();
    access.activate();
    let bridge = PasteBridge::default();
    bridge.set_target(Some(access.clone()), true);
    let mut message: winapi::um::winuser::MSG = unsafe { std::mem::zeroed() };
    message.message = winapi::um::winuser::WM_KEYDOWN;
    message.wParam = b'V' as usize;
    assert!(bridge.normalize(&mut message, true));
    assert_eq!(message.wParam, winapi::um::winuser::VK_F24 as usize);
    let marker = egui::Event::Key {
        key: egui::Key::F24,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::CTRL,
    };
    assert!(bridge.event(&marker).is_some());
    assert!(bridge.event(&marker).is_none());
    assert!(bridge.event(&egui::Event::Paste(String::new())).is_none());
    access.close();
    message.wParam = b'V' as usize;
    assert!(bridge.normalize(&mut message, true));
    assert!(bridge.event(&marker).is_none());
}
