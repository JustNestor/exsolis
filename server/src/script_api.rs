//! Shared mod-scripting contract (language-agnostic).
//!
//! Both the legacy Lua runtime (being removed) and the TS backend use this
//! request/translator layer so "what a mod may do to the world" has one
//! implementation.

use bevy_ecs::prelude::*;
use bevy_log::{debug, info, warn};

use exsolis_common::{
    AIR_ID, BlockId, BlockPos, PlayerId, ServerMessage,
};

use crate::Player;
use crate::chunks::ChunkWorld;
use crate::net::OutgoingPacket;

pub(crate) enum ScriptRequest {
    /// `api.send(player_id, kind, ...)` — a raw `ServerMessage` a mod
    /// wants delivered to one player. `kind` is matched against a small
    /// fixed set of message kinds a mod is allowed to send (see
    /// `build_server_message`); anything else is a no-op + a warning,
    /// never a panic, since the string came from a mod.
    SendTo {
        player_id: PlayerId,
        kind: String,
        args: Vec<ScriptScalar>,
    },
    Broadcast {
        kind: String,
        args: Vec<ScriptScalar>,
        except: Option<PlayerId>,
    },
    BroadcastAction {
        id: String,
        payload_json: String,
        unreliable: bool,
    },
    SetBlock {
        pos: BlockPos,
        block: BlockId,
    },
    /// `api.give_block(player_id, name, count)` — creative give from a
    /// mod. The name is resolved against the frozen M0 registry at call
    /// time (same as `set_block`); the drain step re-validates the id
    /// against the live registry. `amount` is clamped 1..=576 (9 stacks)
    /// at call time; whatever does not fit is dropped with a warning.
    GiveBlock {
        player_id: PlayerId,
        block: BlockId,
        amount: u16,
    },
    /// Give by block name (resolved at drain time against live registry).
    GiveBlockName {
        player_id: PlayerId,
        name: String,
        amount: u16,
    },
    /// Stash the cursor-held stack back into the inventory (inventory
    /// close). Dropped overflow is warned, never duplicated.
    StashHeld {
        player_id: PlayerId,
    },
    /// Set or clear the cursor-held stack using a validated registry name.
    SetHeld {
        player_id: PlayerId,
        item: Option<(String, u8)>,
    },
    /// Select a hotbar slot (0-based). Generic inventory primitive.
    SelectHotbar {
        player_id: PlayerId,
        index: u8,
    },
    /// Apply slot click semantics (left/right) on a generic inventory slot.
    InventoryClick {
        player_id: PlayerId,
        index: u8,
        right: bool,
    },
    /// Generic container primitives (authoritative). `container_id` is an
    /// opaque mod-defined id; currently the player's main inventory is
    /// addressed as "main" / "inventory".
    ContainerSet {
        player_id: PlayerId,
        container_id: String,
        index: u16,
        item: u16,
        count: u8,
    },
    ContainerSwap {
        player_id: PlayerId,
        container_id: String,
        a: u16,
        b: u16,
    },
    ContainerMove {
        player_id: PlayerId,
        container_id: String,
        from: u16,
        to: u16,
    },
    ContainerSplit {
        player_id: PlayerId,
        container_id: String,
        from: u16,
        to: u16,
        amount: u8,
    },
    ContainerMerge {
        player_id: PlayerId,
        container_id: String,
        from: u16,
        to: u16,
    },
    ContainerTransfer {
        player_id: PlayerId,
        from_container: String,
        from: u16,
        to_container: String,
        to: u16,
        amount: u8,
    },
    RegisterKeybind {
        id: String,
        default_key: String,
        description: String,
        category: String,
    },
    /// `api.spawn_entity(kind, { x, y, z, model, scale })`. Ids are
    /// allocated by the server; the request carries no id because a mod
    /// cannot be trusted to pick a unique one.
    SpawnEntity {
        kind: String,
        x: f32,
        y: f32,
        z: f32,
        yaw: f32,
        model: Option<String>,
        scale: f32,
    },
    /// `api.despawn_entity(entity_id)`.
    DespawnEntity {
        entity_id: u64,
    },
    /// `api.set_entity_state(entity_id, { x, y, z, yaw })`.
    SetEntityState {
        entity_id: u64,
        x: f32,
        y: f32,
        z: f32,
        yaw: f32,
    },
    /// `api.get_block_entity(x, y, z)` -> the entity id, or nil.
    QueryBlockEntity {
        pos: BlockPos,
    },
    /// Mount/replace a reactive SDUI screen.
    UiMount {
        player_id: PlayerId,
        id: String,
        xml: String,
        state: exsolis_common::UiValue,
    },
    /// Patch a mounted SDUI screen state.
    UiPatch {
        player_id: PlayerId,
        id: String,
        patches: Vec<exsolis_common::UiPatchOp>,
    },
    /// Hide a mounted SDUI screen.
    UiHide {
        player_id: PlayerId,
        id: String,
    },
}

/// A scalar value crossing the mod/engine boundary.
#[derive(Clone, Debug)]
#[allow(dead_code)] // Bool/as_u8 have no caller yet; kept for the next
// message kind a mod needs.
pub(crate) enum ScriptScalar {
    Int(i64),
    Float(f64),
    Str(String),
    Bool(bool),
}

impl ScriptScalar {
    fn as_f32(&self) -> Option<f32> {
        match self {
            ScriptScalar::Int(i) => Some(*i as f32),
            ScriptScalar::Float(f) => Some(*f as f32),
            _ => None,
        }
    }
    fn as_i32(&self) -> Option<i32> {
        match self {
            ScriptScalar::Int(i) => Some(*i as i32),
            ScriptScalar::Float(f) => Some(*f as i32),
            _ => None,
        }
    }
    fn as_u8(&self) -> Option<u8> {
        self.as_i32().map(|i| i.clamp(0, u8::MAX as i32) as u8)
    }
    fn as_str(&self) -> Option<&str> {
        match self {
            ScriptScalar::Str(s) => Some(s),
            _ => None,
        }
    }
}

pub(crate) fn world_to_chunk_index(pos: BlockPos) -> (exsolis_common::ChunkCoord, usize) {
    const S: i32 = exsolis_common::CHUNK_SIZE as i32;
    let coord = exsolis_common::ChunkCoord::new(
        pos.x.div_euclid(S),
        pos.y.div_euclid(S),
        pos.z.div_euclid(S),
    );
    let (lx, ly, lz) = (
        pos.x.rem_euclid(S) as usize,
        pos.y.rem_euclid(S) as usize,
        pos.z.rem_euclid(S) as usize,
    );
    let idx = lx
        + ly * exsolis_common::CHUNK_SIZE
        + lz * exsolis_common::CHUNK_SIZE * exsolis_common::CHUNK_SIZE;
    (coord, idx)
}

// ---------------------------------------------------------------------
// Bevy systems: bridge ECS <-> Lua
// ---------------------------------------------------------------------

/// Forwards `PlaceBlockRequested` to any Lua `on("place_block", ...)`
/// handlers as an observational hook — this fires in ADDITION to (not
/// instead of) `interaction.rs`'s own server-authoritative handling; a
/// mod cannot override or veto placement in v1, only react to it (e.g.
/// for stats, chat announcements, custom drops via `api.set_block`).

fn main_container_id_ok(id: &str) -> bool {
    matches!(
        id,
        "main" | "inventory" | "player_inventory" | "player.inventory"
    )
}

fn inventory_to_container(
    inv: &exsolis_common::inventory::Inventory,
    id: &str,
) -> exsolis_common::container::Container {
    let mut c = exsolis_common::container::Container::new(
        id.to_owned(),
        exsolis_common::inventory::INVENTORY_SIZE,
        exsolis_common::inventory::MAX_STACK,
    );
    for (i, slot) in inv.slots().iter().enumerate() {
        if let Some(s) = slot {
            let _ = c.set(
                i,
                Some(exsolis_common::container::ItemStack::new(s.item, s.amount)),
            );
        }
    }
    c
}

fn apply_container_slots(
    inv: &mut exsolis_common::inventory::Inventory,
    c: &exsolis_common::container::Container,
) {
    let mut slots = *inv.slots();
    for (i, slot) in c.slots().iter().enumerate() {
        if i >= slots.len() {
            break;
        }
        slots[i] = slot.map(|s| exsolis_common::inventory::Slot {
            item: s.item,
            amount: s.count,
        });
    }
    inv.replace_slots(slots);
}

pub(crate) fn apply_script_requests(
    requests: Vec<ScriptRequest>,
    mut commands: Commands,
    mut world: ResMut<ChunkWorld>,
    registry: Res<crate::entities::EntityRegistry>,
    mut spawns: MessageWriter<crate::entities::SpawnEntityRequest>,
    mut despawns: MessageWriter<crate::entities::DespawnEntityRequest>,
    mut outgoing: MessageWriter<OutgoingPacket>,
    loaded_by: Query<(&Player, &crate::chunks::ChunkRenderState)>,
    blocks: &crate::blocks::ServerBlocks,
    player_map: &crate::PlayerMap,
    inventories: &mut Query<&mut crate::Inventory>,
    hotbar_log: &mut crate::inventory_sync::HotbarSyncLog,
    ui_state: &mut crate::ui_state::UiStateStore,
    inv_changed: &mut MessageWriter<crate::inventory_sync::InventoryChanged>,
) {
    for req in requests {
        match req {
            ScriptRequest::SendTo {
                player_id,
                kind,
                args,
            } => match build_server_message(&kind, &args) {
                Ok(msg) => {
                    outgoing.write(OutgoingPacket::to(player_id, msg));
                }
                Err(e) => warn!("scripting: api.send: {e}"),
            },
            ScriptRequest::Broadcast { kind, args, except } => {
                match build_server_message(&kind, &args) {
                    Ok(msg) => {
                        outgoing.write(match except {
                            Some(id) => OutgoingPacket::broadcast_except(id, msg),
                            None => OutgoingPacket::broadcast(msg),
                        });
                    }
                    Err(e) => warn!("scripting: api.broadcast: {e}"),
                }
            }
            ScriptRequest::BroadcastAction {
                id,
                payload_json,
                unreliable,
            } => {
                let msg = ServerMessage::ModAction { id, payload_json };
                outgoing.write(if unreliable {
                    OutgoingPacket::broadcast_unreliable(msg)
                } else {
                    OutgoingPacket::broadcast(msg)
                });
            }
            ScriptRequest::RegisterKeybind {
                id,
                default_key,
                description,
                category,
            } => {
                // Mods register keybinds from on_player_join. Broadcast for
                // every join so clients that connect after the first
                // registration receive the binding too. Client registration
                // replaces the existing entry by id, so repeats are safe.
                outgoing.write(OutgoingPacket::broadcast(ServerMessage::RegisterKeybind {
                    id,
                    default_key,
                    description,
                    category,
                }));
            }
            ScriptRequest::SetBlock { pos, block } => {
                if blocks.0.def(block).is_none() {
                    warn!("scripting: api.set_block: unknown block id {block}");
                    continue;
                }
                set_block_and_broadcast(pos, block, &mut world, &mut outgoing, &loaded_by, blocks);
            }
            ScriptRequest::GiveBlock {
                player_id,
                block,
                amount,
            } => {
                if blocks.0.def(block).is_none() {
                    warn!("scripting: api.give_block: unknown block id {block}");
                    continue;
                }
                let Some(&entity) = player_map.playerid_to_entity.get(&player_id) else {
                    warn!("scripting: api.give_block: unknown player {player_id}");
                    continue;
                };
                let Ok(mut inventory) = inventories.get_mut(entity) else {
                    warn!("scripting: api.give_block: player {player_id} has no inventory");
                    continue;
                };
                let mut remaining = amount;
                while remaining > 0 {
                    let chunk = remaining.min(exsolis_common::inventory::MAX_STACK as u16) as u8;
                    let fitted = chunk - inventory.add_item(block, chunk);
                    remaining -= fitted as u16;
                    if fitted < chunk {
                        warn!(
                            "scripting: api.give_block: {remaining} of block {block} did not fit in player {player_id} inventory — dropped"
                        );
                        break;
                    }
                }
                info!(
                    "scripting: api.give_block: player {player_id} given block {block} x{amount}"
                );
                let inv = inventory.clone();
                crate::inventory_sync::send_inventory_sync(
                    player_id,
                    &inv,
                    blocks,
                    &mut outgoing,
                    &mut *hotbar_log,
                    inv_changed,
                );
            }
            ScriptRequest::GiveBlockName {
                player_id,
                name,
                amount,
            } => {
                let Some(block) = blocks.id(&name) else {
                    warn!("scripting: give_block_name: unknown block {name:?}");
                    continue;
                };
                if blocks.is_air(block) || blocks.0.def(block).is_some_and(|d| d.hidden) {
                    warn!("scripting: give_block_name: refused {name:?}");
                    continue;
                }
                let Some(&entity) = player_map.playerid_to_entity.get(&player_id) else {
                    warn!("scripting: give_block_name: unknown player {player_id}");
                    continue;
                };
                let Ok(mut inventory) = inventories.get_mut(entity) else {
                    warn!("scripting: give_block_name: player {player_id} has no inventory");
                    continue;
                };
                let mut remaining = amount;
                while remaining > 0 {
                    let chunk = remaining.min(exsolis_common::inventory::MAX_STACK as u16) as u8;
                    let fitted = chunk - inventory.add_item(block, chunk);
                    remaining -= fitted as u16;
                    if fitted < chunk {
                        warn!(
                            "scripting: give_block_name: {remaining} of {name:?} did not fit in player {player_id} inventory — dropped"
                        );
                        break;
                    }
                }
                let inv = inventory.clone();
                crate::inventory_sync::send_inventory_sync(
                    player_id,
                    &inv,
                    blocks,
                    &mut outgoing,
                    &mut *hotbar_log,
                    inv_changed,
                );
            }
            ScriptRequest::StashHeld { player_id } => {
                let Some(&entity) = player_map.playerid_to_entity.get(&player_id) else {
                    continue;
                };
                let Ok(mut inventory) = inventories.get_mut(entity) else {
                    continue;
                };
                let dropped = inventory.stash_held();
                if dropped > 0 {
                    warn!("scripting: stash_held: {dropped} items did not fit, dropped");
                }
                let inv = inventory.clone();
                crate::inventory_sync::send_inventory_sync(
                    player_id,
                    &inv,
                    blocks,
                    &mut outgoing,
                    &mut *hotbar_log,
                    inv_changed,
                );
            }
            ScriptRequest::SetHeld { player_id, item } => {
                let Some(&entity) = player_map.playerid_to_entity.get(&player_id) else {
                    continue;
                };
                let Ok(mut inventory) = inventories.get_mut(entity) else {
                    continue;
                };
                let held = match item {
                    Some((name, amount)) => {
                        let Some(block) = blocks.id(&name) else {
                            warn!("scripting: inventory_set_held: unknown item {name:?}");
                            continue;
                        };
                        if blocks.is_air(block)
                            || blocks
                                .0
                                .def(block)
                                .is_some_and(|definition| definition.hidden)
                        {
                            warn!("scripting: inventory_set_held: refused {name:?}");
                            continue;
                        }
                        Some(exsolis_common::inventory::Slot {
                            item: block,
                            amount,
                        })
                    }
                    None => None,
                };
                inventory.set_held(held);
                let inv = inventory.clone();
                crate::inventory_sync::send_inventory_sync(
                    player_id,
                    &inv,
                    blocks,
                    &mut outgoing,
                    &mut *hotbar_log,
                    inv_changed,
                );
            }
            ScriptRequest::SelectHotbar { player_id, index } => {
                let Some(&entity) = player_map.playerid_to_entity.get(&player_id) else {
                    continue;
                };
                let Ok(mut inventory) = inventories.get_mut(entity) else {
                    continue;
                };
                inventory.select(index);
                let inv = inventory.clone();
                crate::inventory_sync::send_inventory_sync(
                    player_id,
                    &inv,
                    blocks,
                    &mut outgoing,
                    &mut *hotbar_log,
                    inv_changed,
                );
            }
            ScriptRequest::InventoryClick {
                player_id,
                index,
                right,
            } => {
                let Some(&entity) = player_map.playerid_to_entity.get(&player_id) else {
                    continue;
                };
                let Ok(mut inventory) = inventories.get_mut(entity) else {
                    continue;
                };
                if (index as usize) >= exsolis_common::inventory::INVENTORY_SIZE {
                    warn!("scripting: inventory_click: slot {index} out of range");
                    continue;
                }
                if inventory.click(index as usize, right) {
                    let inv = inventory.clone();
                    crate::inventory_sync::send_inventory_sync(
                        player_id,
                        &inv,
                        blocks,
                        &mut outgoing,
                        &mut *hotbar_log,
                        inv_changed,
                    );
                }
            }
            ScriptRequest::ContainerSet {
                player_id,
                container_id,
                index,
                item,
                count,
            } => {
                if !main_container_id_ok(&container_id) {
                    warn!("scripting: container_set: unknown container {container_id:?}");
                    continue;
                }
                let Some(&entity) = player_map.playerid_to_entity.get(&player_id) else {
                    continue;
                };
                let Ok(mut inventory) = inventories.get_mut(entity) else {
                    continue;
                };
                let mut c = inventory_to_container(&inventory, &container_id);
                let stack =
                    (count > 0).then_some(exsolis_common::container::ItemStack::new(item, count));
                if !c.set(index as usize, stack) {
                    warn!("scripting: container_set: slot {index} out of range");
                    continue;
                }
                apply_container_slots(&mut inventory, &c);
                let inv = inventory.clone();
                crate::inventory_sync::send_inventory_sync(
                    player_id,
                    &inv,
                    blocks,
                    &mut outgoing,
                    &mut *hotbar_log,
                    inv_changed,
                );
            }
            ScriptRequest::ContainerSwap {
                player_id,
                container_id,
                a,
                b,
            } => {
                if !main_container_id_ok(&container_id) {
                    warn!("scripting: container_swap: unknown container {container_id:?}");
                    continue;
                }
                let Some(&entity) = player_map.playerid_to_entity.get(&player_id) else {
                    continue;
                };
                let Ok(mut inventory) = inventories.get_mut(entity) else {
                    continue;
                };
                let mut c = inventory_to_container(&inventory, &container_id);
                if !c.swap(a as usize, b as usize) {
                    continue;
                }
                apply_container_slots(&mut inventory, &c);
                let inv = inventory.clone();
                crate::inventory_sync::send_inventory_sync(
                    player_id,
                    &inv,
                    blocks,
                    &mut outgoing,
                    &mut *hotbar_log,
                    inv_changed,
                );
            }
            ScriptRequest::ContainerMove {
                player_id,
                container_id,
                from,
                to,
            } => {
                if !main_container_id_ok(&container_id) {
                    warn!("scripting: container_move: unknown container {container_id:?}");
                    continue;
                }
                let Some(&entity) = player_map.playerid_to_entity.get(&player_id) else {
                    continue;
                };
                let Ok(mut inventory) = inventories.get_mut(entity) else {
                    continue;
                };
                let mut c = inventory_to_container(&inventory, &container_id);
                if !c.move_stack(from as usize, to as usize) {
                    continue;
                }
                apply_container_slots(&mut inventory, &c);
                let inv = inventory.clone();
                crate::inventory_sync::send_inventory_sync(
                    player_id,
                    &inv,
                    blocks,
                    &mut outgoing,
                    &mut *hotbar_log,
                    inv_changed,
                );
            }
            ScriptRequest::ContainerSplit {
                player_id,
                container_id,
                from,
                to,
                amount,
            } => {
                if !main_container_id_ok(&container_id) {
                    warn!("scripting: container_split: unknown container {container_id:?}");
                    continue;
                }
                let Some(&entity) = player_map.playerid_to_entity.get(&player_id) else {
                    continue;
                };
                let Ok(mut inventory) = inventories.get_mut(entity) else {
                    continue;
                };
                let mut c = inventory_to_container(&inventory, &container_id);
                let amt = if amount == 0 { None } else { Some(amount) };
                if c.split(from as usize, to as usize, amt) == 0 {
                    continue;
                }
                apply_container_slots(&mut inventory, &c);
                let inv = inventory.clone();
                crate::inventory_sync::send_inventory_sync(
                    player_id,
                    &inv,
                    blocks,
                    &mut outgoing,
                    &mut *hotbar_log,
                    inv_changed,
                );
            }
            ScriptRequest::ContainerMerge {
                player_id,
                container_id,
                from,
                to,
            } => {
                if !main_container_id_ok(&container_id) {
                    warn!("scripting: container_merge: unknown container {container_id:?}");
                    continue;
                }
                let Some(&entity) = player_map.playerid_to_entity.get(&player_id) else {
                    continue;
                };
                let Ok(mut inventory) = inventories.get_mut(entity) else {
                    continue;
                };
                let mut c = inventory_to_container(&inventory, &container_id);
                if c.merge(from as usize, to as usize) == 0 {
                    continue;
                }
                apply_container_slots(&mut inventory, &c);
                let inv = inventory.clone();
                crate::inventory_sync::send_inventory_sync(
                    player_id,
                    &inv,
                    blocks,
                    &mut outgoing,
                    &mut *hotbar_log,
                    inv_changed,
                );
            }
            ScriptRequest::ContainerTransfer {
                player_id,
                from_container,
                from,
                to_container,
                to,
                amount,
            } => {
                if !main_container_id_ok(&from_container) || !main_container_id_ok(&to_container) {
                    warn!(
                        "scripting: container_transfer: unsupported container {from_container:?}->{to_container:?}"
                    );
                    continue;
                }
                let Some(&entity) = player_map.playerid_to_entity.get(&player_id) else {
                    continue;
                };
                let Ok(mut inventory) = inventories.get_mut(entity) else {
                    continue;
                };
                // Both container ids map to the player's main inventory (only supported case).
                let mut c = inventory_to_container(&inventory, &from_container);
                let amt = if amount == 0 { None } else { Some(amount) };
                if c.transfer_within(from as usize, to as usize, amt) == 0 {
                    continue;
                }
                apply_container_slots(&mut inventory, &c);
                let inv = inventory.clone();
                crate::inventory_sync::send_inventory_sync(
                    player_id,
                    &inv,
                    blocks,
                    &mut outgoing,
                    &mut *hotbar_log,
                    inv_changed,
                );
            }
            ScriptRequest::SpawnEntity {
                kind,
                x,
                y,
                z,
                yaw,
                model,
                scale,
            } => {
                // An unknown kind is a warning, never a panic: the string
                // came from a mod.
                let Ok(kind) = parse_entity_kind(&kind) else {
                    warn!("scripting: api.spawn_entity: unknown kind {kind:?}");
                    continue;
                };
                if let Some(block_pos) = block_pos_from_state(kind, x, y, z) {
                    if registry.at_block(block_pos).is_some() {
                        warn!(
                            "scripting: api.spawn_entity: a block entity already exists at {block_pos:?}"
                        );
                        continue;
                    }
                }
                let mut extra = crate::entities::SpawnExtra::None;
                let mut block_pos = None;
                if kind == exsolis_common::EntityKind::Block {
                    let chest = blocks
                        .id("exsolis:chest")
                        .unwrap_or(exsolis_common::legacy_ids::CHEST as BlockId);
                    let block = block_pos_from_state(kind, x, y, z)
                        .map(|p| block_at(&world, p))
                        .unwrap_or(chest);
                    if !crate::entities::is_block_entity(block, &blocks.0) {
                        warn!(
                            "scripting: api.spawn_entity: {:?} is not a block entity",
                            block
                        );
                        continue;
                    }
                    extra = crate::entities::SpawnExtra::BlockEntity(block);
                    block_pos = block_pos_from_state(kind, x, y, z);
                }
                spawns.write(crate::entities::SpawnEntityRequest {
                    kind,
                    state: exsolis_common::EntityState {
                        x,
                        y,
                        z,
                        yaw,
                        ..Default::default()
                    },
                    model,
                    scale,
                    block_pos,
                    extra,
                    player_token: None,
                });
            }
            ScriptRequest::DespawnEntity { entity_id } => {
                despawns.write(crate::entities::DespawnEntityRequest(entity_id));
            }
            ScriptRequest::SetEntityState {
                entity_id,
                x,
                y,
                z,
                yaw,
            } => {
                let Some(record) = registry.get(entity_id) else {
                    warn!("scripting: api.set_entity_state: unknown entity {entity_id}");
                    continue;
                };
                if !x.is_finite() || !y.is_finite() || !z.is_finite() || !yaw.is_finite() {
                    warn!("scripting: api.set_entity_state: non-finite state for {entity_id}");
                    continue;
                }
                commands
                    .entity(record.entity)
                    .insert(crate::entities::EntityTransform(
                        exsolis_common::EntityState {
                            x,
                            y,
                            z,
                            yaw,
                            ..record.state
                        },
                    ));
                // Push it out immediately rather than waiting for the next
                // sync: a mod that moves an entity expects clients to see it
                // move now.
                outgoing.write(OutgoingPacket::broadcast_unreliable(
                    ServerMessage::EntityStateUpdate {
                        entity_id,
                        state: exsolis_common::EntityState {
                            x,
                            y,
                            z,
                            yaw,
                            ..record.state
                        },
                    },
                ));
            }
            ScriptRequest::QueryBlockEntity { pos } => {
                // Mods get the id synchronously from `get_block_entity`, so
                // this variant only exists to make the lookup requestable
                // from a context without world access; the answer is logged
                // rather than pushed back into Lua.
                debug!(
                    "scripting: block entity at {pos:?} is {:?}",
                    registry.at_block(pos)
                );
            }
            ScriptRequest::UiMount {
                player_id,
                id,
                xml,
                state,
            } => {
                if xml.len() > exsolis_common::UI_MAX_XML_BYTES {
                    warn!("scripting: ui_mount: xml too large for {id}");
                    continue;
                }
                let mount_started = std::time::Instant::now();
                debug!(
                    target: "inventory.trace",
                    player = ?player_id,
                    screen = %id,
                    xml_bytes = xml.len(),
                    at_ms = exsolis_common::epoch_ms(),
                    "scripting: emitting UiMount"
                );
                ui_state.mount(&mut outgoing, player_id, &id, xml, state);
                debug!(
                    target: "inventory.trace",
                    player = ?player_id,
                    screen = %id,
                    mount_ms = mount_started.elapsed().as_secs_f64() * 1000.0,
                    at_ms = exsolis_common::epoch_ms(),
                    "scripting: UiMount emitted to outbox"
                );
            }
            ScriptRequest::UiPatch {
                player_id,
                id,
                patches,
            } => {
                // Preserve the logical batch as one packet. Emitting one
                // packet per operation made the client re-evaluate and
                // reconcile the screen repeatedly for a single UI refresh.
                ui_state.apply_patches(&mut outgoing, player_id, &id, patches);
            }
            ScriptRequest::UiHide { player_id, id } => {
                ui_state.hide(&mut outgoing, player_id, &id);
            }
        }
    }
}

/// Parse a mod-supplied entity kind name.
fn parse_entity_kind(name: &str) -> Result<exsolis_common::EntityKind, ()> {
    use exsolis_common::EntityKind;
    match name {
        "player" => Ok(EntityKind::Player),
        "block" => Ok(EntityKind::Block),
        "item" => Ok(EntityKind::Item),
        "prop" => Ok(EntityKind::Prop),
        _ => Err(()),
    }
}

/// The block position an entity state refers to, for block-kind entities.
fn block_pos_from_state(
    kind: exsolis_common::EntityKind,
    x: f32,
    y: f32,
    z: f32,
) -> Option<BlockPos> {
    (kind == exsolis_common::EntityKind::Block)
        .then(|| BlockPos::new(x.floor() as i32, y.floor() as i32, z.floor() as i32))
}

/// The block currently at `pos`, or air.
fn block_at(world: &ChunkWorld, pos: BlockPos) -> BlockId {
    let (coord, idx) = world_to_chunk_index(pos);
    world
        .ready
        .get(&coord)
        .and_then(|c| c.unpack())
        .map(|blocks| blocks[idx])
        .unwrap_or(AIR_ID)
}

const MOD_ACTION_MAX_DEPTH: usize = 8;
const MOD_ACTION_MAX_NODES: usize = 256;


/// The fixed set of `ServerMessage` kinds a mod is allowed to construct.
/// Deliberately a small allow-list, not a generic "serialize whatever
/// table the mod gives you" — mods are untrusted-ish content, and the
/// wire protocol is something clients hard-code assumptions about
/// (`lib.rs`'s `#[non_exhaustive]` comment), so letting a mod emit
/// arbitrary `ServerMessage` variants with malformed fields is a client
/// crash waiting to happen. Extend this list as mods need more, same as
/// `ClientMessage`/`ServerMessage` themselves get extended: append,
/// don't renumber.
fn build_server_message(kind: &str, _args: &[ScriptScalar]) -> Result<ServerMessage, String> {
    match kind {
        "ui_show" => Err("ui_show removed; use server UI mount/patch".to_owned()),
        "ui_hide" => Err("ui_hide removed; use server UI mount/patch".to_owned()),
        other => Err(format!("unknown message kind '{other}'")),
    }
}

/// Same mutate-then-notify-loaded-viewers logic as
/// `interaction.rs::apply_and_broadcast`, reachable from scripting too so
/// `api.set_block` behaves identically to a player-driven placement from
/// the client's point of view. Kept as its own copy rather than importing
/// `interaction`'s private helper — the two call sites have different
/// enough inputs (no inventory, no reach check: a mod is server-side
/// trusted code, not a client claim) that sharing the fn would mean
/// threading unused params through one side or the other.
fn set_block_and_broadcast(
    pos: BlockPos,
    block: BlockId,
    world: &mut ChunkWorld,
    outgoing: &mut MessageWriter<OutgoingPacket>,
    loaded_by: &Query<(&Player, &crate::chunks::ChunkRenderState)>,
    blocks: &crate::blocks::ServerBlocks,
) {
    let (coord, idx) = world_to_chunk_index(pos);

    let Some(existing) = world.ready.get(&coord) else {
        warn!("scripting: set_block: chunk {coord:?} not loaded");
        return;
    };
    let Some(updated) = existing.set_block(idx, block) else {
        warn!("scripting: set_block: bad index {idx} for chunk {coord:?}");
        return;
    };
    world.ready.insert(coord, updated);

    let kind = blocks.name(block).unwrap_or("exsolis:air").to_string();
    for (player, state) in loaded_by {
        if state.loaded.contains(&coord) {
            outgoing.write(OutgoingPacket::to(
                player.0,
                ServerMessage::BlockUpdate {
                    pos,
                    kind: kind.clone(),
                },
            ));
        }
    }
}
