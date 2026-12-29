// exsolis — TypeScript mod API for the tesjit runtime (mods/ts/*.ts).
//
// Every function boundary must be annotated — parameters *and* return type.
// Handlers subscribe by export *name*: `on_tick` for every tick, and
// `on_<event>` for each event below.

// ───────────────────────── ECS query types ─────────────────────────

/** Opaque Bevy entity identity (cast to `u64` only when needed). */
type Entity = number & { readonly __entity: unique symbol };

type i8 = number;
type i16 = number;
type i32 = number;
type i64 = number;
type u8 = number;
type u16 = number;
type u32 = number;
type u64 = number;
type f32 = number;
type f64 = number;

/** A mutable component borrow in a query. */
type Mut<T> = T;

/**
 * Change-detection query marker. In a row tuple it is a read-only borrow of T
 * and also restricts the query to entities where T was just added. It may also
 * appear in Query's filter position without being listed in the row.
 */
type Added<T> = T;

/** As Added<T>, but matches components added or mutably accessed recently. */
type Changed<T> = T;

// ───────────────────────── cross-mod type imports ─────────────────────────
// A mod can import a component type declared by another loaded mod. The host
// registers every mod's exported layouts before compilation, so the imported
// name resolves to a real Bevy component you can query.
//
//   import type { Lightning } from "@mymod/lightning";
//   export function on_tick(q: Query<[Entity, Lightning]>): void { ... }
//
// Bundles declare their dependencies in a sibling TOML file (`<id>.toml`)
// with only a `dependencies = ["other-mod"]` array. Missing dependencies are
// a hard load error. Layouts are checked against the runtime registration at
// compile time — a mismatch refuses to load rather than misreading memory.
//
// The server appends engine message and component schemas to this file on
// startup; import engine messages from `"exsolis"` with type-only syntax.

/** Query archetype must contain the component. */
type With<T> = T;

/** Query archetype must not contain the component. */
type Without<T> = T;

/** A read-only resource available to `on_tick`. */
type Res<T> = Readonly<T>;

/** Stages supported component values for insertion after all mods finish. */
interface Commands {
  spawn(...components: object[]): void;
}

/** The host supplies matching table rows to `on_tick` each server tick. */
interface Query<T, F = never> extends Iterable<T> {}

/**
 * Read-only world handle, available as an `on_tick` parameter. `get<T>` follows
 * an Entity to one of its components and returns an Option (use `isSome()` /
 * `unwrap()`). Mutations still belong in queries, so change detection stays
 * honest — there is no "mark changed" API.
 */
interface World {
  get<T>(entity: Entity): Option<T>;
}

// ───────────────────────── interceptable messages ─────────────────────────

type MessageStatus = i32;
declare const MessageStatus: {
  readonly Pass: MessageStatus;
  readonly Handled: MessageStatus;
  readonly Canceled: MessageStatus;
};

type First = "First";
type Early = "Early";
type Normal = "Normal";
type Late = "Late";
type Last = "Last";
type Final = "Final";
type Priority = First | Early | Normal | Late | Last | Final;

declare const Priority: {
  readonly First: First;
  readonly Early: Early;
  readonly Normal: Normal;
  readonly Late: Late;
  readonly Last: Last;
  readonly Final: Final;
};

interface IMessageContext<M> {
  mutate(): M;
  status(): MessageStatus;
  set_status(status: MessageStatus): void;
}

interface IMessageReader<M, P = Normal> extends Iterable<IMessageContext<M>> {}
interface IMessageWriter<M> {
  write(payload: M): void;
}

type MessageReader<M> = IMessageReader<M>;
type MessageWriter<M> = IMessageWriter<M>;

// ───────────────────────── host functions ─────────────────────────

/** Log a number to the server console. */
declare function log(x: f64): void;

/** Send a mod message to one player (by decimal id string). */
declare function send(player_id: string, kind: string): void;

/** Send a mod message to every player. */
declare function broadcast(kind: string): void;

/** Place a block (id 0 = air). */
declare function set_block(x: i32, y: i32, z: i32, block: i32): void;

/** Block id at a world position, or 0 (air) if the chunk is not loaded. */
declare function get_block(x: i32, y: i32, z: i32): i32;

/** Number of connected players. */
declare function player_count(): i32;

/** Player id at `index` (use with `player_count`). */
declare function player_id_at(index: i32): string;

/** Player position, or 0 when the id is unknown. */
declare function player_x(id: string): f64;
declare function player_y(id: string): f64;
declare function player_z(id: string): f64;

/** Mount a reactive SDUI screen (state_json is a UiValue JSON object). */
declare function ui_mount(player_id: string, id: string, xml: string, state_json: string): void;
/** Patch one state path (value_json is a UiValue JSON value). */
declare function ui_patch_set(player_id: string, id: string, path: string, value_json: string): void;
/** Replace whole screen state (state_json is a UiValue JSON object). */
declare function ui_patch_replace(player_id: string, id: string, state_json: string): void;
/** Hide a mounted SDUI screen. */
declare function ui_hide(player_id: string, id: string): void;

/** Register a keybind on the client. */
declare function register_keybind(id: string, default_key: string, description: string): void;

/** Broadcast a mod action to all clients (used by client-side FXM effects). */
declare function broadcast_action(id: string, payload_json: string): void;

/** Broadcast an unreliable mod action to all clients. */
declare function broadcast_action_unreliable(id: string, payload_json: string): void;

/** Convert numbers to strings for building JSON payloads. */
declare function f64_to_str(v: f64): string;
declare function i32_to_str(v: i32): string;

// ───────────────────────── query rows ─────────────────────────
//
// The hands the mod a *view* of the world for one tick: a packed array of rows
// in host memory. Rows are read and written through host functions that own
// the offset math, so no mod ever hardcodes a byte offset — and every layout
// is cross-checked against the server's registered layout metadata, so a
// Rust-side layout change is caught rather than silently misinterpreted.

/** Region id of this tick's player rows (0 when there is none). */
declare function query_players(): i32;

/** Number of rows in a query region. */
declare function query_row_count(region: i32): i32;

/** Byte size of one row. */
declare function row_stride(): i32;

/** Byte offset of one row field ("x", "y", "z", "id"), or -1. */
declare function row_offset(field: string): i32;

// ───────────────────────── type layouts ─────────────────────────
//
// Offsets for *any* Rust type in the exported type database, which is what
// makes non-`repr(C)` types usable from mods: rustc reorders struct fields and
// inserts padding, and only the DWARF export knows the real layout. Pass a
// fully-qualified type name and a field; you get bytes (-1 when unknown).
//
//   let off: i32 = field_offset("exsolis_server::chunks::PlayerPosition", "0");

/** Byte offset of `field` inside `ty` (from the exported type database). */
declare function field_offset(ty: string, field: string): i32;

/** Byte size of `ty` (from the exported type database). */
declare function type_size(ty: string): i32;

/** Read a float field of row `index`. */
declare function row_get_f32(index: i32, field: string): f64;

/** Write a float field of row `index`; applied to the world after the tick. */
declare function row_set_f32(index: i32, field: string, value: f64): f64;

/** Read a machine-word field of row `index` (e.g. "id"). */
declare function row_get_i64(index: i32, field: string): i32;

/** Write a machine-word field of row `index`. */
declare function row_set_i64(index: i32, field: string, value: i32): i32;

// ───────────────────────── builtins ─────────────────────────
//
// Runtime helpers shipped with the engine; they take no `declare`, and a mod
// cannot define functions with these names. They are the raw form of the row
// API above — bounds-checked, and intended for reading structures the host has
// not wrapped yet.

declare function load_f64(region: i32, offset: i32): f64;
declare function load_f32(region: i32, offset: i32): f64;
declare function load_i64(region: i32, offset: i32): i32;
declare function load_i32(region: i32, offset: i32): i32;
declare function store_f64(region: i32, offset: i32, value: f64): f64;
declare function store_f32(region: i32, offset: i32, value: f64): f64;
declare function store_i64(region: i32, offset: i32, value: i32): i32;
declare function store_i32(region: i32, offset: i32, value: i32): i32;
declare function region_id(name: string): i32;

// ───────────────────────── handlers ─────────────────────────
//
// Export any of these; the host calls them when the matching thing happens.

/** Once per server tick (20 Hz). */
export function on_tick(): void {}

/** A player connected. */
export function on_player_join(id: string): void {}

/** A player disconnected. */
export function on_player_leave(id: string): void {}

/** A player placed a block. */
export function on_place_block(
  id: string,
  x: i32,
  y: i32,
  z: i32,
  block: i32,
): void {}

/** A player broke a block. */
export function on_break_block(
  id: string,
  x: i32,
  y: i32,
  z: i32,
  block: i32,
): void {}

/** A player selected a hotbar slot. */
export function on_select_hotbar(id: string, index: i32): void {}


/** Opaque 64-bit world handle (TS-visible raw token). */
declare function world_token(): i64;

/** Registered component kind (numeric bevy id). */
declare function component_access_id(name: string): i64;


// Generated engine and component schemas; do not edit below.
interface PlayerLook {
  yaw: f32;
  pitch: f32;
}

interface PlayerPosition {
  position: Vec3;
}

interface Vec3 {
  x: f32;
  y: f32;
  z: f32;
}

declare module "exsolis" {
  export interface BreakBlockRequested {
    player_id: i64;
    x: i32;
    y: i32;
    z: i32;
    _pad: i32;
  }
  export interface PlaceBlockRequested {
    player_id: i64;
    x: i32;
    y: i32;
    z: i32;
    face: i32;
    kind_id: i32;
    _pad: i32;
  }
  export interface UseBlockRequested {
    player_id: i64;
    x: i32;
    y: i32;
    z: i32;
    _pad: i32;
    action: string;
  }
}

