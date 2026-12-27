//! Per-player SDUI screen state store.
//!
//! Owns the authoritative UI state for mounted screens and emits
//! `UiMount`/`UiPatch`/`UiHide` messages when state changes. This keeps
//! state-diff logic out of gameplay code: callers mutate named paths and
//! only real changes go over the wire.

use std::collections::BTreeMap;
use std::time::Instant;

use bevy_ecs::prelude::*;
use exsolis_common::{PlayerId, ServerMessage, UiPatchOp, UiValue};

use crate::net::OutgoingPacket;

/// Cap on retained screens per player (shown + hidden). Hidden screens are
/// kept so a remount with unchanged xml+state can dedup to `UiShow`; beyond
/// the cap the oldest hidden entry is evicted (its next mount is a full
/// `UiMount` again). The client itself only holds `UI_MAX_OPEN` open.
const MAX_RETAINED_SCREENS_PER_PLAYER: usize = 64;

#[derive(Default)]
struct ScreenState {
    xml: String,
    state: UiValue,
    /// False after `hide()`; the entry is retained for `UiShow` dedup.
    shown: bool,
    /// A patch changed state while hidden. The client's cached copy is
    /// stale, so the next mount must be a full `UiMount`, not `UiShow`.
    dirty_while_hidden: bool,
}

fn ui_value_stats(value: &UiValue) -> (usize, usize, usize) {
    // (nodes, arrays, maps)
    match value {
        UiValue::Array(items) => {
            let mut nodes = 1usize;
            let mut arrays = 1usize;
            let mut maps = 0usize;
            for item in items {
                let (n, a, m) = ui_value_stats(item);
                nodes += n;
                arrays += a;
                maps += m;
            }
            (nodes, arrays, maps)
        }
        UiValue::Map(items) => {
            let mut nodes = 1usize;
            let mut arrays = 0usize;
            let mut maps = 1usize;
            for item in items.values() {
                let (n, a, m) = ui_value_stats(item);
                nodes += n;
                arrays += a;
                maps += m;
            }
            (nodes, arrays, maps)
        }
        _ => (1, 0, 0),
    }
}

/// Per-player mounted UI state.
#[derive(Resource, Default)]
pub struct UiStateStore {
    screens: BTreeMap<PlayerId, BTreeMap<String, ScreenState>>,
}

impl UiStateStore {
    /// Apply one logical patch batch and emit one packet containing only
    /// operations that changed the authoritative state.
    pub fn apply_patches(
        &mut self,
        outgoing: &mut MessageWriter<OutgoingPacket>,
        player_id: PlayerId,
        id: &str,
        patches: Vec<UiPatchOp>,
    ) -> bool {
        let Some(screen) = self.screens.get_mut(&player_id).and_then(|m| m.get_mut(id)) else {
            return false;
        };
        let mut changed = Vec::with_capacity(patches.len());
        for patch in patches {
            match &patch {
                UiPatchOp::Set { path, value } => {
                    if get_path(&screen.state, path) == Some(value) {
                        continue;
                    }
                    set_path_value(&mut screen.state, path, value.clone());
                    changed.push(patch);
                }
                UiPatchOp::Remove { path } => {
                    if get_path(&screen.state, path).is_none() {
                        continue;
                    }
                    remove_path_value(&mut screen.state, path);
                    changed.push(patch);
                }
                UiPatchOp::Replace { state } => {
                    if screen.state == *state {
                        continue;
                    }
                    screen.state = state.clone();
                    changed.push(patch);
                }
                _ => {}
            }
        }
        if changed.is_empty() {
            return false;
        }
        if !screen.shown {
            screen.dirty_while_hidden = true;
        }
        outgoing.write(OutgoingPacket::to(
            player_id,
            ServerMessage::UiPatch {
                id: id.to_owned(),
                patches: changed,
            },
        ));
        true
    }

    pub fn mount(
        &mut self,
        outgoing: &mut MessageWriter<OutgoingPacket>,
        player_id: PlayerId,
        id: impl Into<String>,
        xml: impl Into<String>,
        state: UiValue,
    ) {
        let mount_started = Instant::now();
        let id = id.into();
        let xml = xml.into();
        // UiShow dedup: this player already has this exact screen (xml +
        // state), it is currently hidden, and nothing patched it while
        // hidden — the client's cached copy is still valid, so resend only
        // the show signal instead of the full (potentially huge) state.
        let show_dedup = self
            .screens
            .get(&player_id)
            .and_then(|m| m.get(&id))
            .is_some_and(|s| {
                !s.shown && !s.dirty_while_hidden && s.xml == xml && s.state == state
            });
        let (state_nodes, state_arrays, state_maps) = ui_value_stats(&state);
        let xml_bytes = xml.len();
        tracing::info!(
            target: "ui.perf",
            player = ?player_id,
            screen = %id,
            xml_bytes,
            state_nodes,
            state_arrays,
            state_maps,
            show_dedup,
            elapsed_ms = mount_started.elapsed().as_secs_f64() * 1000.0,
            at_ms = exsolis_common::epoch_ms(),
            "UiStateStore mount"
        );
        if show_dedup {
            if let Some(screen) = self
                .screens
                .get_mut(&player_id)
                .and_then(|m| m.get_mut(&id))
            {
                screen.shown = true;
            }
            outgoing.write(OutgoingPacket::to(
                player_id,
                ServerMessage::UiShow { id },
            ));
            return;
        }
        outgoing.write(OutgoingPacket::to(
            player_id,
            ServerMessage::UiMount {
                id: id.clone(),
                xml: xml.clone(),
                state: state.clone(),
            },
        ));
        let screens = self.screens.entry(player_id).or_default();
        if !screens.contains_key(&id) && screens.len() >= MAX_RETAINED_SCREENS_PER_PLAYER {
            if let Some(oldest_hidden) = screens
                .iter()
                .find(|(_, s)| !s.shown)
                .map(|(k, _)| k.clone())
            {
                screens.remove(&oldest_hidden);
            }
        }
        screens.insert(
            id,
            ScreenState {
                xml,
                state,
                shown: true,
                dirty_while_hidden: false,
            },
        );
    }

    /// Resend the full `UiMount` for a retained screen (answer to a client
    /// `UiResyncRequest` after a `UiShow` it had no cached copy for).
    /// Returns false when the store has no such screen.
    pub fn resync(
        &mut self,
        outgoing: &mut MessageWriter<OutgoingPacket>,
        player_id: PlayerId,
        id: &str,
    ) -> bool {
        let Some(screen) = self
            .screens
            .get_mut(&player_id)
            .and_then(|m| m.get_mut(id))
        else {
            return false;
        };
        let xml = screen.xml.clone();
        let state = screen.state.clone();
        screen.shown = true;
        screen.dirty_while_hidden = false;
        outgoing.write(OutgoingPacket::to(
            player_id,
            ServerMessage::UiMount {
                id: id.to_owned(),
                xml,
                state,
            },
        ));
        true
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
            tracing::debug!(
                target: "ui.perf",
                player = ?player_id,
                screen = %id,
                changed = false,
                patch_count = 0usize,
                "UiStateStore replace skipped"
            );
            return false;
        }
        let (state_nodes, state_arrays, state_maps) = ui_value_stats(&state);
        screen.state = state.clone();
        if !screen.shown {
            screen.dirty_while_hidden = true;
        }
        outgoing.write(OutgoingPacket::to(
            player_id,
            ServerMessage::UiPatch {
                id: id.to_owned(),
                patches: vec![UiPatchOp::Replace { state }],
            },
        ));
        tracing::debug!(
            target: "ui.perf",
            player = ?player_id,
            screen = %id,
            changed = true,
            patch_count = 1usize,
            patch_kind = "replace",
            state_nodes,
            state_arrays,
            state_maps,
            "UiStateStore replace"
        );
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
        let _span =
            tracing::debug_span!("ui.patch_object", player = ?player_id, screen = %id).entered();
        let started = Instant::now();
        let Some(old) = self.get(player_id, id).cloned() else {
            return false;
        };
        if old == state {
            tracing::debug!(
                target: "ui.perf",
                player = ?player_id,
                screen = %id,
                changed = false,
                patch_count = 0usize,
                elapsed_ms = started.elapsed().as_secs_f64() * 1000.0,
                "UiStateStore patch_object skipped"
            );
            return false;
        }
        let (UiValue::Map(old_map), UiValue::Map(new_map)) = (&old, &state) else {
            return self.replace(outgoing, player_id, id, state);
        };

        let mut changed = false;
        let mut emitted_patches: usize = 0;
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
                                emitted_patches += 1;
                            }
                        }
                    }
                    continue;
                }
            }
            if self.set_path(outgoing, player_id, id, &k, new_v.clone()) {
                changed = true;
                emitted_patches += 1;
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
                emitted_patches += 1;
            }
        }
        // If nothing emitted due to some edge case, still ensure state is in sync.
        if !changed {
            if let Some(screen) = self.screens.get_mut(&player_id).and_then(|m| m.get_mut(id)) {
                screen.state = state;
                if !screen.shown {
                    // Mutated without going over the wire: cached client copy
                    // (if any) is now stale.
                    screen.dirty_while_hidden = true;
                }
            }
        }
        tracing::debug!(
            target: "ui.perf",
            player = ?player_id,
            screen = %id,
            changed,
            emitted_patches,
            elapsed_ms = started.elapsed().as_secs_f64() * 1000.0,
            "UiStateStore patch_object"
        );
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
        if !screen.shown {
            screen.dirty_while_hidden = true;
        }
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
        if !screen.shown {
            screen.dirty_while_hidden = true;
        }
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
        // Retain the entry (marked hidden) so a later identical mount can
        // dedup to `UiShow`; `clear_player`/the retained cap bound growth.
        if let Some(screen) = self
            .screens
            .get_mut(&player_id)
            .and_then(|m| m.get_mut(id))
        {
            screen.shown = false;
        }
        outgoing.write(OutgoingPacket::to(
            player_id,
            ServerMessage::UiHide { id: id.to_owned() },
        ));
    }

    pub fn is_open(&self, player_id: PlayerId, id: &str) -> bool {
        self.screens
            .get(&player_id)
            .and_then(|m| m.get(id))
            .is_some_and(|s| s.shown)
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

    pub fn open_screen_ids(&self, player_id: PlayerId) -> Vec<String> {
        self.screens
            .get(&player_id)
            .map(|m| {
                m.iter()
                    .filter(|(_, s)| s.shown)
                    .map(|(id, _)| id.clone())
                    .collect()
            })
            .unwrap_or_default()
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

    #[test]
    fn baseline_2000_creative_items_state_metrics() {
        // Synthetic measurement for exsolis-4o2.1 acceptance: 2000+ items.
        // Not a perf assertion (env-dependent); prints baseline numbers for handoff.
        use std::collections::BTreeMap;
        use std::time::Instant;

        let started = Instant::now();
        let mut creative = Vec::new();
        for row_i in 0..223usize {
            // 223*9 = 2007 items
            let mut cells = Vec::new();
            for col in 0..9usize {
                let idx = row_i * 9 + col;
                let mut cell = BTreeMap::new();
                cell.insert(
                    "name".to_string(),
                    UiValue::from(format!("exsolis:block_{idx}")),
                );
                cell.insert(
                    "img".to_string(),
                    UiValue::from(format!("block#exsolis:block_{idx}")),
                );
                cells.push(UiValue::Map(cell));
            }
            let mut row = BTreeMap::new();
            row.insert("i".to_string(), UiValue::from(row_i as i64));
            row.insert("cells".to_string(), UiValue::Array(cells));
            creative.push(UiValue::Map(row));
        }
        let mut slots = Vec::new();
        for i in 9..36usize {
            let mut entry = BTreeMap::new();
            entry.insert("index".to_string(), UiValue::from(i as i64));
            entry.insert("item".to_string(), UiValue::Null);
            slots.push(UiValue::Map(entry));
        }
        let mut slots2 = Vec::new();
        for i in 0..9usize {
            let mut entry = BTreeMap::new();
            entry.insert("index".to_string(), UiValue::from(i as i64));
            entry.insert("item".to_string(), UiValue::Null);
            entry.insert("selected_bg".to_string(), UiValue::from("#777777"));
            slots2.push(UiValue::Map(entry));
        }
        let mut root = BTreeMap::new();
        root.insert("title".to_string(), UiValue::from("Inventory"));
        root.insert("slots".to_string(), UiValue::Array(slots));
        root.insert("slots2".to_string(), UiValue::Array(slots2));
        root.insert("selected".to_string(), UiValue::from(0i64));
        root.insert("held_item".to_string(), UiValue::Null);
        root.insert("creative".to_string(), UiValue::Array(creative));
        let state = UiValue::Map(root);
        let build_ms = started.elapsed().as_secs_f64() * 1000.0;
        let (nodes, arrays, maps) = ui_value_stats(&state);
        let json = serde_json::to_string(&state).unwrap();
        let bincode = bincode::serialize(&exsolis_common::ServerMessage::UiMount {
            id: "inv".to_string(),
            xml: "<div/>".to_string(),
            state: state.clone(),
        })
        .unwrap();
        eprintln!(
            "[4o2.1 baseline] creative_items=2007 rows=223 build_ms={build_ms:.3} ui_nodes={nodes} arrays={arrays} maps={maps} json_bytes={} bincode_mount_bytes={}",
            json.len(),
            bincode.len()
        );
        assert!(nodes > 2000, "expected 2000+ nodes, got {nodes}");
        assert!(json.len() > 100_000, "expected large JSON payload");
    }

    #[derive(Resource)]
    struct TestPhase(u8);

    #[derive(Resource, Default)]
    struct TestLog(Vec<String>);

    fn test_state(title: &str) -> UiValue {
        let mut m = BTreeMap::new();
        m.insert("title".to_string(), UiValue::from(title));
        UiValue::Map(m)
    }

    fn drive_store(
        mut store: ResMut<UiStateStore>,
        mut out: MessageWriter<OutgoingPacket>,
        phase: Res<TestPhase>,
        mut log: ResMut<TestLog>,
    ) {
        match phase.0 {
            1 => store.mount(&mut out, 7, "inv", "<div/>", test_state("Inv")),
            2 => store.hide(&mut out, 7, "inv"),
            3 => store.mount(&mut out, 7, "inv", "<div/>", test_state("Inv")),
            4 => store.hide(&mut out, 7, "inv"),
            5 => {
                store.apply_patches(
                    &mut out,
                    7,
                    "inv",
                    vec![UiPatchOp::Set {
                        path: "title".to_owned(),
                        value: UiValue::from("Changed"),
                    }],
                );
            }
            6 => store.mount(&mut out, 7, "inv", "<div/>", test_state("Changed")),
            7 => {
                let ok = store.resync(&mut out, 7, "inv");
                log.0.push(format!("resync-known={ok}"));
            }
            8 => {
                let ok = store.resync(&mut out, 7, "nope");
                log.0.push(format!("resync-unknown={ok}"));
            }
            _ => {}
        }
        log.0.push(format!("is_open={}", store.is_open(7, "inv")));
    }

    #[test]
    fn remount_unchanged_while_hidden_dedups_to_ui_show() {
        use bevy_app::{App, Update};
        use bevy_ecs::message::Messages;

        let mut app = App::new();
        app.add_message::<OutgoingPacket>()
            .init_resource::<UiStateStore>()
            .insert_resource(TestPhase(0))
            .init_resource::<TestLog>()
            .add_systems(Update, drive_store);

        let drain_kinds = |app: &mut App| -> Vec<&'static str> {
            app.world_mut()
                .resource_mut::<Messages<OutgoingPacket>>()
                .drain()
                .map(|p| match p.payload {
                    crate::net::Payload::Msg(ServerMessage::UiMount { .. }) => "mount",
                    crate::net::Payload::Msg(ServerMessage::UiShow { .. }) => "show",
                    crate::net::Payload::Msg(ServerMessage::UiHide { .. }) => "hide",
                    crate::net::Payload::Msg(ServerMessage::UiPatch { .. }) => "patch",
                    _ => "other",
                })
                .collect()
        };
        let phase = |app: &mut App, n: u8| {
            app.world_mut().resource_mut::<TestPhase>().0 = n;
            app.update();
        };

        phase(&mut app, 1);
        assert_eq!(drain_kinds(&mut app), vec!["mount"]);
        phase(&mut app, 2);
        assert_eq!(drain_kinds(&mut app), vec!["hide"]);
        // Identical remount while hidden -> UiShow, no state resend.
        phase(&mut app, 3);
        assert_eq!(drain_kinds(&mut app), vec!["show"]);
        phase(&mut app, 4);
        assert_eq!(drain_kinds(&mut app), vec!["hide"]);
        // Patch while hidden dirties the cached copy...
        phase(&mut app, 5);
        assert_eq!(drain_kinds(&mut app), vec!["patch"]);
        // ...so even a mount matching the patched store state is a full UiMount.
        phase(&mut app, 6);
        assert_eq!(drain_kinds(&mut app), vec!["mount"]);
        // Resync of a known screen emits a full mount; unknown is a no-op.
        phase(&mut app, 7);
        assert_eq!(drain_kinds(&mut app), vec!["mount"]);
        phase(&mut app, 8);
        assert!(drain_kinds(&mut app).is_empty());

        let log = app.world().resource::<TestLog>().0.join(" ");
        assert!(log.contains("resync-known=true"), "{log}");
        assert!(log.contains("resync-unknown=false"), "{log}");
    }
}
