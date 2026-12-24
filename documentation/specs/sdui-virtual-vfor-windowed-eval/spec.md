# Spec: Windowed Evaluation for Virtual `v-for` (SDUI)

Status: planned (2026-12-24)

## Problem

Inventory (creative catalog) opens slowly on large catalogs. Cold open evaluates the whole SDUI tree even though only a small visible window is spawned.

### Evidence (current behavior)

- `client/src/ui/runtime.rs` — `ScreenRuntime::evaluate()` / `eval_node()`:
  - expands `v-for` over the full source array (`for (i, item) in items.iter().enumerate()`), materializing every row/item into `WidgetDef` nodes.
  - cache (`vfor_cache`) skips only when the list value is unchanged and the v-for body has no external refs (`template_has_external_refs`). This helps unchanged-list patch updates but **not** cold open, first mount, template change, cache eviction, or any external-ref v-for.
- `client/src/ui/spawn.rs` — `spawn_widget()` / `compute_virtual_range()` / `update_virtual_lists()` / `sync_virtual_list_windows()`:
  - virtual scroll is windowed at spawn time (`UiVirtualChildren` + `UiVirtualWindowState`, initial window + overscan).
  - `update_virtual_lists()` computes visible range from `ScrollPosition` + `ComputedNode` every frame; `sync_virtual_list_windows()` rebuilds spawned children only when range/total/generation changes.
- `client/src/ui/mod.rs` — `handle_ui_packets()`:
  - `UiMount` (cache miss / template changed): parses XML, creates runtime, evaluates full template, spawns full tree.
  - `UiPatch`: applies patch to state, `rt.evaluate()` (full), then keyed reconcile.
  - Cache-hit mount with unchanged state skips eval; cache-hit with changed state re-evaluates.
- `mods/ts/player_inventory.ts` — inventory uses `<div overflow="scroll" virtual="true" item-height="52" ...><div v-for="r in creative" ...>` and mounts with full `inventory_ui_state_json()` including full creative catalog. Dynamic refresh patches only `selected/slots/slots2/held_item` (not `creative`).

Net effect: spawn is O(visible) but evaluation is O(N) for cold open.

## Goal

Make virtualized `v-for` evaluation windowed (generic SDUI primitive):

- when a `v-for` is rendered inside a scroll container configured as `overflow=scroll virtual=true item-height=<px>` (vertical, existing contract), evaluate/materialize only items in `[visible_start, visible_end)` for the current window (+overscan);
- cold open becomes O(visible + overscan), not O(catalog size);
- scrolling updates only the affected virtualized region (re-eval/reconcile for that screen's window change), not unrelated UI;
- no game/inventory-specific logic in engine Rust.

## Non-goals

- Horizontal virtualized v-for (can follow same pattern later).
- Arbitrary nested virtual v-for inside virtual v-for.
- Replacing SDUI with a different UI system.
- Moving inventory/creative game rules into engine (opposite).

## Decisions (from grill, 2026-12-24)

1. **Viewport fallback accepted.** First eval may use fallback viewport; must self-correct on first layout/range update. Runtime has no `ComputedNode` (`ScreenRuntime::evaluate()` is template+state only). Primary fallback: explicit px `height` attr of virtual container + `item-height` + `overscan` (inventory already has `height="320" item-height="52"`). Scroll offset = 0 (or remembered runtime scroll state if available). Last fallback: `default_viewport_items = overscan + 24` (matches current `initial_end`). When `update_virtual_lists()` computes a different real range, mark screen dirty and targeted re-eval/reconcile.
2. **Def ownership = Option A (required for O(visible) eval).** `UiVirtualChildren.defs` stores window defs only, plus explicit metadata (`total_count`, `window_start`, `window_end`, `item_height`/existing fields as needed). `update_virtual_lists()` / `sync_virtual_list_windows()` must not assume full defs. Breaking internal change, local to virtual-list path.
3. **Trigger mechanism = generic UI signal, not gameplay.** Preferred: `Changed<UiVirtualList>` / marker from `update_virtual_lists()` when `(visible_start, visible_end, item_count, item_height)` actually changes; a system in `client/src/ui/mod.rs` maps entity -> `UiElement.ui_id` -> runtime and performs targeted re-eval/reconcile for that screen only. No per-frame full work; no gameplay state.
4. **Cache:** normal v-for unchanged. Windowed virtual v-for cache identity includes window (`path, spec, key_expr, list identity/value-eq, window_start, window_end, total_count`). MVP may bypass v-for cache for virtualized v-for (small window), but preferred to include window in key to avoid scroll-jitter misses.
5. **6n8.7 blocked** by generic primitives (`exsolis-6n8.1`, `exsolis-6n8.3`); do not mark ready.
6. **inventory_sync.rs is separate boundary-cleanup owner item** (hotbar-specific wire/InventorySyncDiff/HotbarSyncLog naming/shape) — not part of windowed-eval perf; must be tracked explicitly (6n8.1 or child issue) so “inventory-specific Rust removed” is not ambiguous.
7. **Slice 0 must define reproducible 2000+ creative catalog fixture/command** before before/after metrics.

## Design (minimal/generic)

### 1. Window hint source

Add a per-screen runtime window-hint map keyed by scroll-container runtime key:

```text
VirtualWindowHint { scroll_y: f32, viewport_h: f32, item_height: f32, overscan: usize, total: usize }
```

Source of truth for live scroll/viewport: existing `UiVirtualList` + `ScrollPosition` + `ComputedNode` in `update_virtual_lists()` (spawn.rs). `update_virtual_lists()` (or a small companion system) writes hints back to runtime/state when range inputs change.

For first evaluation before layout is known, use conservative fallback: `scroll_y=0`, `viewport_h` from container px `height` attr if present else fallback `viewport_items = overscan + 24` (current behavior), `overscan`/`item_height` from attrs, `total` from list length. This materializes first window; real layout pass corrects via range-change targeted re-eval.

### 2. Windowed v-for evaluation

In `runtime.rs`, when evaluating children of a virtualized scroll container (`virtual=true`, numeric `item-height>0`, vertical overflow scroll), detect a direct `v-for` child list and materialize only the window slice:

- compute `(viewport_items, start, end)` via `compute_virtual_range()`-compatible logic using hint/fallback;
- iterate only `items[start..end]`;
- preserve stable runtime keys using the same key expression (`path[key]`) so keyed reconcile remains correct;
- keep existing non-virtual v-for behavior unchanged.

Represent window as normal evaluated children (windowed defs only). Virtual metadata must carry total/start/end/generation so spawn/reconcile can keep scroll extent correct.

Windowed v-for cache key must include window identity (`start/end/total` + list identity). Unchanged list + changed window => re-slice (or bypass cache for virtualized v-for in MVP).

### 3. Scroll -> targeted re-eval

When visible range changes for a virtualized scroll container:
- `update_virtual_lists()` detects real change in `(visible_start, visible_end, item_count, item_height)` (edge-triggered).
- mark owning screen runtime dirty for virtual-window refresh (generic UI signal: `Changed<UiVirtualList>`/marker consumed in `mod.rs`; no gameplay state).
- `mod.rs` maps changed entity -> `UiElement.ui_id`/runtime and runs evaluate + reconcile for that screen only (same reconcile path as UiPatch), reason `scroll_range`.

No per-frame eval when range unchanged.

### 4. Spawn/reconcile alignment

**Option A (selected):** `UiVirtualChildren.defs` = materialized window defs only; explicit `total/start/end/item_height` metadata. Spawn/reconcile uses defs as-is (no local re-slicing of a full list). Spacers use total/start/end.

Update `UiVirtualChildren`/`UiVirtualWindowState`/`update_virtual_lists()`/`sync_virtual_list_windows()` and tests accordingly. This is required for O(visible) eval.

### 5. Invalidation/cache rules

- Non-virtual v-for: existing cache behavior unchanged.
- Virtual v-for: cache by `(spec, key_expr, list identity/version, start, end, total, item_height, overscan)`; MVP acceptable to bypass vfor_cache for virtualized v-for if window-only eval is cheap, but prefer window-aware key.
- Any patch that changes list value/len/content invalidates window cache.
- Scroll/range change reuses list identity but changes window slice.
- Template change / cache eviction / unmount keeps existing semantics.

## Instrumentation / perf evidence

Add/confirm `ui.perf` metrics:

- eval: `elapsed_ms`, `nodes`, `vfor_cache_entries`, `windowed_vfor_nodes_materialized` (new), `windowed_vfor_total_items` (new).
- mount/patch reconcile: existing timings plus `virtual_window_reason` (`mount|patch|scroll_range`) where applicable.
- scroll window update: log only on range change with `screen`, `start`, `end`, `total`, `elapsed_ms`.

Acceptance measurement is before/after on same dataset (2000+ creative items).

## Acceptance criteria

- [ ] 2000+ creative items: cold open evaluates only visible window + overscan (node count/elapsed proportional to window, not total).
- [ ] Scrolling creative list updates only virtualized window; no whole-screen/full-catalog eval.
- [ ] Dynamic inventory patch (`selected/slots/slots2/held_item`) does not re-evaluate/rebuild creative catalog.
- [ ] Reopen cache-hit remains fast.
- [ ] Keyed reconcile preserves item identity; no duplicate/missing rows.
- [ ] No inventory-specific names/branches in engine runtime/spawn/mod.rs.
- [ ] Existing non-virtual v-for behavior unchanged.

## Risks

- Eval/spawn window disagreement causing empty/duplicated rows or wrong spacer height.
- Scroll-triggered eval loops (range oscillation) if dirty marking is not edge-triggered.
- Viewport unknown on first frame -> wrong initial window; must self-correct on first layout.
- Reconcile assumptions about full child lists for virtual containers.
- Cache staleness if windowed cache ignores range.

## Rollback

Feature-flag virtual windowed eval (`virtual_eval` attr default true for existing virtual lists only after validation, or config gate). Fallback to previous behavior: full eval + windowed spawn.

## Related

- `documentation/specs/sdui-inventory-modernization/spec.md` (Phase 2/3)
- `documentation/specs/sdui-reactive-delta/spec.md` (delta/patch semantics)
- `documentation/architecture/engine-mod-boundary.md` (engine generic, no gameplay)
- Beads: see execution packet / created issues.
