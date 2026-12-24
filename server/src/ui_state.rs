//! Per-player SDUI screen state store.
//!
//! Owns the authoritative UI state for mounted screens and emits
//! `UiMount`/`UiPatch`/`UiHide` messages when state changes. This keeps
//! state-diff logic out of gameplay code: callers mutate named paths and
//! only real changes go over the wire.

use std::collections::BTreeMap;

use bevy_ecs::prelude::*;
use exsolis_common::{PlayerId, ServerMessage, UiPatchOp, UiValue};

use crate::net::OutgoingPacket;

#[derive(Default)]
struct ScreenState {
    xml: String,
    state: UiValue,
}

/// Per-player mounted UI state.
#[derive(Resource, Default)]
pub struct UiStateStore {
    screens: BTreeMap<PlayerId, BTreeMap<String, ScreenState>>,
}

impl UiStateStore {
    pub fn mount(
        &mut self,
        outgoing: &mut MessageWriter<OutgoingPacket>,
        player_id: PlayerId,
        id: impl Into<String>,
        xml: impl Into<String>,
        state: UiValue,
    ) {
        let id = id.into();
        let xml = xml.into();
        outgoing.write(OutgoingPacket::to(
            player_id,
            ServerMessage::UiMount {
                id: id.clone(),
                xml: xml.clone(),
                state: state.clone(),
            },
        ));
        self.screens
            .entry(player_id)
            .or_default()
            .insert(id, ScreenState { xml, state });
    }

    /// Replace full state; emits `UiPatch Replace` only when changed.
    pub fn replace(
        &mut self,
        outgoing: &mut MessageWriter<OutgoingPacket>,
        player_id: PlayerId,
        id: &str,
        state: UiValue,
    ) -> bool {
        let Some(screen) = self.screens.get_mut(&player_id).and_then(|m| m.get_mut(id)) else {
            return false;
        };
        if screen.state == state {
            return false;
        }
        screen.state = state.clone();
        outgoing.write(OutgoingPacket::to(
            player_id,
            ServerMessage::UiPatch {
                id: id.to_owned(),
                patches: vec![UiPatchOp::Replace { state }],
            },
        ));
        true
    }

    /// Patch top-level object keys with Set/Remove where possible.
    /// Falls back to Replace for non-object states.
    pub fn patch_object(
        &mut self,
        outgoing: &mut MessageWriter<OutgoingPacket>,
        player_id: PlayerId,
        id: &str,
        state: UiValue,
    ) -> bool {
        let Some(old) = self.get(player_id, id).cloned() else {
            return false;
        };
        if old == state {
            return false;
        }
        let (UiValue::Map(old_map), UiValue::Map(new_map)) = (&old, &state) else {
            return self.replace(outgoing, player_id, id, state);
        };

        let mut changed = false;
        let keys: Vec<String> = new_map.keys().cloned().collect();
        for k in keys {
            let Some(new_v) = new_map.get(&k) else {
                continue;
            };
            let old_v = old_map.get(&k);
            // One-level array diff: emit per-index Set when arrays same length.
            if let (Some(UiValue::Array(old_arr)), UiValue::Array(new_arr)) = (old_v, new_v) {
                if old_arr.len() == new_arr.len() {
                    for (i, (ov, nv)) in old_arr.iter().zip(new_arr.iter()).enumerate() {
                        if ov != nv {
                            let path = format!("{k}.{i}");
                            if self.set_path(outgoing, player_id, id, &path, nv.clone()) {
                                changed = true;
                            }
                        }
                    }
                    continue;
                }
            }
            if self.set_path(outgoing, player_id, id, &k, new_v.clone()) {
                changed = true;
            }
        }
        let removed: Vec<String> = old_map
            .keys()
            .filter(|k| !new_map.contains_key(*k))
            .cloned()
            .collect();
        for k in removed {
            if self.remove_path(outgoing, player_id, id, &k) {
                changed = true;
            }
        }
        // If nothing emitted due to some edge case, still ensure state is in sync.
        if !changed {
            if let Some(screen) = self.screens.get_mut(&player_id).and_then(|m| m.get_mut(id)) {
                screen.state = state;
            }
        }
        changed
    }

    /// Set a dotted path. Emits a `Set` patch only when the value changes.
    /// Creates missing intermediate objects.
    pub fn set_path(
        &mut self,
        outgoing: &mut MessageWriter<OutgoingPacket>,
        player_id: PlayerId,
        id: &str,
        path: &str,
        value: UiValue,
    ) -> bool {
        let Some(screen) = self.screens.get_mut(&player_id).and_then(|m| m.get_mut(id)) else {
            return false;
        };
        if get_path(&screen.state, path) == Some(&value) {
            return false;
        }
        set_path_value(&mut screen.state, path, value.clone());
        outgoing.write(OutgoingPacket::to(
            player_id,
            ServerMessage::UiPatch {
                id: id.to_owned(),
                patches: vec![UiPatchOp::Set {
                    path: path.to_owned(),
                    value,
                }],
            },
        ));
        true
    }

    /// Remove a dotted path. Emits `Remove` only when the path existed.
    pub fn remove_path(
        &mut self,
        outgoing: &mut MessageWriter<OutgoingPacket>,
        player_id: PlayerId,
        id: &str,
        path: &str,
    ) -> bool {
        let Some(screen) = self.screens.get_mut(&player_id).and_then(|m| m.get_mut(id)) else {
            return false;
        };
        if get_path(&screen.state, path).is_none() {
            return false;
        }
        remove_path_value(&mut screen.state, path);
        outgoing.write(OutgoingPacket::to(
            player_id,
            ServerMessage::UiPatch {
                id: id.to_owned(),
                patches: vec![UiPatchOp::Remove {
                    path: path.to_owned(),
                }],
            },
        ));
        true
    }

    pub fn hide(
        &mut self,
        outgoing: &mut MessageWriter<OutgoingPacket>,
        player_id: PlayerId,
        id: &str,
    ) {
        if let Some(screens) = self.screens.get_mut(&player_id) {
            screens.remove(id);
        }
        outgoing.write(OutgoingPacket::to(
            player_id,
            ServerMessage::UiHide { id: id.to_owned() },
        ));
    }

    pub fn is_open(&self, player_id: PlayerId, id: &str) -> bool {
        self.screens
            .get(&player_id)
            .is_some_and(|m| m.contains_key(id))
    }

    pub fn get(&self, player_id: PlayerId, id: &str) -> Option<&UiValue> {
        self.screens
            .get(&player_id)
            .and_then(|m| m.get(id))
            .map(|s| &s.state)
    }

    pub fn clear_player(&mut self, player_id: PlayerId) {
        self.screens.remove(&player_id);
    }
}

fn get_path<'a>(root: &'a UiValue, path: &str) -> Option<&'a UiValue> {
    if path.is_empty() {
        return Some(root);
    }
    let mut cur = root;
    for part in path.split('.') {
        match cur {
            UiValue::Map(m) => cur = m.get(part)?,
            UiValue::Array(a) => {
                let idx: usize = part.parse().ok()?;
                cur = a.get(idx)?;
            }
            _ => return None,
        }
    }
    Some(cur)
}

fn set_path_value(root: &mut UiValue, path: &str, value: UiValue) {
    if path.is_empty() {
        *root = value;
        return;
    }
    let parts: Vec<&str> = path.split('.').collect();
    let mut cur = root;
    for (i, part) in parts.iter().enumerate() {
        let last = i + 1 == parts.len();
        if last {
            match cur {
                UiValue::Map(m) => {
                    m.insert((*part).to_owned(), value);
                }
                UiValue::Array(a) => {
                    if let Ok(idx) = part.parse::<usize>() {
                        if idx < a.len() {
                            a[idx] = value;
                        } else if idx == a.len() {
                            a.push(value);
                        } else {
                            // out of range: ignore rather than panic
                        }
                    }
                }
                _ => {
                    // replace non-container with object then set
                    let mut m = BTreeMap::new();
                    m.insert((*part).to_owned(), value);
                    *cur = UiValue::Map(m);
                }
            }
            return;
        }

        let next_is_index = parts[i + 1].parse::<usize>().is_ok();
        // Ensure current is a container
        let need_replace = match cur {
            UiValue::Map(_) | UiValue::Array(_) => false,
            _ => true,
        };
        if need_replace {
            *cur = if next_is_index {
                UiValue::Array(Vec::new())
            } else {
                UiValue::Map(BTreeMap::new())
            };
        }

        match cur {
            UiValue::Map(m) => {
                if !m.contains_key(*part) {
                    m.insert(
                        (*part).to_owned(),
                        if next_is_index {
                            UiValue::Array(Vec::new())
                        } else {
                            UiValue::Map(BTreeMap::new())
                        },
                    );
                }
                // Need to navigate into child; borrowck requires a second lookup.
                cur = m.get_mut(*part).unwrap();
            }
            UiValue::Array(a) => {
                if let Ok(idx) = part.parse::<usize>() {
                    while a.len() <= idx {
                        a.push(UiValue::Null);
                    }
                    if matches!(a[idx], UiValue::Null) {
                        a[idx] = if next_is_index {
                            UiValue::Array(Vec::new())
                        } else {
                            UiValue::Map(BTreeMap::new())
                        };
                    }
                    cur = &mut a[idx];
                } else {
                    return;
                }
            }
            _ => return,
        }
    }
}

fn remove_path_value(root: &mut UiValue, path: &str) {
    if path.is_empty() {
        *root = UiValue::Null;
        return;
    }
    let parts: Vec<&str> = path.split('.').collect();
    if parts.len() == 1 {
        match root {
            UiValue::Map(m) => {
                m.remove(parts[0]);
            }
            UiValue::Array(a) => {
                if let Ok(idx) = parts[0].parse::<usize>() {
                    if idx < a.len() {
                        a.remove(idx);
                    }
                }
            }
            _ => {}
        }
        return;
    }
    let parent_path = parts[..parts.len() - 1].join(".");
    if let Some(parent) = get_path_mut(root, &parent_path) {
        let last = *parts.last().unwrap();
        match parent {
            UiValue::Map(m) => {
                m.remove(last);
            }
            UiValue::Array(a) => {
                if let Ok(idx) = last.parse::<usize>() {
                    if idx < a.len() {
                        a.remove(idx);
                    }
                }
            }
            _ => {}
        }
    }
}

fn get_path_mut<'a>(root: &'a mut UiValue, path: &str) -> Option<&'a mut UiValue> {
    if path.is_empty() {
        return Some(root);
    }
    let mut cur = root;
    for part in path.split('.') {
        match cur {
            UiValue::Map(m) => cur = m.get_mut(part)?,
            UiValue::Array(a) => {
                let idx: usize = part.parse().ok()?;
                cur = a.get_mut(idx)?;
            }
            _ => return None,
        }
    }
    Some(cur)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_path_creates_objects() {
        let mut root = UiValue::object();
        set_path_value(&mut root, "a.b", UiValue::from(1i32));
        assert_eq!(get_path(&root, "a.b"), Some(&UiValue::from(1i32)));
    }

    #[test]
    fn remove_path_removes() {
        let mut root = UiValue::object();
        set_path_value(&mut root, "a", UiValue::from(1i32));
        remove_path_value(&mut root, "a");
        assert_eq!(get_path(&root, "a"), None);
    }
}
