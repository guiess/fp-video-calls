use enigo::{Button, Coordinate, Direction, Enigo, Key, Keyboard, Mouse, Settings};

use crate::protocol::{ControlMessage, MouseButton};

#[test]
fn pointer_mapping_refreshes_after_resize_and_rejects_unavailable_display() {
    let dimensions = std::cell::Cell::new((1920, 1080));
    let point = |x, y| map_point(|| Some(dimensions.get()), x, y);
    assert_eq!(point(0.75, 0.5), Ok((1440, 540)));
    dimensions.set((1280, 720));
    assert_eq!(point(0.75, 0.5), Ok((960, 360)));
    assert_eq!(point(1.0, 1.0), Ok((1279, 719)));
    dimensions.set((0, 720));
    assert!(point(0.5, 0.5).is_err());
    assert!(map_point(|| None, 0.5, 0.5).is_err());
}

#[test]
fn explicit_cleanup_attempts_every_input_and_retries_only_failures_on_drop() {
    use std::{cell::RefCell, rc::Rc};
    struct Device {
        released: Rc<RefCell<Vec<Pressed>>>,
        fail_mouse: bool,
    }
    impl Output for Device {
        fn change(&mut self, item: Pressed, down: bool) -> bool {
            if down {
                return true;
            }
            self.released.borrow_mut().push(item);
            !(self.fail_mouse && matches!(item, Pressed::Button(_)))
        }
    }
    let ctrl = Pressed::Key(Key::Control);
    let tab = Pressed::Key(Key::Tab);
    let left = Pressed::Button(Button::Left);
    for fail_mouse in [false, true] {
        let released = Rc::new(RefCell::new(Vec::new()));
        let mut held = Held::new(Device {
            released: released.clone(),
            fail_mouse,
        });
        for input in [ctrl, tab, left] {
            held.press(input);
        }
        assert_eq!(held.release_all().is_err(), fail_mouse);
        assert_eq!(*released.borrow(), [left, tab, ctrl]);
        drop(held);
        let mut expected = vec![left, tab, ctrl];
        if fail_mouse {
            expected.push(left);
        }
        assert_eq!(*released.borrow(), expected);
    }
}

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

/// A session must confirm release of every injected input before acknowledging revocation.
pub(crate) trait InputControl {
    fn handle(&mut self, message: &ControlMessage) -> Result<(), &'static str>;
    fn release_all(&mut self) -> Result<(), &'static str>;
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

    fn release_all(&mut self) -> Result<(), &'static str> {
        // Keep failed releases for the fallback retry, but never strand other inputs.
        for index in (0..self.items.len()).rev() {
            if self.device.change(self.items[index], false) {
                self.items.remove(index);
            }
        }
        self.items
            .is_empty()
            .then_some(())
            .ok_or("Input release failed")
    }
}

impl<T: Output> Drop for Held<T> {
    fn drop(&mut self) {
        if self.release_all().is_err() {
            tracing::warn!("Input release failed during teardown");
        }
    }
}

/// Injects OS-level mouse and keyboard events using enigo.
pub struct InputInjector {
    held: Held<Enigo>,
}

fn map_point(
    display: impl FnOnce() -> Option<(i32, i32)>,
    x: f64,
    y: f64,
) -> Result<(i32, i32), &'static str> {
    let (width, height) = display()
        .filter(|(w, h)| *w > 0 && *h > 0)
        .ok_or("Display geometry unavailable")?;
    let axis =
        |fraction: f64, length: i32| ((fraction * f64::from(length)) as i32).clamp(0, length - 1);
    Ok((axis(x, width), axis(y, height)))
}

impl InputInjector {
    pub fn new() -> Result<Self, &'static str> {
        let enigo = Enigo::new(&Settings::default()).map_err(|_| "Input unavailable")?;
        Ok(Self {
            held: Held::new(enigo),
        })
    }

    fn move_pointer(&mut self, x: f64, y: f64) -> Result<(), &'static str> {
        // DXGI may recover at a new resolution without a change in control permissions.
        let (px, py) = map_point(|| self.held.device.main_display().ok(), x, y)?;
        self.held
            .device
            .move_mouse(px, py, Coordinate::Abs)
            .map_err(|_| "Pointer positioning failed")
    }

    fn to_enigo_button(button: &MouseButton) -> Button {
        match button {
            MouseButton::Left => Button::Left,
            MouseButton::Right => Button::Right,
            MouseButton::Middle => Button::Middle,
        }
    }
}

impl InputControl for InputInjector {
    fn release_all(&mut self) -> Result<(), &'static str> {
        self.held.release_all()
    }

    fn handle(&mut self, msg: &ControlMessage) -> Result<(), &'static str> {
        match msg {
            ControlMessage::MouseMove { x, y } => {
                self.move_pointer(*x, *y)?;
            }
            ControlMessage::MouseDown { x, y, button } => {
                self.move_pointer(*x, *y)?;
                self.held
                    .press(Pressed::Button(Self::to_enigo_button(button)));
            }
            ControlMessage::MouseUp { x, y, button } => {
                self.move_pointer(*x, *y)?;
                self.held
                    .release(Pressed::Button(Self::to_enigo_button(button)));
            }
            ControlMessage::Scroll { x, y, dx, dy } => {
                self.move_pointer(*x, *y)?;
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
                let Some(k) = Self::map_key(key) else {
                    return Ok(());
                };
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
                let Some(k) = Self::map_key(key) else {
                    return Ok(());
                };
                self.held.release(Pressed::Key(k));
                for modifier in [Key::Control, Key::Shift, Key::Alt, Key::Meta] {
                    self.held.release(Pressed::Key(modifier));
                }
            }
            _ => {}
        }
        Ok(())
    }
}

impl InputInjector {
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
