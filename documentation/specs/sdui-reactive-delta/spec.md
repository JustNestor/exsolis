# SDUI Reactive Delta Modernization

## Status
Approved for implementation (2026-12-24).

## Goal
Modernize server-driven UI from full XML re-render to a reactive model:
- mount XML template once,
- bind template expressions to an explicit UI state store,
- evaluate `v-for` / `v-if` / `{{path}}` on the client,
- send state deltas on changes,
- update only affected UI nodes.

## Non-goals
- No reflection-based binding to arbitrary Bevy ECS component fields from XML.
- No Lua UI API migration (Lua is planned for removal; only minimal compile-compat cleanup).
- No rich patch algebra beyond v1 ops (no splice/move ops unless required).

## Agreed decisions
- State model: explicit screen state-store (mapping from ECS/game data), not ECS reflection.
- Template syntax: keep `v-for`, `v-if`, `{{path}}`.
- Delta: state patches (`Set/Remove/Replace`) + full-resync fallback via remount.
- Protocol: hard break; replace legacy `UiShow(xml)` path.
- Scope: migrate all current UI surfaces in one pass (HUD, inventory, main menu, TS/Rust UI API surface; Lua minimally stubbed for compile).
- Reactivity: Bevy change detection + explicit mapping writes UI state; state store auto-diffs and emits `UiPatch`.
- `v-for` requires stable `key` attribute.

## Wire contract (common)
Replace:
- `ServerMessage::UiShow { id, xml }` (legacy)

With:
- `ServerMessage::UiMount { id: String, xml: String, state: UiValue }`
- `ServerMessage::UiPatch { id: String, patches: Vec<UiPatchOp> }`
- `ServerMessage::UiHide { id: String }` (kept)

New types:
- `UiValue`: `Null | Bool(bool) | I64(i64) | F64(f64) | String(String) | Array(Vec<UiValue>) | Map(BTreeMap<String, UiValue>)` (exact shape may vary, must be serde-stable and typed)
- `UiPatchOp`: `Set { path: String, value: UiValue } | Remove { path: String } | Replace { state: UiValue }`

Wire encoding is bincode (client/server `net.rs`), so `UiValue`/`UiPatchOp` must use serde's default externally-tagged representation — **no `#[serde(tag/content)]`**. Bincode cannot deserialize adjacently/internally tagged enums; that mistake made every `UiMount`/`UiPatch` packet drop on the client ("bad packet from server", inventory never opened). The TS host parses `UiValue` JSON with serde (`parse_ui_value`), so JSON producers must emit the externally-tagged shape (e.g. `{"i64": 64}`, `{"map": {...}}`).

`ClientMessage::UiAction` / `UiDrag` unchanged.

## Client runtime
- Parse template once, preserving `v-for`/`v-if`/`{{}}`/`key` semantics.
- Maintain per-screen state and mounted entity/binding metadata.
- On mount: evaluate template against initial state and spawn.
- On patch: apply to state, recompute affected bindings, update only affected nodes/attrs/text/children.
- `v-for` uses keyed reconciliation (`key`) to minimize insert/remove/reorder/update.
- `clientui:*` screens use same runtime locally (no network).

## Server runtime
- Per-player screen state store + mount/patch/hide helpers.
- Auto-diff state updates; emit `UiPatch` only when changed.
- HUD/inventory mappings use Bevy change detection / authoritative state changes as triggers.

## Migration
- HUD (`server/src/ui.rs`, `server/src/inventory_sync.rs`): mount once, patch on changes.
- Inventory (`assets/xml/inventory.xml`, currently Lua-driven in `mods/main.lua`): move to Rust/TS-driven reactive state; preserve behavior.
- Main menu (`client/src/ui/client_ui.rs`): local mount/state.
- TS API (`server/src/ts_backend.rs`, `mods/exsolis.d.ts`): replace `render_xml` with mount/patch/hide.
- Lua (`server/src/scripting.rs`, `mods/main.lua`): no new UI API; minimal compile-safe removal/stubbing of old UI paths.

## Acceptance criteria
- No full UI tree rebuild for normal state changes (HUD/inventory updates patch nodes).
- `v-for/v-if/{{}}` evaluated client-side.
- ECS/game-state changes propagate through mapping -> state diff -> `UiPatch` automatically.
- All current UI surfaces function on new contract.
- Legacy `UiShow(xml)` and `render_xml` removed/replaced.
- Project compiles; targeted tests/clippy pass.

## Verification
- `cargo fmt --all -- --check`
- `cargo check -p common -p server -p client`
- `cargo test -p common -p server -p client` (targeted/new tests)
- `cargo clippy -p common -p server -p client --all-targets -- -D warnings`
- Manual smoke: server+client, HUD updates, inventory open/click/update, main menu.

## Follow-ups
- [ ] `exsolis-zj1` (P2): Refresh layout/style attrs on reused SDUI nodes during reconciliation. Current reconcile updates text/color/font/image/bg/border/display/hidden + action/hover/drag components, but not layout/style attrs (width/height/padding/margin/gap/position/overflow/scroll/grid/z-index/radius/virtual-list params). If a template changes these on a reused key+same-kind node, patched UI may keep stale layout. Low immediate risk for current HUD/inventory/main menu (mostly static layout), higher future risk for dynamic-layout SDUI.
