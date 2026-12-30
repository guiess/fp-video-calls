use enigo::{Button, Coordinate, Direction, Enigo, Key, Keyboard, Mouse, Settings};
use tracing::info;

use crate::protocol::{ControlMessage, MouseButton};

#[test]
fn disposal_releases_only_held_inputs_once_in_reverse_order() {
    use std::{cell::RefCell, rc::Rc};
    #[derive(Clone, Default)]
    struct Recorder(Rc<RefCell<Vec<(Pressed, bool)>>>);
    impl Output for Recorder {
        fn change(&mut self, item: Pressed, down: bool) -> bool {
            self.0.borrow_mut().push((item, down));
            true
        }
    }
    let recorder = Recorder::default();
    let ctrl = Pressed::Key(Key::Control);
    let left = Pressed::Button(Button::Left);
    let key = Pressed::Key(Key::Tab);
    {
        let mut inputs = Held::new(recorder.clone());
        inputs.press(ctrl);
        inputs.press(key);
        inputs.press(left);
        inputs.press(left);
        inputs.release(key);
    }
    assert_eq!(
        *recorder.0.borrow(),
        [
            (ctrl, true),
            (key, true),
            (left, true),
            (key, false),
            (left, false),
            (ctrl, false)
        ]
    );
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Pressed {
    Key(Key),
    Button(Button),
}

trait Output {
    fn change(&mut self, item: Pressed, down: bool) -> bool;
}

impl Output for Enigo {
    fn change(&mut self, item: Pressed, down: bool) -> bool {
        let direction = if down {
            Direction::Press
        } else {
            Direction::Release
        };
        match item {
            Pressed::Key(key) => self.key(key, direction),
            Pressed::Button(button) => self.button(button, direction),
        }
        .is_ok()
    }
}

struct Held<T: Output> {
    device: T,
    items: Vec<Pressed>,
}

impl<T: Output> Held<T> {
    fn new(device: T) -> Self {
        Self {
            device,
            items: Vec::new(),
        }
    }
    fn press(&mut self, item: Pressed) {
        if !self.items.contains(&item) && self.device.change(item, true) {
            self.items.push(item);
        }
    }
    fn release(&mut self, item: Pressed) {
        if let Some(index) = self.items.iter().position(|held| *held == item) {
            if self.device.change(item, false) {
                self.items.remove(index);
            }
        }
    }
}

impl<T: Output> Drop for Held<T> {
    fn drop(&mut self) {
        for item in self.items.drain(..).rev() {
            if !self.device.change(item, false) {
                tracing::warn!("Input release failed");
            }
        }
    }
}

/// Injects OS-level mouse and keyboard events using enigo.
pub struct InputInjector {
    held: Held<Enigo>,
    screen_width: i32,
    screen_height: i32,
}

impl InputInjector {
    pub fn new() -> Result<Self, &'static str> {
        let enigo = Enigo::new(&Settings::default()).map_err(|_| "Input unavailable")?;
        let (w, h) = Self::get_screen_size();
        info!("[input] injector ready, screen {}x{}", w, h);
        Ok(Self {
            held: Held::new(enigo),
            screen_width: w,
            screen_height: h,
        })
    }

    fn get_screen_size() -> (i32, i32) {
        #[cfg(target_os = "windows")]
        unsafe {
            let w = winapi::um::winuser::GetSystemMetrics(winapi::um::winuser::SM_CXSCREEN);
            let h = winapi::um::winuser::GetSystemMetrics(winapi::um::winuser::SM_CYSCREEN);
            if w > 0 && h > 0 {
                return (w, h);
            }
        }
        (1920, 1080)
    }

    fn to_screen_coords(&self, x: f64, y: f64) -> (i32, i32) {
        let px = (x * self.screen_width as f64) as i32;
        let py = (y * self.screen_height as f64) as i32;
        (
            px.clamp(0, self.screen_width - 1),
            py.clamp(0, self.screen_height - 1),
        )
    }

    fn to_enigo_button(button: &MouseButton) -> Button {
        match button {
            MouseButton::Left => Button::Left,
            MouseButton::Right => Button::Right,
            MouseButton::Middle => Button::Middle,
        }
    }

    /// Handle a control message by injecting the appropriate OS input.
    pub fn handle(&mut self, msg: &ControlMessage) {
        match msg {
            ControlMessage::MouseMove { x, y } => {
                let (px, py) = self.to_screen_coords(*x, *y);
                let _ = self.held.device.move_mouse(px, py, Coordinate::Abs);
            }
            ControlMessage::MouseDown { x, y, button } => {
                let (px, py) = self.to_screen_coords(*x, *y);
                let _ = self.held.device.move_mouse(px, py, Coordinate::Abs);
                self.held
                    .press(Pressed::Button(Self::to_enigo_button(button)));
            }
            ControlMessage::MouseUp { x, y, button } => {
                let (px, py) = self.to_screen_coords(*x, *y);
                let _ = self.held.device.move_mouse(px, py, Coordinate::Abs);
                self.held
                    .release(Pressed::Button(Self::to_enigo_button(button)));
            }
            ControlMessage::Scroll { x, y, dx, dy } => {
                let (px, py) = self.to_screen_coords(*x, *y);
                let _ = self.held.device.move_mouse(px, py, Coordinate::Abs);
                if dy.abs() > 0.0 {
                    let _ = self.held.device.scroll(*dy as i32, enigo::Axis::Vertical);
                }
                if dx.abs() > 0.0 {
                    let _ = self.held.device.scroll(*dx as i32, enigo::Axis::Horizontal);
                }
            }
            ControlMessage::Text { text } => {
                let _ = self.held.device.text(text);
            }
            ControlMessage::KeyDown { key, modifiers } => {
                let Some(k) = Self::map_key(key) else { return };
                for (down, modifier) in [
                    (modifiers.ctrl, Key::Control),
                    (modifiers.shift, Key::Shift),
                    (modifiers.alt, Key::Alt),
                    (modifiers.meta, Key::Meta),
                ] {
                    if down {
                        self.held.press(Pressed::Key(modifier));
                    }
                }
                self.held.press(Pressed::Key(k));
            }
            ControlMessage::KeyUp { key } => {
                let Some(k) = Self::map_key(key) else { return };
                self.held.release(Pressed::Key(k));
                for modifier in [Key::Control, Key::Shift, Key::Alt, Key::Meta] {
                    self.held.release(Pressed::Key(modifier));
                }
            }
            _ => {}
        }
    }

    fn map_key(key: &str) -> Option<Key> {
        match key {
            "Enter" => Some(Key::Return),
            "Backspace" => Some(Key::Backspace),
            "Tab" => Some(Key::Tab),
            "Escape" => Some(Key::Escape),
            "Delete" => Some(Key::Delete),
            "Home" => Some(Key::Home),
            "End" => Some(Key::End),
            "PageUp" => Some(Key::PageUp),
            "PageDown" => Some(Key::PageDown),
            "ArrowUp" => Some(Key::UpArrow),
            "ArrowDown" => Some(Key::DownArrow),
            "ArrowLeft" => Some(Key::LeftArrow),
            "ArrowRight" => Some(Key::RightArrow),
            "Space" | " " => Some(Key::Space),
            "CapsLock" => Some(Key::CapsLock),
            "F1" => Some(Key::F1),
            "F2" => Some(Key::F2),
            "F3" => Some(Key::F3),
            "F4" => Some(Key::F4),
            "F5" => Some(Key::F5),
            "F6" => Some(Key::F6),
            "F7" => Some(Key::F7),
            "F8" => Some(Key::F8),
            "F9" => Some(Key::F9),
            "F10" => Some(Key::F10),
            "F11" => Some(Key::F11),
            "F12" => Some(Key::F12),
            #[cfg(windows)]
            _ if key.len() == 1 && key.as_bytes()[0].is_ascii_alphanumeric() => {
                Some(Key::Other(key.as_bytes()[0].to_ascii_uppercase() as u32))
            }
            _ => None,
        }
    }
}
