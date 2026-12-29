//! Server-side handling of client-reported SDUI interactions.
//!
//! Mirrors `interaction.rs`'s shape (as seen from `events.rs`): a
//! `dispatch_incoming` match arm turns the raw `ClientMessage` into a
//! `*Requested*` `Message`, and a system here owns everything downstream
//! of that. `UiActionRequested` / `UiDragRequested` are deliberately NOT
//! "the mod's problem to validate" — every field the client controls
//! (`ui_id`, `element_id`, `action`, `data`) is untrusted per the
//! doc-comments on `ClientMessage::UiAction`/`UiDrag` in `lib.rs`, and a
//! bug in a mod script must never be the only thing standing between a
//! malformed/spoofed packet and a scripting-layer crash. So the checks
//! that don't need any modding-specific knowledge — length limits, "is
//! this ui_id actually open for this player", "is this the reserved
//! `client:close` action" — happen here, in Rust, before a mod ever sees
//! the event. What a mod does in response (unlock a chest, move an item,
//! deny an interaction) is out of scope for this module entirely.
//!
//! This module owns generic SDUI transport/validation primitives only.
//! Game-specific screens/HUD flows (inventory/creative/hotbar) belong to
//! mods/scripts.

use bevy_app::prelude::*;
use bevy_ecs::prelude::*;
use bevy_log::warn;
use rustc_hash::FxHashMap as HashMap;

use exsolis_common::{PlayerId, UI_DRAG_MAX_ID_LEN, UI_MAX_ACTION_LEN, UI_MAX_ID_LEN, UI_MAX_OPEN};

use crate::message_intercept::{Final, IMessageAppExt, IMessageReader, IMessageWriter};
use crate::net::{GameplaySet, IncomingPacket, OutgoingPacket};

pub struct UiPlugin;

impl Plugin for UiPlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<OpenScreens>()
            .init_resource::<crate::ui_state::UiStateStore>()
            .add_systems(Update, dispatch_ui_packets.in_set(GameplaySet))
            // Needs to observe this frame's UiMount/UiHide traffic
            // (queued by script drain) before net::flush_outgoing drains
            // the same queue.
            .add_systems(
                Update,
                track_open_screens
                    .after(crate::ts_backend::ts_drain_system)
                    .before(crate::net::flush_outgoing),
            );

        app.add_imessage::<UiActionRequested>()
            .in_schedule(Update)
            .after(dispatch_ui_packets)
            .in_set(GameplaySet)
            .build()
            .expect("UiActionRequested dispatcher should install");
        app.add_imessage::<UiDragRequested>()
            .in_schedule(Update)
            .after(dispatch_ui_packets)
            .in_set(GameplaySet)
            .build()
            .expect("UiDragRequested dispatcher should install");
        app.add_imessage::<UiResyncRequested>()
            .in_schedule(Update)
            .after(dispatch_ui_packets)
            .in_set(GameplaySet)
            .build()
            .expect("UiResyncRequested dispatcher should install");
        app.add_imessage_system(handle_ui_resync)
            .expect("UiResyncRequested handler should register");
        app.add_imessage_system(clear_player_ui_state)
            .expect("PlayerLeaved UI cleanup handler should register");
    }
}

/// A validated `UiAction`, ready for a mod's `on("ui_action", ...)`
/// handler. Reaching a mod at all already means: the ids were within
/// length limits, the screen was actually open for this player per the
/// server's own bookkeeping, and it wasn't the reserved `client:close`
/// (which never leaves the client, see `events.rs::CLIENT_CLOSE` on the
/// client side — but see the note in `dispatch_ui_packets` about why the
/// server still can't fully trust that).
#[derive(tesjit_schema::IMessage, Debug, Clone)]
pub struct UiActionRequested {
    pub player_id: PlayerId,
    pub ui_id: String,
    pub element_id: String,
    pub action: String,
    pub data: Option<String>,
}

/// A validated `UiDrag`. Same trust boundary as above, plus: `source_id`
/// and `target_id` both passed length checks and neither is empty. This
/// does NOT mean the drag is semantically legal (that a slot with that id
/// exists, that the player owns it, that the item fits) — only that it's
/// well-formed enough to be worth a mod's attention. All of that
/// remaining validation belongs to whatever owns slot semantics in
/// modding space.
#[derive(tesjit_schema::IMessage, Debug, Clone)]
#[allow(dead_code)]
pub struct UiDragRequested {
    pub player_id: PlayerId,
    pub ui_id: String,
    pub source_id: String,
    pub target_id: String,
    pub data: Option<String>,
}

/// The client received `UiShow` for a screen it has no cached copy of and
/// asks for the full mount again. Length-validated in
/// `dispatch_ui_packets`; existence is checked against `UiStateStore` in
/// `handle_ui_resync` (a resync for a screen the store never had is a
/// no-op, so a forged packet can at most bounce one full mount the server
/// already sent this player).
#[derive(tesjit_schema::IMessage, Debug, Clone)]
pub struct UiResyncRequested {
    pub player_id: PlayerId,
    pub ui_id: String,
}

/// Which `ui_id`s the server believes are open for which players, purely
/// from watching outbound `UiMount`/`UiHide` traffic (see
/// `track_open_screens`). This is bookkeeping, not authority over what a
/// mod is allowed to show — it exists only so `dispatch_ui_packets` can
/// reject a `UiAction`/`UiDrag` for a screen the server never told this
/// client about (a spoofed or stale `ui_id`) without needing to ask
/// scripting's own state.
#[derive(Resource, Default)]
pub struct OpenScreens {
    /// player_id -> set of ui_ids currently shown to them.
    open: HashMap<PlayerId, std::collections::HashSet<String>>,
}

impl OpenScreens {
    pub fn is_open(&self, player_id: PlayerId, ui_id: &str) -> bool {
        self.open
            .get(&player_id)
            .is_some_and(|set| set.contains(ui_id))
    }

    fn mark_open(&mut self, player_id: PlayerId, ui_id: &str) {
        let set = self.open.entry(player_id).or_default();
        if set.len() >= UI_MAX_OPEN && !set.contains(ui_id) {
            // Same cap the client enforces on itself (`UiManager::show`);
            // mirroring it here means a mod that leaks `UiMount`s without
            // matching `UiHide`s can't grow this unboundedly for a
            // long-connected player. The client would already be
            // rejecting the (UI_MAX_OPEN + 1)th screen on its own side,
            // so this doesn't change real behavior — it just keeps our
            // bookkeeping from drifting from what the client will
            // actually have mounted.
            warn!("ui: {player_id} has {UI_MAX_OPEN}+ screens tracked open, not tracking more");
            return;
        }
        set.insert(ui_id.to_owned());
    }

    fn mark_closed(&mut self, player_id: PlayerId, ui_id: &str) {
        if let Some(set) = self.open.get_mut(&player_id) {
            set.remove(ui_id);
        }
    }

    fn clear_player(&mut self, player_id: PlayerId) {
        self.open.remove(&player_id);
    }
}

/// Watches outgoing `UiMount`/`UiHide` (however they were queued — a mod's
/// `api.send`, a future non-mod system, anything going through
/// `OutgoingPacket`) so `OpenScreens` stays truthful without every call
/// site that shows UI having to remember to also update it. `OutgoingPacket`
/// supports multiple independent `MessageReader`s (same guarantee
/// `net.rs`'s own module doc relies on), so reading it here doesn't
/// interfere with `flush_outgoing`'s own drain of the same queue — see
/// `UiPlugin::build` for why this system is explicitly ordered between
/// `drain_script_requests` (the producer) and `flush_outgoing` (the other
/// consumer) rather than left to transitive ordering.
fn track_open_screens(
    mut outgoing: MessageReader<crate::net::OutgoingPacket>,
    mut screens: ResMut<OpenScreens>,
) {
    use crate::net::{Payload, SendTarget};
    use exsolis_common::ServerMessage;

    for packet in outgoing.read() {
        let Payload::Msg(msg) = &packet.payload else {
            continue;
        };
        let (id, opening) = match msg {
            ServerMessage::UiMount { id, .. } => (id, true),
            ServerMessage::UiShow { id, .. } => (id, true),
            ServerMessage::UiHide { id } => (id, false),
            ServerMessage::UiPatch { .. } => continue,
            _ => continue,
        };
        match packet.target {
            SendTarget::One(player_id) => {
                if opening {
                    screens.mark_open(player_id, id);
                } else {
                    screens.mark_closed(player_id, id);
                }
            }
            // Broadcast UiMount/UiHide would need every connected player_id.
            SendTarget::All | SendTarget::AllExcept(_) => {
                warn!(
                    "ui: broadcast UiMount/UiHide isn't tracked by OpenScreens yet, \
                     UiAction/UiDrag validation may reject it incorrectly"
                );
            }
        }
    }
}

fn clear_player_ui_state(
    mut disconnects: IMessageReader<crate::events::PlayerLeaved, Final>,
    mut screens: ResMut<OpenScreens>,
    mut ui_state: ResMut<crate::ui_state::UiStateStore>,
) {
    for leave in &mut disconnects {
        screens.clear_player(leave.payload().0);
        ui_state.clear_player(leave.payload().0);
    }
}

/// Turns `ClientMessage::UiAction`/`UiDrag` into their `*Requested`
/// counterparts, after the checks that don't need modding-specific
/// knowledge. This is a SEPARATE system from `events::dispatch_incoming`
/// (not another match arm there) so `interaction`/`movement`/etc never
/// need to know UI validation exists, and so this file is the one place
/// to look when tightening what's accepted from the wire.
// `pub(crate)` so `scripting.rs` can order its forwarding systems
// `.after(dispatch_ui_packets)` explicitly (same reasoning as
// `flush_outgoing`/`drain_script_requests` above).
pub(crate) fn dispatch_ui_packets(
    mut incoming: MessageReader<IncomingPacket>,
    screens: Res<OpenScreens>,
    mut ui_action: IMessageWriter<UiActionRequested>,
    mut ui_drag: IMessageWriter<UiDragRequested>,
    mut ui_resync: IMessageWriter<UiResyncRequested>,
) {
    use exsolis_common::ClientMessage;

    for packet in incoming.read() {
        let player_id = packet.player_id;

        match &packet.msg {
            ClientMessage::UiAction {
                ui_id,
                element_id,
                action,
                data,
            } => {
                // `client:close` is documented (client `events.rs`) as
                // "closes locally, nothing is sent" — a client that DOES
                // send it anyway is either an old build or not a real
                // client at all. Either way there's nothing for a mod to
                // do with it, so it's dropped here rather than forwarded
                // as a no-op event every mod would have to learn to
                // ignore.
                if action == "client:close" {
                    continue;
                }
                if !validate_ids(player_id, ui_id, &screens) {
                    continue;
                }
                if element_id.is_empty() || element_id.len() > UI_MAX_ID_LEN {
                    warn!("ui: {player_id} sent bad element_id length, dropping");
                    continue;
                }
                if action.len() > UI_MAX_ACTION_LEN
                    || data.as_ref().is_some_and(|d| d.len() > UI_MAX_ACTION_LEN)
                {
                    warn!("ui: {player_id} sent oversized action/data, dropping");
                    continue;
                }
                ui_action.write(UiActionRequested {
                    player_id,
                    ui_id: ui_id.clone(),
                    element_id: element_id.clone(),
                    action: action.clone(),
                    data: data.clone(),
                });
            }
            ClientMessage::UiDrag {
                ui_id,
                source_id,
                target_id,
                data,
            } => {
                if !validate_ids(player_id, ui_id, &screens) {
                    continue;
                }
                if source_id.is_empty()
                    || target_id.is_empty()
                    || source_id.len() > UI_DRAG_MAX_ID_LEN
                    || target_id.len() > UI_DRAG_MAX_ID_LEN
                {
                    warn!("ui: {player_id} sent bad drag id length, dropping");
                    continue;
                }
                if source_id == target_id {
                    // Client-side `on_drag_drop` already filters this, but
                    // the server can't trust the client did — a modified
                    // client could send it directly.
                    continue;
                }
                if data.as_ref().is_some_and(|d| d.len() > UI_MAX_ACTION_LEN) {
                    warn!("ui: {player_id} sent oversized drag data, dropping");
                    continue;
                }
                ui_drag.write(UiDragRequested {
                    player_id,
                    ui_id: ui_id.clone(),
                    source_id: source_id.clone(),
                    target_id: target_id.clone(),
                    data: data.clone(),
                });
            }
            ClientMessage::UiResyncRequest { id } => {
                if id.is_empty() || id.len() > UI_MAX_ID_LEN {
                    warn!("ui: {player_id} sent bad resync ui_id length, dropping");
                    continue;
                }
                ui_resync.write(UiResyncRequested {
                    player_id,
                    ui_id: id.clone(),
                });
            }
            _ => {}
        }
    }
}

/// Answers `UiResyncRequested` with the full `UiMount` from the state
/// store (see `UiStateStore::resync`). Runs after `dispatch_ui_packets`
/// and before the outgoing flush, in the same frame the request arrived.
fn handle_ui_resync(
    mut requests: IMessageReader<UiResyncRequested, Final>,
    mut ui_state: ResMut<crate::ui_state::UiStateStore>,
    mut outgoing: MessageWriter<OutgoingPacket>,
) {
    for request in &mut requests {
        let req = request.payload();
        if !ui_state.resync(&mut outgoing, req.player_id, &req.ui_id) {
            warn!(
                "ui: {} requested resync of unknown screen `{}`, ignoring",
                req.player_id, req.ui_id
            );
        }
    }
}

/// Shared by both match arms: length check + "is this screen actually
/// open for this player" per `OpenScreens`. A `ui_id` a mod never sent
/// this player a `UiMount` for is either a stale client (they had it open,
/// server since hid it — a race, not an attack) or a forged packet; either
/// way there's no mod-side state for it to act on, so it's dropped before
/// ever reaching Lua.
fn validate_ids(player_id: PlayerId, ui_id: &str, screens: &OpenScreens) -> bool {
    if ui_id.is_empty() || ui_id.len() > UI_MAX_ID_LEN {
        warn!("ui: {player_id} sent bad ui_id length, dropping");
        return false;
    }
    if !screens.is_open(player_id, ui_id) {
        warn!("ui: {player_id} sent action for unopened screen `{ui_id}`, dropping");
        return false;
    }
    true
}
