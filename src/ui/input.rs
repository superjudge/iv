use egui::{Key, Modifiers};

use super::keymap::KeyEvent;

fn is_non_text_special_key(key: Key) -> Option<&'static str> {
    match key {
        Key::Enter => Some("Enter"),
        Key::Escape => Some("Escape"),
        Key::Backspace => Some("Backspace"),
        Key::Tab => Some("Tab"),
        Key::ArrowLeft => Some("Left"),
        Key::ArrowRight => Some("Right"),
        Key::ArrowUp => Some("Up"),
        Key::ArrowDown => Some("Down"),
        _ => None,
    }
}

fn fallback_key_name(key: Key, shift: bool) -> Option<String> {
    if let Some(special) = is_non_text_special_key(key) {
        return Some(special.to_string());
    }
    let ch = match key {
        Key::Space => " ",
        Key::Colon => ":",
        Key::Semicolon => {
            if shift {
                ":"
            } else {
                ";"
            }
        }
        Key::Comma => ",",
        Key::Backslash => "\\",
        Key::Slash => {
            if shift {
                "?"
            } else {
                "/"
            }
        }
        Key::Questionmark => "?",
        Key::Exclamationmark => "!",
        Key::OpenBracket => "[",
        Key::CloseBracket => "]",
        Key::Minus => "-",
        Key::Period => ".",
        Key::Plus => "+",
        Key::Equals => {
            if shift {
                "+"
            } else {
                "="
            }
        }
        Key::Quote => "'",
        Key::Num0 => "0",
        Key::Num1 => "1",
        Key::Num2 => "2",
        Key::Num3 => "3",
        Key::Num4 => "4",
        Key::Num5 => "5",
        Key::Num6 => "6",
        Key::Num7 => "7",
        Key::Num8 => "8",
        Key::Num9 => "9",
        Key::A => "a",
        Key::B => "b",
        Key::C => "c",
        Key::D => "d",
        Key::E => "e",
        Key::F => "f",
        Key::G => "g",
        Key::H => "h",
        Key::I => "i",
        Key::J => "j",
        Key::K => "k",
        Key::L => "l",
        Key::M => "m",
        Key::N => "n",
        Key::O => "o",
        Key::P => "p",
        Key::Q => "q",
        Key::R => "r",
        Key::S => "s",
        Key::T => "t",
        Key::U => "u",
        Key::V => "v",
        Key::W => "w",
        Key::X => "x",
        Key::Y => "y",
        Key::Z => "z",
        _ => return None,
    };
    let mut chars = ch.chars();
    let c = chars.next()?;
    (chars.next().is_none()).then_some(c)?;
    Some(ch.to_string())
}

pub(crate) fn egui_key_to_ascii_char(key: Key) -> Option<char> {
    let s = fallback_key_name(key, false)?;
    let mut chars = s.chars();
    let ch = chars.next()?;
    (chars.next().is_none() && ch.is_ascii() && !ch.is_whitespace()).then_some(ch)
}

fn has_paired_text_ahead(events: &[egui::Event], key_idx: usize) -> bool {
    for ev in &events[key_idx + 1..] {
        match ev {
            egui::Event::Text(t) if t.chars().any(|c| !c.is_control()) => return true,
            egui::Event::Key { pressed: true, .. } => return false,
            _ => {}
        }
    }
    false
}

/// Translates `egui` frame input events into `KeyRouter` events without double-dispatching.
///
/// Printable keys prefer `Event::Text` (supporting layout-shifted punctuation like `:`, `?`, `+`)
/// and suppress the matching `Event::Key` on the same frame, while non-text keys (`Enter`, `Escape`,
/// `Backspace`, arrows) and `Event::Key` fallbacks when `Event::Text` is absent are preserved.
pub fn translate_egui_events(events: &[egui::Event], frame_modifiers: Modifiers) -> Vec<KeyEvent> {
    let mut out = Vec::new();
    let mut active_mods = frame_modifiers;

    for (idx, ev) in events.iter().enumerate() {
        match ev {
            egui::Event::ModifiersChanged(mods) => {
                active_mods = *mods;
            }
            egui::Event::Key {
                key,
                pressed: true,
                modifiers,
                ..
            } => {
                active_mods = *modifiers;
                let has_cmd =
                    modifiers.ctrl || modifiers.alt || modifiers.command || modifiers.mac_cmd;
                if let Some(special) = is_non_text_special_key(*key) {
                    out.push(KeyEvent {
                        key: special.to_string(),
                        ctrl: modifiers.ctrl || modifiers.command || modifiers.mac_cmd,
                        shift: modifiers.shift,
                        alt: modifiers.alt,
                    });
                    continue;
                }

                if !has_cmd && has_paired_text_ahead(events, idx) {
                    continue;
                }

                if let Some(name) = fallback_key_name(*key, modifiers.shift) {
                    out.push(KeyEvent {
                        key: name,
                        ctrl: modifiers.ctrl || modifiers.command || modifiers.mac_cmd,
                        shift: modifiers.shift,
                        alt: modifiers.alt,
                    });
                }
            }
            egui::Event::Text(text) => {
                let has_cmd = active_mods.ctrl
                    || active_mods.alt
                    || active_mods.command
                    || active_mods.mac_cmd;
                if has_cmd {
                    continue;
                }
                for ch in text.chars().filter(|c| !c.is_control()) {
                    out.push(KeyEvent {
                        key: ch.to_string(),
                        ctrl: false,
                        shift: ch.is_ascii_uppercase(),
                        alt: false,
                    });
                }
            }
            _ => {}
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mods(ctrl: bool, shift: bool, alt: bool) -> Modifiers {
        Modifiers {
            alt,
            ctrl,
            shift,
            mac_cmd: false,
            command: ctrl,
        }
    }

    #[test]
    fn translate_egui_events_deduplicates_paired_text_and_supports_shifted_punctuation() {
        let events = vec![
            egui::Event::Key {
                key: Key::Semicolon,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: mods(false, true, false),
            },
            egui::Event::Text(":".to_string()),
            egui::Event::Key {
                key: Key::Equals,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: mods(false, true, false),
            },
            egui::Event::Text("+".to_string()),
            egui::Event::Key {
                key: Key::Space,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::NONE,
            },
            egui::Event::Text(" ".to_string()),
            egui::Event::Key {
                key: Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::NONE,
            },
        ];

        let translated = translate_egui_events(&events, Modifiers::NONE);
        assert_eq!(
            translated,
            vec![
                KeyEvent {
                    key: ":".to_string(),
                    ctrl: false,
                    shift: false,
                    alt: false,
                },
                KeyEvent {
                    key: "+".to_string(),
                    ctrl: false,
                    shift: false,
                    alt: false,
                },
                KeyEvent {
                    key: " ".to_string(),
                    ctrl: false,
                    shift: false,
                    alt: false,
                },
                KeyEvent {
                    key: "Enter".to_string(),
                    ctrl: false,
                    shift: false,
                    alt: false,
                },
            ]
        );
    }

    #[test]
    fn translate_egui_events_falls_back_when_key_has_no_text_event_and_respects_alt() {
        let events = vec![
            egui::Event::Key {
                key: Key::Space,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::NONE,
            },
            egui::Event::Key {
                key: Key::ArrowLeft,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::NONE,
            },
            egui::Event::Key {
                key: Key::X,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: mods(false, false, true),
            },
            egui::Event::Text("x".to_string()),
        ];

        let translated = translate_egui_events(&events, Modifiers::NONE);
        assert_eq!(
            translated,
            vec![
                KeyEvent {
                    key: " ".to_string(),
                    ctrl: false,
                    shift: false,
                    alt: false,
                },
                KeyEvent {
                    key: "Left".to_string(),
                    ctrl: false,
                    shift: false,
                    alt: false,
                },
                KeyEvent {
                    key: "x".to_string(),
                    ctrl: false,
                    shift: false,
                    alt: true,
                },
            ]
        );
    }
}
