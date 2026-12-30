use crate::protocol::{ControlMessage as Message, Modifiers, MouseButton};
use egui::{Event, Key, PointerButton, Pos2, Rect};
use std::collections::HashSet;

/// Convert actual events only. Repainting a stationary viewer must never reposition the host cursor.
#[derive(Default)]
pub struct RemoteInput {
    position: Option<Pos2>,
    buttons: Vec<PointerButton>,
    keys: HashSet<Key>,
}

impl RemoteInput {
    pub fn message(&mut self, event: &Event, rect: Rect) -> Option<Message> {
        if !rect.is_positive() {
            return None;
        }
        match event {
            Event::PointerMoved(pos) if self.position != Some(*pos) => {
                self.position = Some(*pos);
                if !rect.contains(*pos) && self.buttons.is_empty() {
                    return None;
                }
                let (x, y) = point(*pos, rect);
                Some(Message::MouseMove { x, y })
            }
            Event::PointerButton {
                pos,
                button,
                pressed,
                ..
            } if rect.contains(*pos) || !pressed => {
                self.button((*button, *pressed), point(*pos, rect))
            }
            Event::Key {
                key,
                pressed,
                modifiers,
                ..
            } => self.key((*key, *pressed), *modifiers),
            Event::Text(text)
                if !self.keys.iter().any(|k| printable(*k))
                    && !text.is_empty()
                    && text.len() <= 128
                    && !text.chars().any(char::is_control) =>
            {
                Some(Message::Text { text: text.clone() })
            }
            _ => None,
        }
    }

    fn button(&mut self, (id, down): (PointerButton, bool), (x, y): (f64, f64)) -> Option<Message> {
        let button = match id {
            PointerButton::Primary => MouseButton::Left,
            PointerButton::Secondary => MouseButton::Right,
            PointerButton::Middle => MouseButton::Middle,
            _ => return None,
        };
        if down {
            if self.buttons.contains(&id) {
                return None;
            }
            self.buttons.push(id);
            return Some(Message::MouseDown { x, y, button });
        }
        let index = self.buttons.iter().position(|b| *b == id)?;
        self.buttons.remove(index);
        Some(Message::MouseUp { x, y, button })
    }

    fn key(&mut self, (id, down): (Key, bool), mods: egui::Modifiers) -> Option<Message> {
        // Winit emits Copy/Cut/Paste instead of the shortcut's key-down.
        if (mods.ctrl || mods.mac_cmd) && matches!(id, Key::C | Key::X | Key::V) {
            return None;
        }
        let name = id.name();
        let key = if name.len() == 1 {
            name.to_owned()
        } else {
            format!("{id:?}")
        };
        if !down {
            return self.keys.remove(&id).then_some(Message::KeyUp { key });
        }
        // Windows egui sets `command` for Ctrl. AltGr also produces a Text event.
        let shortcut = mods.mac_cmd || (mods.ctrl ^ mods.alt);
        if !shortcut && printable(id) {
            return None;
        }
        self.keys.insert(id);
        let modifiers = Modifiers {
            ctrl: mods.ctrl,
            alt: mods.alt,
            shift: mods.shift,
            meta: mods.mac_cmd,
        };
        Some(Message::KeyDown { key, modifiers })
    }
}

fn printable(key: Key) -> bool {
    matches!(key, Key::Space | Key::Quote)
        || (key.symbol_or_name().chars().count() == 1
            && !matches!(
                key,
                Key::ArrowUp | Key::ArrowDown | Key::ArrowLeft | Key::ArrowRight
            ))
}

fn point(pos: Pos2, rect: Rect) -> (f64, f64) {
    let relative = (pos - rect.min) / rect.size();
    (
        relative.x.clamp(0., 1.) as f64,
        relative.y.clamp(0., 1.) as f64,
    )
}
