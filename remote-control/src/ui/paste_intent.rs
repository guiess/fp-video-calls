//! A thread-local native marker preserves Ctrl+V intent/order before egui reads the clipboard.
use crate::clipboard::{Access, Admission};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};
const MAX_INTENTS: usize = 8;

#[derive(Default)]
struct State {
    target: Option<Access>,
    is_enabled: bool,
    is_down: bool,
    queued: VecDeque<Admission>,
}
#[derive(Clone, Default)]
pub struct PasteBridge(Arc<Mutex<State>>);

impl PasteBridge {
    pub fn set_target(&self, target: Option<Access>, is_enabled: bool) {
        let mut state = self.0.lock().unwrap();
        let is_same = state
            .target
            .as_ref()
            .zip(target.as_ref())
            .is_some_and(|(left, right)| left.same_instance(right));
        if !is_same {
            state.queued.clear();
            state.is_down = false;
        }
        state.target = target;
        state.is_enabled = is_enabled;
    }
    pub fn event(&self, event: &egui::Event) -> Option<Admission> {
        if !matches!(
            event,
            egui::Event::Key {
                key: egui::Key::F24,
                pressed: true,
                ..
            }
        ) {
            return None;
        }
        self.0.lock().unwrap().queued.pop_front()
    }
    pub fn is_marker(event: &egui::Event) -> bool {
        matches!(
            event,
            egui::Event::Key {
                key: egui::Key::F24,
                ..
            }
        )
    }
    #[cfg(windows)]
    pub fn normalize(&self, message: &mut winapi::um::winuser::MSG, is_control: bool) -> bool {
        use winapi::um::winuser::{VK_F24, WM_KEYDOWN, WM_KEYUP};
        if message.wParam != b'V' as usize {
            return false;
        }
        let mut state = self.0.lock().unwrap();
        let is_press = message.message == WM_KEYDOWN;
        if !is_press && !(message.message == WM_KEYUP && state.is_down) {
            return false;
        }
        if is_press && (!is_control || !state.is_enabled) {
            return false;
        }
        if is_press && !state.is_down {
            if let Some(target) = &state.target {
                if let Some(ticket) = target.admit_paste() {
                    if state.queued.len() < MAX_INTENTS {
                        state.queued.push_back(ticket);
                    } else {
                        target.report("Native paste intent queue busy; paste was not sent");
                    }
                }
            }
        }
        state.is_down = is_press;
        message.wParam = VK_F24 as usize;
        // F24 is reserved only inside this viewer; the marker occupies the original input position.
        message.lParam = (message.lParam & !(0xff << 16)) | (0x76 << 16);
        true
    }
}

#[cfg(windows)]
mod windows {
    use super::*;
    use std::cell::RefCell;
    use winapi::um::winuser::{
        CallNextHookEx, GetKeyState, SetWindowsHookExW, UnhookWindowsHookEx, MSG, VK_CONTROL,
        WH_GETMESSAGE,
    };
    thread_local! {static BRIDGE: RefCell<Option<PasteBridge>> = const {RefCell::new(None)};}
    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentThreadId() -> u32;
    }
    pub struct Hook(winapi::shared::windef::HHOOK);
    impl Hook {
        pub fn install(bridge: PasteBridge) -> Result<Self, std::io::Error> {
            BRIDGE.with(|current| *current.borrow_mut() = Some(bridge));
            let hook = unsafe {
                SetWindowsHookExW(
                    WH_GETMESSAGE,
                    Some(observe),
                    std::ptr::null_mut(),
                    GetCurrentThreadId(),
                )
            };
            if hook.is_null() {
                return Err(std::io::Error::last_os_error());
            }
            Ok(Self(hook))
        }
    }
    impl Drop for Hook {
        fn drop(&mut self) {
            unsafe {
                UnhookWindowsHookEx(self.0);
            }
            BRIDGE.with(|current| *current.borrow_mut() = None);
        }
    }
    unsafe extern "system" fn observe(code: i32, removed: usize, message: isize) -> isize {
        if code >= 0 && removed == 1 && message != 0 {
            BRIDGE.with(|current| {
                if let Some(bridge) = current.borrow().as_ref() {
                    bridge.normalize(&mut *(message as *mut MSG), GetKeyState(VK_CONTROL) < 0);
                }
            });
        }
        CallNextHookEx(std::ptr::null_mut(), code, removed, message)
    }
}
#[cfg(windows)]
pub use windows::Hook;
