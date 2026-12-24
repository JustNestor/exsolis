//! Game-layer inventory interactions: creative give + slot clicks.
//!
//! This is the remaining *game* logic that will move into authored TS
//! bundles when the engine core stops owning a creative mode. The wire
//! contract (`HotbarSyncLog`, `send_inventory_sync`, `hotbar_diff`) now lives
//! in [`crate::inventory_sync`]; HUD presentation lives in [`crate::ui`].
//! Nothing here touches `RenetServer` directly — outbound traffic goes
//! through `net::OutgoingPacket`, flushed centrally by `net.rs`.

use bevy_app::prelude::*;
use bevy_ecs::message::Message;
use bevy_ecs::prelude::*;
use bevy_log::{info, warn};
use exsolis_common::{PlayerId, inventory::MAX_STACK};

use crate::Inventory;
use crate::PlayerMap;
use crate::blocks::ServerBlocks;
use crate::inventory_sync::{HotbarSyncLog, send_inventory_sync};
use crate::net::{self, OutgoingPacket};

pub struct CreativePlugin;

impl Plugin for CreativePlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<OpenInvScreens>()
            .add_message::<CreativeGiveRequested>()
            .add_systems(
                Update,
                handle_creative_give
                    .after(crate::events::dispatch_incoming)
                    .in_set(net::GameplaySet),
            )
            .add_systems(
                Update,
                (
                    register_inv_keybind_on_join,
                    apply_inventory_clicks,
                    handle_inventory_ui_actions,
                    handle_inventory_keybind,
                    refresh_open_inventory_screens,
                )
                    .after(crate::ui::dispatch_ui_packets)
                    .before(crate::scripting::forward_ui_action)
                    .in_set(net::GameplaySet),
            );
    }
}

#[derive(Resource, Default)]
struct OpenInvScreens(std::collections::HashSet<PlayerId>);

const INV_XML: &str = include_str!("../../assets/xml/inventory.xml");

fn inv_state(inventory: &Inventory, blocks: &ServerBlocks) -> exsolis_common::UiValue {
    use exsolis_common::UiValue;
    use std::collections::BTreeMap;

    let mut slots = Vec::new();
    for i in 9..36usize {
        let mut entry = BTreeMap::new();
        entry.insert("index".to_string(), UiValue::from(i as i64));
        let item = inventory.0.slots().get(i).and_then(|s| *s);
        entry.insert("item".to_string(), item_to_ui(item, blocks));
        slots.push(UiValue::Map(entry));
    }

    let mut slots2 = Vec::new();
    let selected = inventory.selected_index() as usize;
    for i in 0..9usize {
        let mut entry = BTreeMap::new();
        entry.insert("index".to_string(), UiValue::from(i as i64));
        let item = inventory.0.slots().get(i).and_then(|s| *s);
        entry.insert("item".to_string(), item_to_ui(item, blocks));
        entry.insert(
            "selected_bg".to_string(),
            UiValue::from(if selected == i { "#b5b5b5" } else { "#777777" }),
        );
        slots2.push(UiValue::Map(entry));
    }

    // creative rows of 9
    let mut creative = Vec::new();
    let mut row_cells: Vec<UiValue> = Vec::new();
    for name in blocks.0.creative_names() {
        let prefix = if blocks
            .0
            .id(&name)
            .and_then(|id| blocks.0.def(id))
            .is_some_and(|d| d.placeable)
        {
            "block#"
        } else {
            "item#"
        };
        let mut cell = BTreeMap::new();
        cell.insert("name".to_string(), UiValue::from(name.clone()));
        cell.insert("img".to_string(), UiValue::from(format!("{prefix}{name}")));
        row_cells.push(UiValue::Map(cell));
        if row_cells.len() >= 9 {
            let mut row = BTreeMap::new();
            row.insert("i".to_string(), UiValue::from(creative.len() as i64));
            row.insert(
                "cells".to_string(),
                UiValue::Array(std::mem::take(&mut row_cells)),
            );
            creative.push(UiValue::Map(row));
        }
    }
    if !row_cells.is_empty() {
        let mut row = BTreeMap::new();
        row.insert("i".to_string(), UiValue::from(creative.len() as i64));
        row.insert("cells".to_string(), UiValue::Array(row_cells));
        creative.push(UiValue::Map(row));
    }

    let mut root = BTreeMap::new();
    root.insert("title".to_string(), UiValue::from("Inventory"));
    root.insert("slots".to_string(), UiValue::Array(slots));
    root.insert("slots2".to_string(), UiValue::Array(slots2));
    root.insert("selected".to_string(), UiValue::from(selected as i64));
    root.insert(
        "held_item".to_string(),
        item_to_ui(inventory.0.held(), blocks),
    );
    root.insert("creative".to_string(), UiValue::Array(creative));
    UiValue::Map(root)
}

fn item_to_ui(
    slot: Option<exsolis_common::inventory::Slot>,
    blocks: &ServerBlocks,
) -> exsolis_common::UiValue {
    use exsolis_common::UiValue;
    use std::collections::BTreeMap;
    let Some(s) = slot else {
        return UiValue::Null;
    };
    let Some(def) = blocks.0.def(s.item) else {
        return UiValue::Null;
    };
    let prefix = if def.placeable { "block#" } else { "item#" };
    let short = def
        .name
        .rsplit(':')
        .next()
        .and_then(|n| n.chars().next())
        .map(|c| c.to_uppercase().to_string())
        .unwrap_or_else(|| "?".to_string());
    let mut m = BTreeMap::new();
    m.insert("id".to_string(), UiValue::from(s.item as i64));
    m.insert("count".to_string(), UiValue::from(s.amount as i64));
    m.insert("short".to_string(), UiValue::from(short));
    m.insert("color".to_string(), UiValue::from("#6f8f55"));
    m.insert(
        "img".to_string(),
        UiValue::from(format!("{prefix}{}", def.name)),
    );
    UiValue::Map(m)
}

fn mount_inv(
    player_id: PlayerId,
    inventory: &Inventory,
    blocks: &ServerBlocks,
    outgoing: &mut MessageWriter<OutgoingPacket>,
    ui_state: &mut crate::ui_state::UiStateStore,
) {
    ui_state.mount(
        outgoing,
        player_id,
        "inv",
        INV_XML,
        inv_state(inventory, blocks),
    );
}

fn refresh_inv_if_open(
    player_id: PlayerId,
    inventory: &Inventory,
    blocks: &ServerBlocks,
    outgoing: &mut MessageWriter<OutgoingPacket>,
    ui_state: &mut crate::ui_state::UiStateStore,
) {
    if ui_state.is_open(player_id, "inv") {
        ui_state.patch_object(outgoing, player_id, "inv", inv_state(inventory, blocks));
    }
}

fn handle_inventory_ui_actions(
    mut events: MessageReader<crate::ui::UiActionRequested>,
    player_map: Res<PlayerMap>,
    mut inventories: Query<&mut Inventory>,
    blocks: Res<ServerBlocks>,
    mut outgoing: MessageWriter<OutgoingPacket>,
    mut hotbar_log: ResMut<HotbarSyncLog>,
    mut ui_state: ResMut<crate::ui_state::UiStateStore>,
    mut open: ResMut<OpenInvScreens>,
) {
    for ev in events.read() {
        if ev.ui_id != "inv" {
            continue;
        }
        if ev.action == "inventory:close" {
            // stash held and close
            if let Some(&entity) = player_map.playerid_to_entity.get(&ev.player_id) {
                if let Ok(mut inventory) = inventories.get_mut(entity) {
                    let dropped = inventory.stash_held();
                    if dropped > 0 {
                        warn!("[Inv] stash held dropped {dropped}");
                    }
                    let inv = inventory.clone();
                    send_inventory_sync(
                        ev.player_id,
                        &inv,
                        &blocks,
                        &mut outgoing,
                        &mut hotbar_log,
                        &mut ui_state,
                    );
                }
            }
            ui_state.hide(&mut outgoing, ev.player_id, "inv");
            open.0.remove(&ev.player_id);
        } else if ev.action == "inventory:click" || ev.action == "inventory:creative" {
            // click/creative already applied by apply_inventory_clicks; just refresh screen if open
            if open.0.contains(&ev.player_id) {
                if let Some(&entity) = player_map.playerid_to_entity.get(&ev.player_id) {
                    if let Ok(inventory) = inventories.get(entity) {
                        refresh_inv_if_open(
                            ev.player_id,
                            inventory,
                            &blocks,
                            &mut outgoing,
                            &mut ui_state,
                        );
                    }
                }
            }
        }
    }
}

fn handle_inventory_keybind(
    mut events: MessageReader<crate::scripting::KeybindActionRequested>,
    player_map: Res<PlayerMap>,
    mut inventories: Query<&mut Inventory>,
    blocks: Res<ServerBlocks>,
    mut outgoing: MessageWriter<OutgoingPacket>,
    mut hotbar_log: ResMut<HotbarSyncLog>,
    mut ui_state: ResMut<crate::ui_state::UiStateStore>,
    mut open: ResMut<OpenInvScreens>,
) {
    for ev in events.read() {
        if ev.id != "inv:toggle" || ev.state != exsolis_common::KeybindState::Pressed {
            continue;
        }
        if open.0.contains(&ev.player_id) {
            // close
            if let Some(&entity) = player_map.playerid_to_entity.get(&ev.player_id) {
                if let Ok(mut inventory) = inventories.get_mut(entity) {
                    let dropped = inventory.stash_held();
                    if dropped > 0 {
                        warn!("[Inv] stash held dropped {dropped}");
                    }
                    let inv = inventory.clone();
                    send_inventory_sync(
                        ev.player_id,
                        &inv,
                        &blocks,
                        &mut outgoing,
                        &mut hotbar_log,
                        &mut ui_state,
                    );
                }
            }
            ui_state.hide(&mut outgoing, ev.player_id, "inv");
            open.0.remove(&ev.player_id);
        } else {
            if let Some(&entity) = player_map.playerid_to_entity.get(&ev.player_id) {
                if let Ok(inventory) = inventories.get(entity) {
                    mount_inv(
                        ev.player_id,
                        inventory,
                        &blocks,
                        &mut outgoing,
                        &mut ui_state,
                    );
                    open.0.insert(ev.player_id);
                }
            }
        }
    }
}

fn refresh_open_inventory_screens(
    mut outgoing: MessageWriter<OutgoingPacket>,
    mut ui_state: ResMut<crate::ui_state::UiStateStore>,
    open: Res<OpenInvScreens>,
    player_map: Res<PlayerMap>,
    inventories: Query<&Inventory, Changed<Inventory>>,
    blocks: Res<ServerBlocks>,
) {
    for player_id in open.0.iter().copied() {
        let Some(&entity) = player_map.playerid_to_entity.get(&player_id) else {
            continue;
        };
        let Ok(inventory) = inventories.get(entity) else {
            continue;
        };
        refresh_inv_if_open(player_id, inventory, &blocks, &mut outgoing, &mut ui_state);
    }
}

fn register_inv_keybind_on_join(
    mut joined: MessageReader<crate::events::PlayerJoined>,
    mut outgoing: MessageWriter<OutgoingPacket>,
) {
    for ev in joined.read() {
        outgoing.write(OutgoingPacket::to(
            ev.0,
            exsolis_common::ServerMessage::RegisterKeybind {
                id: "inv:toggle".to_string(),
                default_key: "KeyE".to_string(),
                description: "Toggle Inventory".to_string(),
                category: "Inventory".to_string(),
            },
        ));
    }
}

/// Bridged from `events.rs::dispatch_incoming`, same shape as
/// `interaction::PlaceBlockRequested`.
#[derive(Message)]
pub struct CreativeGiveRequested {
    pub player_id: PlayerId,
    pub name: String,
}

/// Sorted block names for `ServerMessage::BlockList`. Snapshot the
/// registry so the join path owns a plain `Vec<String>`. Hidden
/// multiblock parts stay out (placed through their master).
pub(crate) fn sorted_block_names(blocks: &ServerBlocks) -> Vec<String> {
    blocks.0.creative_names()
}

/// Add one stack (`MAX_STACK`) of `block` to `inventory`, returning
/// overflow that did not fit (dropped by the caller with a warning).
/// `add_item` fills same-type stacks first (including the selected slot
/// when it holds this item) and otherwise takes the first empty slot in
/// order, which is exactly the "selected-if-same else first-empty"
/// policy; anything beyond that is overflow.
pub(crate) fn give_stack(inventory: &mut Inventory, block: exsolis_common::BlockId) -> u8 {
    inventory.add_item(block, MAX_STACK)
}

fn handle_creative_give(
    mut events: MessageReader<CreativeGiveRequested>,
    player_map: Res<PlayerMap>,
    mut inventories: Query<&mut Inventory>,
    blocks: Res<ServerBlocks>,
    mut outgoing: MessageWriter<OutgoingPacket>,
    mut hotbar_log: ResMut<HotbarSyncLog>,
    mut ui_state: ResMut<crate::ui_state::UiStateStore>,
) {
    for ev in events.read() {
        let Some(block) = blocks.id(&ev.name) else {
            warn!(
                "[CreativeGive] Unknown block {:?} from player {:?} — dropped (client is untrusted)",
                ev.name, ev.player_id
            );
            continue;
        };
        if blocks.is_air(block) {
            warn!(
                "[CreativeGive] Refused air for player {:?} (name {:?})",
                ev.player_id, ev.name
            );
            continue;
        }
        let Some(&entity) = player_map.playerid_to_entity.get(&ev.player_id) else {
            warn!(
                "[CreativeGive] Player ID {:?} not in PlayerMap",
                ev.player_id
            );
            continue;
        };
        let Ok(mut inventory) = inventories.get_mut(entity) else {
            warn!(
                "[CreativeGive] Entity {:?} missing Inventory component",
                entity
            );
            continue;
        };
        let overflow = give_stack(&mut inventory, block);
        if overflow > 0 {
            warn!(
                "[CreativeGive] {} of {:?} did not fit in player {:?} inventory — dropped",
                overflow, ev.name, ev.player_id
            );
        }
        info!(
            "[CreativeGive] player {:?} gave {:?} (overflow {overflow})",
            ev.player_id, ev.name
        );
        let inv = inventory.clone();
        send_inventory_sync(
            ev.player_id,
            &inv,
            &blocks,
            &mut outgoing,
            &mut hotbar_log,
            &mut ui_state,
        );
    }
}

/// Parse click data (`"3"`, `"left 12"`, `"right 7"`) into slot + button.
fn parse_click(data: Option<&str>) -> Option<(usize, bool)> {
    let data = data?;
    let mut index = None;
    let mut right = false;
    for token in data.split_whitespace() {
        if token.eq_ignore_ascii_case("right") {
            right = true;
        } else if let Ok(i) = token.parse::<usize>() {
            index = Some(i);
        }
    }
    index.map(|i| (i, right))
}

/// MC click mechanics, applied server-side: slot clicks mutate the Rust
/// inventory + cursor held stack, creative cells give. Runs before the
/// scripting forwarder, so the Lua snapshot already includes the result.
/// Unknown names/indices are warned and dropped (client is untrusted).
fn apply_inventory_clicks(
    mut events: MessageReader<crate::ui::UiActionRequested>,
    player_map: Res<PlayerMap>,
    mut inventories: Query<&mut Inventory>,
    blocks: Res<ServerBlocks>,
    mut outgoing: MessageWriter<OutgoingPacket>,
    mut hotbar_log: ResMut<HotbarSyncLog>,
    mut ui_state: ResMut<crate::ui_state::UiStateStore>,
) {
    for ev in events.read() {
        if ev.ui_id != "inv" {
            continue;
        }
        let Some(&entity) = player_map.playerid_to_entity.get(&ev.player_id) else {
            continue;
        };
        let Ok(mut inventory) = inventories.get_mut(entity) else {
            warn!("[InvClick] Entity {:?} missing Inventory", entity);
            continue;
        };
        match ev.action.as_str() {
            "inventory:click" => {
                let Some((index, right)) = parse_click(ev.data.as_deref()) else {
                    warn!("[InvClick] Bad click data {:?}", ev.data);
                    continue;
                };
                if index >= exsolis_common::inventory::INVENTORY_SIZE {
                    warn!("[InvClick] Slot {index} out of range");
                    continue;
                }
                if inventory.click(index, right) {
                    let inv = inventory.clone();
                    send_inventory_sync(
                        ev.player_id,
                        &inv,
                        &blocks,
                        &mut outgoing,
                        &mut hotbar_log,
                        &mut ui_state,
                    );
                }
            }
            "inventory:creative" => {
                let Some(name) = ev.data.as_deref() else {
                    continue;
                };
                let Some(block) = blocks.id(name) else {
                    warn!("[InvClick] Unknown creative block {name:?}");
                    continue;
                };
                // Air and hidden parts are not giveable; items are.
                if blocks.is_air(block) || blocks.0.def(block).is_some_and(|d| d.hidden) {
                    warn!("[InvClick] Refused creative {name:?}");
                    continue;
                }
                // Creative grab: full stack to the cursor (MC-like), not
                // into storage. Whatever was held goes back first.
                let dropped = inventory.grab(block);
                if dropped > 0 {
                    warn!("[InvClick] {dropped} held items did not fit — dropped");
                }
                info!("[InvClick] player {:?} grabbed {name:?}", ev.player_id);
                let inv = inventory.clone();
                send_inventory_sync(
                    ev.player_id,
                    &inv,
                    &blocks,
                    &mut outgoing,
                    &mut hotbar_log,
                    &mut ui_state,
                );
            }
            _ => {}
        }
    }
}
