use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub mod blocks;
mod chunk_blocks;
pub mod container;
pub mod inventory;

pub use blocks::{
    AIR_ID, BlockAnimCatalog, BlockAnimClip, BlockAnimMask, BlockAnimSet, BlockDef, BlockId,
    BlockRegistry, Facing, MultiblockLayout, MultiblockPart, is_air_like_name, mc_item_template,
    orientation_parts, placement_pick,
};
pub use chunk_blocks::{CHUNK_SIZE, CHUNK_VOLUME, ChunkBlocks};

/// Bumped to 3 for the entity messages (`SpawnEntity`, `DespawnEntity`,
/// `EntityStateUpdate`). `EntityKind` gained variants, so an old client's
/// decode of a new server's stream would desync rather than fail cleanly.
pub const PROTOCOL_ID: u64 = 7;
pub const SERVER_ADDR: &str = "127.0.0.1:5000";
pub const TICK_RATE: f32 = 20.0;

/// Wall-clock epoch milliseconds, for correlating `inventory.trace` /
/// `ui.perf` log lines across the client and server processes (same host).
pub fn epoch_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or_default()
}

/// Human-readable UTC timestamp for log file names: `YYYY-MM-DD_HH-MM-SS`.
pub fn log_timestamp_slug() -> String {
    let total = (epoch_ms() / 1000) as i64;
    let days = total.div_euclid(86_400);
    let sod = total.rem_euclid(86_400) as u32;
    let (y, m, d) = civil_from_days(days);
    let hh = sod / 3600;
    let mm = (sod % 3600) / 60;
    let ss = sod % 60;
    format!("{y:04}-{m:02}-{d:02}_{hh:02}-{mm:02}-{ss:02}")
}

// Howard Hinnant civil_from_days (public domain).
fn civil_from_days(days: i64) -> (i32, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u32;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    (year as i32, m, d)
}

/// Where players spawn, shared by server and client so they can't drift.
/// Terrain surface tops out around y=24, so this is just above ground.
pub const SPAWN_POS: [f32; 3] = [0.0, 28.0, 0.0];

pub type LevelId = u32;
pub type PlayerId = u64;

/// A stable asset name and the fastpak xxh3-64 checksum of its decoded bytes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssetHash {
    pub path: String,
    pub checksum: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ChunkCoord {
    pub x: i32,
    pub y: i32,
    pub z: i32,
}

impl ChunkCoord {
    pub fn new(x: i32, y: i32, z: i32) -> Self {
        Self { x, y, z }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct BlockPos {
    pub x: i32,
    pub y: i32,
    pub z: i32,
}

impl BlockPos {
    pub fn new(x: i32, y: i32, z: i32) -> Self {
        Self { x, y, z }
    }
}

/// `#[repr(u8)]` + explicit discriminants: the numeric id is what goes into
/// `ChunkBlocks` palettes on the wire. Never reorder/renumber existing
/// variants without bumping the protocol; append new ones and extend `ALL`.
/// Legacy numeric ids for the 11 built-in blocks (frozen for compat).
/// New code should use `BlockRegistry` names (`"exsolis:stone"`) instead.
pub mod legacy_ids {
    pub const AIR: u8 = 0;
    pub const STONE: u8 = 1;
    pub const DIRT: u8 = 2;
    pub const GRASS: u8 = 3;
    pub const SAND: u8 = 4;
    pub const WATER: u8 = 5;
    pub const SNOW: u8 = 6;
    pub const GLASS: u8 = 7;
    pub const LOG: u8 = 8;
    pub const LEAVES: u8 = 9;
    pub const CHEST: u8 = 10;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Face {
    Top,
    Bottom,
    Left,
    Right,
    Front,
    Back,
}

impl Face {
    pub fn normal(self) -> (i32, i32, i32) {
        match self {
            Face::Top => (0, 1, 0),
            Face::Bottom => (0, -1, 0),
            Face::Left => (-1, 0, 0),
            Face::Right => (1, 0, 0),
            Face::Front => (0, 0, 1),
            Face::Back => (0, 0, -1),
        }
    }
}

/// Animation state of a block entity: which pose its model should be in.
///
/// Server-authoritative: interactions resolve an action through a block's
/// animation set and the server broadcasts the resulting state; clients play
/// the clip the state names (see [`ServerMessage::BlockAnimState`]).
///
/// `#[repr(u8)]` + explicit discriminants: the numeric value is what goes
/// into the wire format. New states MUST be appended or the protocol shifts
/// (same rule as [`EntityKind`]).
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BlockAnimState {
    /// Closed / at-rest pose. The default for freshly placed blocks.
    Closed = 0,
    /// Open / fully posed. Doors, beds, pistons, ...
    Open = 1,
}

impl BlockAnimState {
    /// Stable name used by the animation config files (`"closed"`, `"open"`).
    pub fn as_str(self) -> &'static str {
        match self {
            BlockAnimState::Closed => "closed",
            BlockAnimState::Open => "open",
        }
    }

    /// Inverse of [`BlockAnimState::as_str`]; `None` for unknown states.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "closed" => Some(BlockAnimState::Closed),
            "open" => Some(BlockAnimState::Open),
            _ => None,
        }
    }
}

/// Server-allocated handle for anything in the world that is not a block:
/// players, block entities, dropped items and mod-spawned props.
pub type EntityId = u64;

/// What an [`EntityId`] refers to. Serialized as a bincode enum index, so new
/// kinds MUST be appended or every client's decode shifts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum EntityKind {
    /// A connected player. `entity_id` is stable for the whole session, so a
    /// client can correlate it with the `PlayerId` from `YourPlayerId`.
    Player,
    /// Bound to a `BlockPos` (a chest, a furnace, ...). Spawned and despawned
    /// by block changes, never moved by physics.
    Block,
    /// A dropped item stack, simulated with simple gravity.
    Item,
    /// A mod-spawned decorative prop with a model but no behaviour.
    Prop,
}

/// Server-authoritative placement + facing of an entity.
///
/// `anim` is locomotion the client can use to pick a clip without inferring it
/// from velocity deltas: the server already knows the authoritative speed, and
/// deriving speed client-side from unreliable position updates is noisy.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct EntityState {
    pub x: f32,
    pub y: f32,
    pub z: f32,
    pub yaw: f32,
    pub pitch: f32,
    /// Blocks/second along the horizontal facing. `0.0` means standing still.
    pub speed: f32,
    /// `true` while airborne, so the client can pick a non-ground clip.
    pub airborne: bool,
}

impl Default for EntityState {
    fn default() -> Self {
        Self {
            x: 0.0,
            y: 0.0,
            z: 0.0,
            yaw: 0.0,
            pitch: 0.0,
            speed: 0.0,
            airborne: false,
        }
    }
}

/// NOTE: no longer `Copy` — `UiAction` owns `String`s. Anything that copied a
/// `ClientMessage` implicitly now needs `.clone()` (or a move).
#[non_exhaustive]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ClientMessage {
    MoveAndLook {
        x: f32,
        y: f32,
        z: f32,
        yaw: f32,
        pitch: f32,
    },
    Look {
        yaw: f32,
        pitch: f32,
    },
    PlaceBlock {
        pos: BlockPos,
        kind: String,
        /// Clicked face of the targeted block (placement cell minus target
        /// cell), for view-dependent blocks (stairs facing, slab halves,
        /// pillar axes, wall torches). Appended for wire compatibility.
        face: Face,
    },
    BreakBlock {
        pos: BlockPos,
    },
    SelectHotbar(u8),
    SetRenderDistance(u8),
    /// A UI interaction. `ui_id` is the screen the server mounted with
    /// `UiMount`, `element_id` the widget's `id` attribute (or an auto
    /// path like `#0.2.1` when it had none), `action` the raw `on-click`
    /// string (`"namespace:action"`), `data` the widget's optional `data`
    /// attribute. The server MUST treat all four as untrusted input.
    /// Appended last so existing variant indices don't shift.
    UiAction {
        ui_id: String,
        element_id: String,
        action: String,
        data: Option<String>,
    },
    /// A widget marked `draggable="true"` was dropped on a widget marked
    /// `droppable="true"` within the same `ui_id`, and their `drag-group`s
    /// matched (or neither specified one). Both element ids are whatever
    /// `UiAction.element_id` would be for that widget (explicit `id`, or
    /// the auto structural path). Like `UiAction`, the server MUST treat
    /// `source_id`/`target_id`/`data` as untrusted: the client only
    /// reports geometry, it never moves inventory items itself. Appended
    /// last so existing variant indices don't shift.
    UiDrag {
        ui_id: String,
        source_id: String,
        target_id: String,
        data: Option<String>,
    },
    KeybindAction {
        id: String, // "namespace:action"
        state: KeybindState,
    },
    /// Assets the client does not have (or has at a different content hash).
    AssetRequest {
        assets: Vec<AssetHash>,
    },
    /// The client has persisted and verified the requested assets.
    AssetSyncComplete,
    /// A client asset handler completed a server-requested preload.
    AssetLoadComplete {
        paths: Vec<String>,
    },
    /// Creative-tab request: give one stack of a registered block.
    /// The server validates the name and decides the slot; the client's
    /// inventory is updated via `InventorySync`. Appended last.
    CreativeGive {
        name: String,
    },
    /// Client intent: use a block entity at `pos` (right-click — open a door,
    /// sit in a bed, ...). The server resolves the block's animation set,
    /// applies the named action and owns the resulting state; it then
    /// broadcasts [`ServerMessage::BlockAnimState`] back. The action string
    /// is untrusted client input and MUST be length-checked before it reaches
    /// the resolver. Appended last so existing variant indices don't shift.
    UseBlock {
        pos: BlockPos,
        action: String,
    },
    /// Client has no cached copy of a screen the server `UiShow`n; asks the
    /// server to resend the full `UiMount` from its state store. Appended
    /// last so existing variant indices don't shift.
    UiResyncRequest {
        id: String,
    },
}

/// Typed value for SDUI state stores and patch payloads.
///
/// Wire format note: [`ServerMessage`] is serialized with bincode on the
/// network (see client/server `net.rs`). Bincode does not support serde's
/// adjacently/internally tagged enum representations, so this enum uses
/// the default externally-tagged representation (bincode variant index).
/// Do NOT add `#[serde(tag = ..., content = ...)]` here — it breaks
/// bincode deserialization (`deserialize_identifier`/`deserialize_any`)
/// and every `UiMount`/`UiPatch` packet gets dropped as unreadable.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UiValue {
    Null,
    Bool(bool),
    I64(i64),
    F64(f64),
    String(String),
    Array(Vec<UiValue>),
    Map(BTreeMap<String, UiValue>),
}

impl Default for UiValue {
    fn default() -> Self {
        Self::Null
    }
}

impl UiValue {
    pub fn object() -> Self {
        Self::Map(BTreeMap::new())
    }

    pub fn as_map(&self) -> Option<&BTreeMap<String, UiValue>> {
        match self {
            Self::Map(m) => Some(m),
            _ => None,
        }
    }

    pub fn as_array(&self) -> Option<&[UiValue]> {
        match self {
            Self::Array(a) => Some(a.as_slice()),
            _ => None,
        }
    }

    pub fn as_map_mut(&mut self) -> Option<&mut BTreeMap<String, UiValue>> {
        match self {
            Self::Map(m) => Some(m),
            _ => None,
        }
    }

    pub fn as_array_mut(&mut self) -> Option<&mut Vec<UiValue>> {
        match self {
            Self::Array(a) => Some(a),
            _ => None,
        }
    }
}

impl From<bool> for UiValue {
    fn from(value: bool) -> Self {
        Self::Bool(value)
    }
}
impl From<i64> for UiValue {
    fn from(value: i64) -> Self {
        Self::I64(value)
    }
}
impl From<i32> for UiValue {
    fn from(value: i32) -> Self {
        Self::I64(value as i64)
    }
}
impl From<u8> for UiValue {
    fn from(value: u8) -> Self {
        Self::I64(value as i64)
    }
}
impl From<usize> for UiValue {
    fn from(value: usize) -> Self {
        Self::I64(value as i64)
    }
}
impl From<f64> for UiValue {
    fn from(value: f64) -> Self {
        Self::F64(value)
    }
}
impl From<String> for UiValue {
    fn from(value: String) -> Self {
        Self::String(value)
    }
}
impl From<&str> for UiValue {
    fn from(value: &str) -> Self {
        Self::String(value.to_owned())
    }
}

/// A state-store patch for a mounted SDUI screen.
///
/// Wire format note: same bincode constraint as [`UiValue`] — externally
/// tagged representation only, no serde `tag` attribute.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UiPatchOp {
    /// Set/replace value at a dotted path (`slots.0.count`). Missing
    /// intermediate objects are created by the client runtime.
    Set { path: String, value: UiValue },
    /// Remove value at a dotted path.
    Remove { path: String },
    /// Replace the whole screen state.
    Replace { state: UiValue },
}

#[non_exhaustive]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ServerMessage {
    PlayerJoined(PlayerId),
    PlayerLeft(PlayerId),
    PlayerMoved {
        player_id: PlayerId,
        x: f32,
        y: f32,
        z: f32,
        yaw: f32,
        pitch: f32,
    },
    ChunkData {
        coord: ChunkCoord,
        blocks: ChunkBlocks,
    },
    ChunkUnload {
        coords: ChunkCoord,
    },
    BlockUpdate {
        pos: BlockPos,
        kind: String,
    },
    /// Authoritative position of the receiving player themself. Sent on the
    /// unreliable channel whenever it changes (and repeated a few ticks
    /// after it stops so a single dropped packet can't leave the client
    /// parked at a stale spot). Appended last so existing variant indices
    /// don't shift.
    YourPosition {
        x: f32,
        y: f32,
        z: f32,
    },
    /// Mount (or atomically replace) a named SDUI screen. `xml` is a
    /// template evaluated by the client against `state`. ReliableOrdered.
    UiMount {
        id: String,
        xml: String,
        state: UiValue,
        version: u64,
    },
    /// Apply incremental state patches to a mounted screen. Patches are
    /// applied in order by the client. ReliableOrdered.
    UiPatch {
        id: String,
        patches: Vec<UiPatchOp>,
        version: u64,
    },
    /// Unmount the named UI screen. Unknown ids are ignored. ReliableOrdered.
    UiHide {
        id: String,
    },
    /// Re-show a previously mounted (and since hidden) screen whose xml +
    /// state are unchanged since the client last received them. The client
    /// restores its cached copy; if it has none (evicted / new session) or
    /// the cached version mismatches, it answers with `ClientMessage::UiResyncRequest`.
    /// ReliableOrdered.
    UiShow {
        id: String,
        version: u64,
    },
    RegisterKeybind {
        id: String,          // e.g. "mymod:cast_spell"
        default_key: String, // e.g. "KeyF", "Space", "KeyE"
        description: String, // e.g. "Cast Primary Ability"
        category: String,    // e.g. "Combat"
    },
    UnregisterKeybind {
        id: String,
    },
    /// Server-authored catalog for the current session. The server remains the
    /// authority on which assets are required; client hashes only avoid transfers.
    AssetManifest {
        assets: Vec<AssetHash>,
        base_url: String,
    },
    /// Authenticated, short-lived HTTP(S) URL for a fastpak delta archive.
    AssetDownload {
        url: String,
        assets: Vec<AssetHash>,
    },
    /// Ask the client to make these assets resident through their registered handlers.
    AssetLoad {
        paths: Vec<String>,
    },
    /// New or changed assets are available; download and apply them immediately.
    AssetUpdate {
        url: String,
        assets: Vec<AssetHash>,
    },
    /// Files removed from the authoritative catalog during development.
    AssetRemove {
        paths: Vec<String>,
    },
    /// The server could not create the requested pak; clients may join with fallbacks.
    AssetDownloadFailed {
        reason: String,
    },
    /// A server-side mod asks clients to run a package-declared visual action.
    /// `payload_json` is interpreted by the matching client shader manifest;
    /// clients without a handler ignore it. Appended to preserve existing
    /// bincode variant indices.
    ModAction {
        id: String,
        payload_json: String,
    },
    /// Authenticated identity of the receiving client, for correlating local
    /// model transforms with server-authored actions. Appended for wire compatibility.
    YourPlayerId(PlayerId),
    /// Bring an entity into existence on the client. `model` is a catalog
    /// asset path (`models/girl.glb`) or `None` for entities that render
    /// nothing on their own (a block entity renders its block instead).
    /// ReliableOrdered. Appended last so existing variant indices don't shift.
    SpawnEntity {
        entity_id: EntityId,
        kind: EntityKind,
        state: EntityState,
        model: Option<String>,
        scale: f32,
        /// Set only for `EntityKind::Player`: the session-stable `PlayerId`
        /// this entity belongs to. Lets the client correlate the avatar
        /// with `YourPlayerId` and with mod effects that address players by
        /// id. Appended last so existing variant indices don't shift.
        player_id: Option<PlayerId>,
    },
    /// Remove an entity. Unknown ids are ignored. ReliableOrdered.
    /// Appended for wire compatibility.
    DespawnEntity {
        entity_id: EntityId,
    },
    /// Authoritative transform of an existing entity. Sent on the unreliable
    /// channel; the client interpolates between updates, so a dropped packet
    /// costs smoothness but never correctness. Appended for wire compatibility.
    EntityStateUpdate {
        entity_id: EntityId,
        state: EntityState,
    },
    /// Full sorted block-name list for the creative tab. Sent once per join
    /// (reliable). The client renders `block#<name>` icons from it.
    /// Appended last so existing variant indices don't shift.
    BlockList {
        blocks: Vec<String>,
    },
    /// Authoritative hotbar contents: `(block name, count)` per slot plus
    /// the selected index. Sent on join and after every change (give, place,
    /// break, select). The client renders exactly this. Appended last.
    InventorySync {
        slots: Vec<Option<(String, u8)>>,
        selected: u8,
    },
    /// Animation state of a block entity changed server-side (a door
    /// opening, a bed being slept in, ...). ReliableOrdered: a lost state
    /// packet must not leave a block stuck mid-animation. Appended last so
    /// existing variant indices don't shift.
    BlockAnimState {
        entity_id: EntityId,
        /// Registry name of the animated block (master for multiblock parts).
        block: String,
        state: BlockAnimState,
    },
    /// Incremental hotbar sync: only the slots that changed since the
    /// receiver's last applied sync, plus the authoritative selection.
    /// Sent after an inventory mutation (give / place / break / click /
    /// select) instead of re-sending the whole hotbar — and skipped
    /// entirely for no-op selects. `changes` holds one entry per changed
    /// hotbar slot as `(hotbar_index, contents)`; `contents` is the slot's
    /// new value (`None` when the slot was emptied, `Some((name, amount))`
    /// when a stack moved in). `selected: None` means "unchanged".
    /// Appended last so existing variant indices don't shift.
    InventorySyncDiff {
        changes: Vec<(u8, Option<(String, u8)>)>,
        selected: Option<u8>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum KeybindState {
    Pressed,
    Released,
}

pub const HOTBAR_SIZE: usize = 9;

// ---- SDUI limits, shared so server-side validation matches the client ----

/// Max size of one `UiMount.xml` payload. Sized for large UI templates
/// (~1200 `block#` cells in rows); reliable-ordered, sent on open only.
pub const UI_MAX_XML_BYTES: usize = 8 * 1024 * 1024;
/// Max length of `ui_id` / `element_id`.
pub const UI_MAX_ID_LEN: usize = 64;
/// Max length of `UiAction.action` and `UiAction.data`.
pub const UI_MAX_ACTION_LEN: usize = 256;
/// Max UI screens mounted at the same time on one client.
pub const UI_MAX_OPEN: usize = 32;
/// Max length of `UiDrag.source_id` / `target_id` — reuses the id budget
/// since both are `UiAction.element_id`-shaped.
pub const UI_DRAG_MAX_ID_LEN: usize = UI_MAX_ID_LEN;
/// Maximum namespaced mod action identifier sent to clients.
pub const MOD_ACTION_MAX_ID_BYTES: usize = 128;
/// Maximum UTF-8 JSON payload size for one mod action packet.
pub const MOD_ACTION_MAX_PAYLOAD_BYTES: usize = 4096;
/// Maximum asset path length for a `SpawnModel` request.
pub const MODEL_PATH_MAX_LEN: usize = 256;
/// Maximum decoded bytes for one GLB model. Models dwarf shaders/textures;
/// one oversized asset must not stall joins or exhaust GPU buffers.
pub const GLB_MAX_BYTES: usize = 64 * 1024 * 1024;
/// Maximum length of a block `UseBlock` action string (`"open"`, `"close"`,
/// `"toggle"`, ...). The action is untrusted client input, so it is bounded
/// before it reaches the state resolver.
pub const BLOCK_ACTION_MAX_LEN: usize = 32;

/// Mod action identifiers use the same `namespace:name` form as keybinds.
pub fn is_valid_mod_action_id(id: &str) -> bool {
    if id.is_empty() || id.len() > MOD_ACTION_MAX_ID_BYTES {
        return false;
    }
    let Some((namespace, name)) = id.split_once(':') else {
        return false;
    };
    !namespace.is_empty()
        && !name.is_empty()
        && namespace
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'/'))
}

#[cfg(test)]
mod ui_value_tests {
    use super::{ServerMessage, UiPatchOp, UiValue};
    use std::collections::BTreeMap;

    #[test]
    fn ui_value_serde_roundtrip() {
        let mut map = BTreeMap::new();
        map.insert("name".to_string(), UiValue::from("stone"));
        map.insert("count".to_string(), UiValue::from(64i32));
        map.insert("ok".to_string(), UiValue::from(true));
        let value = UiValue::Map(map);
        let json = serde_json::to_string(&value).unwrap();
        let back: UiValue = serde_json::from_str(&json).unwrap();
        assert_eq!(back, value);
    }

    #[test]
    fn ui_patch_serde_roundtrip() {
        let patches = vec![
            UiPatchOp::Set {
                path: "slots.0.count".to_string(),
                value: UiValue::from(3i32),
            },
            UiPatchOp::Remove {
                path: "held".to_string(),
            },
            UiPatchOp::Replace {
                state: UiValue::object(),
            },
        ];
        let json = serde_json::to_string(&patches).unwrap();
        let back: Vec<UiPatchOp> = serde_json::from_str(&json).unwrap();
        assert_eq!(back, patches);
    }

    /// Regression test: ServerMessage goes over the wire as bincode
    /// (client/server `net.rs`). Adjacently/internally tagged serde enums
    /// serialize with bincode but fail to deserialize, which silently
    /// dropped every UiMount/UiPatch packet ("bad packet from server").
    /// Pin the exact wire roundtrip for the SDUI messages and payloads.
    #[test]
    fn ui_messages_bincode_roundtrip() {
        let mut state = BTreeMap::new();
        state.insert("title".to_string(), UiValue::from("Inventory"));
        state.insert("selected".to_string(), UiValue::from(3i32));
        state.insert("ratio".to_string(), UiValue::from(1.5f64));
        state.insert("open".to_string(), UiValue::Bool(true));
        state.insert("held".to_string(), UiValue::Null);
        state.insert(
            "slots".to_string(),
            UiValue::Array(vec![UiValue::from(1i32), UiValue::from("wood")]),
        );

        let messages = [
            ServerMessage::UiMount {
                id: "inv".to_string(),
                xml: "<div>{{title}}</div>".to_string(),
                state: UiValue::Map(state),
                version: 1,
            },
            ServerMessage::UiPatch {
                id: "inv".to_string(),
                patches: vec![
                    UiPatchOp::Set {
                        path: "slots.0.count".to_string(),
                        value: UiValue::from(12i32),
                    },
                    UiPatchOp::Remove {
                        path: "held".to_string(),
                    },
                    UiPatchOp::Replace {
                        state: UiValue::object(),
                    },
                ],
                version: 2,
            },
            ServerMessage::UiHide {
                id: "inv".to_string(),
            },
            ServerMessage::UiShow {
                id: "inv".to_string(),
                version: 1,
            },
        ];

        for msg in &messages {
            let bytes = bincode::serialize(msg).unwrap();
            let back: ServerMessage = bincode::deserialize(&bytes).unwrap();
            match (&back, msg) {
                (
                    ServerMessage::UiMount {
                        id: a,
                        xml: b,
                        state: c,
                        ..
                    },
                    ServerMessage::UiMount {
                        id: d,
                        xml: e,
                        state: f,
                        ..
                    },
                ) => {
                    assert_eq!((a, b, c), (d, e, f));
                }
                (
                    ServerMessage::UiPatch {
                        id: a, patches: b, ..
                    },
                    ServerMessage::UiPatch {
                        id: c, patches: d, ..
                    },
                ) => {
                    assert_eq!((a, b), (c, d));
                }
                (ServerMessage::UiHide { id: a }, ServerMessage::UiHide { id: b }) => {
                    assert_eq!(a, b);
                }
                (ServerMessage::UiShow { id: a, .. }, ServerMessage::UiShow { id: b, .. }) => {
                    assert_eq!(a, b);
                }
                (a, b) => panic!("variant mismatch: {a:?} vs {b:?}"),
            }
        }
    }
}
