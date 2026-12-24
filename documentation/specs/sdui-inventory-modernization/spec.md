# Spec: SDUI Inventory Modernization + Mod Boundary Cleanup

Status: planned (approved direction 2026-04-24)

## Context

Opening inventory lags in dev build. Inventory/creative currently contains thousands of items (creative catalog). The same SDUI scaling problem applies to any large list/screen.

This work is also a boundary cleanup: inventory/creative/hotbar UI flow is game mechanics and must not live in engine `.rs` (see `documentation/architecture/engine-mod-boundary.md`).

## Approved decisions

- Q1: Systemic SDUI modernization; inventory/creative is first case.
- Q2: Virtualized scroll for long creative list.
- Q3: Wire/contract changes allowed when needed (controlled, with spec/compat notes).
- Q4: LRU cache for hidden screens (fast reopen), with limit/invalidation.
- Q5: Acceptance = 2000+ creative items, first open and reopen without visible stall in dev build; slot click/update does not rebuild whole UI.
- Boundary: engine = SDUI + scripting + very limited generic primitives; game mechanics/UI flow = mods/scripts.
- Migration: do boundary cleanup + perf in one cycle, phased (do not optimize Rust game-flow that should be removed).
- Docs: AGENTS rule + architecture doc.
- Mod language for migrated inventory flow: TypeScript.

## Evidence (current behavior)

### Open (engine-owned today, wrong boundary)
- `server/src/creative.rs`: `handle_inventory_keybind` -> `mount_inv()` -> `inv_state()` builds full `UiValue` including full creative catalog (`blocks.0.creative_names()`), grouped into rows; sends `UiMount`.
- `server/src/ui_state.rs`: `mount()` clones xml+state, stores screen state while open; `hide()` removes it.
- `client/src/ui/mod.rs`: `UiMount` -> `UiManager::mount()` parses XML, evaluates full template (`runtime.evaluate()` expands all `v-for`), despawns old root, spawns full entity tree. No reopen cache.

### Close/reopen
- Close removes server screen state and client runtime/entity tree.
- Reopen rebuilds everything (server state + mount payload + client eval + spawn).

### Updates while open
- `server/src/creative.rs`: `refresh_open_inventory_screens` / `refresh_inv_if_open` rebuild full `inv_state()` (including static creative catalog) and call `patch_object()`.
- `client/src/ui/mod.rs`: `UiPatch` applies patch to state then performs full `evaluate()` + keyed reconcile of whole tree.
- Cost scales with total screen size, not changed subset.

### Existing partial scaffolding
- `client/src/ui/spawn.rs`/`style.rs`/`render_bridge.rs` contain `UiVirtualList` range computation/component, but not a complete windowed spawn/render solution; inventory XML does not use it.

## Goals

- Remove hardcoded inventory/creative/hotbar game flow from engine Rust.
- Provide mod-driven inventory/creative/hotbar via SDUI + TS scripting.
- Make large SDUI lists fast via real windowing/virtualization and incremental updates.
- Make reopen fast via LRU hidden-screen cache.

## Non-goals (for this cycle)

- Full game design of inventory/crafting beyond preserving current needed behavior.
- New art/style pass unrelated to perf/boundary.
- Keeping legacy Lua mod path alive (Lua removal is separately planned).

## Plan

### Phase 0 — Spec/contracts/instrumentation
- Add tracing/metrics around: server inventory state build, UiMount/UiPatch payload size/count, client parse/evaluate/spawn, patch evaluate/reconcile.
- Define TS mod API/SDUI contract needed for inventory/creative/hotbar migration.
- Define LRU cache semantics (which screens, capacity, invalidation on asset/ui schema changes).

### Phase 1 — Boundary migration (before micro-optimizing doomed Rust flow)
- Move inventory screen, creative catalog UI, slot click/creative give flow, inv keybind UX, hotbar HUD presentation to TS mod.
- Remove/retire `server/src/creative.rs` game-flow ownership; keep only generic engine primitives.
- Keep server authoritative for inventory/container mutations where required; expose generic APIs/events to scripts.

### Phase 2 — SDUI large-list performance
- Implement real virtualized scroll/windowing for SDUI lists/grids:
  - render/spawn only visible window + overscan
  - **windowed evaluation for virtual `v-for`** (cold open O(visible), not O(N)) — see `documentation/specs/sdui-virtual-vfor-windowed-eval/spec.md`
  - stable keyed reconciliation for windowed items
  - correct scrollbar/scroll position/click/drag behavior
- Make patch updates incremental:
  - avoid full template evaluate/reconcile when unchanged large list data not affected
  - or isolate dynamic regions so small state changes only re-eval small subtrees
- Add client LRU cache for hidden screens (inventory first): hide without despawn, reopen reuses tree and applies pending state diff; explicit invalidation.

### Phase 3 — Creative catalog scaling
- Creative catalog uses windowed data (virtual scroll) with TS mod-side filtering/search as needed.
- Avoid sending/rebuilding full catalog when not visible; prefer windowed state/source.

## Acceptance criteria

- [ ] 2000+ creative items: first open has no visible stall in dev build (measured).
- [ ] Reopen inventory is near-instant (LRU cache hit, measured).
- [ ] Slot click/selection/held-item update does not full-rebuild creative list or whole screen (measured by eval/spawn counts).
- [ ] No hardcoded creative/inventory/hotbar game flow in engine Rust; behavior owned by TS mod.
- [ ] Engine/mod boundary doc exists and AGENTS contains short rule.
- [ ] Lua removal is tracked as next-session bead and documented.

## Risks

- High risk: touches server/client/common/mod API boundaries.
- Contract changes require compatibility/migration notes.
- Virtualization can break drag/drop/hit-testing/scrollbar/keyboard navigation.
- LRU cache can leak stale UI or memory without strict invalidation.

## Verification (expected)

- `cargo fmt --all -- --check`
- `cargo check -p common -p server -p client`
- targeted tests for SDUI runtime/spawn/virtual list and inventory sync/mod APIs
- `cargo clippy -p common -p server -p client --all-targets -- -D warnings` (as feasible)
- manual dev run: open/close/open inventory with 2000+ items; click slots; creative scroll.
