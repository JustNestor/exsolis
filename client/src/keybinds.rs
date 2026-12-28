use bevy_app::prelude::*;
use bevy_ecs::prelude::*;
use bevy_input::ButtonInput;
use bevy_input::keyboard::KeyCode;
use exsolis_common::{ClientMessage, KeybindState, ServerMessage};
use rustc_hash::FxHashMap as HashMap;

#[derive(Clone, Debug)]
pub struct KeybindEntry {
    pub id: String,
    pub bound_key: KeyCode,
    pub default_key: KeyCode,
    pub description: String,
    pub category: String,
}

#[derive(Resource, Default)]
pub struct KeybindRegistry {
    pub binds: HashMap<String, KeybindEntry>,
    /// Local user remappings stored locally ("namespace:action" -> KeyCode)
    pub local_overrides: HashMap<String, KeyCode>,
}

pub struct KeybindPlugin;

impl Plugin for KeybindPlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<KeybindRegistry>().add_systems(
            Update,
            (handle_incoming_keybind_registration, process_keybind_input)
                .chain()
                .in_set(crate::net::GameplaySet),
        );
    }
}

fn parse_keycode(name: &str) -> Option<KeyCode> {
    // Mods register by `KeyCode` variant name (e.g. "KeyV", "Space"); anything
    // unmapped is dropped by the caller, so keep this list exhaustive for the
    // common cases instead of growing it one key at a time.
    Some(match name {
        "KeyA" => KeyCode::KeyA,
        "KeyB" => KeyCode::KeyB,
        "KeyC" => KeyCode::KeyC,
        "KeyD" => KeyCode::KeyD,
        "KeyE" => KeyCode::KeyE,
        "KeyF" => KeyCode::KeyF,
        "KeyG" => KeyCode::KeyG,
        "KeyH" => KeyCode::KeyH,
        "KeyI" => KeyCode::KeyI,
        "KeyJ" => KeyCode::KeyJ,
        "KeyK" => KeyCode::KeyK,
        "KeyL" => KeyCode::KeyL,
        "KeyM" => KeyCode::KeyM,
        "KeyN" => KeyCode::KeyN,
        "KeyO" => KeyCode::KeyO,
        "KeyP" => KeyCode::KeyP,
        "KeyQ" => KeyCode::KeyQ,
        "KeyR" => KeyCode::KeyR,
        "KeyS" => KeyCode::KeyS,
        "KeyT" => KeyCode::KeyT,
        "KeyU" => KeyCode::KeyU,
        "KeyV" => KeyCode::KeyV,
        "KeyW" => KeyCode::KeyW,
        "KeyX" => KeyCode::KeyX,
        "KeyY" => KeyCode::KeyY,
        "KeyZ" => KeyCode::KeyZ,
        "Digit0" => KeyCode::Digit0,
        "Digit1" => KeyCode::Digit1,
        "Digit2" => KeyCode::Digit2,
        "Digit3" => KeyCode::Digit3,
        "Digit4" => KeyCode::Digit4,
        "Digit5" => KeyCode::Digit5,
        "Digit6" => KeyCode::Digit6,
        "Digit7" => KeyCode::Digit7,
        "Digit8" => KeyCode::Digit8,
        "Digit9" => KeyCode::Digit9,
        "Space" => KeyCode::Space,
        "ShiftLeft" => KeyCode::ShiftLeft,
        "ShiftRight" => KeyCode::ShiftRight,
        "ControlLeft" => KeyCode::ControlLeft,
        "ControlRight" => KeyCode::ControlRight,
        "AltLeft" => KeyCode::AltLeft,
        "AltRight" => KeyCode::AltRight,
        "Enter" => KeyCode::Enter,
        "Escape" => KeyCode::Escape,
        "Tab" => KeyCode::Tab,
        "Backspace" => KeyCode::Backspace,
        "Delete" => KeyCode::Delete,
        "Insert" => KeyCode::Insert,
        "Home" => KeyCode::Home,
        "End" => KeyCode::End,
        "PageUp" => KeyCode::PageUp,
        "PageDown" => KeyCode::PageDown,
        "ArrowUp" => KeyCode::ArrowUp,
        "ArrowDown" => KeyCode::ArrowDown,
        "ArrowLeft" => KeyCode::ArrowLeft,
        "ArrowRight" => KeyCode::ArrowRight,
        "Minus" => KeyCode::Minus,
        "Equal" => KeyCode::Equal,
        "BracketLeft" => KeyCode::BracketLeft,
        "BracketRight" => KeyCode::BracketRight,
        "Semicolon" => KeyCode::Semicolon,
        "Quote" => KeyCode::Quote,
        "Comma" => KeyCode::Comma,
        "Period" => KeyCode::Period,
        "Slash" => KeyCode::Slash,
        "Backslash" => KeyCode::Backslash,
        "Backquote" => KeyCode::Backquote,
        "F1" => KeyCode::F1,
        "F2" => KeyCode::F2,
        "F3" => KeyCode::F3,
        "F4" => KeyCode::F4,
        "F5" => KeyCode::F5,
        "F6" => KeyCode::F6,
        "F7" => KeyCode::F7,
        "F8" => KeyCode::F8,
        "F9" => KeyCode::F9,
        "F10" => KeyCode::F10,
        "F11" => KeyCode::F11,
        "F12" => KeyCode::F12,
        _ => return None,
    })
}

fn handle_incoming_keybind_registration(
    mut incoming: MessageReader<crate::net::IncomingPacket>,
    mut registry: ResMut<KeybindRegistry>,
) {
    for packet in incoming.read() {
        if let ServerMessage::RegisterKeybind {
            id,
            default_key,
            description,
            category,
        } = &packet.0
        {
            let parsed_default = match parse_keycode(default_key) {
                Some(k) => Some(k),
                None => {
                    bevy_log::warn!(
                        target: "inventory.trace",
                        bind = %id,
                        key = %default_key,
                        "keybind registration dropped: unknown key name"
                    );
                    None
                }
            };
            if let Some(parsed_default) = parsed_default {
                let bound_key = registry
                    .local_overrides
                    .get(id)
                    .copied()
                    .unwrap_or(parsed_default);
                registry.binds.insert(
                    id.clone(),
                    KeybindEntry {
                        id: id.clone(),
                        bound_key,
                        default_key: parsed_default,
                        description: description.clone(),
                        category: category.clone(),
                    },
                );
            }
        }
    }
}

fn process_keybind_input(
    keys: Res<ButtonInput<KeyCode>>,
    registry: Res<KeybindRegistry>,
    mut outgoing: MessageWriter<crate::net::OutgoingPacket>,
    // Optional: add UI input focus check here
) {
    for entry in registry.binds.values() {
        if keys.just_pressed(entry.bound_key) {
            bevy_log::debug!(
                target: "inventory.trace",
                bind = %entry.id,
                state = "pressed",
                at_ms = exsolis_common::epoch_ms(),
                "keybind input detected"
            );
            outgoing.write(crate::net::OutgoingPacket::reliable(
                ClientMessage::KeybindAction {
                    id: entry.id.clone(),
                    state: KeybindState::Pressed,
                },
            ));
        } else if keys.just_released(entry.bound_key) {
            bevy_log::debug!(
                target: "inventory.trace",
                bind = %entry.id,
                state = "released",
                at_ms = exsolis_common::epoch_ms(),
                "keybind input detected"
            );
            outgoing.write(crate::net::OutgoingPacket::reliable(
                ClientMessage::KeybindAction {
                    id: entry.id.clone(),
                    state: KeybindState::Released,
                },
            ));
        }
    }
}
