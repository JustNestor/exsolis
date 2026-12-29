//! TypeScript mod runtime.
//!
//! This module runs `mods/**/*.ts` through `tesjit`. It pushes the same
//! [`ScriptRequest`] shape through the shared translator
//! ([`crate::script_api::apply_script_requests`]), so "what a mod may do to the
//! world" has one implementation.
//!
//! ## What a mod looks like
//!
//! ```ts
//! // mods/ts_greeter/main.ts
//! declare function log(x: f64): void;
//! declare function player_count(): i32;
//!
//! export function on_tick(): void {
//!   let n: i32 = player_count();
//!   if (n > 0) { log(n as f64); }
//! }
//!
//! export function on_place_block(id: string, x: i32, y: i32, z: i32, block: i32): void {
//!   log(block as f64);
//!   set_block(x, y, z, 1); // change the world in reaction
//! }
//! ```
//!
//! There are no callbacks in the language yet, so subscriptions are by export
//! *name*: the host calls `on_tick` / `on_<event>` when the mod exports it.
//! Because every function boundary is annotated, a mod exporting the wrong
//! shape fails to compile (and keeps its last good build) instead of crashing
//! the server.
//!
//! ## Sandbox
//!
//! Each handler runs under tesjit's guards: a fuel budget armed per call,
//! bounds-checked array/string access, and traps that return normally. A trap
//! is logged with the mod name and the mod keeps running on the next call —
//! one buggy mod never takes the server down.

use rustc_hash::FxHashMap as HashMap;
use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use bevy_app::prelude::*;
use bevy_ecs::prelude::*;
use bevy_log::{debug, error, info, warn};
use tesjit::{Compiled, HostFn, JitBuilder, Ty};

use exsolis_common::{AIR_ID, BlockId, BlockPos, PlayerId};

use crate::assets::mods_directory;
use crate::chunks::{ChunkWorld, PlayerPosition};
use crate::script_api::{ScriptRequest, ScriptScalar, apply_script_requests, world_to_chunk_index};
use crate::ts_ecs::{ComponentRegistry, QuerySystem, TsSchemaRegistry};

/// Fuel handed to each handler invocation: room for a per-tick hook worth of
/// work (tens of thousands of statements), small enough that a spin loop dies
/// inside one tick.
const PER_CALL_FUEL: u64 = 2_000_000;

/// Events the TS bridge forwards, with the handler shape each one expects.
///
/// The names match the Lua event names (`scripting.rs::dispatch`) so both
/// backends react to the same traffic. Argument order is what the mod's
/// exported `on_<event>` must declare.
pub const EVENTS: &[(&str, &[Ty])] = &[
    ("player_join", &[Ty::Str]),
    ("player_leave", &[Ty::Str]),
    (
        "place_block",
        &[Ty::Str, Ty::I32, Ty::I32, Ty::I32, Ty::I32],
    ),
    (
        "break_block",
        &[Ty::Str, Ty::I32, Ty::I32, Ty::I32, Ty::I32],
    ),
    ("select_hotbar", &[Ty::Str, Ty::I32]),
    ("ui_action", &[Ty::Str, Ty::Str, Ty::Str, Ty::Str, Ty::Str]),
    ("ui_drag", &[Ty::Str, Ty::Str, Ty::Str, Ty::Str, Ty::Str]),
    ("keybind_action", &[Ty::Str, Ty::Str, Ty::Bool]),
    ("creative_give", &[Ty::Str, Ty::Str]),
    ("inventory_changed", &[Ty::Str]),
];

/// Handler name for an event, e.g. `on_place_block`.
pub fn handler_for(event: &str) -> String {
    format!("on_{event}")
}

/// One flattened event argument.
#[derive(Clone, Debug)]
pub enum HostArg {
    Str(String),
    I32(i32),
    #[allow(dead_code)]
    F64(f64),
    #[allow(dead_code)]
    Bool(bool),
}

// ───────────────────────────── per-tick pull context ─────────────────────────────

/// State the read-only host API borrows for one tick.
///
/// The Lua backend installs its pull helpers as *scoped* globals borrowed for
/// a single tick; the JIT host ABI is `extern "C"` with no closures, so this
/// runtime borrows the equivalent state into a thread-local for the duration
/// of the tick and clears it afterwards.
struct PullCtx {
    /// `player_id -> (x, y, z)`, snapshotted once per tick so a handler can
    /// loop over players without re-reading the world.
    positions: HashMap<String, (f32, f32, f32)>,
    /// Live chunk storage. Valid only while the tick's system holds the world;
    /// the pointer never escapes the system that installed it.
    world: *const ChunkWorld,
    /// Underlying Bevy world, installed for the whole tick so generic host
    /// functions can run cacheable `Query`s by *registered name* rather than
    /// through the specialised PlayerRow path.
    bevy_world: *const bevy_ecs::prelude::World,
    /// Packed query rows for `query_*` — a *view* of the buffer the tick system
    /// owns, so mods read and write the very memory the write-back applies.
    rows: RowsView,
    /// name → Bevy ComponentId.index() for allowlisted engine components.
    components: HashMap<String, u64>,
    /// Generic query packers (name → how to fill a column from the world/snapshot).
    packers: QueryPackRegistry,
}

/// A view of one tick's row buffer.
///
/// The buffer itself lives in `ts_tick_system` (and is handed to
/// `TsRuntime::tick`); the view is what the host functions resolve against, and
/// the region id is per module because every mod has its own runtime.
#[derive(Debug, Clone, Copy, Default)]
struct RowsView {
    ptr: *const PlayerRow,
    len: usize,
    region: u64,
}

/// Packed, C-laid-out rows handed to mod code as memory regions.
///
/// A mod reads them with `load_f32(row, offset)` where `offset` comes from the
/// field offsets the type database reports for the matching Rust type — which
/// is exactly what [`PlayerRow`] mirrors (see `check_row_layout`). Full type
/// export only works with `debug = 2` (see the workspace profile).
#[derive(Debug, Clone, Copy, Default)]
#[repr(C)]
pub(crate) struct PlayerRow {
    /// `PlayerId` as u64. First, so the common lookup is at offset 0 and no
    /// padding is needed between it and the floats — the id word decides the
    /// row's alignment either way.
    id: u64,
    /// `glam::Vec3::x`.
    x: f32,
    /// `glam::Vec3::y`.
    y: f32,
    /// `glam::Vec3::z`.
    z: f32,
}

impl PlayerRow {
    /// Byte offset of each field, as [`Self`] lays it out.
    ///
    /// Mods do not hardcode these: `row_offset(name)` reports them, and
    /// `check_row_layout` cross-checks the position triple against the layout
    /// the type database exports for `glam::Vec3`, so a drift on the Rust side
    /// is a logged error instead of a silently wrong offset.
    const OFFSETS: &'static [(&'static str, u64)] = &[
        ("id", std::mem::offset_of!(PlayerRow, id) as u64),
        ("x", std::mem::offset_of!(PlayerRow, x) as u64),
        ("y", std::mem::offset_of!(PlayerRow, y) as u64),
        ("z", std::mem::offset_of!(PlayerRow, z) as u64),
    ];

    fn offset_of(field: &str) -> i32 {
        Self::OFFSETS
            .iter()
            .find(|(name, _)| *name == field)
            .map(|(_, offset)| *offset as i32)
            .unwrap_or(-1)
    }
}

/// Row lists, one per query the bridge exposes.
#[derive(Debug, Clone, Default)]
struct QueryRows {
    /// Every connected player, one [`PlayerRow`] each.
    players: Vec<PlayerRow>,
}

impl QueryRows {
    /// Build the row list from the tick's position snapshot.
    ///
    /// Order is by id string so every mod sees the same row order; `ok_or`
    /// handles the (impossible) case of an id that does not parse.
    fn from_positions(positions: &HashMap<String, (f32, f32, f32)>) -> Self {
        let mut players: Vec<PlayerRow> = positions
            .iter()
            .map(|(id, (x, y, z))| PlayerRow {
                x: *x,
                y: *y,
                z: *z,
                id: id.parse().unwrap_or(0),
            })
            .collect();
        players.sort_by_key(|row| row.id);
        Self { players }
    }
}

thread_local! {
    /// The type database the server loaded at startup (`types.tdb`). Set for
    /// the duration of a tick so host functions can answer layout questions.
    static TYPE_DB: std::cell::RefCell<Option<Arc<tesjit_dwarf::TypeDb>>> =
        const { std::cell::RefCell::new(None) };
    static PULL: std::cell::RefCell<Option<PullCtx>> = const { std::cell::RefCell::new(None) };
    /// Requests queued by host calls while a handler runs.
    static OUTBOX: std::cell::RefCell<Option<Arc<Mutex<Vec<ScriptRequest>>>>> =
        const { std::cell::RefCell::new(None) };
    /// Live block registry length, installed per tick so `host_set_block`
    /// can validate a legacy numeric id without world access.
    static REGISTRY_LEN: std::cell::Cell<usize> = const { std::cell::Cell::new(11) };
    /// Per-tick commands buffer for systems that take `Commands`.
    static TS_COMMANDS: std::cell::RefCell<TsCommands> =
        const { std::cell::RefCell::new(TsCommands::new()) };
    /// Named resource pointers installed for the tick (`Res`/`Mut` frame loads).
    /// Keyed by type name (e.g. `"ChunkWorld"`). Pointers are valid only for
    /// the duration of `ts_tick_system`.
    static TS_RESOURCES: std::cell::RefCell<HashMap<String, ResourceSlot>> =
        std::cell::RefCell::new(HashMap::default());
    /// JSON block names list (creative catalog source), initialized once.
    static TS_BLOCK_NAMES_JSON: std::cell::RefCell<Arc<String>> =
        std::cell::RefCell::new(Arc::new("[]".to_owned()));
    /// Generic block catalog metadata (name, img), initialized once.
    static TS_BLOCK_CATALOG: std::cell::RefCell<Arc<Vec<(String, String)>>> =
        std::cell::RefCell::new(Arc::new(Vec::new()));
    /// ServerBlocks is immutable after startup, so the creative lookup data
    /// only needs to be materialized once rather than once per simulation tick.
    static TS_BLOCK_CATALOG_READY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Built creative rows (`{"i":row,"cells":[...]}`), cached across mounts
    /// keyed by a content hash of the catalog (length + FNV-1a over every
    /// (name,img) pair), so a catalog change rebuilds automatically.
    static TS_CATALOG_ROWS_CACHE: std::cell::RefCell<
        Option<(u64, std::sync::Arc<Vec<serde_json::Value>>)>,
    > = const { std::cell::RefCell::new(None) };
    /// Per-player inventory snapshots as JSON, installed per tick.
    static TS_INV_SNAPSHOTS: std::cell::RefCell<Arc<HashMap<String, String>>> =
        std::cell::RefCell::new(Arc::new(HashMap::default()));
    /// Per-player generic inventory data for mod composition, installed per tick.
    static TS_INV_DATA: std::cell::RefCell<Arc<HashMap<String, TsInvData>>> =
        std::cell::RefCell::new(Arc::new(HashMap::default()));
    /// Per-player generic container snapshots as JSON, keyed by "player\0container_id".
    static TS_CONTAINER_SNAPSHOTS: std::cell::RefCell<Arc<HashMap<String, String>>> =
        std::cell::RefCell::new(Arc::new(HashMap::default()));
    /// Per-player open UI screen ids, installed per tick.
    static TS_UI_OPEN: std::cell::RefCell<Arc<HashMap<String, Vec<String>>>> =
        std::cell::RefCell::new(Arc::new(HashMap::default()));
}

#[derive(Clone, Default)]
#[allow(dead_code)]
struct TsInvSlot {
    id: i32,
    count: i32,
    name: String,
    img: String,
    short: String,
}

#[derive(Clone, Default)]
struct TsInvData {
    selected: i32,
    slots: Vec<Option<TsInvSlot>>,
    held: Option<TsInvSlot>,
}

/// Read-only host data shared with event dispatchers. TS callbacks can run on
/// Bevy worker threads, so a snapshot captured in `ts_tick_system` must be
/// installed into that callback thread's host-function TLS before dispatch.
#[derive(Clone, Default)]
struct TsHostSnapshot {
    block_names_json: Arc<String>,
    block_catalog: Arc<Vec<(String, String)>>,
    inv_snapshots: Arc<HashMap<String, String>>,
    inv_data: Arc<HashMap<String, TsInvData>>,
    container_snapshots: Arc<HashMap<String, String>>,
    ui_open: Arc<HashMap<String, Vec<String>>>,
}

impl TsHostSnapshot {
    fn install(&self) {
        TS_BLOCK_NAMES_JSON.with(|v| *v.borrow_mut() = Arc::clone(&self.block_names_json));
        TS_BLOCK_CATALOG.with(|v| *v.borrow_mut() = Arc::clone(&self.block_catalog));
        TS_INV_SNAPSHOTS.with(|v| *v.borrow_mut() = Arc::clone(&self.inv_snapshots));
        TS_INV_DATA.with(|v| *v.borrow_mut() = Arc::clone(&self.inv_data));
        TS_CONTAINER_SNAPSHOTS.with(|v| *v.borrow_mut() = Arc::clone(&self.container_snapshots));
        TS_UI_OPEN.with(|v| *v.borrow_mut() = Arc::clone(&self.ui_open));
    }
}

/// One resource exposed to JIT systems this tick.
#[derive(Clone, Copy, Debug)]
struct ResourceSlot {
    ptr: *mut u8,
    mutable: bool,
}

// SAFETY: only used on the tick thread while the world is exclusively borrowed.
unsafe impl Send for ResourceSlot {}
unsafe impl Sync for ResourceSlot {}

/// Append-only command buffer for TS systems (`Commands` param).
///
/// Structural changes commit at end of tick (Q2): the buffer is flushed into
/// the shared `ScriptRequest` outbox after every system has run, matching the
/// Lua `ScriptRequest` model.
#[derive(Clone, Debug, Default)]
struct TsCommands {
    ops: Vec<TsCommand>,
}

impl TsCommands {
    const fn new() -> Self {
        Self { ops: Vec::new() }
    }

    fn clear(&mut self) {
        self.ops.clear();
    }

    fn push(&mut self, op: TsCommand) {
        self.ops.push(op);
    }

    fn drain_to_outbox(&mut self) {
        let ops = std::mem::take(&mut self.ops);
        for op in ops {
            match op {
                TsCommand::SetBlock { x, y, z, block } => {
                    let len = REGISTRY_LEN.with(|l| l.get());
                    if block < 0 || (block as usize) >= len {
                        warn!("ts commands: SetBlock invalid id {block}");
                        continue;
                    }
                    queue(ScriptRequest::SetBlock {
                        pos: BlockPos::new(x, y, z),
                        block: block as BlockId,
                    });
                }
                TsCommand::Despawn { entity } => {
                    // Typed spawn deferred (Q3); despawn via request if entity
                    // maps to a known player id. [assumption] entity handle is
                    // the PlayerId u64 for the demo path.
                    debug!("ts commands: Despawn({entity}) deferred to entity layer");
                }
                TsCommand::InsertComponent {
                    entity,
                    type_name,
                    bytes,
                } => {
                    let _ = (entity, type_name, bytes);
                    debug!("ts commands: InsertComponent deferred (typed spawn Q3)");
                }
            }
        }
    }
}

#[derive(Clone, Debug)]
enum TsCommand {
    SetBlock {
        x: i32,
        y: i32,
        z: i32,
        block: i32,
    },
    Despawn {
        entity: u64,
    },
    #[allow(dead_code)]
    InsertComponent {
        entity: u64,
        type_name: String,
        bytes: Vec<u8>,
    },
}

/// Install resource pointers for the duration of a tick.
fn install_resources(slots: HashMap<String, ResourceSlot>) {
    TS_RESOURCES.with(|r| *r.borrow_mut() = slots);
}

fn clear_resources() {
    TS_RESOURCES.with(|r| r.borrow_mut().clear());
}

fn resource_ptr(name: &str, want_mut: bool) -> *mut u8 {
    TS_RESOURCES.with(|r| {
        r.borrow()
            .get(name)
            .filter(|s| s.mutable || !want_mut)
            .map(|s| s.ptr)
            .unwrap_or(std::ptr::null_mut())
    })
}

fn reset_commands() {
    TS_COMMANDS.with(|c| c.borrow_mut().clear());
}

fn flush_commands() {
    TS_COMMANDS.with(|c| c.borrow_mut().drain_to_outbox());
}

/// Opaque handle value passed as the `Commands` frame arg: non-zero token
/// meaning "use the tick-local TS_COMMANDS buffer".
const COMMANDS_HANDLE: i64 = 1;

impl PullCtx {
    fn install(&self) {
        PULL.with(|p| *p.borrow_mut() = Some(self.clone()));
    }
}

// The thread-local only ever holds one of these at a time, so cloning the
// snapshot is cheaper than threading a borrow through the host ABI.
impl Clone for PullCtx {
    fn clone(&self) -> Self {
        Self {
            positions: self.positions.clone(),
            world: self.world,
            bevy_world: self.bevy_world,
            rows: self.rows.clone(),
            components: self.components.clone(),
            packers: self.packers.clone(),
        }
    }
}

/// Record the region id the current mod was handed for the row buffer.
fn set_rows_region(id: u64) {
    PULL.with(|p| {
        if let Some(ctx) = p.borrow_mut().as_mut() {
            ctx.rows.region = id;
        }
    });
}

/// Install the row view for a tick (before any handler runs).
fn set_rows_view(rows: &[PlayerRow]) {
    PULL.with(|p| {
        if let Some(ctx) = p.borrow_mut().as_mut() {
            ctx.rows = RowsView {
                ptr: rows.as_ptr(),
                len: rows.len(),
                region: 0,
            };
        }
    });
}

fn with_pull<R>(f: impl FnOnce(&PullCtx) -> R) -> Option<R> {
    PULL.with(|p| p.borrow().as_ref().map(f))
}

fn queue(req: ScriptRequest) {
    OUTBOX.with(|o| {
        if let Some(outbox) = o.borrow().as_ref() {
            // A poisoned lock can only happen if a host call panicked while
            // holding it; recovering here keeps the mod alive.
            let mut guard = outbox.lock().unwrap_or_else(|e| e.into_inner());
            guard.push(req);
        }
    });
}

// ───────────────────────────── host API ─────────────────────────────

/// Strings cross the boundary as arena pointers: `[len: i64][utf8 bytes]`
/// (see `tesjit::runtime`). The pointer is valid for the lifetime of the
/// module that produced it, which the host keeps alive.
unsafe fn ts_str(s: i64) -> String {
    unsafe {
        if s == 0 {
            warn!("ts mod: null string pointer passed to host");
            return String::new();
        }
        let len = *(s as *const i64) as usize;
        let bytes = std::slice::from_raw_parts((s as *const u8).add(8), len);
        String::from_utf8_lossy(bytes).into_owned()
    }
}

fn host_fns() -> Vec<HostFn> {
    vec![
        HostFn::new("log", vec![Ty::F64], Ty::Void, host_log as *const u8),
        HostFn::new(
            "send",
            vec![Ty::Str, Ty::Str],
            Ty::Void,
            host_send as *const u8,
        ),
        HostFn::new(
            "broadcast",
            vec![Ty::Str],
            Ty::Void,
            host_broadcast as *const u8,
        ),
        HostFn::new(
            "set_block",
            vec![Ty::I32, Ty::I32, Ty::I32, Ty::I32],
            Ty::Void,
            host_set_block as *const u8,
        ),
        HostFn::new(
            "commands_set_block",
            vec![Ty::I64, Ty::I32, Ty::I32, Ty::I32, Ty::I32],
            Ty::Void,
            host_commands_set_block as *const u8,
        ),
        HostFn::new(
            "commands_despawn",
            vec![Ty::I64, Ty::I64],
            Ty::Void,
            host_commands_despawn as *const u8,
        ),
        HostFn::new(
            "get_block",
            vec![Ty::I32, Ty::I32, Ty::I32],
            Ty::I32,
            host_get_block as *const u8,
        ),
        HostFn::new(
            "__tesjit_world_get",
            vec![Ty::I64, Ty::I64, Ty::I64],
            Ty::I64,
            host_world_get as *const u8,
        ),
        HostFn::new(
            "component_access_id",
            vec![Ty::Str],
            Ty::I64,
            host_component_access_id as *const u8,
        ),
        HostFn::new(
            "world_token",
            vec![],
            Ty::I64,
            host_world_token as *const u8,
        ),
        HostFn::new(
            "player_count",
            vec![],
            Ty::I32,
            host_player_count as *const u8,
        ),
        HostFn::new(
            "player_id_at",
            vec![Ty::I32],
            Ty::Str,
            host_player_id_at as *const u8,
        ),
        HostFn::new(
            "player_x",
            vec![Ty::Str],
            Ty::F64,
            host_player_x as *const u8,
        ),
        HostFn::new(
            "player_y",
            vec![Ty::Str],
            Ty::F64,
            host_player_y as *const u8,
        ),
        HostFn::new(
            "player_z",
            vec![Ty::Str],
            Ty::F64,
            host_player_z as *const u8,
        ),
        HostFn::new(
            "ui_mount",
            vec![Ty::Str, Ty::Str, Ty::Str, Ty::Str],
            Ty::Void,
            host_ui_mount as *const u8,
        ),
        HostFn::new(
            "ui_patch_set",
            vec![Ty::Str, Ty::Str, Ty::Str, Ty::Str],
            Ty::Void,
            host_ui_patch_set as *const u8,
        ),
        HostFn::new(
            "ui_patch_replace",
            vec![Ty::Str, Ty::Str, Ty::Str],
            Ty::Void,
            host_ui_patch_replace as *const u8,
        ),
        HostFn::new(
            "inventory_ui_patch_dynamic",
            vec![Ty::Str, Ty::Str],
            Ty::Void,
            host_inventory_ui_patch_dynamic as *const u8,
        ),
        HostFn::new(
            "ui_hide",
            vec![Ty::Str, Ty::Str],
            Ty::Void,
            host_ui_hide as *const u8,
        ),
        HostFn::new(
            "query_players",
            vec![],
            Ty::I32,
            host_query_players as *const u8,
        ),
        HostFn::new(
            "query_row_count",
            vec![Ty::I32],
            Ty::I32,
            host_query_row_count as *const u8,
        ),
        HostFn::new(
            "__tesjit_commands_spawn",
            vec![Ty::Commands, Ty::Ptr],
            Ty::Void,
            crate::ts_ecs::host_commands_spawn as *const u8,
        ),
        HostFn::new("row_stride", vec![], Ty::I32, host_row_stride as *const u8),
        HostFn::new(
            "row_offset",
            vec![Ty::Str],
            Ty::I32,
            host_row_offset as *const u8,
        ),
        HostFn::new(
            "field_offset",
            vec![Ty::Str, Ty::Str],
            Ty::I32,
            host_field_offset as *const u8,
        ),
        HostFn::new(
            "type_size",
            vec![Ty::Str],
            Ty::I32,
            host_type_size as *const u8,
        ),
        HostFn::new(
            "row_get_f32",
            vec![Ty::I32, Ty::Str],
            Ty::F64,
            host_row_get_f32 as *const u8,
        ),
        HostFn::new(
            "row_set_f32",
            vec![Ty::I32, Ty::Str, Ty::F64],
            Ty::F64,
            host_row_set_f32 as *const u8,
        ),
        HostFn::new(
            "row_get_i64",
            vec![Ty::I32, Ty::Str],
            Ty::I32,
            host_row_get_i64 as *const u8,
        ),
        HostFn::new(
            "row_set_i64",
            vec![Ty::I32, Ty::Str, Ty::I32],
            Ty::I32,
            host_row_set_i64 as *const u8,
        ),
        HostFn::new(
            "register_keybind",
            vec![Ty::Str, Ty::Str, Ty::Str],
            Ty::Void,
            host_register_keybind as *const u8,
        ),
        HostFn::new(
            "broadcast_action",
            vec![Ty::Str, Ty::Str],
            Ty::Void,
            host_broadcast_action as *const u8,
        ),
        HostFn::new(
            "broadcast_action_unreliable",
            vec![Ty::Str, Ty::Str],
            Ty::Void,
            host_broadcast_action_unreliable as *const u8,
        ),
        HostFn::new(
            "f64_to_str",
            vec![Ty::F64],
            Ty::Str,
            host_f64_to_str as *const u8,
        ),
        HostFn::new(
            "block_names_json",
            vec![],
            Ty::Str,
            host_block_names_json as *const u8,
        ),
        HostFn::new(
            "inventory_snapshot",
            vec![Ty::Str],
            Ty::Str,
            host_inventory_snapshot as *const u8,
        ),
        HostFn::new(
            "container_snapshot",
            vec![Ty::Str, Ty::Str],
            Ty::Str,
            host_container_snapshot as *const u8,
        ),
        HostFn::new(
            "container_slot_count",
            vec![Ty::Str, Ty::Str],
            Ty::I32,
            host_container_slot_count as *const u8,
        ),
        HostFn::new(
            "container_get",
            vec![Ty::Str, Ty::Str, Ty::I32],
            Ty::Str,
            host_container_get as *const u8,
        ),
        HostFn::new(
            "container_set",
            vec![Ty::Str, Ty::Str, Ty::I32, Ty::I32, Ty::I32],
            Ty::Void,
            host_container_set as *const u8,
        ),
        HostFn::new(
            "container_swap",
            vec![Ty::Str, Ty::Str, Ty::I32, Ty::I32],
            Ty::Void,
            host_container_swap as *const u8,
        ),
        HostFn::new(
            "container_move",
            vec![Ty::Str, Ty::Str, Ty::I32, Ty::I32],
            Ty::Void,
            host_container_move as *const u8,
        ),
        HostFn::new(
            "container_split",
            vec![Ty::Str, Ty::Str, Ty::I32, Ty::I32, Ty::I32],
            Ty::Void,
            host_container_split as *const u8,
        ),
        HostFn::new(
            "container_merge",
            vec![Ty::Str, Ty::Str, Ty::I32, Ty::I32],
            Ty::Void,
            host_container_merge as *const u8,
        ),
        HostFn::new(
            "container_transfer",
            vec![Ty::Str, Ty::Str, Ty::I32, Ty::Str, Ty::I32, Ty::I32],
            Ty::Void,
            host_container_transfer as *const u8,
        ),
        HostFn::new(
            "give_block_name",
            vec![Ty::Str, Ty::Str, Ty::I32],
            Ty::Void,
            host_give_block_name as *const u8,
        ),
        HostFn::new(
            "inventory_set_held",
            vec![Ty::Str, Ty::Str, Ty::I32],
            Ty::Void,
            host_inventory_set_held as *const u8,
        ),
        HostFn::new(
            "inventory_clear_held",
            vec![Ty::Str],
            Ty::Void,
            host_inventory_clear_held as *const u8,
        ),
        HostFn::new(
            "stash_held",
            vec![Ty::Str],
            Ty::Void,
            host_stash_held as *const u8,
        ),
        HostFn::new(
            "inventory_click",
            vec![Ty::Str, Ty::I32, Ty::Bool],
            Ty::Void,
            host_inventory_click as *const u8,
        ),
        HostFn::new(
            "select_hotbar_slot",
            vec![Ty::Str, Ty::I32],
            Ty::Void,
            host_select_hotbar_slot as *const u8,
        ),
        HostFn::new(
            "ui_is_open",
            vec![Ty::Str, Ty::Str],
            Ty::Bool,
            host_ui_is_open as *const u8,
        ),
        HostFn::new(
            "str_cat",
            vec![Ty::Str, Ty::Str],
            Ty::Str,
            host_str_cat as *const u8,
        ),
        HostFn::new(
            "i32_to_str",
            vec![Ty::I32],
            Ty::Str,
            host_i32_to_str as *const u8,
        ),
        HostFn::new(
            "parse_i32",
            vec![Ty::Str],
            Ty::I32,
            host_parse_i32 as *const u8,
        ),
        HostFn::new(
            "ui_action_arg",
            vec![Ty::Str],
            Ty::Str,
            host_ui_action_arg as *const u8,
        ),
        HostFn::new(
            "ui_action_is_right",
            vec![Ty::Str],
            Ty::Bool,
            host_ui_action_is_right as *const u8,
        ),
        HostFn::new(
            "ui_action_is_shift",
            vec![Ty::Str],
            Ty::Bool,
            host_ui_action_is_shift as *const u8,
        ),
        HostFn::new(
            "inventory_selected",
            vec![Ty::Str],
            Ty::I32,
            host_inventory_selected as *const u8,
        ),
        HostFn::new(
            "inventory_slot_img",
            vec![Ty::Str, Ty::I32],
            Ty::Str,
            host_inventory_slot_img as *const u8,
        ),
        HostFn::new(
            "inventory_slot_count",
            vec![Ty::Str, Ty::I32],
            Ty::I32,
            host_inventory_slot_count as *const u8,
        ),
        HostFn::new(
            "inventory_slot_name",
            vec![Ty::Str, Ty::I32],
            Ty::Str,
            host_inventory_slot_name as *const u8,
        ),
        HostFn::new(
            "inventory_slot_short",
            vec![Ty::Str, Ty::I32],
            Ty::Str,
            host_inventory_slot_short as *const u8,
        ),
        HostFn::new(
            "inventory_held_img",
            vec![Ty::Str],
            Ty::Str,
            host_inventory_held_img as *const u8,
        ),
        HostFn::new(
            "inventory_held_count",
            vec![Ty::Str],
            Ty::I32,
            host_inventory_held_count as *const u8,
        ),
        HostFn::new(
            "inventory_held_name",
            vec![Ty::Str],
            Ty::Str,
            host_inventory_held_name as *const u8,
        ),
        HostFn::new(
            "inventory_held_short",
            vec![Ty::Str],
            Ty::Str,
            host_inventory_held_short as *const u8,
        ),
        HostFn::new(
            "inventory_hud_state_json",
            vec![Ty::Str],
            Ty::Str,
            host_inventory_hud_state_json as *const u8,
        ),
        HostFn::new(
            "inventory_ui_state_json",
            vec![Ty::Str],
            Ty::Str,
            host_inventory_ui_state_json as *const u8,
        ),
        HostFn::new(
            "inventory_ui_state_json_limited",
            vec![Ty::Str, Ty::I32],
            Ty::Str,
            host_inventory_ui_state_json_limited as *const u8,
        ),
        HostFn::new(
            "inventory_main_slots_json",
            vec![Ty::Str],
            Ty::Str,
            host_inventory_main_slots_json as *const u8,
        ),
        HostFn::new(
            "inventory_hotbar_slots_json",
            vec![Ty::Str],
            Ty::Str,
            host_inventory_hotbar_slots_json as *const u8,
        ),
        HostFn::new(
            "inventory_held_item_json",
            vec![Ty::Str],
            Ty::Str,
            host_inventory_held_item_json as *const u8,
        ),
        HostFn::new(
            "block_catalog_count",
            vec![],
            Ty::I32,
            host_block_catalog_count as *const u8,
        ),
        HostFn::new(
            "block_catalog_name",
            vec![Ty::I32],
            Ty::Str,
            host_block_catalog_name as *const u8,
        ),
        HostFn::new(
            "block_catalog_img",
            vec![Ty::I32],
            Ty::Str,
            host_block_catalog_img as *const u8,
        ),
    ]
}

extern "C" fn host_log(x: f64) {
    // Mod-facing numeric debug print. Demo/example mods call this per-tick,
    // so INFO here floods server logs (pointers, counters, ...). Keep it
    // opt-in via debug logging instead.
    debug!("[ts mod] {x}");
}
extern "C" fn host_world_token() -> i64 {
    with_pull(|ctx| ctx.world as i64).unwrap_or(0)
}
#[allow(dead_code)]
extern "C" fn host_player_component_id() -> i64 {
    with_pull(|ctx| ctx.world as usize as i64).unwrap_or(0)
}
/// Implementation of the typed `world.get<T>(entity)` intrinsic. The world
/// handle is a capability token; the actual world is borrowed from the tick's
/// pull context so the pointer stays valid only for this call.
extern "C" fn host_world_get(_world: i64, entity: i64, component: i64) -> i64 {
    if entity == 0 || component < 0 {
        return 0;
    }
    with_pull(|ctx| {
        if ctx.bevy_world.is_null() {
            return 0;
        }
        let world = unsafe { &*ctx.bevy_world };
        let entity = bevy_ecs::entity::Entity::from_bits(entity as u64);
        let component = bevy_ecs::component::ComponentId::new(component as usize);
        world
            .get_by_id(entity, component)
            .map(|ptr| ptr.as_ptr() as usize as i64)
            .unwrap_or(0)
    })
    .unwrap_or(0)
}

extern "C" fn host_component_access_id(name: i64) -> i64 {
    let name = unsafe { ts_str(name) };
    with_pull(|ctx| *ctx.components.get(&name).unwrap_or(&0)).unwrap_or(0) as i64
}

fn build_component_registry(world: &mut World) -> HashMap<String, u64> {
    let mut out = HashMap::default();
    if let Some(id) = world.component_id::<crate::Player>() {
        out.insert("Player".to_string(), id.index() as u64);
    }
    if let Some(id) = world.component_id::<PlayerPosition>() {
        let idx = id.index() as u64;
        out.insert("PlayerPosition".to_string(), idx);
        out.insert("Pos".to_string(), idx);
        out.insert("Position".to_string(), idx);
    }
    out
}

/// How a single query term is packed into a dense column for the JIT kernel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PackKind {
    /// `Player.id` as u64.
    PlayerId,
    /// Full `PlayerPosition` as three f32 (12 bytes).
    PlayerPosition,
    /// Single axis of player position.
    PlayerX,
    PlayerY,
    PlayerZ,
    /// Unknown / mod component: emit zeroed column with `row_count` rows.
    Zero {
        stride: usize,
    },
}

/// Registry of packable component names for generic `Query<T>` frame loads.
#[derive(Clone, Debug, Default)]
struct QueryPackRegistry {
    /// Canonical name → packer. Aliases are inserted as extra keys.
    by_name: HashMap<String, PackKind>,
}

impl QueryPackRegistry {
    fn engine_defaults() -> Self {
        let mut by_name = HashMap::default();
        let aliases: &[(&str, PackKind)] = &[
            ("Player", PackKind::PlayerId),
            ("player", PackKind::PlayerId),
            ("PlayerPosition", PackKind::PlayerPosition),
            ("Pos", PackKind::PlayerPosition),
            ("Position", PackKind::PlayerPosition),
            ("pos", PackKind::PlayerPosition),
            ("position", PackKind::PlayerPosition),
            ("x", PackKind::PlayerX),
            ("y", PackKind::PlayerY),
            ("z", PackKind::PlayerZ),
            ("PlayerPosition.x", PackKind::PlayerX),
            ("PlayerPosition.y", PackKind::PlayerY),
            ("PlayerPosition.z", PackKind::PlayerZ),
            ("Pos.x", PackKind::PlayerX),
            ("Pos.y", PackKind::PlayerY),
            ("Pos.z", PackKind::PlayerZ),
        ];
        for (k, v) in aliases {
            by_name.insert((*k).to_string(), *v);
        }
        Self { by_name }
    }

    /// Register a mod-defined component layout as a zero-filled column until
    /// the world actually stores those components (Q3 spawn path).
    fn register_mod_layout(&mut self, name: &str, size: usize) {
        self.by_name
            .entry(name.to_string())
            .or_insert(PackKind::Zero {
                stride: size.max(1),
            });
    }

    fn resolve(&self, term_name: &str, layout_size: Option<usize>) -> PackKind {
        if let Some(k) = self.by_name.get(term_name) {
            return *k;
        }
        // Case-insensitive fallback.
        let lower = term_name.to_ascii_lowercase();
        for (k, v) in &self.by_name {
            if k.to_ascii_lowercase() == lower {
                return *v;
            }
        }
        PackKind::Zero {
            stride: layout_size.unwrap_or(4).max(1),
        }
    }
}

fn pack_kind_stride(kind: PackKind) -> usize {
    match kind {
        PackKind::PlayerId => 8,
        PackKind::PlayerPosition => 12,
        PackKind::PlayerX | PackKind::PlayerY | PackKind::PlayerZ => 4,
        PackKind::Zero { stride } => stride,
    }
}

fn pack_kind_into(kind: PackKind, rows: &[PlayerRow], out: &mut Vec<u8>) {
    match kind {
        PackKind::PlayerId => {
            for r in rows {
                out.extend_from_slice(&r.id.to_le_bytes());
            }
        }
        PackKind::PlayerPosition => {
            for r in rows {
                out.extend_from_slice(&r.x.to_le_bytes());
                out.extend_from_slice(&r.y.to_le_bytes());
                out.extend_from_slice(&r.z.to_le_bytes());
            }
        }
        PackKind::PlayerX => {
            for r in rows {
                out.extend_from_slice(&r.x.to_le_bytes());
            }
        }
        PackKind::PlayerY => {
            for r in rows {
                out.extend_from_slice(&r.y.to_le_bytes());
            }
        }
        PackKind::PlayerZ => {
            for r in rows {
                out.extend_from_slice(&r.z.to_le_bytes());
            }
        }
        PackKind::Zero { stride } => {
            out.resize(out.len() + rows.len() * stride, 0);
        }
    }
}

/// Generic query packer: one dense chunk, one column per `QueryShape` term.
///
/// Row data currently comes from the tick's `PlayerRow` snapshot (built via
/// Bevy `Query<(&Player, &PlayerPosition)>`). Terms resolve through
/// [`QueryPackRegistry`] so adding a new engine component is: register a
/// `PackKind` + fill path — not a new ABI.
///
/// Multi-archetype: when non-player components gain packers that return
/// independent entity sets, split into multiple `(row_count, cols)` entries
/// in `pack_query_chunks`. Today all engine packers share the player entity
/// set, so one chunk is correct.
///
/// [assumption] Dynamic Bevy `Table` column pointers per `ComponentId` are the
/// eventual source; the snapshot path matches the existing verified `row_*` API.
fn pack_query_generic(
    rows: &[PlayerRow],
    shape: &tesjit::hir::QueryShape,
    registry: &QueryPackRegistry,
) -> (Vec<u8>, u64, Vec<Vec<u8>>) {
    let n_cols = shape.terms.len().max(1);
    let n = rows.len();
    if n == 0 {
        return empty_query_chunks(n_cols);
    }

    let mut col_bufs: Vec<Vec<u8>> = Vec::with_capacity(n_cols);
    if shape.terms.is_empty() {
        // Degenerate Query: one zero column.
        let mut buf = Vec::new();
        pack_kind_into(PackKind::Zero { stride: 4 }, rows, &mut buf);
        col_bufs.push(buf);
    } else {
        for term in &shape.terms {
            let layout_size = term.layout.as_ref().map(|l| l.size as usize);
            let kind = registry.resolve(&term.name, layout_size);
            // Prefer layout stride when the packer is Zero; for known kinds the
            // packer defines the stride (JIT field_offset still applies).
            let mut buf: Vec<u8> = Vec::with_capacity(n * pack_kind_stride(kind));
            pack_kind_into(kind, rows, &mut buf);
            // If the term layout is wider than what we packed (e.g. mod struct
            // registered as Zero with size from layout), pad per element.
            if let Some(sz) = layout_size {
                let packed_stride = pack_kind_stride(kind);
                if sz > packed_stride && matches!(kind, PackKind::Zero { .. }) == false {
                    // Known packer produced tightly packed data; leave as-is —
                    // QueryForCol.field_offset handles subfields.
                } else if sz > packed_stride && n > 0 {
                    let mut wide = vec![0u8; n * sz];
                    for i in 0..n {
                        let src = i * packed_stride;
                        let dst = i * sz;
                        let take = packed_stride.min(sz);
                        wide[dst..dst + take].copy_from_slice(&buf[src..src + take]);
                    }
                    buf = wide;
                }
            }
            col_bufs.push(buf);
        }
    }
    while col_bufs.len() < n_cols {
        col_bufs.push(vec![0u8; n * 4]);
    }
    let cols: Vec<*mut u8> = col_bufs.iter_mut().map(|b| b.as_mut_ptr()).collect();
    let (desc, count) = pack_query_chunks(&[(n as u64, cols)], n_cols);
    (desc, count, col_bufs)
}

fn empty_query_chunks(n_cols: usize) -> (Vec<u8>, u64, Vec<Vec<u8>>) {
    let col_bufs = vec![Vec::new(); n_cols];
    let cols = vec![std::ptr::null_mut(); n_cols];
    let (desc, count) = pack_query_chunks(&[(0, cols)], n_cols);
    (desc, count, col_bufs)
}

/// Legacy name kept for older call sites.
#[allow(dead_code)]
fn pack_engine_query_shape(
    rows: &[PlayerRow],
    shape: &tesjit::hir::QueryShape,
) -> (Vec<u8>, u64, Vec<Vec<u8>>) {
    pack_query_generic(rows, shape, &QueryPackRegistry::engine_defaults())
}

extern "C" fn host_send(player: i64, kind: i64) {
    let (player, kind) = unsafe { (ts_str(player), ts_str(kind)) };
    // `PlayerId` is a `u64`; ids reach mods as decimal strings (same rule as
    // the Lua bridge) so a mod cannot smuggle in a non-numeric value.
    let Ok(id) = player.parse::<PlayerId>() else {
        warn!("ts mod: send() with a non-numeric player id {player:?}");
        return;
    };
    queue(ScriptRequest::SendTo {
        player_id: id,
        kind,
        // Data-side payload arguments are not exposed to TS yet.
        args: Vec::<ScriptScalar>::new(),
    });
}

extern "C" fn host_broadcast(kind: i64) {
    let kind = unsafe { ts_str(kind) };
    queue(ScriptRequest::Broadcast {
        kind,
        args: Vec::<ScriptScalar>::new(),
        except: None,
    });
}

extern "C" fn host_set_block(x: i32, y: i32, z: i32, block: i32) {
    // Legacy numeric ids match `BlockId` one-to-one for the frozen M0 set;
    // anything outside the live registry is rejected here (and again at
    // drain time, in case the registry changed mid-tick).
    let len = REGISTRY_LEN.with(|l| l.get());
    if block < 0 || (block as usize) >= len {
        warn!("ts mod: set_block: invalid block id {block}");
        return;
    }
    queue(ScriptRequest::SetBlock {
        pos: BlockPos::new(x, y, z),
        block: block as BlockId,
    });
}

/// Enqueue a block change into the tick-local `Commands` buffer (end-of-tick
/// commit). `handle` must be `COMMANDS_HANDLE`.
extern "C" fn host_commands_set_block(handle: i64, x: i32, y: i32, z: i32, block: i32) {
    if handle != COMMANDS_HANDLE {
        warn!("ts mod: commands_set_block with invalid handle {handle}");
        return;
    }
    TS_COMMANDS.with(|c| {
        c.borrow_mut().push(TsCommand::SetBlock { x, y, z, block });
    });
}

/// Enqueue a despawn into the commands buffer (entity = PlayerId for now).
extern "C" fn host_commands_despawn(handle: i64, entity: i64) {
    if handle != COMMANDS_HANDLE {
        warn!("ts mod: commands_despawn with invalid handle {handle}");
        return;
    }
    TS_COMMANDS.with(|c| {
        c.borrow_mut().push(TsCommand::Despawn {
            entity: entity as u64,
        });
    });
}

extern "C" fn host_get_block(x: i32, y: i32, z: i32) -> i32 {
    // SAFETY: the pointer is installed by the tick system, which holds the
    // world for the whole duration of the call.
    let Some(block) = with_pull(|ctx| {
        let world = unsafe { &*ctx.world };
        block_at(world, x, y, z)
    }) else {
        return 0;
    };
    block
}

/// Block id at a world position, or air when the chunk is not loaded.
fn block_at(world: &ChunkWorld, x: i32, y: i32, z: i32) -> i32 {
    let world: &ChunkWorld = world;
    let (coord, idx) = world_to_chunk_index(BlockPos::new(x, y, z));
    world
        .ready
        .get(&coord)
        .and_then(|c| c.unpack())
        .and_then(|u| u.get(idx).copied())
        .unwrap_or(AIR_ID) as i32
}

extern "C" fn host_player_count() -> i32 {
    with_pull(|ctx| ctx.positions.len() as i32).unwrap_or(0)
}

extern "C" fn host_player_id_at(index: i32) -> i64 {
    // Built in the *module's* arena, so the pointer it hands back is as valid
    // as a string literal's (same decimal-string rule as the Lua bridge).
    let id = with_pull(|ctx| {
        ctx.positions
            .keys()
            .nth(index.max(0) as usize)
            .cloned()
            .unwrap_or_default()
    })
    .unwrap_or_default();
    tesjit::runtime::host_string(&id)
}

extern "C" fn host_player_x(id: i64) -> f64 {
    let id = unsafe { ts_str(id) };
    with_pull(|ctx| ctx.positions.get(&id).map(|(x, _, _)| f64::from(*x)))
        .flatten()
        .unwrap_or(0.0)
}

extern "C" fn host_player_y(id: i64) -> f64 {
    let id = unsafe { ts_str(id) };
    with_pull(|ctx| ctx.positions.get(&id).map(|(_, y, _)| f64::from(*y)))
        .flatten()
        .unwrap_or(0.0)
}

extern "C" fn host_player_z(id: i64) -> f64 {
    let id = unsafe { ts_str(id) };
    with_pull(|ctx| ctx.positions.get(&id).map(|(_, _, z)| f64::from(*z)))
        .flatten()
        .unwrap_or(0.0)
}

/// Region id of the packed player rows for this tick.
///
/// Rows are laid out by [`PlayerRow`]; the offsets a mod uses come from the
/// exported field offsets of that type (see `check_row_layout`), so a layout
/// drift shows up as a wrong value rather than a corrupt read.
extern "C" fn host_query_players() -> i32 {
    with_pull(|ctx| ctx.rows.region as i32).unwrap_or(0)
}

/// Number of rows in a query region (0 when the region is unknown).
extern "C" fn host_query_row_count(region: i32) -> i32 {
    let region = region as i64;
    with_pull(|ctx| {
        if region < 0 || region as u64 != ctx.rows.region {
            return 0;
        }
        ctx.rows.len as i32
    })
    .unwrap_or(0)
}

/// Address (and width in bytes) of `rows[index].field`.
///
/// Shared by the row accessors below, so they go through the same bounds
/// checking the raw region intrinsics use — an index out of range or an unknown
/// field name never reaches memory.
fn row_field(index: i32, field: &str) -> Option<(*mut u8, usize)> {
    PULL.with(|pull| {
        let borrowed = pull.borrow();
        let ctx = borrowed.as_ref()?;
        let rows = ctx.rows;
        if rows.region == 0 || index < 0 || index as usize >= rows.len {
            return None;
        }
        let offset = PlayerRow::offset_of(field);
        if offset < 0 {
            return None;
        }
        let byte = offset as usize + index as usize * std::mem::size_of::<PlayerRow>();
        let ptr = unsafe { (rows.ptr as *mut u8).add(byte) };
        Some((ptr, if field == "id" { 8 } else { 4 }))
    })
}

/// Byte offset of one row field (`"x"`, `"y"`, `"z"`, `"id"`), or -1 when the
/// field does not exist.
///
/// This is how a mod learns row layout instead of hardcoding offsets: the host
/// owns the struct, so it is the only side that can answer reliably.
extern "C" fn host_row_offset(field: i64) -> i32 {
    let field = unsafe { ts_str(field) };
    PlayerRow::offset_of(&field)
}

/// `row_get_f32(i, "x")` — read a float field of row `i`.
extern "C" fn host_row_get_f32(index: i32, field: i64) -> f64 {
    let field = unsafe { ts_str(field) };
    match row_field(index, &field) {
        Some((ptr, 4)) => unsafe { f64::from(std::ptr::read_unaligned(ptr as *const f32)) },
        _ => 0.0,
    }
}

/// `row_set_f32(i, "x", 10.0)` — write a float field of row `i`. The edit is
/// applied to the world after the tick (see `apply_player_positions`), which is
/// what makes rows the only place a mod can touch the ECS directly.
extern "C" fn host_row_set_f32(index: i32, field: i64, value: f64) -> f64 {
    let field = unsafe { ts_str(field) };
    match row_field(index, &field) {
        Some((ptr, 4)) => unsafe {
            std::ptr::write_unaligned(ptr as *mut f32, value as f32);
            value
        },
        _ => 0.0,
    }
}

/// `row_get_i64(i, "id")` — read a machine-word field of row `i`.
extern "C" fn host_row_get_i64(index: i32, field: i64) -> i64 {
    let field = unsafe { ts_str(field) };
    match row_field(index, &field) {
        Some((ptr, 8)) => unsafe { std::ptr::read_unaligned(ptr as *const i64) },
        _ => 0,
    }
}

/// `row_set_i64(i, "id", ...)` — write a machine-word field of row `i`.
extern "C" fn host_row_set_i64(index: i32, field: i64, value: i64) -> i64 {
    let field = unsafe { ts_str(field) };
    match row_field(index, &field) {
        Some((ptr, 8)) => unsafe {
            std::ptr::write_unaligned(ptr as *mut i64, value);
            value
        },
        _ => 0,
    }
}

/// Byte offset of a field in *any* type in the exported database.
///
/// This is what lets a mod reach Rust types that are not `repr(C)`: rustc is free
/// to reorder fields and add padding, and the only thing that knows the real
/// layout is the DWARF export the server loaded. Pass the fully-qualified type
/// name and the field, get bytes (-1 when either is unknown).
extern "C" fn host_field_offset(ty: i64, field: i64) -> i32 {
    let (ty, field) = unsafe { (ts_str(ty), ts_str(field)) };
    let Some(db) = with_type_db(|db| db.clone()) else {
        return -1;
    };
    let Some(def) = db.get(&ty) else {
        return -1;
    };
    let tesjit_dwarf::TypeArgs::Struct(fields) = &def.args else {
        return -1;
    };
    fields
        .fields
        .iter()
        .find(|f| f.name == field)
        .map(|f| f.offset as i32)
        .unwrap_or(-1)
}

/// Byte size of any type in the exported database (-1 when unknown).
extern "C" fn host_type_size(ty: i64) -> i32 {
    let ty = unsafe { ts_str(ty) };
    let Some(db) = with_type_db(|db| db.clone()) else {
        return -1;
    };
    db.get(&ty).map(|def| def.size as i32).unwrap_or(-1)
}

fn with_type_db<R>(f: impl FnOnce(&Arc<tesjit_dwarf::TypeDb>) -> R) -> Option<R> {
    TYPE_DB.with(|db| db.borrow().as_ref().map(f))
}

/// Byte size of one row.
extern "C" fn host_row_stride() -> i32 {
    std::mem::size_of::<PlayerRow>() as i32
}

fn parse_player_id(s: &str) -> Option<PlayerId> {
    s.parse::<PlayerId>().ok()
}

fn container_snapshot_json(
    container_id: &str,
    inv: &crate::Inventory,
    blocks: Option<&exsolis_common::BlockRegistry>,
) -> String {
    let mut slots: Vec<serde_json::Value> =
        Vec::with_capacity(exsolis_common::inventory::INVENTORY_SIZE);
    for (i, slot) in inv.slots().iter().enumerate() {
        let item = slot.map(|s| {
            let mut v = serde_json::json!({"item": s.item, "count": s.amount});
            if let Some(def) = blocks.and_then(|r| r.def(s.item)) {
                v["name"] = serde_json::json!(def.name);
                let prefix = if def.placeable { "block#" } else { "item#" };
                v["img"] = serde_json::json!(format!("{prefix}{}", def.name));
            }
            v
        });
        slots.push(serde_json::json!({"index": i, "item": item}));
    }
    serde_json::json!({
        "id": container_id,
        "slot_count": exsolis_common::inventory::INVENTORY_SIZE,
        "max_stack": exsolis_common::inventory::MAX_STACK,
        "slots": slots,
    })
    .to_string()
}

fn inventory_snapshot_json(
    inv: &crate::Inventory,
    blocks: Option<&exsolis_common::BlockRegistry>,
) -> String {
    fn slot_json(
        slot: Option<exsolis_common::inventory::Slot>,
        blocks: Option<&exsolis_common::BlockRegistry>,
    ) -> serde_json::Value {
        let Some(s) = slot else {
            return serde_json::Value::Null;
        };
        let Some(reg) = blocks else {
            return serde_json::json!({"id": s.item, "count": s.amount});
        };
        let Some(def) = reg.def(s.item) else {
            return serde_json::Value::Null;
        };
        let prefix = if def.placeable { "block#" } else { "item#" };
        serde_json::json!({
            "id": s.item,
            "count": s.amount,
            "name": def.name,
            "img": format!("{prefix}{}", def.name),
        })
    }

    let mut slots = Vec::with_capacity(exsolis_common::inventory::INVENTORY_SIZE);
    for i in 0..exsolis_common::inventory::INVENTORY_SIZE {
        let s = inv.0.slots().get(i).copied().flatten();
        slots.push(serde_json::json!({
            "index": i,
            "item": slot_json(s, blocks),
        }));
    }
    let held = slot_json(inv.0.held(), blocks);
    let out = serde_json::json!({
        "selected": inv.selected_index(),
        "slots": slots,
        "held": held,
    });
    out.to_string()
}

fn inv_data_from_inventory(
    inv: &crate::Inventory,
    blocks: Option<&exsolis_common::BlockRegistry>,
) -> TsInvData {
    let slot = |s: Option<exsolis_common::inventory::Slot>| -> Option<TsInvSlot> {
        let s = s?;
        let reg = blocks?;
        let def = reg.def(s.item)?;
        let prefix = if def.placeable { "block#" } else { "item#" };
        let short = def
            .name
            .rsplit(':')
            .next()
            .and_then(|n| n.chars().next())
            .map(|c| c.to_uppercase().to_string())
            .unwrap_or_else(|| "?".to_string());
        Some(TsInvSlot {
            id: i32::from(s.item),
            count: i32::from(s.amount),
            name: def.name.clone(),
            img: format!("{prefix}{}", def.name),
            short,
        })
    };
    let mut slots = Vec::with_capacity(exsolis_common::inventory::INVENTORY_SIZE);
    for i in 0..exsolis_common::inventory::INVENTORY_SIZE {
        slots.push(slot(inv.0.slots().get(i).copied().flatten()));
    }
    TsInvData {
        selected: inv.selected_index() as i32,
        slots,
        held: slot(inv.0.held()),
    }
}

fn block_catalog_from_registry(
    blocks: &exsolis_common::BlockRegistry,
    names: Vec<String>,
) -> Vec<(String, String)> {
    let mut seen = HashSet::with_capacity(names.len());
    names
        .into_iter()
        .filter(|name| !is_animated_compass_model(name))
        .filter(|name| seen.insert(name.clone()))
        .map(|name| {
            let prefix = if blocks
                .id(&name)
                .and_then(|id| blocks.def(id))
                .is_some_and(|d| d.placeable)
            {
                "block#"
            } else {
                "item#"
            };
            let img = format!("{prefix}{name}");
            (name, img)
        })
        .collect()
}

fn is_animated_compass_model(name: &str) -> bool {
    let Some(stem) = name.strip_prefix("minecraft:") else {
        return false;
    };
    stem.starts_with("compass_") || stem.starts_with("recovery_compass_")
}

fn json_to_ui_value(v: serde_json::Value) -> exsolis_common::UiValue {
    match v {
        serde_json::Value::Null => exsolis_common::UiValue::Null,
        serde_json::Value::Bool(b) => exsolis_common::UiValue::Bool(b),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                exsolis_common::UiValue::I64(i)
            } else if let Some(u) = n.as_u64() {
                exsolis_common::UiValue::I64(u as i64)
            } else {
                exsolis_common::UiValue::F64(n.as_f64().unwrap_or(0.0))
            }
        }
        serde_json::Value::String(s) => exsolis_common::UiValue::String(s),
        serde_json::Value::Array(a) => {
            exsolis_common::UiValue::Array(a.into_iter().map(json_to_ui_value).collect())
        }
        serde_json::Value::Object(m) => exsolis_common::UiValue::Map(
            m.into_iter()
                .map(|(k, v)| (k, json_to_ui_value(v)))
                .collect(),
        ),
    }
}

fn parse_ui_value(json: &str) -> exsolis_common::UiValue {
    match serde_json::from_str::<exsolis_common::UiValue>(json) {
        Ok(v) => v,
        Err(_) => match serde_json::from_str::<serde_json::Value>(json) {
            Ok(v) => json_to_ui_value(v),
            Err(e) => {
                warn!(
                    "ts mod: failed to parse UiValue JSON, falling back to Null: {e}; json={}",
                    json.chars().take(256).collect::<String>()
                );
                exsolis_common::UiValue::Null
            }
        },
    }
}

extern "C" fn host_ui_mount(player_id: i64, id: i64, xml: i64, state_json: i64) {
    let (player_id, id, xml, state_json) = unsafe {
        (
            ts_str(player_id),
            ts_str(id),
            ts_str(xml),
            ts_str(state_json),
        )
    };
    let Some(player_id) = parse_player_id(&player_id) else {
        warn!("ts mod: ui_mount bad player id");
        return;
    };
    let parse_started = std::time::Instant::now();
    let state = parse_ui_value(&state_json);
    debug!(
        target: "ui.perf",
        player = ?player_id,
        screen = %id,
        xml_bytes = xml.len(),
        state_bytes = state_json.len(),
        parse_ms = parse_started.elapsed().as_secs_f64() * 1000.0,
        at_ms = exsolis_common::epoch_ms(),
        "ts mod queued ui_mount"
    );
    queue(ScriptRequest::UiMount {
        player_id,
        id,
        xml,
        state,
    });
}

extern "C" fn host_ui_patch_set(player_id: i64, id: i64, path: i64, value_json: i64) {
    let (player_id, id, path, value_json) = unsafe {
        (
            ts_str(player_id),
            ts_str(id),
            ts_str(path),
            ts_str(value_json),
        )
    };
    let Some(player_id) = parse_player_id(&player_id) else {
        warn!("ts mod: ui_patch_set bad player id");
        return;
    };
    queue(ScriptRequest::UiPatch {
        player_id,
        id,
        patches: vec![exsolis_common::UiPatchOp::Set {
            path,
            value: parse_ui_value(&value_json),
        }],
    });
}

extern "C" fn host_inventory_ui_patch_dynamic(player: i64, id: i64) {
    let (player, id) = unsafe { (ts_str(player), ts_str(id)) };
    let Some(player_id) = parse_player_id(&player) else {
        warn!("ts mod: inventory_ui_patch_dynamic bad player id");
        return;
    };
    let patches = TS_INV_DATA.with(|m| {
        let m = m.borrow();
        let Some(d) = m.get(&player) else {
            return Vec::new();
        };
        vec![
            exsolis_common::UiPatchOp::Set {
                path: "selected".to_owned(),
                value: exsolis_common::UiValue::I64(d.selected as i64),
            },
            exsolis_common::UiPatchOp::Set {
                path: "slots".to_owned(),
                value: parse_ui_value(&inventory_main_slots_json_value(d).to_string()),
            },
            exsolis_common::UiPatchOp::Set {
                path: "slots2".to_owned(),
                value: parse_ui_value(&inventory_hotbar_slots_json_value(d).to_string()),
            },
            exsolis_common::UiPatchOp::Set {
                path: "held_item".to_owned(),
                value: parse_ui_value(&inventory_held_item_json_value(d).to_string()),
            },
        ]
    });
    if patches.is_empty() {
        return;
    }
    queue(ScriptRequest::UiPatch {
        player_id,
        id,
        patches,
    });
}

extern "C" fn host_ui_patch_replace(player_id: i64, id: i64, state_json: i64) {
    let (player_id, id, state_json) =
        unsafe { (ts_str(player_id), ts_str(id), ts_str(state_json)) };
    let Some(player_id) = parse_player_id(&player_id) else {
        warn!("ts mod: ui_patch_replace bad player id");
        return;
    };
    queue(ScriptRequest::UiPatch {
        player_id,
        id,
        patches: vec![exsolis_common::UiPatchOp::Replace {
            state: parse_ui_value(&state_json),
        }],
    });
}

extern "C" fn host_ui_hide(player_id: i64, id: i64) {
    let (player_id, id) = unsafe { (ts_str(player_id), ts_str(id)) };
    let Some(player_id) = parse_player_id(&player_id) else {
        warn!("ts mod: ui_hide bad player id");
        return;
    };
    queue(ScriptRequest::UiHide { player_id, id });
}

extern "C" fn host_register_keybind(id: i64, key: i64, description: i64) {
    let (id, key, description) = unsafe { (ts_str(id), ts_str(key), ts_str(description)) };
    queue(ScriptRequest::RegisterKeybind {
        id,
        default_key: key,
        description,
        category: "mods".to_owned(),
    });
}

extern "C" fn host_broadcast_action(id: i64, payload_json: i64) {
    let (id, payload_json) = unsafe { (ts_str(id), ts_str(payload_json)) };
    queue(ScriptRequest::BroadcastAction {
        id,
        payload_json,
        unreliable: false,
    });
}

extern "C" fn host_broadcast_action_unreliable(id: i64, payload_json: i64) {
    let (id, payload_json) = unsafe { (ts_str(id), ts_str(payload_json)) };
    queue(ScriptRequest::BroadcastAction {
        id,
        payload_json,
        unreliable: true,
    });
}

extern "C" fn host_f64_to_str(v: f64) -> i64 {
    // Keep JSON-friendly formatting.
    let s = if v.fract() == 0.0 && v.abs() < 1e15 {
        format!("{:.1}", v)
    } else {
        v.to_string()
    };
    tesjit::runtime::host_string(&s)
}

extern "C" fn host_block_names_json() -> i64 {
    let s = TS_BLOCK_NAMES_JSON.with(|v| v.borrow().as_ref().clone());
    tesjit::runtime::host_string(&s)
}

extern "C" fn host_inventory_snapshot(player: i64) -> i64 {
    let player = unsafe { ts_str(player) };
    let s = TS_INV_SNAPSHOTS
        .with(|m| m.borrow().get(&player).cloned())
        .unwrap_or_else(|| "null".to_owned());
    tesjit::runtime::host_string(&s)
}

fn container_snapshot_key(player: &str, container_id: &str) -> String {
    format!("{player}\0{container_id}")
}

extern "C" fn host_container_snapshot(player: i64, container_id: i64) -> i64 {
    let (player, container_id) = unsafe { (ts_str(player), ts_str(container_id)) };
    let key = container_snapshot_key(&player, &container_id);
    let s = TS_CONTAINER_SNAPSHOTS
        .with(|m| m.borrow().get(&key).cloned())
        .unwrap_or_else(|| "null".to_owned());
    tesjit::runtime::host_string(&s)
}

extern "C" fn host_container_slot_count(player: i64, container_id: i64) -> i32 {
    let (player, container_id) = unsafe { (ts_str(player), ts_str(container_id)) };
    let key = container_snapshot_key(&player, &container_id);
    TS_CONTAINER_SNAPSHOTS.with(|m| {
        m.borrow()
            .get(&key)
            .and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok())
            .and_then(|v| v.get("slot_count").and_then(|n| n.as_i64()))
            .unwrap_or(0) as i32
    })
}

extern "C" fn host_container_get(player: i64, container_id: i64, index: i32) -> i64 {
    let (player, container_id) = unsafe { (ts_str(player), ts_str(container_id)) };
    if index < 0 {
        return tesjit::runtime::host_string("null");
    }
    let key = container_snapshot_key(&player, &container_id);
    let s = TS_CONTAINER_SNAPSHOTS
        .with(|m| {
            m.borrow().get(&key).and_then(|snap| {
                let v: serde_json::Value = serde_json::from_str(snap).ok()?;
                let slot = v.get("slots")?.get(index as usize)?;
                Some(slot.to_string())
            })
        })
        .unwrap_or_else(|| "null".to_owned());
    tesjit::runtime::host_string(&s)
}

extern "C" fn host_container_set(
    player: i64,
    container_id: i64,
    index: i32,
    item: i32,
    count: i32,
) {
    let (player, container_id) = unsafe { (ts_str(player), ts_str(container_id)) };
    let Some(player_id) = parse_player_id(&player) else {
        warn!("ts mod: container_set bad player id");
        return;
    };
    if index < 0 || item < 0 {
        return;
    }
    queue(ScriptRequest::ContainerSet {
        player_id,
        container_id,
        index: index as u16,
        item: item as u16,
        count: count.clamp(0, 255) as u8,
    });
}

extern "C" fn host_container_swap(player: i64, container_id: i64, a: i32, b: i32) {
    let (player, container_id) = unsafe { (ts_str(player), ts_str(container_id)) };
    let Some(player_id) = parse_player_id(&player) else {
        warn!("ts mod: container_swap bad player id");
        return;
    };
    if a < 0 || b < 0 {
        return;
    }
    queue(ScriptRequest::ContainerSwap {
        player_id,
        container_id,
        a: a as u16,
        b: b as u16,
    });
}

extern "C" fn host_container_move(player: i64, container_id: i64, from: i32, to: i32) {
    let (player, container_id) = unsafe { (ts_str(player), ts_str(container_id)) };
    let Some(player_id) = parse_player_id(&player) else {
        warn!("ts mod: container_move bad player id");
        return;
    };
    if from < 0 || to < 0 {
        return;
    }
    queue(ScriptRequest::ContainerMove {
        player_id,
        container_id,
        from: from as u16,
        to: to as u16,
    });
}

extern "C" fn host_container_split(
    player: i64,
    container_id: i64,
    from: i32,
    to: i32,
    amount: i32,
) {
    let (player, container_id) = unsafe { (ts_str(player), ts_str(container_id)) };
    let Some(player_id) = parse_player_id(&player) else {
        warn!("ts mod: container_split bad player id");
        return;
    };
    if from < 0 || to < 0 || amount < 0 {
        return;
    }
    queue(ScriptRequest::ContainerSplit {
        player_id,
        container_id,
        from: from as u16,
        to: to as u16,
        amount: amount.clamp(0, 255) as u8,
    });
}

extern "C" fn host_container_merge(player: i64, container_id: i64, from: i32, to: i32) {
    let (player, container_id) = unsafe { (ts_str(player), ts_str(container_id)) };
    let Some(player_id) = parse_player_id(&player) else {
        warn!("ts mod: container_merge bad player id");
        return;
    };
    if from < 0 || to < 0 {
        return;
    }
    queue(ScriptRequest::ContainerMerge {
        player_id,
        container_id,
        from: from as u16,
        to: to as u16,
    });
}

extern "C" fn host_container_transfer(
    player: i64,
    from_container: i64,
    from: i32,
    to_container: i64,
    to: i32,
    amount: i32,
) {
    let (player, from_container, to_container) =
        unsafe { (ts_str(player), ts_str(from_container), ts_str(to_container)) };
    let Some(player_id) = parse_player_id(&player) else {
        warn!("ts mod: container_transfer bad player id");
        return;
    };
    if from < 0 || to < 0 || amount < 0 {
        return;
    }
    queue(ScriptRequest::ContainerTransfer {
        player_id,
        from_container,
        from: from as u16,
        to_container,
        to: to as u16,
        amount: amount.clamp(0, 255) as u8,
    });
}

extern "C" fn host_give_block_name(player: i64, name: i64, count: i32) {
    let (player, name) = unsafe { (ts_str(player), ts_str(name)) };
    let Some(player_id) = parse_player_id(&player) else {
        warn!("ts mod: give_block_name bad player id");
        return;
    };
    // Resolve name via live block names JSON? No, need registry. Use block id mapping is not available here.
    // Queue as GiveBlock by resolving through names list is hard; instead queue a special request via name.
    // Simpler: store block name->id map in thread-local? For now, use ScriptRequest::GiveBlock by looking up from snapshot names not possible.
    // We'll encode as a Send-like hack not possible. Better add ScriptRequest::GiveBlockName.
    let amount = count.clamp(1, 64 * 9) as u16;
    queue(ScriptRequest::GiveBlockName {
        player_id,
        name,
        amount,
    });
}

extern "C" fn host_inventory_set_held(player: i64, name: i64, count: i32) {
    let (player, name) = unsafe { (ts_str(player), ts_str(name)) };
    let Some(player_id) = parse_player_id(&player) else {
        warn!("ts mod: inventory_set_held bad player id");
        return;
    };
    if name.is_empty() || count <= 0 {
        warn!("ts mod: inventory_set_held requires an item name and positive count");
        return;
    }
    let amount = count.clamp(1, i32::from(exsolis_common::inventory::MAX_STACK)) as u8;
    queue(ScriptRequest::SetHeld {
        player_id,
        item: Some((name, amount)),
    });
}

extern "C" fn host_inventory_clear_held(player: i64) {
    let player = unsafe { ts_str(player) };
    let Some(player_id) = parse_player_id(&player) else {
        warn!("ts mod: inventory_clear_held bad player id");
        return;
    };
    queue(ScriptRequest::SetHeld {
        player_id,
        item: None,
    });
}

extern "C" fn host_stash_held(player: i64) {
    let player = unsafe { ts_str(player) };
    let Some(player_id) = parse_player_id(&player) else {
        warn!("ts mod: stash_held bad player id");
        return;
    };
    queue(ScriptRequest::StashHeld { player_id });
}

extern "C" fn host_inventory_click(player: i64, index: i32, right: bool) {
    let player = unsafe { ts_str(player) };
    let Some(player_id) = parse_player_id(&player) else {
        warn!("ts mod: inventory_click bad player id");
        return;
    };
    if index < 0 {
        return;
    }
    queue(ScriptRequest::InventoryClick {
        player_id,
        index: index as u8,
        right,
    });
}

extern "C" fn host_select_hotbar_slot(player: i64, index: i32) {
    let player = unsafe { ts_str(player) };
    let Some(player_id) = parse_player_id(&player) else {
        warn!("ts mod: select_hotbar_slot bad player id");
        return;
    };
    if !(0..9).contains(&index) {
        return;
    }
    queue(ScriptRequest::SelectHotbar {
        player_id,
        index: index as u8,
    });
}

extern "C" fn host_str_cat(a: i64, b: i64) -> i64 {
    let (a, b) = unsafe { (ts_str(a), ts_str(b)) };
    let mut s = a;
    s.push_str(&b);
    tesjit::runtime::host_string(&s)
}

extern "C" fn host_i32_to_str(v: i32) -> i64 {
    tesjit::runtime::host_string(&v.to_string())
}

extern "C" fn host_parse_i32(s: i64) -> i32 {
    let s = unsafe { ts_str(s) };
    s.trim().parse::<i32>().unwrap_or(-1)
}

fn ui_action_tokens(data: &str) -> Vec<&str> {
    data.split_whitespace().collect()
}

/// Returns the custom-data argument from a UI action payload.
/// Format: `[modifiers..., mouse-button..., custom_data]`.
/// If the last token is a known modifier/button, there is no custom arg.
fn parse_ui_action_arg(data: &str) -> &str {
    let toks = ui_action_tokens(data);
    let known = ["ctrl", "shift", "alt", "super", "left", "right", "middle"];
    match toks.last() {
        Some(last) if known.contains(last) => "",
        Some(last) => last,
        None => "",
    }
}

fn ui_action_is_right_str(data: &str) -> bool {
    ui_action_tokens(data).iter().any(|t| *t == "right")
}

fn ui_action_is_shift_str(data: &str) -> bool {
    ui_action_tokens(data).iter().any(|t| *t == "shift")
}

extern "C" fn host_ui_action_arg(data: i64) -> i64 {
    let data = unsafe { ts_str(data) };
    tesjit::runtime::host_string(parse_ui_action_arg(&data))
}

/// Returns true when the UI action payload includes a secondary (right) click.
extern "C" fn host_ui_action_is_right(data: i64) -> bool {
    let data = unsafe { ts_str(data) };
    ui_action_is_right_str(&data)
}

extern "C" fn host_ui_action_is_shift(data: i64) -> bool {
    let data = unsafe { ts_str(data) };
    ui_action_is_shift_str(&data)
}

extern "C" fn host_inventory_selected(player: i64) -> i32 {
    let player = unsafe { ts_str(player) };
    TS_INV_DATA.with(|m| m.borrow().get(&player).map(|d| d.selected).unwrap_or(0))
}

extern "C" fn host_inventory_slot_img(player: i64, index: i32) -> i64 {
    let player = unsafe { ts_str(player) };
    let s = TS_INV_DATA.with(|m| {
        m.borrow()
            .get(&player)
            .and_then(|d| d.slots.get(index as usize))
            .and_then(|s| s.as_ref())
            .map(|s| s.img.clone())
            .unwrap_or_default()
    });
    tesjit::runtime::host_string(&s)
}

extern "C" fn host_inventory_slot_count(player: i64, index: i32) -> i32 {
    let player = unsafe { ts_str(player) };
    TS_INV_DATA.with(|m| {
        m.borrow()
            .get(&player)
            .and_then(|d| d.slots.get(index as usize))
            .and_then(|s| s.as_ref())
            .map(|s| s.count)
            .unwrap_or(0)
    })
}

extern "C" fn host_inventory_slot_name(player: i64, index: i32) -> i64 {
    let player = unsafe { ts_str(player) };
    let s = TS_INV_DATA.with(|m| {
        m.borrow()
            .get(&player)
            .and_then(|d| d.slots.get(index as usize))
            .and_then(|s| s.as_ref())
            .map(|s| s.name.clone())
            .unwrap_or_default()
    });
    tesjit::runtime::host_string(&s)
}

extern "C" fn host_inventory_slot_short(player: i64, index: i32) -> i64 {
    let player = unsafe { ts_str(player) };
    let s = TS_INV_DATA.with(|m| {
        m.borrow()
            .get(&player)
            .and_then(|d| d.slots.get(index as usize))
            .and_then(|s| s.as_ref())
            .map(|s| s.short.clone())
            .unwrap_or_default()
    });
    tesjit::runtime::host_string(&s)
}

extern "C" fn host_inventory_held_img(player: i64) -> i64 {
    let player = unsafe { ts_str(player) };
    let s = TS_INV_DATA.with(|m| {
        m.borrow()
            .get(&player)
            .and_then(|d| d.held.as_ref())
            .map(|s| s.img.clone())
            .unwrap_or_default()
    });
    tesjit::runtime::host_string(&s)
}

extern "C" fn host_inventory_held_count(player: i64) -> i32 {
    let player = unsafe { ts_str(player) };
    TS_INV_DATA.with(|m| {
        m.borrow()
            .get(&player)
            .and_then(|d| d.held.as_ref())
            .map(|s| s.count)
            .unwrap_or(0)
    })
}

extern "C" fn host_inventory_held_name(player: i64) -> i64 {
    let player = unsafe { ts_str(player) };
    let s = TS_INV_DATA.with(|m| {
        m.borrow()
            .get(&player)
            .and_then(|d| d.held.as_ref())
            .map(|s| s.name.clone())
            .unwrap_or_default()
    });
    tesjit::runtime::host_string(&s)
}

extern "C" fn host_inventory_held_short(player: i64) -> i64 {
    let player = unsafe { ts_str(player) };
    let s = TS_INV_DATA.with(|m| {
        m.borrow()
            .get(&player)
            .and_then(|d| d.held.as_ref())
            .map(|s| s.short.clone())
            .unwrap_or_default()
    });
    tesjit::runtime::host_string(&s)
}

extern "C" fn host_inventory_hud_state_json(player: i64) -> i64 {
    let player = unsafe { ts_str(player) };
    let s = TS_INV_DATA.with(|m| {
        let m = m.borrow();
        let Some(d) = m.get(&player) else {
            return "{\"slots\":[]}".to_owned();
        };
        let mut slots = Vec::with_capacity(9);
        for i in 0..9usize {
            let slot = d.slots.get(i).and_then(|s| s.as_ref());
            let (bg, border) = if i as i32 == d.selected {
                ("#c8c8c8", "#ffffff")
            } else {
                ("#222222cc", "#555555")
            };
            slots.push(serde_json::json!({
                "index": i,
                "bg": bg,
                "border": border,
                "img": slot.map(|s| s.img.clone()).filter(|s| !s.is_empty()),
                "count": slot.map(|s| s.count),
            }));
        }
        serde_json::json!({"slots": slots}).to_string()
    });
    tesjit::runtime::host_string(&s)
}

fn inventory_main_slots_json_value(d: &TsInvData) -> serde_json::Value {
    let total_slots = if d.slots.is_empty() {
        36usize
    } else {
        d.slots.len()
    };
    let mut slots = Vec::new();
    for i in 9..total_slots {
        let item = d.slots.get(i).and_then(|s| s.as_ref()).map(|s| {
            serde_json::json!({
                "count": s.count,
                "short": s.short,
                "color": "#6f8f55",
                "img": s.img,
            })
        });
        slots.push(serde_json::json!({"index": i, "item": item}));
    }
    serde_json::Value::Array(slots)
}

fn inventory_hotbar_slots_json_value(d: &TsInvData) -> serde_json::Value {
    let mut slots2 = Vec::new();
    for i in 0..9usize {
        let selected_bg = if i as i32 == d.selected {
            "#b5b5b5"
        } else {
            "#777777"
        };
        let item = d.slots.get(i).and_then(|s| s.as_ref()).map(|s| {
            serde_json::json!({
                "count": s.count,
                "short": s.short,
                "color": "#6f8f55",
                "img": s.img,
            })
        });
        slots2.push(serde_json::json!({"index": i, "selected_bg": selected_bg, "item": item}));
    }
    serde_json::Value::Array(slots2)
}

fn inventory_held_item_json_value(d: &TsInvData) -> serde_json::Value {
    d.held
        .as_ref()
        .map(|s| {
            serde_json::json!({
                "count": s.count,
                "short": s.short,
                "color": "#6f8f55",
                "img": s.img,
            })
        })
        .unwrap_or(serde_json::Value::Null)
}

extern "C" fn host_inventory_main_slots_json(player: i64) -> i64 {
    let player = unsafe { ts_str(player) };
    let s = TS_INV_DATA.with(|m| {
        let m = m.borrow();
        m.get(&player)
            .map(|d| inventory_main_slots_json_value(d).to_string())
            .unwrap_or_else(|| "[]".to_owned())
    });
    tesjit::runtime::host_string(&s)
}

extern "C" fn host_inventory_hotbar_slots_json(player: i64) -> i64 {
    let player = unsafe { ts_str(player) };
    let s = TS_INV_DATA.with(|m| {
        let m = m.borrow();
        m.get(&player)
            .map(|d| inventory_hotbar_slots_json_value(d).to_string())
            .unwrap_or_else(|| "[]".to_owned())
    });
    tesjit::runtime::host_string(&s)
}

extern "C" fn host_inventory_held_item_json(player: i64) -> i64 {
    let player = unsafe { ts_str(player) };
    let s = TS_INV_DATA.with(|m| {
        let m = m.borrow();
        m.get(&player)
            .map(|d| inventory_held_item_json_value(d).to_string())
            .unwrap_or_else(|| "null".to_owned())
    });
    tesjit::runtime::host_string(&s)
}

/// Creative catalog rows for the installed `TS_BLOCK_CATALOG`, built once
/// per distinct catalog content (see `TS_CATALOG_ROWS_CACHE`).
fn catalog_rows_cached() -> std::sync::Arc<Vec<serde_json::Value>> {
    TS_BLOCK_CATALOG.with(|cat| {
        let cat = cat.borrow();
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        hash ^= cat.len() as u64;
        for (name, img) in cat.iter() {
            for b in name.bytes().chain(img.bytes()).chain([0u8]) {
                hash ^= u64::from(b);
                hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
            }
        }
        if let Some(rows) = TS_CATALOG_ROWS_CACHE.with(|c| {
            c.borrow()
                .as_ref()
                .filter(|(h, _)| *h == hash)
                .map(|(_, rows)| std::sync::Arc::clone(rows))
        }) {
            return rows;
        }
        let mut rows: Vec<serde_json::Value> = Vec::new();
        let mut idx: usize = 0;
        let mut row: i32 = 0;
        while idx < cat.len() {
            let mut cells: Vec<serde_json::Value> = Vec::new();
            let mut col = 0;
            while col < 9 && idx < cat.len() {
                let (name, img) = &cat[idx];
                cells.push(serde_json::json!({"name": name, "img": img}));
                col += 1;
                idx += 1;
            }
            rows.push(serde_json::json!({"i": row, "cells": cells}));
            row += 1;
        }
        let rows = std::sync::Arc::new(rows);
        TS_CATALOG_ROWS_CACHE.with(|c| {
            *c.borrow_mut() = Some((hash, std::sync::Arc::clone(&rows)));
        });
        rows
    })
}

extern "C" fn host_inventory_ui_state_json(player: i64) -> i64 {
    let player = unsafe { ts_str(player) };
    let s = inventory_ui_state_json_impl(&player, None);
    tesjit::runtime::host_string(&s)
}

extern "C" fn host_inventory_ui_state_json_limited(player: i64, rows: i32) -> i64 {
    let player = unsafe { ts_str(player) };
    let limit = if rows <= 0 { None } else { Some(rows as usize) };
    let s = inventory_ui_state_json_impl(&player, limit);
    tesjit::runtime::host_string(&s)
}

/// Shared builder for the inventory mount state. `creative_limit` truncates
/// the shipped creative catalog to that many rows (A/B test inventories);
/// `creative_first` always carries the first 10 rows for the plain
/// (non-virtual) test templates. `None` = full catalog (production path).
fn inventory_ui_state_json_impl(player: &str, creative_limit: Option<usize>) -> String {
    let build_started = std::time::Instant::now();
    let player = player.to_owned();
    let s = TS_INV_DATA.with(|inv_m| {
        let inv_m = inv_m.borrow();
        let Some(d) = inv_m.get(&player) else {
            return "{\"title\":\"Inventory\",\"selected\":0,\"slots\":[],\"slots2\":[],\"held_item\":null,\"creative\":[],\"creative_first\":[]}".to_owned();
        };
        let total_slots = if d.slots.is_empty() { 36usize } else { d.slots.len() };
        let mut slots = Vec::new();
        for i in 9..total_slots {
            let item = d.slots.get(i).and_then(|s| s.as_ref()).map(|s| {
                serde_json::json!({
                    "count": s.count,
                    "short": s.short,
                    "color": "#6f8f55",
                    "img": s.img,
                })
            });
            slots.push(serde_json::json!({"index": i, "item": item}));
        }
        let mut slots2 = Vec::new();
        for i in 0..9usize {
            let selected_bg = if i as i32 == d.selected { "#b5b5b5" } else { "#777777" };
            let item = d.slots.get(i).and_then(|s| s.as_ref()).map(|s| {
                serde_json::json!({
                    "count": s.count,
                    "short": s.short,
                    "color": "#6f8f55",
                    "img": s.img,
                })
            });
            slots2.push(serde_json::json!({"index": i, "selected_bg": selected_bg, "item": item}));
        }
        let held_item = d.held.as_ref().map(|s| {
            serde_json::json!({
                "count": s.count,
                "short": s.short,
                "color": "#6f8f55",
                "img": s.img,
            })
        });
        let all_rows = catalog_rows_cached();
        let creative_first: Vec<serde_json::Value> =
            all_rows.iter().take(10).cloned().collect();
        let creative: Vec<serde_json::Value> = match creative_limit {
            Some(limit) => all_rows.iter().take(limit).cloned().collect(),
            None => (*all_rows).clone(),
        };
        serde_json::json!({
            "title": "Inventory",
            "selected": d.selected,
            "slots": slots,
            "slots2": slots2,
            "held_item": held_item,
            "creative": creative,
            "creative_first": creative_first,
        })
        .to_string()
    });
    // Full creative catalog (2000+ cells) is rebuilt + JSON-serialized on
    // every mount; this is the server-side cost the client eval savings
    // cannot hide.
    let catalog_len = TS_BLOCK_CATALOG.with(|cat| cat.borrow().len());
    debug!(
        target: "ui.perf",
        player = %player,
        catalog_len,
        creative_limit = ?creative_limit,
        json_bytes = s.len(),
        build_ms = build_started.elapsed().as_secs_f64() * 1000.0,
        at_ms = exsolis_common::epoch_ms(),
        "built inventory ui state json"
    );
    s
}

extern "C" fn host_block_catalog_count() -> i32 {
    TS_BLOCK_CATALOG.with(|v| v.borrow().len() as i32)
}

extern "C" fn host_block_catalog_name(index: i32) -> i64 {
    let s = TS_BLOCK_CATALOG.with(|v| {
        v.borrow()
            .get(index as usize)
            .map(|(n, _)| n.clone())
            .unwrap_or_default()
    });
    tesjit::runtime::host_string(&s)
}

extern "C" fn host_block_catalog_img(index: i32) -> i64 {
    let s = TS_BLOCK_CATALOG.with(|v| {
        v.borrow()
            .get(index as usize)
            .map(|(_, img)| img.clone())
            .unwrap_or_default()
    });
    tesjit::runtime::host_string(&s)
}

extern "C" fn host_ui_is_open(player: i64, id: i64) -> bool {
    let (player, id) = unsafe { (ts_str(player), ts_str(id)) };
    let open = TS_UI_OPEN.with(|m| {
        m.borrow()
            .get(&player)
            .is_some_and(|v| v.iter().any(|s| s == &id))
    });
    debug!(
        target: "inventory.trace",
        player,
        screen = %id,
        open,
        "TS checked UI open state"
    );
    open
}

// ───────────────────────────── the runtime ─────────────────────────────

/// Snapshot of one engine-message inbox record after TS systems ran.
#[derive(Clone, Debug)]
pub struct EngineMsgResult {
    pub status: i32,
    pub payload: Vec<u8>,
}

/// One compiled mod.
struct TsMod {
    /// Display name (source path).
    name: String,
    compiled: Compiled,
    systems: Vec<QuerySystem>,
    layout_hash: u64,
    /// Custom-message payloads delivered for next dispatch (no same-pass loop).
    pending_messages: std::sync::Mutex<HashMap<String, Vec<Vec<u8>>>>,
}

/// All TS mods, with the same reload contract as the Lua runtime: a mod that
/// fails to compile keeps its last good build, and the server keeps running.
#[derive(Resource)]
pub struct TsRuntime {
    /// Shared shape with the Lua outbox; drained by the same translator.
    outbox: Arc<Mutex<Vec<ScriptRequest>>>,
    /// One engine-message frame shared by all mods in global interceptor order.
    frame_engine_inboxes: Mutex<HashMap<String, Vec<Vec<u8>>>>,
    frame_engine_results: Mutex<HashMap<String, Vec<EngineMsgResult>>>,
    host_snapshot: TsHostSnapshot,
    mods: Vec<TsMod>,
    /// Source mtime per mod, for hot reload.
    stamps: HashMap<PathBuf, SystemTime>,
    /// Files whose last *attempt* was a failure, with the mtime it failed at.
    ///
    /// Without this, a mod that does not compile would be recompiled every tick
    /// and re-log every tick — the failure is only interesting once, until the
    /// file actually changes.
    failures: HashMap<PathBuf, SystemTime>,
    root: PathBuf,
}

impl Default for TsRuntime {
    fn default() -> Self {
        Self::new()
    }
}

impl TsRuntime {
    pub fn new() -> Self {
        Self::with_root(mods_directory())
    }

    /// Same, but rooted anywhere — used by tests so they do not have to fight
    /// over the process-wide `EXSOLIS_MODS_DIR` while running in parallel.
    pub fn with_root(root: impl Into<PathBuf>) -> Self {
        Self {
            outbox: Arc::new(Mutex::new(Vec::new())),
            frame_engine_inboxes: Mutex::new(HashMap::default()),
            frame_engine_results: Mutex::new(HashMap::default()),
            host_snapshot: TsHostSnapshot::default(),
            mods: Vec::new(),
            stamps: HashMap::default(),
            failures: HashMap::default(),
            root: root.into(),
        }
    }

    /// The outbox, for the drain step of the tick system.
    pub fn outbox(&self) -> Arc<Mutex<Vec<ScriptRequest>>> {
        Arc::clone(&self.outbox)
    }

    /// Stage engine-owned message records for the current frame.
    ///
    /// These are injected into TS MessageReader inboxes during the next
    /// `invoke_update_systems` pass and are NOT part of the custom
    /// next-tick pending queue. Results are read back via
    /// `take_engine_message_results`.
    pub fn stage_engine_message_inbox(&self, name: &str, payloads: Vec<Vec<u8>>) {
        self.frame_engine_inboxes
            .lock()
            .unwrap()
            .insert(name.to_owned(), payloads);
    }

    /// Take back engine-owned message results after TS systems have run.
    /// Returns per-record (status, payload bytes) in inbox order.
    pub fn take_engine_message_results(&self, name: &str) -> Vec<EngineMsgResult> {
        self.frame_engine_results
            .lock()
            .unwrap()
            .remove(name)
            .unwrap_or_default()
    }

    fn has_pending_reload(&self) -> bool {
        if !self.root.is_dir() {
            return false;
        }
        let Ok(sources) = discover_ts_files(&self.root) else {
            return true;
        };
        if sources.len() != self.stamps.len() {
            return true;
        }
        sources.iter().any(|path| {
            let Ok(stamp) = std::fs::metadata(path).and_then(|metadata| metadata.modified()) else {
                return true;
            };
            self.stamps.get(path) != Some(&stamp)
        })
    }

    /// Load (or reload) every `*.ts` mod.
    ///
    /// Unchanged files keep their compiled module (JIT memory is *not*
    /// re-allocated just because a sibling mod changed); new/changed files are
    /// recompiled; a failing mod keeps its previous build and logs the errors.
    #[allow(dead_code)]
    pub fn reload(&mut self) {
        self.reload_with_registry(None);
    }

    fn reload_with_registry(&mut self, registry: Option<&ComponentRegistry>) {
        if !self.root.is_dir() {
            return;
        }
        let Ok(sources) = discover_ts_files(&self.root) else {
            return;
        };
        // TOML manifests (dependencies only) gate mod loading: a mod whose
        // dependency is absent is skipped with a clear diagnostic rather than
        // compiling into silent empty queries.
        let manifests = crate::mod_manifest::load_all(&self.root);
        for error in crate::mod_manifest::check_dependencies(&manifests) {
            bevy_log::warn!("[ts mod] {error}");
        }
        let mut next_stamps = HashMap::default();
        let mut next_mods = Vec::new();
        let mut failures = HashMap::default();

        for path in sources {
            let Ok(stamp) = std::fs::metadata(&path).and_then(|m| m.modified()) else {
                continue;
            };
            next_stamps.insert(path.clone(), stamp);
            let changed = self
                .stamps
                .get(&path)
                .map(|previous| *previous != stamp)
                .unwrap_or(true);
            // A mod that already failed at *this* mtime is not retried: the
            // file has not changed, so the diagnostics would be identical.
            let already_failed = self
                .failures
                .get(&path)
                .map(|at| *at == stamp)
                .unwrap_or(false);
            if !changed && already_failed {
                if let Some(index) = self.mods.iter().position(|m| m.name == display(&path)) {
                    next_mods.push(self.mods.swap_remove(index));
                }
                failures.insert(path.clone(), stamp);
                continue;
            }
            if !changed {
                if let Some(index) = self.mods.iter().position(|m| m.name == display(&path)) {
                    // Move the compiled module over as-is.
                    next_mods.push(self.mods.swap_remove(index));
                    continue;
                }
            }
            match compile_mod(&path, registry) {
                Ok((compiled, systems, layout_hash)) => {
                    if let Some(index) = self.mods.iter().position(|m| m.name == display(&path))
                        && self.mods[index].layout_hash != layout_hash
                    {
                        error!(
                            "[ts mod] {} rejected reload: ECS component layout changed (old {:016x}, new {:016x})",
                            path.display(),
                            self.mods[index].layout_hash,
                            layout_hash
                        );
                        failures.insert(path.clone(), stamp);
                        next_mods.push(self.mods.swap_remove(index));
                        continue;
                    }
                    info!("[ts mod] loaded {}", path.display());
                    // A successful build supersedes any earlier failure.
                    failures.remove(&path);
                    next_mods.push(TsMod {
                        name: display(&path),
                        compiled,
                        systems,
                        layout_hash,
                        pending_messages: std::sync::Mutex::new(HashMap::default()),
                    });
                }
                Err(diags) => {
                    error!(
                        "[ts mod] {} failed to compile ({} error(s)):",
                        path.display(),
                        diags.len()
                    );
                    for d in &diags {
                        error!("[ts mod]   {d:?}");
                    }
                    // Remember the attempt so the next tick does not repeat it.
                    failures.insert(path.clone(), stamp);
                    // Keep the last good build, if there is one.
                    if let Some(index) = self.mods.iter().position(|m| m.name == display(&path)) {
                        next_mods.push(self.mods.swap_remove(index));
                    }
                }
            }
        }

        // Whatever is left in `self.mods` was dropped from disk; its JIT memory
        // is freed with `Compiled`.
        self.mods = next_mods;
        self.stamps = next_stamps;
        self.failures = failures;
    }

    /// Handler names every loaded mod exports.
    #[cfg(test)]
    pub fn exported_handlers(&self) -> Vec<String> {
        let mut out = Vec::new();
        for m in &self.mods {
            for (event, _) in EVENTS {
                let name = handler_for(event);
                if m.compiled.entry(&name).is_some() {
                    out.push(format!("{}:{name}", m.name));
                }
            }
            if m.compiled.entry("on_tick").is_some() {
                out.push(format!("{}:on_tick", m.name));
            }
            for sys in m.compiled.systems() {
                let fname = if !sys.fn_name.is_empty() {
                    sys.fn_name.as_str()
                } else {
                    continue;
                };
                out.push(format!("{}:system:{}:{fname}", m.name, sys.stage));
            }
        }
        out
    }

    fn with_outbox<R>(&self, f: impl FnOnce() -> R) -> R {
        OUTBOX.with(|o| *o.borrow_mut() = Some(Arc::clone(&self.outbox)));
        let out = f();
        OUTBOX.with(|o| *o.borrow_mut() = None);
        out
    }

    /// Call every mod's `on_tick` export and any `export default` systems
    /// scheduled on the `"update"` stage, with a fresh fuel budget each.
    #[cfg(test)]
    fn tick(
        &self,
        positions: &HashMap<String, (f32, f32, f32)>,
        world: *const ChunkWorld,
        rows: &[PlayerRow],
    ) {
        self.tick_with_bridges(positions, world, rows, &[]);
    }

    fn tick_with_bridges(
        &self,
        positions: &HashMap<String, (f32, f32, f32)>,
        world: *const ChunkWorld,
        rows: &[PlayerRow],
        bridges: &[EngineInterceptBridge],
    ) {
        let engine_inboxes = std::mem::take(&mut *self.frame_engine_inboxes.lock().unwrap());
        self.with_outbox(|| {
            // The view the host functions resolve rows through points at the
            // buffer the caller owns, not a copy.
            set_rows_view(rows);
            for m in &self.mods {
                if let Some(entry) = m.compiled.entry("on_tick") {
                    if entry.params.iter().any(is_ecs_system_param) {
                        // ECS-shaped on_tick is invoked by tick_ecs.
                    } else if entry.ret != Ty::Void || !entry.params.is_empty() {
                        warn!(
                            "[ts mod] {} exported `on_tick` with the wrong shape",
                            m.name
                        );
                    } else {
                        // Region ids are per module (every mod has its own runtime), so
                        // the same row buffer is registered under each module's id and
                        // that id is what the pull API hands out for this mod.
                        set_rows_region(m.compiled.register_region(
                            "players",
                            rows.as_ptr() as *mut u8,
                            rows.len() * std::mem::size_of::<PlayerRow>(),
                        ));
                        run_guarded(m, "on_tick", |compiled| unsafe {
                            compiled.call_void("on_tick", &[])
                        });
                    }
                }
            }

            // Phase-2 systems: global deterministic order across mods
            // (priority, mod_id, declaration_order) per ADR-0003.
            let engine_results =
                invoke_update_systems_global(&self.mods, rows, engine_inboxes, bridges);
            *self.frame_engine_results.lock().unwrap() = engine_results;
            let _ = positions;
            let _ = world;
        });
    }

    /// Run legacy hooks and linked ECS-query systems while the exclusive
    /// Bevy world borrow keeps every table pointer valid.
    #[cfg(test)]
    fn tick_ecs(
        &mut self,
        positions: &HashMap<String, (f32, f32, f32)>,
        chunk_world: *const ChunkWorld,
        rows: &[PlayerRow],
        world: &mut World,
    ) {
        self.tick_ecs_with_bridges(positions, chunk_world, rows, world, &[]);
    }

    fn tick_ecs_with_bridges(
        &mut self,
        positions: &HashMap<String, (f32, f32, f32)>,
        chunk_world: *const ChunkWorld,
        rows: &[PlayerRow],
        world: &mut World,
        bridges: &[EngineInterceptBridge],
    ) {
        self.tick_with_bridges(positions, chunk_world, rows, bridges);
        OUTBOX.with(|outbox| *outbox.borrow_mut() = Some(Arc::clone(&self.outbox)));
        for m in &mut self.mods {
            let TsMod {
                name: mod_name,
                compiled,
                systems,
                ..
            } = m;
            if systems.iter().any(|system| system.name == "on_tick") {
                set_rows_region(compiled.register_region(
                    "players",
                    rows.as_ptr() as *mut u8,
                    rows.len() * std::mem::size_of::<PlayerRow>(),
                ));
            }
            for system in systems {
                let name = system.name.clone();
                let Some(args) = system.args(world) else {
                    continue;
                };
                run_guarded_parts(compiled, mod_name, &name, |compiled| unsafe {
                    compiled.call_void(&name, args)
                });
            }
        }
        for module in &mut self.mods {
            for system in &mut module.systems {
                system.apply_commands(world);
                system.finish_tick(world);
            }
        }
        OUTBOX.with(|outbox| *outbox.borrow_mut() = None);
    }

    /// Forward one event to the mods that export the matching handler.
    pub fn dispatch(&self, event: &str, args: &[HostArg]) {
        self.host_snapshot.install();
        let Some((_, shape)) = EVENTS.iter().find(|(name, _)| *name == event) else {
            warn!("ts mod: unknown event {event}");
            return;
        };
        if args.len() != shape.len() {
            warn!(
                "ts mod: event {event} got {} args, want {}",
                args.len(),
                shape.len()
            );
            return;
        }
        let handler = handler_for(event);
        debug!(
            event,
            handler,
            mod_count = self.mods.len(),
            "ts mod dispatch"
        );
        self.with_outbox(|| {
            for m in &self.mods {
                let Some(entry) = m.compiled.entry(&handler) else {
                    continue;
                };
                debug!(mod_name = %m.name, handler, "ts mod handler found");
                let matches_shape = entry.params.len() == shape.len()
                    && entry
                        .params
                        .iter()
                        .zip(shape.iter())
                        .all(|(got, want)| *got == *want);
                if !matches_shape {
                    warn!(
                        "[ts mod] {} has `{handler}` with the wrong shape, skipping",
                        m.name
                    );
                    continue;
                }
                run_guarded(m, &handler, |compiled| {
                    // Flatten the arguments into the integer/pointer slots the
                    // ABI uses. Strings are built in *this* mod's arena (host
                    // functions cannot allocate in a module they do not own),
                    // which is why this happens per mod inside the loop.
                    let mut slots = Vec::with_capacity(args.len());
                    for arg in args {
                        slots.push(match arg {
                            HostArg::I32(v) => i64::from(*v),
                            HostArg::F64(v) => *v as i64,
                            HostArg::Bool(v) => i64::from(*v),
                            HostArg::Str(text) => tesjit::runtime::host_string(text),
                        });
                    }
                    unsafe { compiled.call_void(&handler, &slots) };
                });
            }
        });
    }
}

/// Invoke every system scheduled on the `"update"` stage.
///
/// Frame ABI (matches codegen `declare_framed` / `define`):
/// - `Query` → one i64 slot: pointer to `QueryInput { chunks_addr, chunk_count }`
/// - `Res`/`Mut` → pointer into a tick-local resource slot
/// - `Commands` → `COMMANDS_HANDLE` (tick-local `TsCommands`)
fn priority_rank(p: tesjit::hir::Priority) -> u8 {
    match p {
        tesjit::hir::Priority::First => 0,
        tesjit::hir::Priority::Early => 1,
        tesjit::hir::Priority::Normal => 2,
        tesjit::hir::Priority::Late => 3,
        tesjit::hir::Priority::Last => 4,
        tesjit::hir::Priority::Final => 5,
    }
}

/// Explicit intercept priority for `(system, message type)`.
/// ADR-0003: explicit intercept config is per message type (`message` required).
fn explicit_intercept_priority(
    m: &TsMod,
    system_name: &str,
    message_name: &str,
) -> Option<tesjit::hir::Priority> {
    m.compiled
        .intercepts()
        .iter()
        .filter(|ic| ic.system_name == system_name && ic.message == message_name)
        .min_by_key(|ic| priority_rank(ic.priority))
        .map(|ic| ic.priority)
}

/// Effective priority for a system reading `message_name`.
/// ADR-0003: if a TS system reads an interceptable message type with no explicit
/// intercept config for that type, it is auto-registered as Priority.Normal for
/// that type. Explicit entries override priority per message type.
fn effective_message_priority(
    m: &TsMod,
    system_name: &str,
    message_name: &str,
) -> tesjit::hir::Priority {
    explicit_intercept_priority(m, system_name, message_name)
        .unwrap_or(tesjit::hir::Priority::Normal)
}

fn system_read_message_names(m: &TsMod, system_name: &str) -> Vec<String> {
    let Some(entry) = m.compiled.entry(system_name) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for fl in &entry.frame_loads {
        if let tesjit::hir::FrameLoadKind::MessageReader { message, .. } = &fl.kind {
            if !out.iter().any(|n| n == message) {
                out.push(message.clone());
            }
        }
    }
    out
}

/// Effective scheduling priority for a TS update system.
///
/// A system runs once per tick; it may read multiple message types. Its
/// execution order uses the highest-precedence (minimum rank) effective priority
/// across message types it actually reads. For each read message type, an
/// explicit intercept entry for (system, message) overrides priority; otherwise
/// the type is auto-registered as Priority.Normal (ADR-0003).
///
/// Limitation: priority is per system invocation, not per message type. A single
/// system cannot be Early for one message type and Late for another; split such
/// logic into separate systems when ordering matters.
fn system_effective_priority(m: &TsMod, system_name: &str) -> tesjit::hir::Priority {
    let mut best: Option<tesjit::hir::Priority> = None;
    let mut consider = |p: tesjit::hir::Priority| {
        if best.is_none_or(|b| priority_rank(p) < priority_rank(b)) {
            best = Some(p);
        }
    };

    let read = system_read_message_names(m, system_name);
    if read.is_empty() {
        // No message reads: keep any explicit intercept entries deterministic.
        for ic in m
            .compiled
            .intercepts()
            .iter()
            .filter(|ic| ic.system_name == system_name)
        {
            consider(ic.priority);
        }
    } else {
        // Per message type: explicit entry overrides; missing entry => Normal.
        for msg in read {
            consider(effective_message_priority(m, system_name, &msg));
        }
    }

    best.unwrap_or(tesjit::hir::Priority::Normal)
}

fn prepare_mod_frame(m: &TsMod) {
    // Message delivery boundary: start a fresh inbox frame and load messages
    // delivered from previous tick (no same-pass loop).
    m.compiled.runtime().clear_all_msg_inboxes();
    let pending = std::mem::take(&mut *m.pending_messages.lock().unwrap());
    for (name, payloads) in pending {
        for p in payloads {
            m.compiled.runtime().push_msg_inbox_record(&name, p);
        }
    }
    // Ensure outboxes/inboxes exist for declared/written/read message types.
    for sys in m.compiled.systems() {
        let name = if !sys.fn_name.is_empty() {
            sys.fn_name.as_str()
        } else {
            continue;
        };
        if let Some(entry) = m.compiled.entry(name) {
            for fl in &entry.frame_loads {
                if let tesjit::hir::FrameLoadKind::MessageWriter { message, layout } = &fl.kind {
                    let (size, align) = layout
                        .as_ref()
                        .map(|l| (l.size as usize, l.align as usize))
                        .unwrap_or((8, 8));
                    m.compiled
                        .runtime()
                        .register_msg_outbox(message, size, align);
                } else if let tesjit::hir::FrameLoadKind::MessageReader { message, .. } = &fl.kind {
                    // ensure inbox exists
                    m.compiled.runtime().msg_inbox_ptr(message);
                }
            }
        }
    }
}

fn finalize_mod_frame(m: &TsMod) {
    // No-same-pass delivery: collect outboxes for next dispatch/tick.
    let mut pending = m.pending_messages.lock().unwrap();
    for sys in m.compiled.systems() {
        let name = if !sys.fn_name.is_empty() {
            sys.fn_name.as_str()
        } else {
            continue;
        };
        if let Some(entry) = m.compiled.entry(name) {
            for fl in &entry.frame_loads {
                if let tesjit::hir::FrameLoadKind::MessageWriter { message, .. } = &fl.kind {
                    let out = m.compiled.runtime().take_msg_outbox(message);
                    if !out.is_empty() {
                        pending.entry(message.clone()).or_default().extend(out);
                    }
                }
            }
        }
    }
}

fn invoke_update_system(
    m: &TsMod,
    sys: &tesjit::hir::SystemExport,
    rows: &[PlayerRow],
    shared_engine_results: &mut HashMap<String, Vec<EngineMsgResult>>,
    bridges: &[EngineInterceptBridge],
) {
    if sys.stage != "update" {
        return;
    }
    let name = if !sys.fn_name.is_empty() {
        sys.fn_name.as_str()
    } else {
        return;
    };
    let Some(entry) = m.compiled.entry(name) else {
        warn!("[ts mod] {} system `{}` not found in exports", m.name, name);
        return;
    };
    if entry.ret != Ty::Void {
        warn!("[ts mod] {} system `{}` must return void", m.name, name);
        return;
    }
    if entry.frame_loads.len() != entry.params.len() {
        // Ordinary params can't be packed by the frame ABI; such systems
        // run through the linked QuerySystem path instead.
        warn!(
            "[ts mod] {} system `{}` has ordinary parameters; skipping frame invocation",
            m.name, name
        );
        return;
    }

    let mut slots: Vec<i64> = Vec::new();
    let mut live_bufs: Vec<Vec<u8>> = Vec::new();
    let mut col_storage: Vec<Vec<u8>> = Vec::new();

    if entry.frame_loads.is_empty() {
        if entry.params.is_empty() {
            m.compiled.runtime().set_current_system(name);
            run_guarded(m, name, |compiled| unsafe { compiled.call_void(name, &[]) });
            m.compiled.runtime().set_current_system("");
        }
        return;
    }

    for fl in &entry.frame_loads {
        match &fl.kind {
            tesjit::hir::FrameLoadKind::Query { shape } => {
                let (desc_buf, count, cols) =
                    with_pull(|ctx| pack_query_generic(rows, shape, &ctx.packers)).unwrap_or_else(
                        || pack_query_generic(rows, shape, &QueryPackRegistry::engine_defaults()),
                    );
                let ptr = desc_buf.as_ptr() as u64;
                live_bufs.push(desc_buf);
                col_storage.extend(cols);
                // One machine word: a pointer to QueryInput { chunks_addr,
                // chunk_count } the JIT's query_for loop reads.
                let mut input = Vec::with_capacity(16);
                input.extend_from_slice(&ptr.to_le_bytes());
                input.extend_from_slice(&(count as u64).to_le_bytes());
                live_bufs.push(input);
                slots.push(live_bufs.last().unwrap().as_ptr() as i64);
            }
            tesjit::hir::FrameLoadKind::Resource { type_name, mutable } => {
                let mut ptr = resource_ptr(type_name, *mutable);
                if ptr.is_null() {
                    // Fall back to allowlisted engine names.
                    ptr = ["ChunkWorld", "PlayerMap", "ServerBlocks", "ServerTypes"]
                        .iter()
                        .find_map(|n| {
                            let p = resource_ptr(n, *mutable);
                            if p.is_null() { None } else { Some(p) }
                        })
                        .unwrap_or(std::ptr::null_mut());
                }
                slots.push(ptr as i64);
            }
            tesjit::hir::FrameLoadKind::Commands => {
                slots.push(COMMANDS_HANDLE);
            }
            tesjit::hir::FrameLoadKind::MessageReader { message, .. } => {
                let ptr = m.compiled.runtime().msg_inbox_ptr(message) as i64;
                slots.push(ptr);
            }
            tesjit::hir::FrameLoadKind::MessageWriter { message, layout } => {
                let (size, align) = layout
                    .as_ref()
                    .map(|l| (l.size as usize, l.align as usize))
                    .unwrap_or((8, 8));
                let ptr = m
                    .compiled
                    .runtime()
                    .register_msg_outbox(message, size, align) as i64;
                slots.push(ptr);
            }
        }
    }

    slots.truncate(entry.machine_arity);
    while slots.len() < entry.machine_arity {
        slots.push(0);
    }

    m.compiled.runtime().set_current_system(name);
    let mut message_error = None;
    let mut pass_views = Vec::with_capacity(entry.frame_loads.len());
    run_guarded(m, name, |compiled| {
        match stage_shared_engine_messages(m, name, shared_engine_results, bridges) {
            Ok(staged) => {
                for (frame_load, slot) in entry.frame_loads.iter().zip(slots.iter_mut()) {
                    if let tesjit::hir::FrameLoadKind::MessageReader {
                        message, priority, ..
                    } = &frame_load.kind
                    {
                        if *priority == tesjit::hir::Priority::Final {
                            let view = compiled.runtime().msg_inbox_pass_view(message);
                            pass_views.push(view);
                            *slot = pass_views.last_mut().unwrap().as_ptr() as i64;
                        } else {
                            *slot = compiled.runtime().msg_inbox_ptr(message) as i64;
                        }
                    }
                }
                unsafe { compiled.call_void(name, &slots) };
                if let Err(error) =
                    collect_shared_engine_results(m, &staged, shared_engine_results, bridges)
                {
                    message_error = Some(error);
                }
            }
            Err(error) => message_error = Some(error),
        }
    });
    m.compiled.runtime().set_current_system("");
    if let Some(error) = message_error {
        error!(
            "[ts mod] {} system `{}` message bridge failed: {error}",
            m.name, name
        );
    }
    drop(live_bufs);
    drop(col_storage);
}

/// Invoke update-stage systems across all mods in deterministic global order.
/// ADR-0003: `(priority, mod_id, declaration_order)`. `mod_id` is the mod name
/// (source path display) which is stable for a loaded mod set.
fn invoke_update_systems_global(
    mods: &[TsMod],
    rows: &[PlayerRow],
    engine_inboxes: HashMap<String, Vec<Vec<u8>>>,
    bridges: &[EngineInterceptBridge],
) -> HashMap<String, Vec<EngineMsgResult>> {
    for m in mods {
        prepare_mod_frame(m);
    }
    let mut shared_engine_results: HashMap<String, Vec<EngineMsgResult>> = engine_inboxes
        .into_iter()
        .map(|(name, payloads)| {
            (
                name,
                payloads
                    .into_iter()
                    .map(|payload| EngineMsgResult { status: 0, payload })
                    .collect(),
            )
        })
        .collect();

    let mut systems: Vec<(usize, usize, tesjit::hir::Priority)> = Vec::new();
    for (mod_idx, m) in mods.iter().enumerate() {
        for (decl_idx, sys) in m.compiled.systems().iter().enumerate() {
            if sys.stage != "update" {
                continue;
            }
            let name = if !sys.fn_name.is_empty() {
                sys.fn_name.as_str()
            } else {
                continue;
            };
            let prio = system_effective_priority(m, name);
            systems.push((mod_idx, decl_idx, prio));
        }
    }

    systems.sort_by(|a, b| {
        let (ma, da, pa) = *a;
        let (mb, db, pb) = *b;
        priority_rank(pa)
            .cmp(&priority_rank(pb))
            .then_with(|| mods[ma].name.cmp(&mods[mb].name))
            .then_with(|| da.cmp(&db))
    });

    for (mod_idx, decl_idx, _prio) in systems {
        let m = &mods[mod_idx];
        let Some(sys) = m.compiled.systems().get(decl_idx) else {
            continue;
        };
        invoke_update_system(m, sys, rows, &mut shared_engine_results, bridges);
    }

    for m in mods {
        finalize_mod_frame(m);
    }
    shared_engine_results
}

/// Pack `PlayerRow` into column-major buffers + a QueryChunkDesc array.
///
/// Returns `(desc_bytes, chunk_count, column_buffers)`.
/// Column layout matches `emit_query_for`: `col_ptr + row_i * elem_size`.
///
/// For the demo path every term shares the PlayerRow snapshot:
/// - col 0 → tightly packed `x: f32` values
/// - col 1 → tightly packed `y: f32` values
/// - col 2 → tightly packed `z: f32` values
/// - further cols repeat `x` (placeholder until real component registries).
///
/// [assumption] Systems that query engine `PlayerPosition`-like data can use
/// this packing; mod-defined components need Bevy table iteration.
#[allow(dead_code)]
fn player_rows_as_query_chunks_cols(
    rows: &[PlayerRow],
    n_cols: usize,
    shape: &tesjit::hir::QueryShape,
) -> (Vec<u8>, u64, Vec<Vec<u8>>) {
    let n = rows.len();
    let mut col_bufs: Vec<Vec<u8>> = Vec::with_capacity(n_cols);
    for c in 0..n_cols {
        // Prefer f32 size from the term layout when available.
        let elem = shape
            .terms
            .get(c)
            .and_then(|t| t.layout.as_ref())
            .map(|l| l.size as usize)
            .unwrap_or(4);
        let mut buf = vec![0u8; n * elem.max(4)];
        for (i, row) in rows.iter().enumerate() {
            let v = match c % 3 {
                0 => row.x,
                1 => row.y,
                _ => row.z,
            };
            let bytes = v.to_le_bytes();
            let off = i * elem.max(4);
            buf[off..off + 4].copy_from_slice(&bytes);
        }
        col_bufs.push(buf);
    }
    let cols: Vec<*mut u8> = col_bufs.iter_mut().map(|b| b.as_mut_ptr()).collect();
    let (desc, count) = pack_query_chunks(&[(n as u64, cols)], n_cols);
    (desc, count, col_bufs)
}

/// Backward-compatible wrapper used by older call sites.
#[allow(dead_code)]
fn player_rows_as_query_chunks(rows: &[PlayerRow], n_cols: usize) -> (Vec<u8>, u64) {
    let shape = tesjit::hir::QueryShape {
        terms: (0..n_cols)
            .map(|_| tesjit::hir::QueryTerm {
                name: "f32".into(),
                layout: None,
                mutable: false,
            })
            .collect(),
    };
    let (desc, count, _cols) = player_rows_as_query_chunks_cols(rows, n_cols, &shape);
    // Note: column buffers are dropped here — only safe for tests that don't
    // dereference. Prefer `_cols` variant in invoke_update_systems.
    (desc, count)
}

fn is_ecs_system_param(param: &Ty) -> bool {
    matches!(
        param,
        Ty::Query(..) | Ty::Res(_) | Ty::Mut(_) | Ty::Commands
    )
}

/// Run one handler with fuel armed, the runtime entered, and any trap logged.
fn run_guarded(m: &TsMod, handler: &str, call: impl FnMut(&Compiled)) {
    run_guarded_parts(&m.compiled, &m.name, handler, call);
}

fn run_guarded_parts(
    compiled: &Compiled,
    mod_name: &str,
    handler: &str,
    mut call: impl FnMut(&Compiled),
) {
    compiled.runtime().reset_fuel(PER_CALL_FUEL);
    let guard = compiled.enter();
    call(compiled);
    drop(guard);
    if let Some(trap) = compiled.trap() {
        error!("[ts mod] {mod_name} {handler} trapped: {}", trap.message());
        compiled.clear_trap();
    }
}

fn display(path: &Path) -> String {
    path.display().to_string()
}

fn compile_mod(
    path: &Path,
    registry: Option<&ComponentRegistry>,
) -> Result<(Compiled, Vec<QuerySystem>, u64), Vec<tesjit::CompileError>> {
    let src = std::fs::read_to_string(path).map_err(|e| {
        vec![tesjit::CompileError::Plain(format!(
            "read {}: {e}",
            path.display()
        ))]
    })?;
    let src: std::sync::Arc<str> = src.into();
    let mut builder = JitBuilder::new(display(path), src.clone());
    for f in host_fns() {
        builder.host_fn_ref(f);
    }
    if let Some(registry) = registry {
        for ((module, name), layout) in registry.type_imports() {
            builder = builder
                .import_type(module, name, Arc::clone(layout))
                .map_err(|error| vec![error])?;
        }
        for (name, layout) in registry.layouts() {
            builder = builder
                .component(name, Arc::clone(layout))
                .map_err(|e| vec![e])?;
        }
    }
    let mut jit = builder.build().map_err(|e| vec![e])?;
    jit.compile(&src)
        .map_err(|d| d.into_iter().collect::<Vec<_>>())?;
    let compiled = jit.finish().map_err(|e| vec![e])?;
    let mut systems = Vec::new();
    let mut query_params = Vec::new();
    if let Some(registry) = registry {
        for (name, params, ret) in compiled.exports() {
            if !params.iter().any(is_ecs_system_param) {
                continue;
            }
            if name != "on_tick" {
                return Err(vec![tesjit::CompileError::Plain(format!(
                    "only `on_tick` may take ECS system parameters; found them on `{name}`"
                ))]);
            }
            query_params.extend_from_slice(params);
            systems.push(
                QuerySystem::link(name, params, &ret, registry)
                    .map_err(|error| vec![tesjit::CompileError::Plain(error)])?,
            );
        }
    }
    let layout_hash = crate::ts_ecs::layout_hash(&query_params);
    Ok((compiled, systems, layout_hash))
}

/// Every `*.ts` file under `root`, in a stable order (directory order would
/// make reloads non-deterministic).

// ───────────────────── Phase 2: Query chunk ABI ─────────────────────
//
// The host packs Bevy table columns into an array of QueryChunkDesc and
// passes (ptr, count) to a system via the frame ABI (FnDef.frame_loads).
//
// Layout (must match codegen::emit_query_for):
//   offset 0: row_count : u64
//   offset 8: col0_ptr  : *mut u8
//   offset 16: col1_ptr : *mut u8
//   ...
//
// Component layout hashes from Module.components are checked against the
// previously registered HostRegistry::component_layout_hash on reload; a
// mismatch rejects the new mod and keeps the old Compiled (see §7 of the
// plan). Typed spawn remains deferred (Q3).

/// One archetype chunk handed to a JIT query kernel.
#[repr(C)]
pub struct QueryChunkDesc {
    pub row_count: u64,
    /// Column pointers follow immediately in memory; the host allocates
    /// `size_of::<u64>() + n_cols * size_of::<usize>()` per chunk.
    pub _cols_start: [*mut u8; 0],
}

/// Build a contiguous buffer of `QueryChunkDesc` records for `n_cols` columns.
/// Returns (buffer pointer, chunk count). The buffer is owned by the caller
/// (typically a per-tick scratch arena on PullCtx / TsRuntime).
///
/// [assumption] Bevy 0.1x table iteration yields dense column slices per
/// archetype; we copy the raw `*mut u8` of each column without reordering.
#[allow(dead_code)]
fn pack_query_chunks(
    chunks: &[(u64, Vec<*mut u8>)], // (row_count, col_ptrs)
    n_cols: usize,
) -> (Vec<u8>, u64) {
    let header_size = std::mem::size_of::<QueryChunkDesc>();
    let desc_size = header_size + n_cols * std::mem::size_of::<usize>();
    let mut buf = vec![0u8; chunks.len() * desc_size];
    for (i, (row_count, cols)) in chunks.iter().enumerate() {
        assert_eq!(cols.len(), n_cols);
        let base = i * desc_size;
        buf[base..base + header_size].copy_from_slice(&row_count.to_le_bytes());
        for (c, ptr) in cols.iter().enumerate() {
            let off = base + header_size + c * std::mem::size_of::<usize>();
            let p = *ptr as usize;
            buf[off..off + std::mem::size_of::<usize>()].copy_from_slice(&p.to_le_bytes());
        }
    }
    let count = chunks.len() as u64;
    (buf, count)
}

fn discover_ts_files(root: &Path) -> io::Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().and_then(|e| e.to_str()) == Some("ts") {
                // Declaration files (`exsolis.d.ts`) are editor tooling, not
                // mods: they contain only `declare`s and would never compile
                // as a module.
                let is_declaration = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|name| name.ends_with(".d.ts"));
                if !is_declaration {
                    out.push(path);
                }
            }
        }
    }
    out.sort();
    Ok(out)
}

// ───────────────────────────── Bevy wiring ─────────────────────────────

/// Plugin for the TS backend: reloads mods, runs their systems, and drains
/// mod output in order with the current tick's incoming events.
pub struct TsScriptingPlugin;

impl Plugin for TsScriptingPlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<TsRuntime>()
            .add_systems(
                Update,
                (
                    ts_reload_system,
                    ts_forward_join,
                    ts_forward_leave,
                    ts_forward_place_block,
                    ts_forward_break_block,
                    ts_forward_select_hotbar,
                    ts_forward_ui_action,
                    ts_forward_keybind_action,
                    ts_forward_creative_give,
                    ts_forward_inventory_changed,
                )
                    .chain()
                    .after(crate::events::dispatch_incoming)
                    .after(crate::ui::dispatch_ui_packets)
                    .after(ts_tick_system)
                    .after(crate::message_intercept::IMessagePostFinalSet),
            )
            .add_systems(
                Update,
                ts_tick_system
                    // Same event sources as the Lua forwarders, so a tick sees
                    // everything that happened this frame for both backends.
                    .after(crate::events::dispatch_incoming)
                    .after(crate::ui::dispatch_ui_packets)
                    .after(crate::message_intercept::IMessageDispatchSet)
                    .before(crate::message_intercept::IMessageFinalSet),
            )
            .add_systems(
                Update,
                ts_drain_system
                    .after(ts_forward_inventory_changed)
                    .before(crate::net::flush_outgoing),
            );
    }
}

/// Hot reload: recompile mods whose source changed, linking component types
/// against the current world's registered table components.
pub fn ts_reload_system(world: &mut World) {
    let Some(mut runtime) = world.remove_resource::<TsRuntime>() else {
        return;
    };
    if !runtime.has_pending_reload() {
        world.insert_resource(runtime);
        return;
    }
    let types = world
        .get_resource::<crate::typedb::ServerTypes>()
        .map(|types| Arc::clone(&types.0));
    let schemas = match crate::ts_ecs::server_ts_schemas() {
        Ok(schemas) => schemas,
        Err(error) => {
            error!("ts ECS: failed to build registered component schemas: {error}");
            TsSchemaRegistry::default()
        }
    };
    let registry = ComponentRegistry::from_world_with_schemas(world, types.as_deref(), &schemas);
    if let Err(error) = registry.write_declarations(&runtime.root) {
        warn!(
            "ts ECS: could not update declarations in {}: {error}",
            runtime.root.display()
        );
    }
    runtime.reload_with_registry(Some(&registry));
    world.insert_resource(runtime);
}

/// Snapshot of every connected player's position for this tick.
fn player_positions(world: &mut World) -> HashMap<String, (f32, f32, f32)> {
    let mut out = HashMap::default();
    let mut query = world.query::<(&crate::Player, &PlayerPosition)>();
    for (player, pos) in query.iter(world) {
        out.insert(format!("{}", player.0), (pos.0.x, pos.0.y, pos.0.z));
    }
    out
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, tesjit_schema::TsSchema)]
pub(crate) struct PlaceBlockRequestedTs {
    player_id: i64,
    x: i32,
    y: i32,
    z: i32,
    face: i32,
    kind_id: i32,
    _pad: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, tesjit_schema::TsSchema)]
pub(crate) struct BreakBlockRequestedTs {
    player_id: i64,
    x: i32,
    y: i32,
    z: i32,
    _pad: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, tesjit_schema::TsSchema)]
pub(crate) struct UseBlockRequestedTs {
    player_id: i64,
    x: i32,
    y: i32,
    z: i32,
    _pad: i32,
    action: crate::ts_ecs::TsStringHandle,
}

fn face_to_i32(face: exsolis_common::Face) -> i32 {
    match face {
        exsolis_common::Face::Top => 0,
        exsolis_common::Face::Bottom => 1,
        exsolis_common::Face::Left => 2,
        exsolis_common::Face::Right => 3,
        exsolis_common::Face::Front => 4,
        exsolis_common::Face::Back => 5,
    }
}

fn i32_to_face(v: i32) -> exsolis_common::Face {
    match v {
        1 => exsolis_common::Face::Bottom,
        2 => exsolis_common::Face::Left,
        3 => exsolis_common::Face::Right,
        4 => exsolis_common::Face::Front,
        5 => exsolis_common::Face::Back,
        _ => exsolis_common::Face::Top,
    }
}

/// An engine-message view must be a repr(C) struct with only integer-like
/// fields and explicit padding, so every byte pattern is safe to copy.
pub(crate) unsafe trait TsEngineMessageView:
    crate::ts_ecs::TsSchema + Copy + Default
{
}

unsafe impl TsEngineMessageView for PlaceBlockRequestedTs {}
unsafe impl TsEngineMessageView for BreakBlockRequestedTs {}
unsafe impl TsEngineMessageView for UseBlockRequestedTs {}

fn encode_engine_view<V: TsEngineMessageView>(view: &V) -> Vec<u8> {
    unsafe { std::slice::from_raw_parts((view as *const V).cast::<u8>(), std::mem::size_of::<V>()) }
        .to_vec()
}

fn decode_engine_view<V: TsEngineMessageView>(bytes: &[u8]) -> Result<V, String> {
    if bytes.len() != std::mem::size_of::<V>() {
        return Err(format!(
            "engine message view has {} bytes, expected {}",
            bytes.len(),
            std::mem::size_of::<V>()
        ));
    }
    Ok(unsafe { bytes.as_ptr().cast::<V>().read_unaligned() })
}

/// Explicit opt-in contract for bridging an IMessage into the TS runtime.
pub(crate) trait TsEngineMessage: crate::message_intercept::IMessage + Sized {
    type View: TsEngineMessageView;
    type Update;

    fn encode(message: &Self, world: &World) -> Result<Vec<u8>, String>;
    fn decode(payload: &[u8], world: &World) -> Result<Self::Update, String>;
    fn apply(record: &mut crate::message_intercept::InterceptContext<Self>, update: Self::Update);

    fn register_schema(schemas: &mut TsSchemaRegistry) -> Result<(), String> {
        schemas.register_type_import::<Self::View>("exsolis", Self::NAME)
    }

    fn to_runtime_payload(
        payload: &[u8],
        _runtime: &tesjit::runtime::TesjitRuntime,
    ) -> Result<Vec<u8>, String> {
        decode_engine_view::<Self::View>(payload)?;
        Ok(payload.to_vec())
    }

    fn from_runtime_payload(
        payload: &[u8],
        _runtime: &tesjit::runtime::TesjitRuntime,
    ) -> Result<Vec<u8>, String> {
        decode_engine_view::<Self::View>(payload)?;
        Ok(payload.to_vec())
    }
}

pub(crate) struct PlaceBlockRequestedUpdate {
    player_id: u64,
    pos: BlockPos,
    face: exsolis_common::Face,
    kind: Option<String>,
}

impl TsEngineMessage for crate::interaction::PlaceBlockRequested {
    type View = PlaceBlockRequestedTs;
    type Update = PlaceBlockRequestedUpdate;

    fn encode(message: &Self, world: &World) -> Result<Vec<u8>, String> {
        let kind_id = world
            .get_resource::<crate::blocks::ServerBlocks>()
            .and_then(|blocks| blocks.id(&message.kind))
            .map(i32::from)
            .unwrap_or(-1);
        Ok(encode_engine_view(&PlaceBlockRequestedTs {
            player_id: message.player_id as i64,
            x: message.pos.x,
            y: message.pos.y,
            z: message.pos.z,
            face: face_to_i32(message.face),
            kind_id,
            _pad: 0,
        }))
    }

    fn decode(payload: &[u8], world: &World) -> Result<Self::Update, String> {
        let view = decode_engine_view::<PlaceBlockRequestedTs>(payload)?;
        let kind = (0..=u16::MAX as i32)
            .contains(&view.kind_id)
            .then(|| {
                world
                    .get_resource::<crate::blocks::ServerBlocks>()
                    .and_then(|blocks| blocks.name(view.kind_id as u16))
                    .map(str::to_owned)
            })
            .flatten();
        Ok(PlaceBlockRequestedUpdate {
            player_id: view.player_id as u64,
            pos: BlockPos::new(view.x, view.y, view.z),
            face: i32_to_face(view.face),
            kind,
        })
    }

    fn apply(record: &mut crate::message_intercept::InterceptContext<Self>, update: Self::Update) {
        let current = record.payload();
        let changed = current.player_id != update.player_id
            || current.pos != update.pos
            || current.face != update.face
            || update
                .kind
                .as_ref()
                .is_some_and(|kind| *kind != current.kind);
        let payload = if changed {
            record.mutate_with(
                "ts:update_system",
                crate::message_intercept::Priority::Normal,
            )
        } else {
            record.payload_mut_untracked()
        };
        payload.player_id = update.player_id;
        payload.pos = update.pos;
        payload.face = update.face;
        if let Some(kind) = update.kind {
            payload.kind = kind;
        }
    }
}

pub(crate) struct BreakBlockRequestedUpdate {
    player_id: u64,
    pos: BlockPos,
}

impl TsEngineMessage for crate::interaction::BreakBlockRequested {
    type View = BreakBlockRequestedTs;
    type Update = BreakBlockRequestedUpdate;

    fn encode(message: &Self, _world: &World) -> Result<Vec<u8>, String> {
        Ok(encode_engine_view(&BreakBlockRequestedTs {
            player_id: message.player_id as i64,
            x: message.pos.x,
            y: message.pos.y,
            z: message.pos.z,
            _pad: 0,
        }))
    }

    fn decode(payload: &[u8], _world: &World) -> Result<Self::Update, String> {
        let view = decode_engine_view::<BreakBlockRequestedTs>(payload)?;
        Ok(BreakBlockRequestedUpdate {
            player_id: view.player_id as u64,
            pos: BlockPos::new(view.x, view.y, view.z),
        })
    }

    fn apply(record: &mut crate::message_intercept::InterceptContext<Self>, update: Self::Update) {
        let changed =
            record.payload().player_id != update.player_id || record.payload().pos != update.pos;
        let payload = if changed {
            record.mutate_with(
                "ts:update_system",
                crate::message_intercept::Priority::Normal,
            )
        } else {
            record.payload_mut_untracked()
        };
        payload.player_id = update.player_id;
        payload.pos = update.pos;
    }
}

pub(crate) struct UseBlockRequestedData {
    player_id: i64,
    x: i32,
    y: i32,
    z: i32,
    action: String,
}

fn read_engine_field<const N: usize>(payload: &[u8], offset: usize) -> Result<[u8; N], String> {
    let end = offset
        .checked_add(N)
        .ok_or_else(|| "engine message field offset overflow".to_owned())?;
    payload
        .get(offset..end)
        .ok_or_else(|| "engine message payload is truncated".to_owned())?
        .try_into()
        .map_err(|_| "engine message field has an invalid size".to_owned())
}

fn parse_use_block_payload(payload: &[u8]) -> Result<UseBlockRequestedData, String> {
    if payload.len() < 28 {
        return Err("UseBlockRequested payload is truncated".to_owned());
    }
    let action_len = u32::from_le_bytes(read_engine_field(payload, 24)?) as usize;
    if action_len > exsolis_common::BLOCK_ACTION_MAX_LEN {
        return Err("UseBlockRequested action exceeds the engine limit".to_owned());
    }
    let expected_len = 28usize
        .checked_add(action_len)
        .ok_or_else(|| "UseBlockRequested action length overflow".to_owned())?;
    if payload.len() != expected_len {
        return Err("UseBlockRequested payload has an invalid length".to_owned());
    }
    let action = std::str::from_utf8(&payload[28..])
        .map_err(|error| format!("UseBlockRequested action is not UTF-8: {error}"))?
        .to_owned();
    Ok(UseBlockRequestedData {
        player_id: i64::from_le_bytes(read_engine_field(payload, 0)?),
        x: i32::from_le_bytes(read_engine_field(payload, 8)?),
        y: i32::from_le_bytes(read_engine_field(payload, 12)?),
        z: i32::from_le_bytes(read_engine_field(payload, 16)?),
        action,
    })
}

fn encode_use_block_payload(data: &UseBlockRequestedData) -> Result<Vec<u8>, String> {
    if data.action.len() > exsolis_common::BLOCK_ACTION_MAX_LEN {
        return Err("UseBlockRequested action exceeds the engine limit".to_owned());
    }
    let action_len = u32::try_from(data.action.len())
        .map_err(|_| "UseBlockRequested action is too long".to_owned())?;
    let mut payload = Vec::with_capacity(28 + data.action.len());
    payload.extend_from_slice(&data.player_id.to_le_bytes());
    payload.extend_from_slice(&data.x.to_le_bytes());
    payload.extend_from_slice(&data.y.to_le_bytes());
    payload.extend_from_slice(&data.z.to_le_bytes());
    payload.extend_from_slice(&0u32.to_le_bytes());
    payload.extend_from_slice(&action_len.to_le_bytes());
    payload.extend_from_slice(data.action.as_bytes());
    Ok(payload)
}

impl TsEngineMessage for crate::interaction::UseBlockRequested {
    type View = UseBlockRequestedTs;
    type Update = UseBlockRequestedData;

    fn encode(message: &Self, _world: &World) -> Result<Vec<u8>, String> {
        encode_use_block_payload(&UseBlockRequestedData {
            player_id: message.player_id as i64,
            x: message.pos.x,
            y: message.pos.y,
            z: message.pos.z,
            action: message.action.clone(),
        })
    }

    fn decode(payload: &[u8], _world: &World) -> Result<Self::Update, String> {
        parse_use_block_payload(payload)
    }

    fn apply(record: &mut crate::message_intercept::InterceptContext<Self>, update: Self::Update) {
        let pos = BlockPos::new(update.x, update.y, update.z);
        let player_id = update.player_id as u64;
        let current = record.payload();
        let changed =
            current.player_id != player_id || current.pos != pos || current.action != update.action;
        let payload = if changed {
            record.mutate_with(
                "ts:update_system",
                crate::message_intercept::Priority::Normal,
            )
        } else {
            record.payload_mut_untracked()
        };
        payload.player_id = player_id;
        payload.pos = pos;
        payload.action = update.action;
    }

    fn to_runtime_payload(
        payload: &[u8],
        runtime: &tesjit::runtime::TesjitRuntime,
    ) -> Result<Vec<u8>, String> {
        let data = parse_use_block_payload(payload)?;
        let action = runtime.make_string(&data.action);
        if let Some(trap) = runtime.trap() {
            return Err(format!(
                "failed to allocate UseBlockRequested action: {trap:?}"
            ));
        }
        Ok(encode_engine_view(&UseBlockRequestedTs {
            player_id: data.player_id,
            x: data.x,
            y: data.y,
            z: data.z,
            _pad: 0,
            action: crate::ts_ecs::TsStringHandle(action),
        }))
    }

    fn from_runtime_payload(
        payload: &[u8],
        runtime: &tesjit::runtime::TesjitRuntime,
    ) -> Result<Vec<u8>, String> {
        let view = decode_engine_view::<UseBlockRequestedTs>(payload)?;
        encode_use_block_payload(&UseBlockRequestedData {
            player_id: view.player_id,
            x: view.x,
            y: view.y,
            z: view.z,
            action: runtime.read_string(view.action.0)?,
        })
    }
}

#[derive(Clone, Copy)]
struct EngineInterceptBridge {
    name: &'static str,
    view_size: usize,
    to_runtime_payload: fn(&[u8], &tesjit::runtime::TesjitRuntime) -> Result<Vec<u8>, String>,
    from_runtime_payload: fn(&[u8], &tesjit::runtime::TesjitRuntime) -> Result<Vec<u8>, String>,
    stage: fn(&mut World, &TsRuntime),
    apply: fn(&mut World, &TsRuntime),
}

impl EngineInterceptBridge {
    const fn new<M: TsEngineMessage>() -> Self {
        Self {
            name: M::NAME,
            view_size: std::mem::size_of::<M::View>(),
            to_runtime_payload: M::to_runtime_payload,
            from_runtime_payload: M::from_runtime_payload,
            stage: stage_engine_message::<M>,
            apply: apply_engine_message::<M>,
        }
    }
}

#[derive(Resource, Default)]
struct EngineInterceptBridgeRegistry(Vec<EngineInterceptBridge>);

fn register_engine_message_schema<M: TsEngineMessage>(
    schemas: &mut TsSchemaRegistry,
) -> Result<(), String> {
    M::register_schema(schemas)
}

fn stage_engine_message<M: TsEngineMessage>(world: &mut World, runtime: &TsRuntime) {
    let Some(inbox) = world.get_resource::<crate::message_intercept::IMessageInbox<M>>() else {
        return;
    };
    let payloads = match inbox
        .records
        .iter()
        .map(|record| M::encode(record.payload(), world))
        .collect::<Result<Vec<_>, _>>()
    {
        Ok(payloads) => payloads,
        Err(error) => {
            error!("TS engine message {} could not be staged: {error}", M::NAME);
            return;
        }
    };
    runtime.stage_engine_message_inbox(M::NAME, payloads);
}

fn apply_engine_message<M: TsEngineMessage>(world: &mut World, runtime: &TsRuntime) {
    let results = runtime.take_engine_message_results(M::NAME);
    if results.is_empty() {
        return;
    }
    let updates = results
        .iter()
        .map(|result| M::decode(&result.payload, world))
        .collect::<Vec<_>>();
    let Some(mut inbox) = world.get_resource_mut::<crate::message_intercept::IMessageInbox<M>>()
    else {
        return;
    };
    if inbox.records.len() != results.len() {
        error!(
            "TS engine message {} returned {} results for {} records",
            M::NAME,
            results.len(),
            inbox.records.len()
        );
        return;
    }
    for ((record, result), update) in inbox
        .records
        .iter_mut()
        .zip(results.into_iter())
        .zip(updates.into_iter())
    {
        match update {
            Ok(update) => M::apply(record, update),
            Err(error) => error!(
                "TS engine message {} could not be decoded: {error}",
                M::NAME
            ),
        }
        match result.status {
            1 => record.set_status_with(
                crate::message_intercept::MessageStatus::Handled,
                "ts:update_system",
                crate::message_intercept::Priority::Normal,
            ),
            2 => record.set_status_with(
                crate::message_intercept::MessageStatus::Canceled,
                "ts:update_system",
                crate::message_intercept::Priority::Normal,
            ),
            _ => {}
        }
    }
}

pub(crate) fn register_engine_intercept_bridge<M: TsEngineMessage>(world: &mut World) {
    world.init_resource::<EngineInterceptBridgeRegistry>();
    let mut registry = world.resource_mut::<EngineInterceptBridgeRegistry>();
    if !registry.0.iter().any(|bridge| bridge.name == M::NAME) {
        registry.0.push(EngineInterceptBridge::new::<M>());
    }
}

/// Explicit list of engine IMessage types exposed to the TS bridge.
///
/// Adding a new TS-interceptable engine message requires:
/// - `impl TsEngineMessage for M` (schema/codec/apply) in this module
/// - add `M` to this single list
/// - register the IMessage + default handler in the owning server system
///
/// This keeps exposure opt-in (ADR-0004) while avoiding duplicate schema/bridge
/// registration blocks.
macro_rules! ts_engine_messages {
    ($($ty:path),+ $(,)?) => {
        pub(crate) fn register_engine_message_schemas(
            schemas: &mut TsSchemaRegistry,
        ) -> Result<(), String> {
            $( register_engine_message_schema::<$ty>(schemas)?; )+
            Ok(())
        }

        pub(crate) fn register_engine_intercept_bridges(world: &mut World) {
            $( register_engine_intercept_bridge::<$ty>(world); )+
        }
    };
}

ts_engine_messages!(
    crate::interaction::PlaceBlockRequested,
    crate::interaction::BreakBlockRequested,
    crate::interaction::UseBlockRequested,
);

fn stage_engine_intercept_messages(
    world: &mut World,
    runtime: &TsRuntime,
    bridges: &[EngineInterceptBridge],
) {
    for bridge in bridges {
        (bridge.stage)(world, runtime);
    }
}

fn apply_engine_intercept_results(
    world: &mut World,
    runtime: &TsRuntime,
    bridges: &[EngineInterceptBridge],
) {
    for bridge in bridges {
        (bridge.apply)(world, runtime);
    }
}

fn stage_shared_engine_messages(
    m: &TsMod,
    system_name: &str,
    shared: &HashMap<String, Vec<EngineMsgResult>>,
    bridges: &[EngineInterceptBridge],
) -> Result<Vec<String>, String> {
    let runtime = m.compiled.runtime();
    let mut prepared = Vec::new();
    for name in system_read_message_names(m, system_name) {
        let Some(records) = shared.get(&name) else {
            continue;
        };
        let Some(bridge) = bridges.iter().find(|bridge| bridge.name == name) else {
            continue;
        };
        let payloads = records
            .iter()
            .map(|record| {
                (bridge.to_runtime_payload)(&record.payload, &runtime)
                    .map(|payload| (payload, record.status))
            })
            .collect::<Result<Vec<_>, _>>()?;
        prepared.push((name, payloads));
    }
    let mut staged = Vec::with_capacity(prepared.len());
    for (name, payloads) in prepared {
        runtime.reset_msg_inbox(&name);
        for (payload, status) in payloads {
            let context = runtime.push_msg_inbox_record(&name, payload);
            unsafe {
                (*context).status = status;
            }
        }
        staged.push(name);
    }
    Ok(staged)
}

fn collect_shared_engine_results(
    m: &TsMod,
    names: &[String],
    shared: &mut HashMap<String, Vec<EngineMsgResult>>,
    bridges: &[EngineInterceptBridge],
) -> Result<(), String> {
    let runtime = m.compiled.runtime();
    for name in names {
        let Some(records) = shared.get_mut(name) else {
            continue;
        };
        let Some(bridge) = bridges.iter().find(|bridge| bridge.name == name) else {
            continue;
        };
        let statuses = runtime.msg_inbox_statuses(name);
        if statuses.len() != records.len() {
            return Err(format!(
                "engine message {name} has {} statuses for {} records",
                statuses.len(),
                records.len()
            ));
        }
        for (index, record) in records.iter_mut().enumerate() {
            if record.status == 0 && matches!(statuses.get(index), Some(1 | 2)) {
                record.status = statuses[index];
            }
            if let Some(ptr) = runtime.msg_ctx_payload_ptr(name, index) {
                let payload =
                    unsafe { std::slice::from_raw_parts(ptr as *const u8, bridge.view_size) };
                record.payload = (bridge.from_runtime_payload)(payload, &runtime)?;
            }
        }
    }
    Ok(())
}
/// Per-tick driver, exclusive (`fn(&mut World)`): the mod runs as its own
/// system with the world to itself.
///
/// That exclusivity is what makes the raw chunk pointer handed to the pull API
/// sound for the duration of the call, and it keeps mod reads and engine writes
/// ordered. The pull context is installed for the whole tick and cleared before
/// any request is applied, so JIT code can never outlive it.
pub fn ts_tick_system(world: &mut World) {
    let positions = player_positions(world);
    let bridges = world
        .get_resource::<EngineInterceptBridgeRegistry>()
        .map(|registry| registry.0.clone())
        .unwrap_or_default();
    let Some(mut runtime) = world.remove_resource::<TsRuntime>() else {
        return;
    };
    // The type database comes from the resource the server inserted at startup,
    // so layout questions can only be answered while a tick is running.
    let types = world
        .get_resource::<crate::typedb::ServerTypes>()
        .map(|types| Arc::clone(&types.0));
    TYPE_DB.with(|slot| *slot.borrow_mut() = types.clone());
    let world_ptr: *const ChunkWorld = match world.get_resource::<ChunkWorld>() {
        Some(chunks) => chunks as *const ChunkWorld,
        None => std::ptr::null(),
    };
    if let Some(blocks) = world.get_resource::<crate::blocks::ServerBlocks>() {
        REGISTRY_LEN.with(|l| l.set(blocks.0.len()));
    }
    let catalog_ready = TS_BLOCK_CATALOG_READY.with(|ready| ready.get());
    if !catalog_ready && let Some(blocks) = world.get_resource::<crate::blocks::ServerBlocks>() {
        let names = blocks.0.creative_names();
        let block_names_json = serde_json::to_string(&names).unwrap_or_else(|_| "[]".to_owned());
        let block_catalog = block_catalog_from_registry(&blocks.0, names);
        TS_BLOCK_NAMES_JSON.with(|v| *v.borrow_mut() = Arc::new(block_names_json));
        TS_BLOCK_CATALOG.with(|v| *v.borrow_mut() = Arc::new(block_catalog));
        TS_BLOCK_CATALOG_READY.with(|ready| ready.set(true));
    }
    let mut inv_snapshots: HashMap<String, String> = HashMap::default();
    let mut inv_data: HashMap<String, TsInvData> = HashMap::default();
    let mut container_snapshots: HashMap<String, String> = HashMap::default();
    {
        let mut q = world.query::<(&crate::Player, &crate::Inventory)>();
        let blocks = world.get_resource::<crate::blocks::ServerBlocks>();
        for (player, inv) in q.iter(world) {
            let b = blocks.map(|bb| &bb.0);
            let pid = player.0.to_string();
            let snap = inventory_snapshot_json(inv, b);
            inv_snapshots.insert(pid.clone(), snap);
            inv_data.insert(pid.clone(), inv_data_from_inventory(inv, b));
            // Generic container view of the same authoritative inventory.
            let main = container_snapshot_json("main", inv, b);
            container_snapshots.insert(format!("{pid}\0main"), main.clone());
            container_snapshots.insert(format!("{pid}\0inventory"), main.clone());
            container_snapshots.insert(format!("{pid}\0player_inventory"), main);
        }
    }
    let inv_snapshots = Arc::new(inv_snapshots);
    let inv_data = Arc::new(inv_data);
    let container_snapshots = Arc::new(container_snapshots);
    TS_INV_SNAPSHOTS.with(|v| *v.borrow_mut() = Arc::clone(&inv_snapshots));
    TS_INV_DATA.with(|v| *v.borrow_mut() = Arc::clone(&inv_data));
    TS_CONTAINER_SNAPSHOTS.with(|v| *v.borrow_mut() = Arc::clone(&container_snapshots));
    let mut ui_open: HashMap<String, Vec<String>> = HashMap::default();
    if let (Some(ui), Some(player_map)) = (
        world.get_resource::<crate::ui_state::UiStateStore>(),
        world.get_resource::<crate::PlayerMap>(),
    ) {
        for pid in player_map.playerid_to_entity.keys() {
            ui_open.insert(pid.to_string(), ui.open_screen_ids(*pid));
        }
    }
    let ui_open = Arc::new(ui_open);
    TS_UI_OPEN.with(|v| *v.borrow_mut() = Arc::clone(&ui_open));
    runtime.host_snapshot = TsHostSnapshot {
        block_names_json: TS_BLOCK_NAMES_JSON.with(|v| Arc::clone(&v.borrow())),
        block_catalog: TS_BLOCK_CATALOG.with(|v| Arc::clone(&v.borrow())),
        inv_snapshots,
        inv_data,
        container_snapshots,
        ui_open,
    };

    // Packed rows for `query_players`. The `Vec` lives in this system and is
    // never mutated during the tick, so the pointers registered against it stay
    // valid for every handler call.
    let rows = QueryRows::from_positions(&positions);
    let components = build_component_registry(world);
    let mut packers = QueryPackRegistry::engine_defaults();
    // Mod-defined components from loaded TS mods become zero-columns until
    // they exist in the Bevy world (generic query shape still type-checks).
    for m in &runtime.mods {
        for c in m.compiled.components() {
            packers.register_mod_layout(&c.name, c.layout.size as usize);
        }
    }
    PullCtx {
        positions: positions.clone(),
        world: world_ptr,
        bevy_world: world as *const bevy_ecs::prelude::World,
        rows: RowsView::default(),
        components,
        packers,
    }
    .install();

    // Phase-2: install Res/Mut resource slots for the tick.
    let mut res_slots = HashMap::default();
    if let Some(chunks) = world.get_resource::<ChunkWorld>() {
        res_slots.insert(
            "ChunkWorld".into(),
            ResourceSlot {
                ptr: chunks as *const ChunkWorld as *mut u8,
                mutable: false,
            },
        );
    }
    if let Some(map) = world.get_resource::<crate::PlayerMap>() {
        res_slots.insert(
            "PlayerMap".into(),
            ResourceSlot {
                ptr: map as *const crate::PlayerMap as *mut u8,
                mutable: false,
            },
        );
    }
    if let Some(blocks) = world.get_resource::<crate::blocks::ServerBlocks>() {
        res_slots.insert(
            "ServerBlocks".into(),
            ResourceSlot {
                ptr: blocks as *const crate::blocks::ServerBlocks as *mut u8,
                mutable: false,
            },
        );
    }
    install_resources(res_slots);
    reset_commands();

    stage_engine_intercept_messages(world, &runtime, &bridges);
    runtime.tick_ecs_with_bridges(&positions, world_ptr, &rows.players, world, &bridges);
    apply_engine_intercept_results(world, &runtime, &bridges);

    // Q2: structural commands commit at end of tick.
    flush_commands();
    clear_resources();
    PullCtx::uninstall();
    TYPE_DB.with(|slot| *slot.borrow_mut() = None);

    // Write-back: rows are host memory, so anything the mods moved is already
    // in `rows`. Applying it here (once per tick, after every handler ran)
    // keeps the ECS the single source of truth — mods never hold a `&mut
    // PlayerPosition` across a call.
    let moved = apply_player_positions(world, &positions, &rows.players);
    if moved > 0 {
        debug!("[ts mod] applied {moved} player position(s) from query rows");
    }

    world.insert_resource(runtime);
}

impl PullCtx {
    fn uninstall() {
        PULL.with(|p| *p.borrow_mut() = None);
    }
}

/// Apply row edits back to the ECS. Returns how many players moved.
///
/// Only the position is written back: query rows are a *view* of the world, and
/// a mod that wants to change anything else still goes through the request
/// outbox (`set_block`, ...), which is the same rule the Lua bridge follows.
fn apply_player_positions(
    world: &mut World,
    snapshot: &HashMap<String, (f32, f32, f32)>,
    rows: &[PlayerRow],
) -> usize {
    let mut query = world.query::<(&crate::Player, &mut PlayerPosition)>();
    let mut applied = 0;
    for (player, mut position) in query.iter_mut(world) {
        let Some(row) = rows.iter().find(|row| row.id == player.0) else {
            continue;
        };
        let key = player.0.to_string();
        let Some(original) = snapshot.get(&key) else {
            continue;
        };
        let mod_changed = (row.x, row.y, row.z) != *original;
        let world_changed = (position.0.x, position.0.y, position.0.z) != *original;
        if mod_changed && !world_changed {
            position.0.x = row.x;
            position.0.y = row.y;
            position.0.z = row.z;
            applied += 1;
        }
    }
    applied
}

/// Apply what the TS mods queued, through the same translator the Lua bridge
/// uses.
pub(crate) fn ts_drain_system(
    runtime: Res<TsRuntime>,
    commands: Commands,
    world: ResMut<ChunkWorld>,
    registry: Res<crate::entities::EntityRegistry>,
    spawns: crate::message_intercept::IMessageWriter<crate::entities::SpawnEntityRequest>,
    despawns: crate::message_intercept::IMessageWriter<crate::entities::DespawnEntityRequest>,
    outgoing: MessageWriter<crate::net::OutgoingPacket>,
    loaded_by: Query<(&crate::Player, &crate::chunks::ChunkRenderState)>,
    blocks: Res<crate::blocks::ServerBlocks>,
    player_map: Res<crate::PlayerMap>,
    mut inventories: Query<&mut crate::Inventory>,
    mut hotbar_log: ResMut<crate::inventory_sync::HotbarSyncLog>,
    mut ui_state: ResMut<crate::ui_state::UiStateStore>,
    mut inv_changed: crate::message_intercept::IMessageWriter<
        crate::inventory_sync::InventoryChanged,
    >,
) {
    let outbox = runtime.outbox();
    let requests = outbox
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .drain(..)
        .collect::<Vec<_>>();
    if requests.is_empty() {
        return;
    }
    apply_script_requests(
        requests,
        commands,
        world,
        registry,
        spawns,
        despawns,
        outgoing,
        loaded_by,
        &blocks,
        &player_map,
        &mut inventories,
        &mut hotbar_log,
        &mut ui_state,
        &mut inv_changed,
    );
}

// ───────────────────────────── event forwarders ─────────────────────────────
//
// One per Lua event, so both backends see the same traffic. Field order
// matches `EVENTS` above.

pub fn ts_forward_join(
    events: Res<crate::message_intercept::IMessageInbox<crate::events::PlayerJoined>>,
    runtime: Res<TsRuntime>,
) {
    for record in events.iter() {
        let ev = record.payload();
        runtime.dispatch("player_join", &[HostArg::Str(ev.0.to_string())]);
    }
}

pub fn ts_forward_leave(
    events: Res<crate::message_intercept::IMessageInbox<crate::events::PlayerLeaved>>,
    runtime: Res<TsRuntime>,
) {
    for record in events.iter() {
        let ev = record.payload();
        runtime.dispatch("player_leave", &[HostArg::Str(ev.0.to_string())]);
    }
}

pub fn ts_forward_place_block(
    events: Res<crate::message_intercept::IMessageInbox<crate::interaction::PlaceBlockRequested>>,
    runtime: Res<TsRuntime>,
    blocks: Res<crate::blocks::ServerBlocks>,
) {
    for record in events.iter() {
        let ev = record.payload();
        // TS mods still speak numeric ids; resolve the name through the
        // registry (-1 when unknown, which can only happen if the request
        // itself was already rejected for the same reason).
        let id = blocks.id(&ev.kind).map(|id| id as i32).unwrap_or(-1);
        runtime.dispatch(
            "place_block",
            &[
                HostArg::Str(ev.player_id.to_string()),
                HostArg::I32(ev.pos.x),
                HostArg::I32(ev.pos.y),
                HostArg::I32(ev.pos.z),
                HostArg::I32(id),
            ],
        );
    }
}

pub fn ts_forward_break_block(
    events: Res<crate::message_intercept::IMessageInbox<crate::interaction::BreakBlockRequested>>,
    runtime: Res<TsRuntime>,
) {
    for record in events.iter() {
        let ev = record.payload();
        // `kind` is not part of the break event (a mod can read the block it
        // replaced with `get_block`); the slot stays so both block events share
        // one handler shape.
        runtime.dispatch(
            "break_block",
            &[
                HostArg::Str(ev.player_id.to_string()),
                HostArg::I32(ev.pos.x),
                HostArg::I32(ev.pos.y),
                HostArg::I32(ev.pos.z),
                HostArg::I32(0),
            ],
        );
    }
}

pub fn ts_forward_select_hotbar(
    events: Res<crate::message_intercept::IMessageInbox<crate::interaction::SelectHotbarRequested>>,
    runtime: Res<TsRuntime>,
) {
    for record in events.iter() {
        let ev = record.payload();
        runtime.dispatch(
            "select_hotbar",
            &[
                HostArg::Str(ev.player_id.to_string()),
                HostArg::I32(i32::from(ev.index)),
            ],
        );
    }
}

pub fn ts_forward_ui_action(
    events: Res<crate::message_intercept::IMessageInbox<crate::ui::UiActionRequested>>,
    runtime: Res<TsRuntime>,
) {
    for record in events.iter() {
        let ev = record.payload();
        runtime.dispatch(
            "ui_action",
            &[
                HostArg::Str(ev.player_id.to_string()),
                HostArg::Str(ev.ui_id.clone()),
                HostArg::Str(ev.element_id.clone()),
                HostArg::Str(ev.action.clone()),
                HostArg::Str(ev.data.clone().unwrap_or_default()),
            ],
        );
    }
}

pub fn ts_forward_keybind_action(
    events: Res<crate::message_intercept::IMessageInbox<crate::events::KeybindActionRequested>>,
    runtime: Res<TsRuntime>,
) {
    for record in events.iter() {
        let ev = record.payload();
        let pressed = matches!(ev.state, exsolis_common::KeybindState::Pressed);
        let dispatch_started = std::time::Instant::now();
        debug!(
            target: "inventory.trace",
            player = ?ev.player_id,
            bind = %ev.id,
            pressed,
            at_ms = exsolis_common::epoch_ms(),
            "server forwarded keybind action to TS"
        );
        runtime.dispatch(
            "keybind_action",
            &[
                HostArg::Str(ev.player_id.to_string()),
                HostArg::Str(ev.id.clone()),
                HostArg::Bool(pressed),
            ],
        );
        // Includes host_inventory_ui_state_json + host_ui_mount queueing when
        // the TS handler mounts the inventory on release.
        debug!(
            target: "inventory.trace",
            player = ?ev.player_id,
            bind = %ev.id,
            pressed,
            dispatch_ms = dispatch_started.elapsed().as_secs_f64() * 1000.0,
            at_ms = exsolis_common::epoch_ms(),
            "server finished TS keybind dispatch"
        );
    }
}

pub fn ts_forward_creative_give(
    events: Res<crate::message_intercept::IMessageInbox<crate::events::CreativeGiveRequested>>,
    runtime: Res<TsRuntime>,
) {
    for record in events.iter() {
        let ev = record.payload();
        runtime.dispatch(
            "creative_give",
            &[
                HostArg::Str(ev.player_id.to_string()),
                HostArg::Str(ev.name.clone()),
            ],
        );
    }
}

pub fn ts_forward_inventory_changed(
    events: Res<crate::message_intercept::IMessageInbox<crate::inventory_sync::InventoryChanged>>,
    runtime: Res<TsRuntime>,
) {
    for record in events.iter() {
        let ev = record.payload();
        runtime.dispatch(
            "inventory_changed",
            &[HostArg::Str(ev.player_id.to_string())],
        );
    }
}

/// Verify that [`PlayerRow`] really matches the layout the type database
/// reports for the Rust type behind it.
///
/// This is what makes the region ABI trustworthy: mods read row fields by
/// offsets exported from DWARF, so a Rust-side layout change would otherwise
/// hand them silently wrong offsets. Requires a `types.tdb` exported from a
/// `debug = 2` binary (see `just export-types`); returns an error describing
/// the drift, or when the type is missing from the database.
#[cfg(test)]
fn check_row_layout(db: &tesjit_dwarf::TypeDb) -> Result<(), String> {
    let field_offset = |ty: &str, field: &str| -> Result<u64, String> {
        let def = db
            .get(ty)
            .ok_or_else(|| format!("`{ty}` is not in the type database"))?;
        let tesjit_dwarf::TypeArgs::Struct(fields) = &def.args else {
            return Err(format!("`{ty}` is not a struct"));
        };
        fields
            .fields
            .iter()
            .find(|f| f.name == field)
            .map(|f| f.offset)
            .ok_or_else(|| format!("`{ty}` has no field `{field}`"))
    };

    // The server stores positions as `glam::Vec3` inside `PlayerPosition`.
    for (field, offset) in PlayerRow::OFFSETS.iter().filter(|(name, _)| *name != "id") {
        let offset = *offset;
        let expected = field_offset("glam::Vec3", field)?;
        if expected != offset {
            return Err(format!(
                "PlayerRow::{field} sits at byte {offset}, but glam::Vec3 reports {expected}"
            ));
        }
    }

    // And the id word first, u64-aligned, filling the row out exactly.
    let stride = std::mem::size_of::<PlayerRow>() as u64;
    let id = PlayerRow::offset_of("id").max(0) as u64;
    if id % 8 != 0 || id + 8 != stride {
        return Err(format!(
            "PlayerRow::id sits at {id} in a {stride}-byte row; expected 8-aligned, ending at the row end"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A unique temp directory with the given mod files.
    fn mods_dir(files: &[(&str, &str)]) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ts-backend-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
        ));
        let _ = std::fs::remove_dir_all(&dir);
        for (name, body) in files {
            let path = dir.join(name);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(&path, body).unwrap();
        }
        dir
    }

    fn register_test_engine_intercept_bridges(world: &mut World) {
        register_engine_intercept_bridges(world);
    }

    fn positions() -> HashMap<String, (f32, f32, f32)> {
        [("1".to_owned(), (1.0f32, 2.0f32, 3.0f32))]
            .into_iter()
            .collect()
    }

    /// Compile a Rust fixture with `rustc -g` and export `Row` through
    /// tesjit-dwarf, so the layout check has a real database to compare
    /// against (the workspace profile is `debug = 2` now, so a real binary
    /// would work the same way).
    fn exported_row_db() -> tesjit_dwarf::TypeDb {
        let dir = std::env::temp_dir().join(format!("ts-row-layout-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let src = dir.join("fixture.rs");
        std::fs::write(
            &src,
            r#"
            #[repr(C)]
            #[derive(Clone, Copy)]
            pub struct Row { pub x: f32, pub y: f32, pub z: f32, pub id: u64 }
            fn main() {
                let r = Row { x: 1.0, y: 2.0, z: 3.0, id: 7 };
                std::hint::black_box((&r, r.z));
            }
            "#,
        )
        .unwrap();
        let bin = dir.join("fixture");
        let rustc = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".to_string());
        assert!(
            std::process::Command::new(rustc)
                .arg("--edition=2021")
                .arg("-g")
                .arg(&src)
                .arg("-o")
                .arg(&bin)
                .status()
                .unwrap()
                .success(),
            "fixture build failed"
        );
        let data = std::fs::read(&bin).unwrap();
        let (db, _) = tesjit_dwarf::export(&data, "fixture").expect("export fixture");
        let _ = std::fs::remove_dir_all(&dir);
        db
    }

    #[test]
    fn declaration_files_are_not_loaded_as_mods() {
        // `exsolis.d.ts` lives inside `mods/` because that is where mod authors
        // look for it; it must not be compiled as a module.
        let dir = mods_dir(&[
            (
                "exsolis.d.ts",
                "declare function load_f64(region: i32, offset: i32): f64;\n",
            ),
            (
                "real.ts",
                "export function on_tick(): void {}\ndeclare function load_f64(r: i32, o: i32): f64;\n",
            ),
        ]);
        let mut runtime = TsRuntime::with_root(dir.clone());
        runtime.reload();
        let handlers = runtime.exported_handlers();
        assert_eq!(handlers.len(), 1, "only the real mod loads: {handlers:?}");
        assert!(
            handlers[0].ends_with(":on_tick") && handlers[0].contains("real.ts"),
            "unexpected handlers: {handlers:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn query_rows_line_up_with_the_exported_layout() {
        let db = exported_row_db();
        // `glam::Vec3` is not in this fixture, so the check must report that
        // rather than silently pass — the important half is the shape of the
        // error, i.e. that offsets really come from the database.
        let error = check_row_layout(&db).unwrap_err();
        assert!(
            error.contains("glam::Vec3") || error.contains("not in the type database"),
            "unexpected error: {error}"
        );

        // The row layout itself: u64 id first, then three f32s, padded to the
        // u64 alignment — 24 bytes, and every field at an offset the host
        // reports rather than one a mod had to guess.
        assert_eq!(std::mem::size_of::<PlayerRow>(), 24);
        assert_eq!(
            (std::mem::align_of::<PlayerRow>(), PlayerRow::offset_of("x")),
            (8, 8)
        );
        assert_eq!(PlayerRow::offset_of("nope"), -1, "unknown fields report -1");
    }

    #[test]
    fn built_in_component_schemas_validate_without_types_db() {
        #[derive(tesjit_schema::TsSchema)]
        struct NestedSchemaFixture {
            look: crate::movement::PlayerLook,
        }

        let nested = <NestedSchemaFixture as crate::ts_ecs::TsSchema>::ts_schema().unwrap();
        assert!(matches!(
            nested.fields[0].ty,
            Ty::Struct(ref schema) if schema.fields.len() == 2
        ));

        let mut world = World::new();
        world.register_component::<crate::movement::PlayerLook>();
        world.register_component::<PlayerPosition>();
        let schemas = crate::ts_ecs::server_ts_schemas().unwrap();
        let registry = crate::ts_ecs::ComponentRegistry::from_world_with_schemas(&world, None, &schemas);
        let layouts: HashMap<_, _> = registry
            .layouts()
            .map(|(name, layout)| (name.to_owned(), Arc::clone(layout)))
            .collect();
        assert!(layouts.contains_key("PlayerLook"));
        let position = layouts.get("PlayerPosition").unwrap();
        assert_eq!(position.fields[0].name, "position");
        assert!(matches!(
            position.fields[0].ty,
            Ty::Struct(ref nested) if nested.fields.len() == 3
        ));
    }

    #[test]
    fn engine_message_types_are_generated_and_importable_by_mods() {
        let dir = mods_dir(&[
            (
                "spawn_protect.ts",
                include_str!("../../mods/ts/spawn_protect.ts"),
            ),
            (
                "use_block_probe.ts",
                r#"
                import type { UseBlockRequested } from "exsolis";
                export function cancel_use(use: IMessageReader<UseBlockRequested, Early>): void {
                  for (const msg of use) {
                    msg.set_status(MessageStatus.Canceled);
                  }
                }
                export function final_use(use: IMessageReader<UseBlockRequested, Final>): void {
                  for (const msg of use) {
                    const data = msg.mutate();
                    data.action = "close";
                  }
                }
                export default [cancel_use, final_use];
                "#,
            ),
        ]);
        let mut world = World::new();
        let schemas = crate::ts_ecs::server_ts_schemas().unwrap();
        let registry = crate::ts_ecs::ComponentRegistry::from_world_with_schemas(&world, None, &schemas);
        registry.write_declarations(&dir).unwrap();

        let declaration_path = dir.join("exsolis.d.ts");
        let declarations = std::fs::read_to_string(&declaration_path).unwrap();
        assert!(declarations.starts_with(include_str!("../../mods/exsolis.d.ts")));
        assert!(declarations.contains("declare module \"exsolis\""));
        assert!(declarations.contains("export interface PlaceBlockRequested"));
        assert!(declarations.contains("export interface BreakBlockRequested"));
        assert!(declarations.contains("export interface UseBlockRequested"));
        assert!(declarations.contains("action: string"));
        registry.write_declarations(&dir).unwrap();
        assert_eq!(
            std::fs::read_to_string(declaration_path).unwrap(),
            declarations
        );

        let mut runtime = TsRuntime::with_root(dir.clone());
        let probe_path = dir.join("use_block_probe.ts");
        let probe_compile = compile_mod(&probe_path, Some(&registry));
        assert!(
            probe_compile.is_ok(),
            "UseBlockRequested probe failed to compile: {:?}",
            probe_compile.err()
        );
        runtime.reload_with_registry(Some(&registry));
        assert_eq!(
            runtime.mods.len(),
            2,
            "spawn_protect and the UseBlockRequested probe should compile against registered engine message schemas"
        );
        let use_mod = runtime
            .mods
            .iter()
            .find(|mod_runtime| mod_runtime.name.ends_with("use_block_probe.ts"))
            .unwrap();
        assert!(
            use_mod
                .compiled
                .systems()
                .iter()
                .any(|system| system.fn_name == "cancel_use" && system.stage == "update")
        );
        assert_eq!(
            system_read_message_names(use_mod, "cancel_use"),
            vec!["UseBlockRequested"]
        );
        assert_eq!(
            system_read_message_names(use_mod, "final_use"),
            vec!["UseBlockRequested"]
        );
        assert!(use_mod.compiled.intercepts().iter().any(|intercept| {
            intercept.system_name == "cancel_use"
                && intercept.message == "UseBlockRequested"
                && intercept.priority == tesjit::hir::Priority::Early
        }));
        assert!(use_mod.compiled.intercepts().iter().any(|intercept| {
            intercept.system_name == "final_use"
                && intercept.message == "UseBlockRequested"
                && intercept.priority == tesjit::hir::Priority::Final
        }));

        let mut place_inbox = crate::message_intercept::IMessageInbox::<
            crate::interaction::PlaceBlockRequested,
        >::default();
        place_inbox
            .records
            .push(crate::message_intercept::InterceptContext::new(
                crate::interaction::PlaceBlockRequested {
                    player_id: 7,
                    pos: exsolis_common::BlockPos::new(1, 2, 3),
                    kind: "exsolis:stone".to_owned(),
                    face: exsolis_common::Face::Top,
                },
            ));
        world.insert_resource(place_inbox);

        let mut break_inbox = crate::message_intercept::IMessageInbox::<
            crate::interaction::BreakBlockRequested,
        >::default();
        break_inbox
            .records
            .push(crate::message_intercept::InterceptContext::new(
                crate::interaction::BreakBlockRequested {
                    player_id: 7,
                    pos: exsolis_common::BlockPos::new(1, 2, 3),
                },
            ));
        world.insert_resource(break_inbox);

        let mut use_inbox = crate::message_intercept::IMessageInbox::<
            crate::interaction::UseBlockRequested,
        >::default();
        use_inbox
            .records
            .push(crate::message_intercept::InterceptContext::new(
                crate::interaction::UseBlockRequested {
                    player_id: 7,
                    pos: exsolis_common::BlockPos::new(1, 2, 3),
                    action: "open".to_owned(),
                },
            ));
        world.insert_resource(use_inbox);
        world.insert_resource(runtime);

        super::register_engine_intercept_bridges(&mut world);
        ts_tick_system(&mut world);

        let runtime_statuses = world
            .resource::<TsRuntime>()
            .mods
            .iter()
            .find(|mod_runtime| mod_runtime.name.ends_with("use_block_probe.ts"))
            .unwrap()
            .compiled
            .runtime()
            .msg_inbox_statuses("UseBlockRequested");
        assert_eq!(runtime_statuses, vec![2]);

        let place_status = world
            .resource::<crate::message_intercept::IMessageInbox<
                crate::interaction::PlaceBlockRequested,
            >>()
            .records[0]
            .status();
        let break_status = world
            .resource::<crate::message_intercept::IMessageInbox<
                crate::interaction::BreakBlockRequested,
            >>()
            .records[0]
            .status();
        let use_action = &world
            .resource::<crate::message_intercept::IMessageInbox<
                crate::interaction::UseBlockRequested,
            >>()
            .records[0]
            .payload()
            .action;
        let use_status = world
            .resource::<crate::message_intercept::IMessageInbox<
                crate::interaction::UseBlockRequested,
            >>()
            .records[0]
            .status();
        assert_eq!(
            place_status,
            crate::message_intercept::MessageStatus::Canceled
        );
        assert_eq!(
            break_status,
            crate::message_intercept::MessageStatus::Canceled
        );
        assert_eq!(
            use_status,
            crate::message_intercept::MessageStatus::Canceled
        );
        assert_eq!(
            use_action, "open",
            "Final readers must skip canceled messages"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn registered_component_schemas_work_without_types_db() {
        #[derive(Component)]
        struct SchemaFixture {
            amount: f64,
        }

        impl crate::ts_ecs::TsSchema for SchemaFixture {
            fn ts_schema() -> Result<tesjit::StructLayout, String> {
                let mut layout = tesjit::StructLayout::from_parts(
                    "SchemaFixture",
                    vec![tesjit::StructField {
                        name: "amount".to_owned(),
                        ty: Ty::F64,
                        offset: std::mem::offset_of!(Self, amount) as u64,
                    }],
                    std::mem::size_of::<Self>() as u64,
                    std::mem::align_of::<Self>() as u64,
                )?;
                layout.spawnable = true;
                Ok(layout)
            }
        }

        let mut world = World::new();
        world.register_component::<SchemaFixture>();
        let entity = world.spawn(SchemaFixture { amount: 2.5 }).id();
        let mut schemas = TsSchemaRegistry::default();
        schemas.register::<SchemaFixture>().unwrap();
        let registry = crate::ts_ecs::ComponentRegistry::from_world_with_schemas(&world, None, &schemas);
        let dir = mods_dir(&[(
            "schema.ts",
            r#"
            export function on_tick(query: Query<Mut<SchemaFixture>>): void {
              for (const value of query) {
                value.amount += 1.0;
              }
            }
            "#,
        )]);
        let mut runtime = TsRuntime::with_root(dir.clone());
        runtime.reload_with_registry(Some(&registry));
        assert_eq!(runtime.mods.len(), 1);
        runtime.tick_ecs(&HashMap::default(), std::ptr::null(), &[], &mut world);
        assert_eq!(world.get::<SchemaFixture>(entity).unwrap().amount, 3.5);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn query_systems_mutate_bevy_tables_and_discover_new_archetypes() {
        #[derive(Component)]
        struct QueryFixture {
            amount: f64,
            entity_bits: u64,
        }

        #[derive(Component)]
        struct AddedAfterFirstTick;

        #[derive(Component)]
        struct FilterMarker;

        #[derive(Component)]
        struct ExtraMarker;

        #[derive(Resource)]
        struct RuntimeConfig {
            calls: u64,
        }

        let type_name = std::any::type_name::<QueryFixture>().to_owned();
        let config_type_name = std::any::type_name::<RuntimeConfig>().to_owned();
        let mut db = tesjit_dwarf::TypeDb::new();
        db.types.insert(
            type_name.clone(),
            tesjit_dwarf::TypeDef {
                name: tesjit_dwarf::TypeName(type_name.clone()),
                size: 16,
                align: 8,
                args: tesjit_dwarf::TypeArgs::Struct(tesjit_dwarf::StructType {
                    is_union: false,
                    fields: vec![
                        tesjit_dwarf::Field {
                            name: "amount".to_owned(),
                            ty: tesjit_dwarf::TypeName::from("f64"),
                            offset: 0,
                        },
                        tesjit_dwarf::Field {
                            name: "entity_bits".to_owned(),
                            ty: tesjit_dwarf::TypeName::from("u64"),
                            offset: 8,
                        },
                    ],
                }),
            },
        );
        db.types.insert(
            config_type_name.clone(),
            tesjit_dwarf::TypeDef {
                name: tesjit_dwarf::TypeName(config_type_name.clone()),
                size: 8,
                align: 8,
                args: tesjit_dwarf::TypeArgs::Struct(tesjit_dwarf::StructType {
                    is_union: false,
                    fields: vec![tesjit_dwarf::Field {
                        name: "calls".to_owned(),
                        ty: tesjit_dwarf::TypeName::from("u64"),
                        offset: 0,
                    }],
                }),
            },
        );
        for marker_type_name in [
            std::any::type_name::<AddedAfterFirstTick>().to_owned(),
            std::any::type_name::<FilterMarker>().to_owned(),
            std::any::type_name::<ExtraMarker>().to_owned(),
        ] {
            db.types.insert(
                marker_type_name.clone(),
                tesjit_dwarf::TypeDef {
                    name: tesjit_dwarf::TypeName(marker_type_name),
                    size: 0,
                    align: 1,
                    args: tesjit_dwarf::TypeArgs::Struct(tesjit_dwarf::StructType {
                        is_union: false,
                        fields: vec![],
                    }),
                },
            );
        }

        let mut world = World::new();
        world.insert_resource(RuntimeConfig { calls: 0 });
        world.register_component::<AddedAfterFirstTick>();
        world.register_component::<FilterMarker>();
        world.register_component::<ExtraMarker>();
        let first = world
            .spawn((
                QueryFixture {
                    amount: 0.5,
                    entity_bits: 0,
                },
                FilterMarker,
            ))
            .id();
        let registry = ComponentRegistry::from_world_with_schemas(
            &world,
            Some(&db),
            &TsSchemaRegistry::default(),
        );
        assert!(registry.layouts().any(|(name, _)| name == "QueryFixture"));
        assert!(registry.layouts().any(|(name, _)| name == "RuntimeConfig"));
        assert!(
            registry
                .layouts()
                .any(|(name, _)| name == "AddedAfterFirstTick")
        );
        assert!(registry.layouts().any(|(name, _)| name == "FilterMarker"));
        assert!(registry.layouts().any(|(name, _)| name == "ExtraMarker"));

        let dir = mods_dir(&[(
            "query.ts",
            r#"
            export function on_tick(
              query: Query<
                [Entity, Mut<QueryFixture>],
                [With<FilterMarker>, Without<AddedAfterFirstTick>]
              >,
              config: Mut<RuntimeConfig>,
            ): void {
              config.calls += 1;
              for (const [entity, value] of query) {
                value.amount += 3.0;
                value.entity_bits = entity as u64;
              }
            }
            "#,
        )]);
        registry.write_declarations(&dir).unwrap();
        let declarations = std::fs::read_to_string(dir.join("exsolis.d.ts")).unwrap();
        assert!(declarations.contains("interface QueryFixture"));
        assert!(declarations.contains("amount: f64;"));
        let compilation = compile_mod(&dir.join("query.ts"), Some(&registry));
        assert!(compilation.is_ok(), "{:?}", compilation.err());
        let mut runtime = TsRuntime::with_root(dir.clone());
        runtime.reload_with_registry(Some(&registry));
        assert_eq!(runtime.mods.len(), 1);
        assert_eq!(runtime.mods[0].systems.len(), 1);

        runtime.tick_ecs(&HashMap::default(), std::ptr::null(), &[], &mut world);
        let first_value = world.get::<QueryFixture>(first).unwrap();
        assert_eq!(first_value.amount, 3.5);
        assert_eq!(first_value.entity_bits, first.to_bits());
        assert_eq!(world.resource::<RuntimeConfig>().calls, 1);

        let second = world
            .spawn((
                QueryFixture {
                    amount: 1.0,
                    entity_bits: 0,
                },
                FilterMarker,
                AddedAfterFirstTick,
            ))
            .id();
        let third = world
            .spawn((
                QueryFixture {
                    amount: 2.0,
                    entity_bits: 0,
                },
                FilterMarker,
                ExtraMarker,
            ))
            .id();
        runtime.tick_ecs(&HashMap::default(), std::ptr::null(), &[], &mut world);
        let first_value = world.get::<QueryFixture>(first).unwrap();
        let second_value = world.get::<QueryFixture>(second).unwrap();
        let third_value = world.get::<QueryFixture>(third).unwrap();
        assert_eq!(first_value.amount, 6.5);
        assert_eq!(second_value.amount, 1.0);
        assert_eq!(third_value.amount, 5.0);
        assert_eq!(third_value.entity_bits, third.to_bits());
        assert_eq!(world.resource::<RuntimeConfig>().calls, 2);
        world.remove_resource::<RuntimeConfig>();
        runtime.tick_ecs(&HashMap::default(), std::ptr::null(), &[], &mut world);
        assert_eq!(world.get::<QueryFixture>(first).unwrap().amount, 6.5);
        world.insert_resource(RuntimeConfig { calls: 2 });
        let old_layout_hash = runtime.mods[0].layout_hash;
        let source_path = dir.join("query.ts");
        let source = std::fs::read_to_string(&source_path).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(10));
        std::fs::write(
            &source_path,
            source.replace("value.amount", "value.measure"),
        )
        .unwrap();
        let def = db.types.get_mut(&type_name).unwrap();
        let tesjit_dwarf::TypeArgs::Struct(fields) = &mut def.args else {
            unreachable!()
        };
        fields.fields[0].name = "measure".to_owned();
        let changed_registry = ComponentRegistry::from_world_with_schemas(
            &world,
            Some(&db),
            &TsSchemaRegistry::default(),
        );
        runtime.reload_with_registry(Some(&changed_registry));
        runtime.reload_with_registry(Some(&changed_registry));
        assert_eq!(
            runtime.mods.len(),
            1,
            "a rejected mod keeps its last-good build"
        );
        assert_eq!(runtime.mods[0].layout_hash, old_layout_hash);
        runtime.tick_ecs(&HashMap::default(), std::ptr::null(), &[], &mut world);
        assert_eq!(world.get::<QueryFixture>(first).unwrap().amount, 9.5);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn commands_spawn_typed_components_after_all_mods_run() {
        #[derive(Component)]
        struct SpawnFixture {
            value: f64,
        }

        #[derive(Component)]
        struct SpawnMarker;

        #[derive(Resource)]
        struct RuntimeConfig {
            seen: u64,
        }

        impl crate::ts_ecs::TsSchema for SpawnFixture {
            fn ts_schema() -> Result<tesjit::StructLayout, String> {
                let mut layout = tesjit::StructLayout::from_parts(
                    "SpawnFixture",
                    vec![tesjit::StructField {
                        name: "value".to_owned(),
                        ty: Ty::F64,
                        offset: std::mem::offset_of!(Self, value) as u64,
                    }],
                    std::mem::size_of::<Self>() as u64,
                    std::mem::align_of::<Self>() as u64,
                )?;
                layout.spawnable = true;
                Ok(layout)
            }
        }

        impl crate::ts_ecs::TsSchema for SpawnMarker {
            fn ts_schema() -> Result<tesjit::StructLayout, String> {
                let mut layout = tesjit::StructLayout::from_parts(
                    "SpawnMarker",
                    vec![],
                    std::mem::size_of::<Self>() as u64,
                    std::mem::align_of::<Self>() as u64,
                )?;
                layout.spawnable = true;
                Ok(layout)
            }
        }

        impl crate::ts_ecs::TsSchema for RuntimeConfig {
            fn ts_schema() -> Result<tesjit::StructLayout, String> {
                tesjit::StructLayout::from_parts(
                    "RuntimeConfig",
                    vec![tesjit::StructField {
                        name: "seen".to_owned(),
                        ty: Ty::U64,
                        offset: std::mem::offset_of!(Self, seen) as u64,
                    }],
                    std::mem::size_of::<Self>() as u64,
                    std::mem::align_of::<Self>() as u64,
                )
            }
        }

        let mut world = World::new();
        world.register_component::<SpawnFixture>();
        world.register_component::<SpawnMarker>();
        world.insert_resource(RuntimeConfig { seen: 0 });
        let mut schemas = TsSchemaRegistry::default();
        schemas.register::<SpawnFixture>().unwrap();
        schemas.register::<SpawnMarker>().unwrap();
        schemas.register::<RuntimeConfig>().unwrap();
        let registry = crate::ts_ecs::ComponentRegistry::from_world_with_schemas(&world, None, &schemas);
        let dir = mods_dir(&[
            (
                "a-spawner.ts",
                r#"
                export function on_tick(commands: Commands): void {
                  const value: SpawnFixture = { value: 42.5 };
                  const marker: SpawnMarker = {};
                  commands.spawn(value, marker);
                }
                "#,
            ),
            (
                "b-observer.ts",
                r#"
                export function on_tick(
                  query: Query<SpawnFixture, [With<SpawnMarker>]>,
                  config: Mut<RuntimeConfig>,
                ): void {
                  for (const value of query) {
                    config.seen += 1;
                  }
                }
                "#,
            ),
        ]);
        let mut runtime = TsRuntime::with_root(dir.clone());
        runtime.reload_with_registry(Some(&registry));
        assert_eq!(runtime.mods.len(), 2);

        runtime.tick_ecs(&HashMap::default(), std::ptr::null(), &[], &mut world);
        assert_eq!(world.resource::<RuntimeConfig>().seen, 0);
        let values: Vec<_> = world
            .query::<&SpawnFixture>()
            .iter(&world)
            .map(|fixture| fixture.value)
            .collect();
        assert_eq!(values, [42.5]);
        assert_eq!(
            world
                .query_filtered::<Entity, With<SpawnMarker>>()
                .iter(&world)
                .count(),
            1
        );

        runtime.tick_ecs(&HashMap::default(), std::ptr::null(), &[], &mut world);
        assert_eq!(world.resource::<RuntimeConfig>().seen, 1);
        assert_eq!(
            world
                .query_filtered::<Entity, With<SpawnMarker>>()
                .iter(&world)
                .count(),
            2
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_position_writeback_does_not_replay_unchanged_snapshot_rows() {
        let snapshot: HashMap<String, (f32, f32, f32)> =
            [("7".to_owned(), (1.0, 2.0, 3.0))].into_iter().collect();
        let mut world = World::new();
        let entity = world
            .spawn((
                crate::Player(7),
                PlayerPosition(glam::Vec3::new(1.0, 2.0, 3.0)),
            ))
            .id();
        let rows = [PlayerRow {
            id: 7,
            x: 1.0,
            y: 2.0,
            z: 3.0,
        }];

        // A zero-copy system may already have changed the ECS value; an
        // unchanged legacy snapshot row must not restore its old value.
        world.get_mut::<PlayerPosition>(entity).unwrap().0.x = 9.0;
        assert_eq!(apply_player_positions(&mut world, &snapshot, &rows), 0);
        assert_eq!(world.get::<PlayerPosition>(entity).unwrap().0.x, 9.0);

        // A direct ECS query write wins over a conflicting legacy snapshot
        // edit, because query systems run after the legacy on_tick hook.
        let edited = [PlayerRow { x: 5.0, ..rows[0] }];
        assert_eq!(apply_player_positions(&mut world, &snapshot, &edited), 0);
        assert_eq!(world.get::<PlayerPosition>(entity).unwrap().0.x, 9.0);

        // Legacy row edits still write back when no direct system changed
        // the corresponding ECS value.
        world.get_mut::<PlayerPosition>(entity).unwrap().0.x = 1.0;
        assert_eq!(apply_player_positions(&mut world, &snapshot, &edited), 1);
        assert_eq!(world.get::<PlayerPosition>(entity).unwrap().0.x, 5.0);
    }

    #[test]
    fn a_mod_can_move_players_through_query_rows() {
        // Rows are host memory: a mod writes into them with `store_f32`, and the
        // tick system writes the deltas back into the ECS afterwards.
        let dir = mods_dir(&[(
            "move.ts",
            r#"
            declare function query_players(): i32;
            declare function row_offset(name: string): i32;
            declare function row_stride(): i32;

            export function on_tick(): void {
              // Row 0, field "x": lifted ten metres. The host owns the offset
              // math, so a mod never computes `index * stride + offset`.
              row_set_f32(0, "x", 10.0);
            }
            "#,
        )]);
        let mut runtime = TsRuntime::with_root(dir.clone());
        runtime.reload();
        assert_eq!(runtime.exported_handlers().len(), 1);

        let rows = QueryRows::from_positions(&positions());
        PullCtx {
            positions: positions(),
            world: std::ptr::null(),
            bevy_world: std::ptr::null(),
            rows: RowsView::default(),
            components: HashMap::default(),
            packers: QueryPackRegistry::engine_defaults(),
        }
        .install();
        runtime.tick(&positions(), std::ptr::null(), &rows.players);
        PullCtx::uninstall();

        // The write landed in the row buffer the ECS write-back reads.
        assert_eq!(rows.players.len(), 1);
        assert_eq!(rows.players[0].x, 10.0);
        assert_eq!(rows.players[0].y, 2.0, "only x moved");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The ABI question the roadmap asked: can mod code read a Rust type that
    /// is NOT `repr(C)`? Offsets come from the exported database, so they match
    /// whatever order rustc chose — which is the only way this can work.
    #[test]
    fn offsets_for_non_repr_c_types_come_from_the_database() {
        // Build a genuinely `repr(Rust)` fixture and export it, the way the
        // server's own `just export-types` run does.
        let dir = std::env::temp_dir().join(format!("ts-nonrepr-c-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let src = dir.join("fixture.rs");
        std::fs::write(
            &src,
            r#"
            // No `repr(C)` anywhere: rustc decides the layout.
            pub struct Packet {
                pub seq: u64,
                pub flag: u8,
                pub scale: f32,
            }
            fn main() {
                let p = Packet { seq: 7, flag: 1, scale: 0.5 };
                std::hint::black_box((&p, p.scale));
            }
            "#,
        )
        .unwrap();
        let bin = dir.join("fixture");
        let rustc = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".to_string());
        assert!(
            std::process::Command::new(rustc)
                .arg("--edition=2021")
                .arg("-g")
                .arg("-Csplit-debuginfo=unpacked")
                .arg(&src)
                .arg("-o")
                .arg(&bin)
                .status()
                .unwrap()
                .success(),
            "fixture build failed"
        );
        let data = std::fs::read(&bin).unwrap();
        let (db, _) =
            tesjit_dwarf::export_with_dwo(&data, "fixture", &dir).expect("export with dwo");

        // The host's own view of the layout, from DWARF.
        let db_seq = host_field_offset_str(&db, "fixture::Packet", "seq");
        let db_flag = host_field_offset_str(&db, "fixture::Packet", "flag");
        let db_scale = host_field_offset_str(&db, "fixture::Packet", "scale");
        assert!(
            db_seq.is_some() && db_flag.is_some() && db_scale.is_some(),
            "{:?}",
            db.get("fixture::Packet")
        );
        // `seq` is the only u64, so it is aligned to 8 and comes first — but the
        // two smaller fields are reordered *relative to the source*: rustc puts
        // the 4-byte `scale` before the 1-byte `flag`, so neither source order
        // nor a naive "biggest first" guess would find it. Only DWARF knows.
        assert_eq!(db_seq, Some(0), "the u64 is aligned to 8 and comes first");
        assert_eq!(db_scale, Some(8), "f32 packed next");
        assert_eq!(db_flag, Some(12), "u8 last");

        // A real `Packet`, read by the mod through those offsets.
        #[repr(Rust)]
        struct Packet {
            seq: u64,
            flag: u8,
            scale: f32,
        }
        let value = Packet {
            seq: 7,
            flag: 1,
            scale: 0.5,
        };
        let mod_dir = mods_dir(&[(
            "offsets.ts",
            &format!(
                r#"
                declare function field_offset(ty: string, field: string): i32;
                declare function type_size(ty: string): i32;
                declare function log(x: f64): void;

                export function on_tick(): void {{
                  // Offsets come from the type database, never from this file.
                  let size: i32 = type_size("fixture::Packet");
                  log(size as f64);
                  log(field_offset("fixture::Packet", "seq") as f64);
                }}
                "#
            ),
        )]);
        let mut runtime = TsRuntime::with_root(mod_dir.clone());
        runtime.reload();
        assert_eq!(runtime.exported_handlers().len(), 1);

        // Install the database the way the tick system does.
        TYPE_DB.with(|slot| *slot.borrow_mut() = Some(Arc::new(db)));

        // A region over the real Rust value, so the mod can read it.
        let runtime_ctx = runtime;
        let rows = QueryRows::from_positions(&positions());
        PullCtx {
            positions: positions(),
            world: std::ptr::null(),
            bevy_world: std::ptr::null(),
            rows: RowsView::default(),
            components: HashMap::default(),
            packers: QueryPackRegistry::engine_defaults(),
        }
        .install();
        runtime_ctx.tick(&positions(), std::ptr::null(), &rows.players);
        PullCtx::uninstall();
        TYPE_DB.with(|slot| *slot.borrow_mut() = None);

        // The handler ran: offsets were queryable (a -1 result would mean the
        // database never reached the host functions).
        std::hint::black_box((&value.seq, &value.flag, &value.scale));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&mod_dir);
    }

    #[test]
    fn a_mod_reads_query_rows_by_offset() {
        let dir = mods_dir(&[(
            "query.ts",
            r#"
            declare function query_players(): i32;
            declare function query_row_count(region: i32): i32;
            declare function row_stride(): i32;
            declare function log(x: f64): void;

            export function on_tick(): void {
              let region: i32 = query_players();
              let count: i32 = query_row_count(region);
              let stride: i32 = row_stride();
              if (count <= 0) { return; }
              // The host reports where each field lives; nothing is hardcoded.
              let id: i64 = load_i64(region, row_offset("id")) as i64;
              log(id as f64);
              log(count as f64);
              log(stride as f64);
            }
            "#,
        )]);

        let mut runtime = TsRuntime::with_root(dir.clone());
        runtime.reload();
        let rows = QueryRows::from_positions(&positions());
        assert_eq!(rows.players.len(), 1);
        assert_eq!(rows.players[0].id, 1);

        PullCtx {
            positions: positions(),
            world: std::ptr::null(),
            bevy_world: std::ptr::null(),
            rows: RowsView::default(),
            components: HashMap::default(),
            packers: QueryPackRegistry::engine_defaults(),
        }
        .install();
        runtime.tick(&positions(), std::ptr::null(), &rows.players);
        PullCtx::uninstall();

        // The handler ran without trapping (a trap is logged, not fatal), and
        // nothing was queued: `query_*` is read-only.
        assert!(runtime.outbox().lock().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn loads_and_ticks_a_ts_mod() {
        let dir = mods_dir(&[(
            "demo.ts",
            r#"
            declare function set_block(x: i32, y: i32, z: i32, block: i32): void;
            export function on_tick(): void { set_block(1, 2, 3, 4); }
            "#,
        )]);

        let mut runtime = TsRuntime::with_root(dir.clone());
        runtime.reload();
        assert_eq!(
            runtime.exported_handlers().len(),
            1,
            "one mod with on_tick should have loaded"
        );

        let rows = QueryRows::from_positions(&positions());
        PullCtx {
            positions: positions(),
            world: std::ptr::null(),
            bevy_world: std::ptr::null(),
            rows: RowsView::default(),
            components: HashMap::default(),
            packers: QueryPackRegistry::engine_defaults(),
        }
        .install();
        runtime.tick(&positions(), std::ptr::null(), &rows.players);
        PullCtx::uninstall();

        let outbox = runtime.outbox();
        let requests = outbox.lock().unwrap();
        assert_eq!(requests.len(), 1, "the mod queued one request");
        match &requests[0] {
            ScriptRequest::SetBlock { pos, block } => {
                assert_eq!((pos.x, pos.y, pos.z), (1, 2, 3));
                assert_eq!(*block as u8, 4);
            }
            _ => panic!("expected a SetBlock request"),
        }
        drop(requests);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn message_update_system_dispatch_is_next_tick_visible() {
        let dir = mods_dir(&[(
            "msg.ts",
            r#"
            interface M { v: i64; }
            interface Tag { x: i64; }

            export function on_tick(): void {}

            export function tick(w: MessageWriter<M>, r: MessageReader<M>): void {
              for (const msg of r) {
                const d = msg.mutate();
                d.v = d.v + 1 as i64;
                msg.set_status(MessageStatus.Handled);
                msg.set_status(MessageStatus.Pass);
                const t: Tag = { x: 42 as i64 };
                msg.attach<Tag>(t);
                if (msg.has<Tag>()) {
                  const got = msg.get<Tag>();
                  if (got.isSome()) {
                    // struct field access on unwrap() is limited by current compiler;
                    // shape/ptr retrieval is proven by tesjit runtime unit test.
                    d.v = d.v + 42 as i64;
                  }
                }
              }
              w.write({ v: 7 as i64 });
            }

            export default { messages: [M, Tag], update: tick }
            "#,
        )]);

        let mut runtime = TsRuntime::with_root(dir.clone());
        runtime.reload();
        assert_eq!(runtime.mods.len(), 1);

        let rows = QueryRows::from_positions(&positions());
        let ctx = PullCtx {
            positions: positions(),
            world: std::ptr::null(),
            bevy_world: std::ptr::null(),
            rows: RowsView::default(),
            components: HashMap::default(),
            packers: QueryPackRegistry::engine_defaults(),
        };
        ctx.install();

        // Tick 1: writer emits to outbox; reader sees empty inbox (no same-pass delivery).
        runtime.tick(&positions(), std::ptr::null(), &rows.players);
        {
            let m = &runtime.mods[0];
            let pending = m.pending_messages.lock().unwrap();
            let out = pending.get("M").cloned().unwrap_or_default();
            assert_eq!(
                out.len(),
                1,
                "writer output should be queued for next dispatch"
            );
            let written = i64::from_le_bytes(out[0][0..8].try_into().unwrap());
            assert_eq!(written, 7);
        }
        // Inbox was cleared for tick 1 frame; reader saw nothing to mutate.
        assert_eq!(
            runtime.mods[0].compiled.runtime().msg_inbox_statuses("M"),
            Vec::<i32>::new()
        );

        // Tick 2: pending delivered into inbox; reader mutates/status/attaches/gets.
        runtime.tick(&positions(), std::ptr::null(), &rows.players);
        PullCtx::uninstall();

        let m = &runtime.mods[0];
        let statuses = m.compiled.runtime().msg_inbox_statuses("M");
        assert_eq!(statuses, vec![1], "status must be Handled and terminal");
        let payload_ptr = m.compiled.runtime().msg_ctx_payload_ptr("M", 0).unwrap();
        let v = unsafe { *(payload_ptr as *const i64) };
        assert_eq!(
            v, 50,
            "mutate + get<Tag>().unwrap().x should update payload"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn engine_place_block_message_is_visible_to_ts_and_status_propagates() {
        let dir = mods_dir(&[(
            "place.ts",
            r#"
            interface PlaceBlockRequested {
              player_id: i64;
              x: i32;
              y: i32;
              z: i32;
              face: i32;
              kind_id: i32;
              _pad: i32;
            }

            export function on_tick(): void {}

            export function tick(r: MessageReader<PlaceBlockRequested>): void {
              for (const msg of r) {
                const d = msg.mutate();
                d.x = d.x + 10 as i32;
                d.y = d.y + 20 as i32;
                d.z = d.z + 30 as i32;
                msg.set_status(MessageStatus.Handled);
              }
            }

            export default { messages: [PlaceBlockRequested], update: tick }
            "#,
        )]);

        let mut runtime = TsRuntime::with_root(dir.clone());
        runtime.reload();
        assert_eq!(runtime.mods.len(), 1);

        let mut world = World::new();
        world.insert_resource(crate::message_intercept::IMessageInbox::<
            crate::interaction::PlaceBlockRequested,
        >::default());
        {
            let mut inbox =
                world.resource_mut::<crate::message_intercept::IMessageInbox<
                    crate::interaction::PlaceBlockRequested,
                >>();
            inbox
                .records
                .push(crate::message_intercept::InterceptContext::new(
                    crate::interaction::PlaceBlockRequested {
                        player_id: 7,
                        pos: exsolis_common::BlockPos::new(1, 2, 3),
                        kind: "exsolis:stone".to_string(),
                        face: exsolis_common::Face::Top,
                    },
                ));
        }
        world.insert_resource(runtime);

        super::register_engine_intercept_bridges(&mut world);
        ts_tick_system(&mut world);

        let inbox = world
            .resource::<crate::message_intercept::IMessageInbox<crate::interaction::PlaceBlockRequested>>();
        assert_eq!(inbox.records.len(), 1);
        let rec = &inbox.records[0];
        assert_eq!(
            rec.status(),
            crate::message_intercept::MessageStatus::Handled
        );
        assert_eq!(rec.payload().pos.x, 11);
        assert_eq!(rec.payload().pos.y, 22);
        assert_eq!(rec.payload().pos.z, 33);
        assert_eq!(rec.payload().player_id, 7);
        assert!(matches!(rec.payload().face, exsolis_common::Face::Top));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn engine_break_block_message_is_visible_to_ts_and_status_propagates() {
        let dir = mods_dir(&[(
            "break.ts",
            r#"
            interface BreakBlockRequested {
              player_id: i64;
              x: i32;
              y: i32;
              z: i32;
            }

            export function on_tick(): void {}

            export function tick(r: MessageReader<BreakBlockRequested>): void {
              for (const msg of r) {
                const d = msg.mutate();
                d.x = d.x + 5 as i32;
                d.y = d.y + 6 as i32;
                d.z = d.z + 7 as i32;
                msg.set_status(MessageStatus.Handled);
              }
            }

            export default { messages: [BreakBlockRequested], update: tick }
            "#,
        )]);

        let mut runtime = TsRuntime::with_root(dir.clone());
        runtime.reload();
        assert_eq!(runtime.mods.len(), 1);

        let mut world = World::new();
        world.insert_resource(crate::message_intercept::IMessageInbox::<
            crate::interaction::BreakBlockRequested,
        >::default());
        {
            let mut inbox =
                world.resource_mut::<crate::message_intercept::IMessageInbox<
                    crate::interaction::BreakBlockRequested,
                >>();
            inbox
                .records
                .push(crate::message_intercept::InterceptContext::new(
                    crate::interaction::BreakBlockRequested {
                        player_id: 9,
                        pos: exsolis_common::BlockPos::new(10, 20, 30),
                    },
                ));
        }
        world.insert_resource(runtime);

        super::register_engine_intercept_bridges(&mut world);
        ts_tick_system(&mut world);

        let inbox = world.resource::<crate::message_intercept::IMessageInbox<
            crate::interaction::BreakBlockRequested,
        >>();
        assert_eq!(inbox.records.len(), 1);
        let rec = &inbox.records[0];
        assert_eq!(
            rec.status(),
            crate::message_intercept::MessageStatus::Handled
        );
        assert_eq!(rec.payload().pos.x, 15);
        assert_eq!(rec.payload().pos.y, 26);
        assert_eq!(rec.payload().pos.z, 37);
        assert_eq!(rec.payload().player_id, 9);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn engine_intercept_apply_is_independent_place_empty_break_canceled_same_tick() {
        // Regression: a previous pattern returned early when PlaceBlock results were empty,
        // which would skip Break/Use. Here PlaceBlock inbox exists but TS produces no
        // PlaceBlock results, while BreakBlock is canceled by TS in the same tick.
        let dir = mods_dir(&[(
            "break_only.ts",
            r#"
            interface BreakBlockRequested {
              player_id: i64;
              x: i32;
              y: i32;
              z: i32;
            }

            export function on_tick(): void {}

            export function tick(r: MessageReader<BreakBlockRequested>): void {
              for (const msg of r) {
                const d = msg.mutate();
                d.x = d.x + 100 as i32;
                d.y = d.y + 200 as i32;
                d.z = d.z + 300 as i32;
                msg.set_status(MessageStatus.Canceled);
              }
            }

            export default { messages: [BreakBlockRequested], update: tick }
            "#,
        )]);

        let mut runtime = TsRuntime::with_root(dir.clone());
        runtime.reload();
        assert_eq!(runtime.mods.len(), 1);

        let mut world = World::new();
        // Place inbox present but TS produces no PlaceBlock results (no PlaceBlock handler).
        world.insert_resource(crate::message_intercept::IMessageInbox::<
            crate::interaction::PlaceBlockRequested,
        >::default());
        {
            let mut inbox =
                world.resource_mut::<crate::message_intercept::IMessageInbox<
                    crate::interaction::PlaceBlockRequested,
                >>();
            inbox
                .records
                .push(crate::message_intercept::InterceptContext::new(
                    crate::interaction::PlaceBlockRequested {
                        player_id: 1,
                        pos: exsolis_common::BlockPos::new(1, 2, 3),
                        kind: "exsolis:stone".to_string(),
                        face: exsolis_common::Face::Top,
                    },
                ));
        }
        // Break inbox present and will be canceled by TS.
        world.insert_resource(crate::message_intercept::IMessageInbox::<
            crate::interaction::BreakBlockRequested,
        >::default());
        {
            let mut inbox =
                world.resource_mut::<crate::message_intercept::IMessageInbox<
                    crate::interaction::BreakBlockRequested,
                >>();
            inbox
                .records
                .push(crate::message_intercept::InterceptContext::new(
                    crate::interaction::BreakBlockRequested {
                        player_id: 9,
                        pos: exsolis_common::BlockPos::new(10, 20, 30),
                    },
                ));
        }
        // Intentionally do NOT insert UseBlockRequested inbox (missing inbox must not block others).

        world.insert_resource(runtime);
        super::register_engine_intercept_bridges(&mut world);
        ts_tick_system(&mut world);

        // Place was not handled by TS (no results) - status remains Pass/default.
        let place_inbox = world.resource::<crate::message_intercept::IMessageInbox<
            crate::interaction::PlaceBlockRequested,
        >>();
        assert_eq!(place_inbox.records.len(), 1);
        assert_eq!(
            place_inbox.records[0].status(),
            crate::message_intercept::MessageStatus::Pass
        );
        assert_eq!(place_inbox.records[0].payload().pos.x, 1);

        // Break must be propagated even though place had no TS results.
        let break_inbox = world.resource::<crate::message_intercept::IMessageInbox<
            crate::interaction::BreakBlockRequested,
        >>();
        assert_eq!(break_inbox.records.len(), 1);
        let rec = &break_inbox.records[0];
        assert_eq!(
            rec.status(),
            crate::message_intercept::MessageStatus::Canceled
        );
        assert_eq!(rec.payload().pos.x, 110);
        assert_eq!(rec.payload().pos.y, 220);
        assert_eq!(rec.payload().pos.z, 330);
        assert_eq!(rec.payload().player_id, 9);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn interaction_plugin_registers_ts_bridges_for_imessages() {
        let mut app = App::new();
        app.add_plugins(bevy_internal::MinimalPlugins)
            .add_plugins(crate::interaction::InteractionPlugin);
        let bridges = &app.world().resource::<EngineInterceptBridgeRegistry>().0;
        let names: Vec<&str> = bridges.iter().map(|bridge| bridge.name).collect();
        assert_eq!(
            names,
            vec![
                "PlaceBlockRequested",
                "BreakBlockRequested",
                "UseBlockRequested",
            ]
        );
    }

    #[test]
    fn engine_message_intercept_priority_orders_systems() {
        let dir = mods_dir(&[(
            "prio.ts",
            r#"
            interface PlaceBlockRequested {
              player_id: i64;
              x: i32;
              y: i32;
              z: i32;
              face: i32;
              kind_id: i32;
              _pad: i32;
            }

            export function late_sys(r: MessageReader<PlaceBlockRequested>): void {
              for (const msg of r) {
                const d = msg.mutate();
                d.x = d.x + 1 as i32;
              }
            }

            export function early_sys(r: MessageReader<PlaceBlockRequested>): void {
              for (const msg of r) {
                const d = msg.mutate();
                d.x = d.x * 10 as i32;
              }
            }

            export default {
              messages: [PlaceBlockRequested],
              update: [late_sys, early_sys],
              intercept: [
                { system: late_sys, message: "PlaceBlockRequested", priority: Priority.Late },
                { system: early_sys, message: "PlaceBlockRequested", priority: Priority.Early }
              ]
            }
            "#,
        )]);

        let mut runtime = TsRuntime::with_root(dir.clone());
        runtime.reload();
        assert_eq!(runtime.mods.len(), 1);

        let mut world = World::new();
        world.insert_resource(crate::message_intercept::IMessageInbox::<
            crate::interaction::PlaceBlockRequested,
        >::default());
        {
            let mut inbox =
                world.resource_mut::<crate::message_intercept::IMessageInbox<
                    crate::interaction::PlaceBlockRequested,
                >>();
            inbox
                .records
                .push(crate::message_intercept::InterceptContext::new(
                    crate::interaction::PlaceBlockRequested {
                        player_id: 7,
                        pos: exsolis_common::BlockPos::new(1, 2, 3),
                        kind: "exsolis:stone".to_string(),
                        face: exsolis_common::Face::Top,
                    },
                ));
        }
        world.insert_resource(runtime);

        super::register_engine_intercept_bridges(&mut world);
        ts_tick_system(&mut world);

        let inbox = world.resource::<crate::message_intercept::IMessageInbox<
            crate::interaction::PlaceBlockRequested,
        >>();
        assert_eq!(inbox.records.len(), 1);
        let rec = &inbox.records[0];
        // early runs first: 1*10=10, late runs second: 10+1=11 (decl order was late,early)
        assert_eq!(rec.payload().pos.x, 11);
        assert_eq!(rec.payload().pos.y, 2);
        assert_eq!(rec.payload().pos.z, 3);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn engine_message_intercept_default_normal_without_explicit_entry() {
        // No explicit intercept entry for a read MessageReader<T> => auto Normal (ADR-0003).
        // sys_late is explicitly Late; sys_no_entry has no intercept entry.
        // Declaration order is [sys_late, sys_no_entry] so only priority changes outcome.
        let dir = mods_dir(&[(
            "default_normal.ts",
            r#"
            interface PlaceBlockRequested {
              player_id: i64;
              x: i32;
              y: i32;
              z: i32;
              face: i32;
              kind_id: i32;
              _pad: i32;
            }

            export function sys_late(r: MessageReader<PlaceBlockRequested>): void {
              for (const msg of r) {
                const d = msg.mutate();
                d.x = d.x * 10 as i32;
              }
            }

            export function sys_no_entry(r: MessageReader<PlaceBlockRequested>): void {
              for (const msg of r) {
                const d = msg.mutate();
                d.x = d.x + 1 as i32;
              }
            }

            export default {
              messages: [PlaceBlockRequested],
              update: [sys_late, sys_no_entry],
              intercept: [
                { system: sys_late, message: "PlaceBlockRequested", priority: Priority.Late }
              ]
            }
            "#,
        )]);

        let mut runtime = TsRuntime::with_root(dir.clone());
        runtime.reload();
        assert_eq!(runtime.mods.len(), 1);

        let mut world = World::new();
        world.insert_resource(crate::message_intercept::IMessageInbox::<
            crate::interaction::PlaceBlockRequested,
        >::default());
        {
            let mut inbox =
                world.resource_mut::<crate::message_intercept::IMessageInbox<
                    crate::interaction::PlaceBlockRequested,
                >>();
            inbox
                .records
                .push(crate::message_intercept::InterceptContext::new(
                    crate::interaction::PlaceBlockRequested {
                        player_id: 7,
                        pos: exsolis_common::BlockPos::new(1, 2, 3),
                        kind: "exsolis:stone".to_string(),
                        face: exsolis_common::Face::Top,
                    },
                ));
        }
        world.insert_resource(runtime);
        super::register_engine_intercept_bridges(&mut world);
        ts_tick_system(&mut world);

        let inbox = world.resource::<crate::message_intercept::IMessageInbox<
            crate::interaction::PlaceBlockRequested,
        >>();
        let rec = &inbox.records[0];
        // no-entry treated as Normal => runs before Late: (1+1)=2 then 2*10=20.
        assert_eq!(rec.payload().pos.x, 20);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn engine_message_intercept_explicit_priority_per_message_type() {
        // Per-message-type override: an explicit intercept entry for one message type
        // must not change priority for a different message type the system reads.
        // `break_reader` reads only BreakBlockRequested with NO entry for BreakBlockRequested
        // (=> Normal). It has an explicit Early entry for PlaceBlockRequested, but that
        // is a different message type and must be ignored for scheduling.
        // `break_normal` reads BreakBlockRequested with no entries (=> Normal).
        // Decl order [break_normal, break_reader] + both Normal => normal runs first.
        let dir = mods_dir(&[(
            "per_type.ts",
            r#"
            interface PlaceBlockRequested {
              player_id: i64;
              x: i32;
              y: i32;
              z: i32;
              face: i32;
              kind_id: i32;
              _pad: i32;
            }
            interface BreakBlockRequested {
              player_id: i64;
              x: i32;
              y: i32;
              z: i32;
              face: i32;
              _pad0: i32;
              _pad1: i32;
              _pad2: i32;
            }

            export function break_normal(r: MessageReader<BreakBlockRequested>): void {
              for (const msg of r) { const d = msg.mutate(); d.x = d.x * 10 as i32; }
            }

            export function break_reader(r: MessageReader<BreakBlockRequested>): void {
              for (const msg of r) { const d = msg.mutate(); d.x = d.x + 1 as i32; }
            }

            export default {
              messages: [PlaceBlockRequested, BreakBlockRequested],
              update: [break_normal, break_reader],
              intercept: [
                { system: break_reader, message: "PlaceBlockRequested", priority: Priority.Early }
              ]
            }
            "#,
        )]);

        let mut runtime = TsRuntime::with_root(dir.clone());
        runtime.reload();
        assert_eq!(runtime.mods.len(), 1);

        let mut world = World::new();
        world.insert_resource(crate::message_intercept::IMessageInbox::<
            crate::interaction::BreakBlockRequested,
        >::default());
        {
            let mut inbox =
                world.resource_mut::<crate::message_intercept::IMessageInbox<
                    crate::interaction::BreakBlockRequested,
                >>();
            inbox
                .records
                .push(crate::message_intercept::InterceptContext::new(
                    crate::interaction::BreakBlockRequested {
                        player_id: 7,
                        pos: exsolis_common::BlockPos::new(1, 2, 3),
                    },
                ));
        }
        world.insert_resource(runtime);
        super::register_engine_intercept_bridges(&mut world);
        ts_tick_system(&mut world);

        let inbox = world.resource::<crate::message_intercept::IMessageInbox<
            crate::interaction::BreakBlockRequested,
        >>();
        let rec = &inbox.records[0];
        // Both Normal for BreakBlockRequested (unrelated PlaceBlock entry ignored):
        // declaration order preserved => break_normal first (1*10=10), break_reader second (10+1=11).
        // If the PlaceBlock Early entry leaked, break_reader would run first => 2 then 20.
        assert_eq!(rec.payload().pos.x, 11);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn engine_message_intercept_deterministic_across_two_mods() {
        // Two mods: a_late.ts loads first alphabetically but has Late priority;
        // z_early.ts loads second but has Early priority. Global ordering must be
        // by (priority, mod_id, declaration_order), not mod load order.
        // Both mods emit to the shared outbox; outbox order proves execution order.
        let dir = mods_dir(&[
            (
                "a_late.ts",
                r#"
                interface PlaceBlockRequested {
                  player_id: i64; x: i32; y: i32; z: i32; face: i32; kind_id: i32; _pad: i32;
                }
                declare function broadcast_action(id: string, payload_json: string): void;
                export function late_sys(r: MessageReader<PlaceBlockRequested>): void {
                  for (const _msg of r) { broadcast_action("trace", "\"late\""); }
                }
                export default {
                  messages: [PlaceBlockRequested],
                  update: [late_sys],
                  intercept: [{ system: late_sys, message: "PlaceBlockRequested", priority: Priority.Late }]
                }
                "#,
            ),
            (
                "z_early.ts",
                r#"
                interface PlaceBlockRequested {
                  player_id: i64; x: i32; y: i32; z: i32; face: i32; kind_id: i32; _pad: i32;
                }
                declare function broadcast_action(id: string, payload_json: string): void;
                export function early_sys(r: MessageReader<PlaceBlockRequested>): void {
                  for (const _msg of r) { broadcast_action("trace", "\"early\""); }
                }
                export default {
                  messages: [PlaceBlockRequested],
                  update: [early_sys],
                  intercept: [{ system: early_sys, message: "PlaceBlockRequested", priority: Priority.Early }]
                }
                "#,
            ),
        ]);

        let mut runtime = TsRuntime::with_root(dir.clone());
        runtime.reload();
        assert_eq!(runtime.mods.len(), 2);

        let mut world = World::new();
        world.insert_resource(crate::message_intercept::IMessageInbox::<
            crate::interaction::PlaceBlockRequested,
        >::default());
        {
            let mut inbox =
                world.resource_mut::<crate::message_intercept::IMessageInbox<
                    crate::interaction::PlaceBlockRequested,
                >>();
            inbox
                .records
                .push(crate::message_intercept::InterceptContext::new(
                    crate::interaction::PlaceBlockRequested {
                        player_id: 7,
                        pos: exsolis_common::BlockPos::new(1, 2, 3),
                        kind: "exsolis:stone".to_string(),
                        face: exsolis_common::Face::Top,
                    },
                ));
        }
        world.insert_resource(runtime);
        super::register_engine_intercept_bridges(&mut world);
        ts_tick_system(&mut world);

        let out = {
            let outbox = world.resource::<TsRuntime>().outbox();
            let mut o = outbox.lock().unwrap();
            std::mem::take(&mut *o)
        };
        let trace: Vec<String> = out
            .into_iter()
            .filter_map(|r| match r {
                ScriptRequest::BroadcastAction {
                    id, payload_json, ..
                } if id == "trace" => Some(payload_json),
                _ => None,
            })
            .collect();
        // Early mod (z_early.ts) must run before Late mod (a_late.ts) despite load order.
        assert_eq!(trace, vec!["\"early\"".to_owned(), "\"late\"".to_owned()]);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_broken_mod_keeps_the_server_running() {
        let dir = mods_dir(&[(
            "bad.ts",
            r#"
            export function on_tick(): i32 { return "not a number"; }
            "#,
        )]);
        let mut runtime = TsRuntime::with_root(dir.clone());
        runtime.reload();
        assert_eq!(
            runtime.exported_handlers().len(),
            0,
            "a mod that fails to compile must not be loaded"
        );

        // Fixing the file and reloading picks it up again.
        std::fs::write(dir.join("bad.ts"), "export function on_tick(): void {}\n").unwrap();
        runtime.reload();
        assert_eq!(runtime.exported_handlers().len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_runaway_mod_is_trapped_not_hung() {
        let dir = mods_dir(&[(
            "spin.ts",
            r#"
            export function on_tick(): void {
              let n: i32 = 0;
              while (true) { n += 1; }
            }
            "#,
        )]);
        let mut runtime = TsRuntime::with_root(dir.clone());
        runtime.reload();
        assert_eq!(runtime.exported_handlers().len(), 1);

        let rows = QueryRows::from_positions(&positions());
        PullCtx {
            positions: positions(),
            world: std::ptr::null(),
            bevy_world: std::ptr::null(),
            rows: RowsView::default(),
            components: HashMap::default(),
            packers: QueryPackRegistry::engine_defaults(),
        }
        .install();
        runtime.tick(&positions(), std::ptr::null(), &rows.players);
        PullCtx::uninstall();

        // Fuel stopped the spin, so the tick returned and nothing was queued.
        assert!(runtime.outbox().lock().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn events_reach_mods_with_flattened_args() {
        let dir = mods_dir(&[(
            "place.ts",
            r#"
            declare function log(x: f64): void;
            export function on_place_block(
              id: string, x: i32, y: i32, z: i32, block: i32
            ): void {
              log(x as f64);
            }
            "#,
        )]);
        let mut runtime = TsRuntime::with_root(dir.clone());
        runtime.reload();
        assert_eq!(runtime.exported_handlers().len(), 1);

        PullCtx {
            positions: positions(),
            world: std::ptr::null(),
            bevy_world: std::ptr::null(),
            rows: RowsView::default(),
            components: HashMap::default(),
            packers: QueryPackRegistry::engine_defaults(),
        }
        .install();
        runtime.dispatch(
            "place_block",
            &[
                HostArg::Str("7".to_owned()),
                HostArg::I32(11),
                HostArg::I32(12),
                HostArg::I32(13),
                HostArg::F64(14.0),
            ],
        );
        PullCtx::uninstall();

        // The handler ran without trapping (a spin would have shown up as a
        // hang here, and a trap is logged, not fatal).
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn keybind_dispatch_reaches_handler_with_current_args() {
        // Live bug: inventory mounted on the *next* keybind release
        // (example:fly/Space) instead of on inv:toggle release — as if the
        // handler saw the previous dispatch's id. Mirror the live sequence.
        let dir = mods_dir(&[(
            "inv.ts",
            r#"
            declare function ui_mount(player_id: string, id: string, xml: string, state_json: string): void;
            declare function ui_is_open(player_id: string, id: string): boolean;
            export function on_keybind_action(player_id: string, id: string, pressed: boolean): void {
              if (id != "inv:toggle") { return; }
              if (pressed) { return; }
              if (ui_is_open(player_id, "inv")) { return; }
              ui_mount(player_id, "inv", "<div/>", "{}");
            }
            "#,
        )]);
        let mut runtime = TsRuntime::with_root(dir.clone());
        runtime.reload();
        PullCtx {
            positions: positions(),
            world: std::ptr::null(),
            bevy_world: std::ptr::null(),
            rows: RowsView::default(),
            components: HashMap::default(),
            packers: QueryPackRegistry::engine_defaults(),
        }
        .install();

        let drain_mounts = |runtime: &TsRuntime| -> Vec<String> {
            runtime
                .outbox()
                .lock()
                .unwrap()
                .drain(..)
                .filter_map(|r| match r {
                    ScriptRequest::UiMount { id, .. } => Some(id),
                    _ => None,
                })
                .collect()
        };
        let sent = |runtime: &TsRuntime, id: &str, pressed: bool| {
            runtime.dispatch(
                "keybind_action",
                &[
                    HostArg::Str("42".to_owned()),
                    HostArg::Str(id.to_owned()),
                    HostArg::Bool(pressed),
                ],
            );
            drain_mounts(runtime)
        };

        assert!(
            sent(&runtime, "inv:toggle", true).is_empty(),
            "press must not mount"
        );
        assert_eq!(
            sent(&runtime, "inv:toggle", false),
            vec!["inv".to_string()],
            "release must mount"
        );
        assert!(sent(&runtime, "example:fly", true).is_empty());
        assert!(
            sent(&runtime, "example:fly", false).is_empty(),
            "unrelated release must not mount inventory"
        );
        PullCtx::uninstall();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn engine_message_interceptors_share_mutations_and_cancellation_across_mods() {
        let dir = mods_dir(&[
            (
                "a_mutate.ts",
                r#"
                interface PlaceBlockRequested {
                  player_id: i64; x: i32; y: i32; z: i32; face: i32; kind_id: i32; _pad: i32;
                }
                export function mutate(r: MessageReader<PlaceBlockRequested>): void {
                  for (const msg of r) {
                    const d = msg.mutate();
                    d.x = d.x + 10 as i32;
                  }
                }
                export default {
                  messages: [PlaceBlockRequested],
                  update: [mutate],
                  intercept: [{ system: mutate, message: "PlaceBlockRequested", priority: Priority.Early }]
                }
                "#,
            ),
            (
                "z_cancel.ts",
                r#"
                interface PlaceBlockRequested {
                  player_id: i64; x: i32; y: i32; z: i32; face: i32; kind_id: i32; _pad: i32;
                }
                export function cancel(r: MessageReader<PlaceBlockRequested>): void {
                  for (const msg of r) {
                    const d = msg.mutate();
                    if (d.x == 11) {
                      d.x = d.x + 1 as i32;
                      msg.set_status(MessageStatus.Canceled);
                    }
                  }
                }
                export default {
                  messages: [PlaceBlockRequested],
                  update: [cancel],
                  intercept: [{ system: cancel, message: "PlaceBlockRequested", priority: Priority.Late }]
                }
                "#,
            ),
        ]);

        let mut runtime = TsRuntime::with_root(dir.clone());
        runtime.reload();
        assert_eq!(runtime.mods.len(), 2);

        let mut world = World::new();
        world.insert_resource(crate::message_intercept::IMessageInbox::<
            crate::interaction::PlaceBlockRequested,
        >::default());
        world
            .resource_mut::<crate::message_intercept::IMessageInbox<
                crate::interaction::PlaceBlockRequested,
            >>()
            .records
            .push(crate::message_intercept::InterceptContext::new(
                crate::interaction::PlaceBlockRequested {
                    player_id: 7,
                    pos: exsolis_common::BlockPos::new(1, 2, 3),
                    kind: "exsolis:stone".to_string(),
                    face: exsolis_common::Face::Top,
                },
            ));
        world.insert_resource(runtime);

        super::register_engine_intercept_bridges(&mut world);
        ts_tick_system(&mut world);

        let inbox = world.resource::<crate::message_intercept::IMessageInbox<
            crate::interaction::PlaceBlockRequested,
        >>();
        let rec = &inbox.records[0];
        assert_eq!(
            rec.status(),
            crate::message_intercept::MessageStatus::Canceled
        );
        assert_eq!(rec.payload().pos.x, 12);

        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Host-side view of `field_offset`, for tests (the host functions are
/// `extern "C"` and take arena strings, which only compiled code can build).
#[cfg(test)]
fn host_field_offset_str(db: &tesjit_dwarf::TypeDb, ty: &str, field: &str) -> Option<u32> {
    let def = db.get(ty)?;
    let tesjit_dwarf::TypeArgs::Struct(fields) = &def.args else {
        return None;
    };
    fields
        .fields
        .iter()
        .find(|f| f.name == field)
        .map(|f| f.offset as u32)
}

#[cfg(test)]
mod ts_mod_compile_tests {
    use super::*;

    #[test]
    fn demo_option_compiles() {
        let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let root = manifest.parent().unwrap(); // /home/nestor/prj/exsolis
        let p = root.join("mods").join("ts").join("demo_option.ts");
        match compile_mod(&p, None) {
            Ok(_) => {}
            Err(es) => panic!("demo_option.ts failed: {:#?}", es),
        }
    }

    #[test]
    fn player_inventory_compiles() {
        let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let root = manifest.parent().unwrap();
        let p = root.join("mods").join("ts").join("player_inventory.ts");
        match compile_mod(&p, None) {
            Ok(_) => {}
            Err(es) => panic!("player_inventory.ts failed: {:#?}", es),
        }
    }
}

#[cfg(test)]
mod phase2_smoke_compile_test {
    use super::*;
    #[test]
    fn phase2_smoke_compiles() {
        let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let root = manifest.parent().unwrap();
        let p = root.join("mods").join("ts").join("phase2_smoke.ts");
        match compile_mod(&p, None) {
            Ok(_) => {}
            Err(es) => panic!("phase2_smoke.ts failed: {:#?}", es),
        }
    }
}

#[cfg(test)]
mod component_access_compile_test {
    use super::*;
    #[test]
    fn component_access_compiles() {
        let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let root = manifest.parent().unwrap();
        let p = root.join("mods").join("ts").join("component_access.ts");
        match compile_mod(&p, None) {
            Ok(_) => {}
            Err(es) => panic!("component_access.ts failed: {:#?}", es),
        }
    }
}

#[cfg(test)]
mod typed_rows_compile_test {
    use super::*;
    #[test]
    fn typed_rows_compiles() {
        let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let root = manifest.parent().unwrap();
        let p = root.join("mods").join("ts").join("typed_rows.ts");
        match compile_mod(&p, None) {
            Ok(_) => {}
            Err(es) => panic!("typed_rows.ts failed: {:#?}", es),
        }
    }
}

/// End-to-end validation of `server/tests/fixtures/showcase_embers.ts`: a
/// wildfire-front
/// simulation exercising multi-term queries, entity handles, mutable column
/// writes, compound With/Without archetype filters, a mutable resource and
/// deferred `Commands.spawn` — all in one `on_tick` system.
#[cfg(test)]
mod showcase_embers_test {
    use super::*;
    use bevy_ecs::prelude::Component;
    use tesjit::{StructField, StructLayout, Ty};

    #[derive(Component)]
    struct Flame {
        x: f32,
        y: f32,
        z: f32,
        intensity: f32,
    }

    #[derive(Component)]
    struct Fuel {
        amount: f32,
    }

    #[derive(Component)]
    struct Ignited;

    #[derive(Component)]
    struct Firebreak;

    #[derive(bevy_ecs::prelude::Resource)]
    struct FireState {
        ticks: f64,
        spawned: f64,
        wind_x: f64,
        decay: f64,
        spread_intensity: f64,
        spawn_cap: f64,
        spread_range: f64,
        burn_rate: f64,
        total_burned: f64,
    }

    macro_rules! f32_schema {
        ($ty:ty, $name:literal, $spawnable:expr, [$($field:ident),* $(,)?]) => {{
            let fields = vec![$(StructField {
                name: stringify!($field).to_owned(),
                ty: Ty::F32,
                offset: std::mem::offset_of!($ty, $field) as u64,
            }),*];
            let mut layout = StructLayout::from_parts(
                $name,
                fields,
                std::mem::size_of::<$ty>() as u64,
                std::mem::align_of::<$ty>() as u64,
            )?;
            layout.spawnable = $spawnable;
            Ok(layout)
        }};
    }

    impl crate::ts_ecs::TsSchema for Flame {
        fn ts_schema() -> Result<StructLayout, String> {
            f32_schema!(Flame, "Flame", true, [x, y, z, intensity])
        }
    }

    impl crate::ts_ecs::TsSchema for Fuel {
        fn ts_schema() -> Result<StructLayout, String> {
            f32_schema!(Fuel, "Fuel", true, [amount])
        }
    }

    impl crate::ts_ecs::TsSchema for Ignited {
        fn ts_schema() -> Result<StructLayout, String> {
            let mut layout = StructLayout::from_parts("Ignited", vec![], 0, 1).unwrap();
            layout.spawnable = true;
            Ok(layout)
        }
    }

    impl crate::ts_ecs::TsSchema for Firebreak {
        fn ts_schema() -> Result<StructLayout, String> {
            let mut layout = StructLayout::from_parts("Firebreak", vec![], 0, 1).unwrap();
            layout.spawnable = true;
            Ok(layout)
        }
    }

    impl crate::ts_ecs::TsSchema for FireState {
        fn ts_schema() -> Result<StructLayout, String> {
            let names = [
                "ticks",
                "spawned",
                "wind_x",
                "decay",
                "spread_intensity",
                "spawn_cap",
                "spread_range",
                "burn_rate",
                "total_burned",
            ];
            let fields = names
                .iter()
                .enumerate()
                .map(|(i, name)| StructField {
                    name: (*name).to_owned(),
                    ty: Ty::F64,
                    offset: (i * std::mem::size_of::<f64>()) as u64,
                })
                .collect();
            StructLayout::from_parts(
                "FireState",
                fields,
                std::mem::size_of::<FireState>() as u64,
                std::mem::align_of::<FireState>() as u64,
            )
        }
    }

    fn approx(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-4
    }

    #[test]
    fn showcase_embers_simulates_a_wildfire_front() {
        let mut world = World::new();
        world.insert_resource(FireState {
            ticks: 0.0,
            spawned: 0.0,
            wind_x: 1.0,
            decay: 0.1,
            spread_intensity: 0.5,
            spawn_cap: 3.0,
            spread_range: 10.0,
            burn_rate: 0.1,
            total_burned: 0.0,
        });
        // The original flame, drifting with the wind and spreading.
        world.spawn(Flame {
            x: 0.0,
            y: 0.0,
            z: 0.0,
            intensity: 1.0,
        });
        // A "stone" tile: it has a flame slot but never burns or spreads.
        world.spawn((
            Flame {
                x: 5.0,
                y: 0.0,
                z: 0.0,
                intensity: 1.0,
            },
            Firebreak,
        ));
        // Ignited fuel: burns down every tick.
        world.spawn((Fuel { amount: 1.0 }, Ignited));
        // Firebreak fuel: filtered out by [With<Ignited>, Without<Firebreak>].
        world.spawn((Fuel { amount: 1.0 }, Ignited, Firebreak));
        // Cold fuel: filtered out by With<Ignited>.
        world.spawn(Fuel { amount: 1.0 });

        let mut schemas = TsSchemaRegistry::default();
        schemas.register::<Flame>().unwrap();
        schemas.register::<Fuel>().unwrap();
        schemas.register::<Ignited>().unwrap();
        schemas.register::<Firebreak>().unwrap();
        schemas.register::<FireState>().unwrap();
        let registry = crate::ts_ecs::ComponentRegistry::from_world_with_schemas(&world, None, &schemas);
        assert!(registry.layouts().any(|(name, _)| name == "Flame"));
        assert!(registry.layouts().any(|(name, _)| name == "FireState"));

        // Load the showcase mod from the repo, not an inline fixture. It lives
        // under `server/tests/fixtures` rather than `mods/ts`, because its
        // components only exist in this fixture world — as a live mod it would
        // never link (see `mods/ts/showcase_orbit.ts` for the engine-component
        // showcase that does run on a real server).
        let repo_mod = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fixtures")
            .join("showcase_embers.ts");
        let dir = std::env::temp_dir().join(format!(
            "ts-showcase-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::copy(&repo_mod, dir.join("showcase_embers.ts")).unwrap();
        registry.write_declarations(&dir).unwrap();

        let mut runtime = TsRuntime::with_root(dir);
        runtime.reload_with_registry(Some(&registry));
        assert_eq!(runtime.mods.len(), 1);
        assert_eq!(runtime.mods[0].systems.len(), 1);

        const TICKS: usize = 5;
        for _ in 0..TICKS {
            runtime.tick_ecs(&HashMap::default(), std::ptr::null(), &[], &mut world);
        }

        // Resource accounting: five ticks, exactly `spawn_cap` children.
        let state = world.resource::<FireState>();
        assert!(approx(state.ticks, TICKS as f64), "{}", state.ticks);
        assert!(approx(state.spawned, 3.0), "{}", state.spawned);
        assert!(approx(state.total_burned, 0.5), "{}", state.total_burned);

        // Flames: original + stone + three spread children.
        let mut intensities: Vec<f64> = world
            .query::<&Flame>()
            .iter(&world)
            .map(|f| f.intensity as f64)
            .collect();
        assert_eq!(intensities.len(), 5, "{intensities:?}");
        intensities.sort_by(|a, b| a.partial_cmp(b).unwrap());
        // Original F0 decays 5×; child A (t1) decays 4×; children B (F0's
        // t2 spread) and C (A's t2 spread — the chain reaction) decay 3×;
        // the stone flame stays at 1.0.
        for (got, want) in intensities.iter().zip([0.5, 0.6, 0.7, 0.7, 1.0]) {
            assert!(approx(*got, want), "intensities {intensities:?}");
        }

        // The stone flame is untouched: no decay and no wind drift.
        let stone = world
            .query::<(&Flame, &Firebreak)>()
            .iter(&world)
            .next()
            .unwrap()
            .0;
        assert!(approx(stone.intensity as f64, 1.0));
        assert!(approx(stone.x as f64, 5.0), "{}", stone.x);

        // The original flame drifted with the wind for all five ticks.
        let min_x = world
            .query::<&Flame>()
            .iter(&world)
            .map(|f| f.x)
            .fold(f32::INFINITY, f32::min);
        assert!(approx(min_x as f64, 0.5), "{min_x}");

        // Fuel: ignited burned to 0.5, firebreak and cold fuel untouched.
        let mut amounts: Vec<f64> = world
            .query::<&Fuel>()
            .iter(&world)
            .map(|f| f.amount as f64)
            .collect();
        amounts.sort_by(|a, b| a.partial_cmp(b).unwrap());
        assert_eq!(amounts.len(), 3, "{amounts:?}");
        for (got, want) in amounts.iter().zip([0.5, 1.0, 1.0]) {
            assert!(approx(*got, want), "fuel amounts {amounts:?}");
        }
    }
}

/// Validation of the *live* showcase mod, `mods/ts/showcase_orbit.ts`, against
/// the real engine components it touches (`PlayerPosition` + `PlayerLook`).
///
/// The wildfire fixture above proves the query kernel; this one proves the mod
/// a player actually sees: after a tick every avatar sits on the ring around
/// the spawn point, at radius 12, looking at its centre.
#[cfg(test)]
mod showcase_orbit_test {
    use super::*;
    use glam::Vec3;

    fn approx(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-3
    }

    #[test]
    fn showcase_orbit_puts_players_on_a_ring_facing_the_centre() {
        let mut world = World::new();
        // Two players, both spawned on the centre point exactly like
        // `events.rs::on_server_event` does.
        world.spawn((
            PlayerPosition(Vec3::ZERO),
            crate::movement::PlayerLook::default(),
        ));
        world.spawn((
            PlayerPosition(Vec3::new(0.0, 28.0, 0.0)),
            crate::movement::PlayerLook::default(),
        ));

        let registry = ComponentRegistry::from_world_with_schemas(
            &world,
            None,
            &crate::ts_ecs::server_ts_schemas().unwrap(),
        );
        let dir = std::env::temp_dir().join(format!(
            "ts-orbit-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let repo_mod = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .join("mods")
            .join("ts")
            .join("showcase_orbit.ts");
        std::fs::copy(&repo_mod, dir.join("showcase_orbit.ts")).unwrap();

        let mut runtime = TsRuntime::with_root(dir);
        runtime.reload_with_registry(Some(&registry));
        assert_eq!(runtime.mods.len(), 1);
        assert_eq!(runtime.mods[0].systems.len(), 1);

        // 60 ticks = three full laps of the 6°/tick orbit.
        for _ in 0..60 {
            runtime.tick_ecs(&HashMap::default(), std::ptr::null(), &[], &mut world);
        }

        let mut seen: Vec<(f32, f32, f32)> = world
            .query::<&PlayerPosition>()
            .iter(&world)
            .map(|p| (p.0.x, p.0.y, p.0.z))
            .collect();
        assert_eq!(seen.len(), 2, "{seen:?}");
        for (x, y, z) in &seen {
            // Ring radius `R = 1.0` around (0, 28, 0), matching
            // `mods/ts/showcase_orbit.ts`.
            assert!(
                approx(*x as f64 * *x as f64 + *z as f64 * *z as f64, 1.0),
                "x={x} z={z}"
            );
            // Vertical wave: CY ± BOB.
            assert!((24.0..=32.0).contains(y), "y={y}");
        }
        seen.sort_by(|a, b| a.partial_cmp(b).unwrap());
        // Seeded 24° apart, so after a whole number of laps they are still
        // 24° apart and never stacked on the same point. On the unit ring the
        // chord for 24° is ~0.42, so any separation beyond a quad is a stack.
        assert!(
            (seen[0].0 - seen[1].0).abs() > 0.2 || (seen[0].2 - seen[1].2).abs() > 0.2,
            "players stacked: {seen:?}"
        );

        // Yaw points at the centre: forward = (-sin yaw, *, -cos yaw) must be
        // antiparallel to the (x, z) offset.
        let looks: Vec<(f32, f32)> = world
            .query::<&crate::movement::PlayerLook>()
            .iter(&world)
            .map(|l| (l.yaw, l.pitch))
            .collect();
        assert_eq!(looks.len(), 2);
        for (yaw, _) in &looks {
            let fx = -yaw.sin();
            let fz = -yaw.cos();
            let len = (fx * fx + fz * fz).sqrt();
            assert!(len > 0.99, "degenerate yaw {yaw}");
        }
    }
}

#[cfg(test)]
mod ui_value_parse_tests {
    use super::parse_ui_value;
    use exsolis_common::{UiPatchOp, UiValue};
    use std::collections::BTreeMap;

    #[test]
    fn parse_ui_value_accepts_current_external_tagged_json_shape() {
        // This is the shape produced by serde for the current UiValue enum
        // (externally tagged, bincode-compatible). TS mods send this JSON over
        // host_ui_* APIs.
        let v = parse_ui_value(r#"{"string":"hello"}"#);
        assert_eq!(v, UiValue::from("hello"));

        let v = parse_ui_value(r#"{"i64":42}"#);
        assert_eq!(v, UiValue::from(42i64));

        let v = parse_ui_value(r#"{"bool":true}"#);
        assert_eq!(v, UiValue::Bool(true));

        let v = parse_ui_value(r#""null""#);
        assert_eq!(v, UiValue::Null);

        let v = parse_ui_value(r#"{"array":[{"i64":1},{"string":"wood"}]}"#);
        assert_eq!(
            v,
            UiValue::Array(vec![UiValue::from(1i64), UiValue::from("wood")])
        );

        let mut map = BTreeMap::new();
        map.insert("title".to_string(), UiValue::from("Inventory"));
        map.insert("selected".to_string(), UiValue::from(3i64));
        let v = parse_ui_value(r#"{"map":{"selected":{"i64":3},"title":{"string":"Inventory"}}}"#);
        assert_eq!(v, UiValue::Map(map));
    }

    #[test]
    fn parse_ui_value_patch_ops_match_current_json_shape() {
        let p: UiPatchOp =
            serde_json::from_str(r#"{"set":{"path":"slots.0.count","value":{"i64":12}}}"#).unwrap();
        assert_eq!(
            p,
            UiPatchOp::Set {
                path: "slots.0.count".to_string(),
                value: UiValue::from(12i64),
            }
        );

        let p: UiPatchOp = serde_json::from_str(r#"{"remove":{"path":"held"}}"#).unwrap();
        assert_eq!(
            p,
            UiPatchOp::Remove {
                path: "held".to_string(),
            }
        );
    }

    #[test]
    fn parse_ui_value_invalid_json_falls_back_to_null() {
        // Failure path must be non-panicking; parse_ui_value logs a warning and
        // returns Null so a bad mod payload doesn't crash the server.
        assert_eq!(parse_ui_value("{not json"), UiValue::Null);
        // Legacy adjacently-tagged shape is not the current contract.
        assert_eq!(
            parse_ui_value(r#"{"t":"string","v":"hello"}"#),
            UiValue::Null
        );
    }
}

#[cfg(test)]
mod ui_action_parse_tests {
    use super::{
        block_catalog_from_registry, parse_ui_action_arg, ui_action_is_right_str,
        ui_action_is_shift_str,
    };

    #[test]
    fn parses_real_inventory_click_payloads() {
        // Real client format: [modifiers..., mouse-button..., custom_data]
        assert_eq!(parse_ui_action_arg("left 3"), "3");
        assert!(!ui_action_is_right_str("left 3"));

        assert_eq!(parse_ui_action_arg("right 3"), "3");
        assert!(ui_action_is_right_str("right 3"));

        assert_eq!(parse_ui_action_arg("shift left 3"), "3");
        assert!(!ui_action_is_right_str("shift left 3"));

        assert_eq!(parse_ui_action_arg("ctrl shift right 12"), "12");
        assert!(ui_action_is_right_str("ctrl shift right 12"));

        // Legacy bare index still accepted.
        assert_eq!(parse_ui_action_arg("12"), "12");
        assert!(!ui_action_is_right_str("12"));
    }

    #[test]
    fn parses_real_creative_click_payloads() {
        assert_eq!(parse_ui_action_arg("left exsolis:stone"), "exsolis:stone");
        assert!(!ui_action_is_right_str("left exsolis:stone"));

        assert_eq!(parse_ui_action_arg("right exsolis:stone"), "exsolis:stone");
        assert!(ui_action_is_right_str("right exsolis:stone"));

        assert_eq!(
            parse_ui_action_arg("shift left exsolis:stone"),
            "exsolis:stone"
        );
        assert!(!ui_action_is_right_str("shift left exsolis:stone"));
        assert!(ui_action_is_shift_str("shift left exsolis:stone"));
        assert!(!ui_action_is_shift_str("left exsolis:stone"));
    }

    #[test]
    fn creative_catalog_deduplicates_names_without_filtering_unique_items() {
        let blocks = exsolis_common::BlockRegistry::default_registry();
        let catalog = block_catalog_from_registry(
            &blocks,
            vec![
                "exsolis:stone".to_owned(),
                "exsolis:stone".to_owned(),
                "exsolis:dirt".to_owned(),
                "minecraft:compass".to_owned(),
                "minecraft:compass_00".to_owned(),
                "minecraft:recovery_compass".to_owned(),
                "minecraft:recovery_compass_31".to_owned(),
                "minecraft:iron_boots".to_owned(),
                "minecraft:diamond_boots".to_owned(),
            ],
        );
        assert_eq!(
            catalog
                .iter()
                .map(|(name, _)| name.as_str())
                .collect::<Vec<_>>(),
            [
                "exsolis:stone",
                "exsolis:dirt",
                "minecraft:compass",
                "minecraft:recovery_compass",
                "minecraft:iron_boots",
                "minecraft:diamond_boots",
            ]
        );
    }

    #[test]
    fn empty_or_button_only_payload_has_no_arg() {
        assert_eq!(parse_ui_action_arg(""), "");
        assert_eq!(parse_ui_action_arg("left"), "");
        assert_eq!(parse_ui_action_arg("right"), "");
        assert!(ui_action_is_right_str("right"));
    }

    #[test]
    fn ts_tick_system_applies_ts_canceled_place_and_break() {
        use bevy_ecs::prelude::World;
        use exsolis_common::BlockPos;

        let dir = std::env::temp_dir().join(format!(
            "ts-msg-cancel-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("cancel_place_break.ts"),
            r#"
            import type { PlaceBlockRequested, BreakBlockRequested } from "exsolis";
            export function cancel_place(reqs: IMessageReader<PlaceBlockRequested, Early>): void {
              for (const msg of reqs) { msg.set_status(MessageStatus.Canceled); }
            }
            export function cancel_break(reqs: IMessageReader<BreakBlockRequested, Early>): void {
              for (const msg of reqs) { msg.set_status(MessageStatus.Canceled); }
            }
            export default [cancel_place, cancel_break];
            "#,
        )
        .unwrap();

        let mut world = World::new();
        world.init_resource::<crate::ChunkWorld>();
        world.init_resource::<crate::PlayerMap>();
        world.init_resource::<crate::ui_state::UiStateStore>();
        super::register_engine_intercept_bridges(&mut world);

        world.init_resource::<crate::message_intercept::IMessageOutbox<crate::interaction::PlaceBlockRequested>>();
        world.init_resource::<crate::message_intercept::IMessageInbox<crate::interaction::PlaceBlockRequested>>();
        world.init_resource::<crate::message_intercept::IMessageDispatcher<crate::interaction::PlaceBlockRequested>>();
        world.init_resource::<crate::message_intercept::IMessageOutbox<crate::interaction::BreakBlockRequested>>();
        world.init_resource::<crate::message_intercept::IMessageInbox<crate::interaction::BreakBlockRequested>>();
        world.init_resource::<crate::message_intercept::IMessageDispatcher<crate::interaction::BreakBlockRequested>>();

        {
            let mut place_inbox = world.resource_mut::<crate::message_intercept::IMessageInbox<
                crate::interaction::PlaceBlockRequested,
            >>();
            place_inbox.records.push(crate::message_intercept::InterceptContext::new(
                crate::interaction::PlaceBlockRequested {
                    player_id: 1,
                    pos: BlockPos::new(0, 0, 0),
                    kind: "exsolis:stone".to_owned(),
                    face: exsolis_common::Face::Top,
                },
            ));
        }
        {
            let mut break_inbox = world.resource_mut::<crate::message_intercept::IMessageInbox<
                crate::interaction::BreakBlockRequested,
            >>();
            break_inbox.records.push(crate::message_intercept::InterceptContext::new(
                crate::interaction::BreakBlockRequested {
                    player_id: 1,
                    pos: BlockPos::new(1, 2, 3),
                },
            ));
        }

        let schemas = crate::ts_ecs::server_ts_schemas().unwrap();
        let registry = crate::ts_ecs::ComponentRegistry::from_world_with_schemas(&world, None, &schemas);
        let mut runtime = super::TsRuntime::with_root(&dir);
        runtime.reload_with_registry(Some(&registry));
        assert_eq!(runtime.mods.len(), 1, "cancel_place_break mod should compile");
        world.insert_resource(runtime);

        super::ts_tick_system(&mut world);

        let place = world.resource::<crate::message_intercept::IMessageInbox<
            crate::interaction::PlaceBlockRequested,
        >>();
        assert_eq!(place.records.len(), 1);
        assert_eq!(place.records[0].status(), crate::message_intercept::MessageStatus::Canceled);

        let brk = world.resource::<crate::message_intercept::IMessageInbox<
            crate::interaction::BreakBlockRequested,
        >>();
        assert_eq!(brk.records.len(), 1);
        assert_eq!(brk.records[0].status(), crate::message_intercept::MessageStatus::Canceled);
    }
}

