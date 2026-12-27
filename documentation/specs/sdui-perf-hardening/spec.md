# SDUI perforance hardening (inventory open path)

- Status: draft
- Beads: exsolis-sa0 (baseline); follow-up issues created from this spec (see Beads section)
- Date: 2026-12-27

## Problem

Opening the creative inventory (SDUI, ~2141-item catalog) feels slow (~250 ms
release-to-visible) even though windowed v-for evaluation was already
optimized. Instrumentation (`inventory.trace` / `ui.perf`, epoch `at_ms` on
every hop) plus an A/B test (`inv` virtualized vs `inv2` plain+truncated
state vs `inv3` plain+full state, same visible 10 rows) located the cost
outside eval/spawn:

| Hop (release build, measured) | `inv` (285 KB) | `inv2` (27 KB) | `inv3` (285 KB) |
|---|---|---|---|
| Keybind release client→server receive | 1–45 ms (20 TPS tick quantization, median ~19 ms) | same | same |
| Server state JSON build | 3.1–3.9 ms (186 KB JSON) | 1.3–1.9 ms (still builds all rows, then truncates) | 3.1–3.9 ms |
| Server JSON parse (host `ui_mount`) | 1.0–1.3 ms | 0.09–0.13 ms | 0.9–1.2 ms |
| Bincode serialize | 0.2–0.5 ms | 0.02 ms | 0.3–0.5 ms |
| **Wire: server flush → client received** | **197–202 ms** | **3–7 ms** | **199–204 ms** |
| Client deserialize | 1.2–2.9 ms | 0.2 ms | 1.2 ms |
| Client mount total (cold) | 2.32 ms (eval 0.89, spawn 0.94) | 1.75 ms (eval 1.09, spawn 0.36) | 1.28 ms (eval 0.67, spawn 0.35) |

Conclusions:

1. **Virtualization is not the slowdown.** Plain vs virtualized mount/eval
   differ by <1 ms (within noise); windowed eval materializes 10/238 rows.
2. **The 285 KB mount payload dominates**: ~200 ms on the wire for every
   open — including cache-hit reopens, where the client discards the state
   after a deep-equality check. The wire time scales with payload (≈1 tick
   per ~70 KB at 20 TPS ⇒ Renet transport updates are paced by the server
   tick), not with any processing.
3. **Icons are the visible tail**: first open drains 85 pending block-preview
   uploads at 4/frame; each `upload_pixels` waits on the GPU flight, so a
   frame's sync costs 5–10 ms (release) and the drain takes ~180–250 ms.
   Scrolling continuously generates new pending icons, janking scroll.
4. Server tick quantization adds 0–50 ms to keybind receipt (inherent to
   20 TPS; acceptable floor).

## Goals

- Reopen (cached screen, unchanged state): key-release → visible < 60 ms
  (bounded by server tick + one small packet).
- Cold open: panel visible < 100 ms after server receipt; icons complete
  without >8 ms frames.
- Scroll: one row-step window update must not stall a frame beyond the
  normal frame budget; newly visible icons prioritized.
- Keep SDUI generic: all mechanisms are engine SDUI/runtime primitives, no
  inventory-specific engine code (mods own catalog content).

## Non-goals

- Changing the 20 TPS server tick.
- Rewriting the renderer/asset stack.
- Removing the test inventories (`inv2`/`inv3`) — they stay as A/B
  regression fixtures until the work lands, then are retired.

## Constraints / invariants

- Engine/mod boundary: catalog content stays in the mod; engine provides
  generic mount/show/data primitives only.
- Protocol changes are all-or-nothing client+server (PROTOCOL_ID bump).
- Cache correctness: a "show" fast path must never display stale state;
  client cache eviction must be recoverable (resync request).

## Proposed design

### WP1 (P0): Generic `UiShow` remount — stop reshipping unchanged state

New `ServerMessage::UiShow { id }` (generic SDUI primitive):

- Server `UiStateStore` remembers, per (player, screen), the last
  `(xml_hash, state)` sent. When a mod mounts a screen whose xml+state are
  identical to what was last sent *and* that mount was previously hidden
  (not merely patched over), the translator emits `UiShow` instead of
  `UiMount { xml, state }`.
- Client `handle_ui_packets`: `UiShow` restores the cached screen via the
  existing cache-hit path. If the client has no cached copy (evicted/new
  session), it replies with a `UiResyncRequest { id }` client message;
  server answers with the full `UiMount` from `UiStateStore`.
- TS host fast path (optional, after protocol lands): `ui_is_open` already
  lets mods skip work; `UiStateStore` dedup happens in the translator for
  both Lua and TS mounts, so no mod changes required. The mod still builds
  its JSON (3–6 ms) — WP5 removes that for the catalog case.

Expected: reopen wire 285 KB→~50 B, release→visible ≈ tick (≤50 ms) +
small packet (≤7 ms) + cache restore (~1 ms).

### WP2 (P1): Catalog-on-join — hide the cold-open payload in join latency

Cold first open still ships 285 KB (~200 ms on the wire). Ship large static
per-screen data once, before first mount:

- Client `UiManager` buffers `UiPatch` ops for screens not yet mounted
  (instead of warn/drop) and applies them after mount. (Generic.)
- The inventory mod, on player join, sends the creative catalog as a
  `UiPatch` (Replace `creative`) to the `inv` screen; mount state then
  carries only dynamic fields (`slots`, `slots2`, `selected`, `held_item`,
  `title`). Buffered patch + mount must be ordered/atomic: patch applied
  before first eval (mount handler drains buffered patches for that id).
- Catalog versioning: if the mod's catalog changes (hot reload), it
  re-sends the patch; dynamic patches never touch `creative`.

Expected: cold-open payload ~15 KB (like `inv2`: 27 KB, 3–7 ms wire);
catalog transfer happens during join/loading where ~200 ms is invisible.

Prerequisite: WP1's resync path must also handle the catalog patch
(resync = mount + buffered catalog patch re-send).

### WP3 (P1): Renet pacing investigation

Confirm why 285 KB takes ~4 server ticks on localhost (fragment budget per
`transport.update()`? reliable send window?). Options if confirmed:
run transport update on a faster schedule than gameplay tick (e.g. net
system in `FixedUpdate` substeps or a dedicated flush loop), or raise the
per-update fragment budget for reliable channels. This benefits every
large packet (chunk data, asset sync), not just SDUI. Measure wire gap
before/after with the existing `at_ms` instrumentation; target <50 ms for
285 KB localhost.

### WP4 (P1): Image upload batching + texture decode cache

- `upload_pixels`: hoist the per-upload `flight().wait()` out — wait once
  per `sync_ui_images` batch, upload the batch, register all.
- Replace the fixed count budget (4/frame) with a time budget
  (~4 ms/frame measured with `Instant`), at least 1, so cheap icons drain
  fast and expensive ones never blow the frame.
- `block_preview::decode_block`: cache decoded PNG textures across icons
  (keyed by texture path) instead of a per-call `tex_cache`; many previews
  share textures (grass variants, etc.).
- Priority: process pending srcs in on-screen order first (walk order from
  the visible tree) before off-screen/overscan icons.

Expected: icon drain ~180 ms → <60 ms; scroll frames lose the 5–15 ms
sync spikes.

### WP5 (P2): Server/client micro-costs

- Cache built catalog rows in the TS host snapshot (rebuild only when
  `TS_BLOCK_CATALOG` version changes); `inventory_ui_state_json` for an
  unchanged catalog becomes string assembly + dynamic slots (~0.3 ms).
  For the limited variant, stop after N rows instead of building all then
  truncating.
- `virtual_defs_generation`: hash def fields directly instead of
  `format!("{defs:?}")` (allocates a large String per window materialize).
- `spawn.rs` virtual path clones `window_defs` into `UiVirtualChildren`
  after already spawning from them — move instead of clone where borrow
  allows (~0.6 ms spawn delta `inv` vs plain).

## Acceptance criteria

- [ ] Reopen `inv` (cached, unchanged): release→visible < 60 ms median over
      5 opens (log-derived `at_ms` deltas), payload per reopen < 1 KB.
- [ ] Cold `inv` open: panel visible < 100 ms after server receipt;
      wire packet < 50 KB on first mount after join.
- [ ] `inv2`/`inv3` retired or repurposed as regression fixtures; A/B
      numbers in this spec remain reproducible via logs.
- [ ] Icon drain after cold open: no `sync_ui_images` frame > 8 ms;
      pending reaches 0 in < 100 ms.
- [ ] Scrolling `inv` end-to-end: no scroll-range frame > 16 ms in logs
      during a continuous scroll.
- [ ] No regressions: client `ui::` tests, server tests (modulo the two
      known pre-existing failures), tesjit tests pass.

## Risks / open questions

- `UiShow` correctness when mods mount with changed xml but identical
  state (hash both) or patch while hidden (state store must track).
- Buffered-patch semantics (WP2) interact with `UiHide` caching: define
  when buffered patches expire (on mount, on eviction, on disconnect).
- Renet pacing fix may increase CPU/bandwidth bursts; measure chunk
  streaming side effects.
- Time-budget image uploads interact with the Vulkan flight model; ensure
  the single-wait batch still respects frame-in-flight lifetime rules.

## Beads

- Baseline/instrumentation: `exsolis-sa0`.
- Implementation issues created from WP1–WP5 (children of the SDUI
  performance follow-up; see `bd show` for ids).

## ADRs / related docs

- `documentation/specs/sdui-virtual-vfor-windowed-eval/spec.md` (windowed eval)
- `documentation/architecture/engine-mod-boundary.md`
