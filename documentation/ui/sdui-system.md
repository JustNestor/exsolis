# SDUI system — how it works now (code-level)

> Current-state description of server-driven UI as implemented in the tree
> (2026-12-22). For the author-facing vocabulary see
> [XML UI — how to use it](xml-ui.md); this page is the mechanism: who
> expands what, where each transformation lives in code, and where the
> trust boundary sits. Line references are `path:line` from the repo root
> and were checked against the source at the time of writing.

## 1. Architecture in one picture

```text
                    SERVER (authoritative)                      CLIENT (thin view)
  mods ──Lua/TS──▶ api.render_xml ──▶ ui_template::render[_file] ──▶ DataValue ──▶ XML string
         Rust HUD ───────────────────▶ ui_template::render_file("hud", data)          │
                                                                                      │
                              api.send / api.broadcast / send_hud                     │
                                   queue ScriptRequest ──▶ drain_script_requests      │
                                   (Lua) / ts_drain_system (TS) ──▶ build_server_message
                                                                                      │
                                              ServerMessage::UiShow { id, xml } ──────┼─▶ net::drain_incoming
                                              ServerMessage::UiHide { id }            │   (drops clientui: ids)
                                              (ReliableOrdered)                       ▼
                                                                      ui::parse_ui ──▶ WidgetDef tree
                                                                      style::resolve ──▶ bevy_ui Node/styles
                                                                      spawn::spawn_ui ─▶ Bevy entity subtree
                                                                      render_bridge::extract_ui (PostUpdate)
                                                                             ──▶ UiInstance quads ──▶ Vulkan ui_pass

  user input ─▶ bevy_picking observers (on_ui_click / pointer enter/leave, drag)
             ─▶ UiAction / UiDrag (reliable) ──▶ server ui::dispatch_ui_packets (validate)
                                                ──▶ creative::apply_inventory_clicks (inv only)
                                                ──▶ scripting::forward_ui_action/drag ──▶ Lua on("ui_action"/"ui_drag")
                                                (TS: declared, but see §11 — no forwarder is registered)
```

Key invariants, all enforced in code rather than by convention:

- **The template language never reaches the client.** `{{…}}`, `v-if` and
  `v-for` are expanded on the server into a plain XML string
  (`server/src/ui_template.rs:3-5`). The client parser rejects them as
  unknown attributes if a mod sends raw template text directly.
- **The client never decides what an action means.** It reports
  `ui_id`, `element_id`, `action`, `data` — all untrusted — and the server
  validates shapes before any mod sees them (`server/src/ui.rs:1-22`).
- **Screens are per-player.** `UiShow` is tracked per `PlayerId` on the
  server (`OpenScreens`), and per `ui_id` on the client (`UiManager`).
  Broadcast `UiShow` is explicitly *not* tracked (§8).

## 2. File map

| Side | File | Role |
|---|---|---|
| common | `common/src/lib.rs` | `UiShow`/`UiHide`/`UiAction`/`UiDrag` wire types; shared SDUI limits (`UI_MAX_XML_BYTES`, …) |
| server | `server/src/ui_template.rs` | Template engine: Lua-table → `DataValue`, expansion, XML serialization |
| server | `server/src/ui.rs` | `OpenScreens` bookkeeping, `dispatch_ui_packets` validation, HUD rendering (`send_hud`) |
| server | `server/src/scripting.rs` | Lua `api.render_xml`, `ui_show`/`ui_hide` message building, `forward_ui_action`/`forward_ui_drag`, inventory snapshot refresh |
| server | `server/src/creative.rs` | The one place that *interprets* two actions (`inventory:click`, `inventory:creative`) on the `inv` screen |
| server | `server/src/ts_backend.rs` | TS `render_xml` host fn (no data); `ui_action`/`ui_drag` declared in `EVENTS` but never forwarded (§11) |
| client | `client/src/ui/mod.rs` | `UiManager` (mount/hide/modal/scroll memory), `UiPlugin`, cursor/Esc ownership |
| client | `client/src/ui/parse.rs` | Pure XML → `WidgetDef` AST parser, image-src sandbox |
| client | `client/src/ui/style.rs` | Attribute strings → `bevy_ui` `Node`/styles; anchor wrapper |
| client | `client/src/ui/spawn.rs` | `WidgetDef` → Bevy entity tree, observers, scrollbars, virtual lists, `<cursor>` overlays |
| client | `client/src/ui/events.rs` | Picking observers → `UiAction` routing, `client:close`, `clientui:` loopback |
| client | `client/src/ui/drag.rs` | Drag ghost + `UiDrag` reporting |
| client | `client/src/ui/render_bridge.rs` | Bevy layout/text output → Vulkan `UiInstance` quads; glyph/image atlas uploads |
| client | `client/src/ui/img_assets.rs`, `block_preview.rs` | `<img>` decode (disk cache) and CPU `block#`/`item#` previews |
| client | `client/src/ui/client_ui.rs` | Local main-menu screens (`clientui:` ids) |
| client | `client/src/ui/dev_reload.rs` | Debug-only F5 reload of `assets/xml/ui.xml` as screen `dev` |

## 3. Wire protocol

`common/src/lib.rs` — both directions ride the Renet **reliable-ordered**
channel (gameplay packets go through `OutgoingPacket::reliable`).

```rust
// server → client
UiShow { id: String, xml: String }   // mount, or atomically replace same id
UiHide { id: String }                // unmount; unknown ids are ignored

// client → server
UiAction { ui_id, element_id, action, data: Option<String> }
UiDrag   { ui_id, source_id, target_id, data: Option<String> }
```

Shared limits (`common/src/lib.rs:449-458`): XML ≤ 8 MiB, ids ≤ 64 chars,
action/data ≤ 256 chars, ≤ 32 screens open per client. These constants are
used by *both* sides so validation cannot drift.

## 4. Server side

### 4.1 Template engine (`server/src/ui_template.rs`)

The renderer is a three-stage pipeline over an owned AST (`TplNode`):

```
roxmltree parse (parse_tpl, :218) ──▶ expand_nodes (:292) ──▶ serialize (:444)
```

**Data model.** `DataValue::{Nil, Bool, Int, Float, Str, Array, Map}`
(`:42-52`). Lua tables convert via `data_from_lua`/`table_from_lua`
(`:113-179`): a table whose keys are exactly `1..n` becomes an `Array`;
everything else a `Map`. Consequences that still bite at runtime:

- An **empty Lua table is an empty `Map`** (`all_seq` starts
  `!pairs.is_empty()`, `:139`), so `v-for` over it is a hard error
  ("not an array"), not an empty list.
- Integral floats render without `.0` (`display`, `:92-107`); `Array`/`Map`
  interpolate to `""`.

**Expansion.** `Scope` (`:253-283`) carries the root data plus a stack of
`v-for` locals searched innermost-first; dotted paths resolve through maps
and numeric array indices (`{{slots.0}}` works, `{{slots.first}}` → `""`).
`v-for` is applied **before** `v-if` on the same node — each iteration gets
its own `v-if` check (`expand_nodes` → `expand_nodes_no_for`, `:292-358`) —
and both directive attributes are stripped from the output. Interpolation
runs in text *and* attribute values and is XML-escaped on serialization
(`escape_text`/`escape_attr`, `:417-471`), so data cannot break out of the
document.

**Entry points.**

| Caller | Call | Data |
|---|---|---|
| Lua mod | `api.render_xml(src, data?)` (`server/src/scripting.rs:630-646`) | the mod's table; `src` starting with `<` is an inline template, otherwise a file under `assets/xml/` |
| Rust HUD | `ui_template::render_file("hud", …)` (`server/src/ui.rs:97`) | built in Rust from the inventory (see §4.3) |
| TS mod | `render_xml(file)` host fn (`server/src/ts_backend.rs:430-435,1126-1131`) | **always empty** `DataValue::default()` — see §11 |

`render` requires the expansion to yield **exactly one** root node
(`:485-490`): `v-if`/`v-for` on the root is an error. `render_file` rejects
`..` path components (`:495-511`).

### 4.2 Sending a screen (Lua path)

Mods never touch `ServerMessage` directly. `api.send(player, "ui_show", id, xml)`
queues a `ScriptRequest` during the Lua callback; after all callbacks of the
tick, `drain_script_requests` (`server/src/scripting.rs:1391`) resolves it
through `build_server_message` (`:1796-1826`), which checks the XML size
against `UI_MAX_XML_BYTES` before constructing `UiShow`. The drain is
explicitly `.before(net::flush_outgoing)` so the packet cannot be stranded
past the frame's flush (`server/src/scripting.rs:112-130`).

While the outgoing queue drains, `ui::track_open_screens`
(`server/src/ui.rs:198-240`, ordered `.after(drain_script_requests)
.before(flush_outgoing)`) watches every `OutgoingPacket` for `UiShow`/
`UiHide` and records target `PlayerId → ui_id` in `OpenScreens` (capped at
32/player, `:160-175`). This passive bookkeeping is what later lets the
server reject actions for screens it never showed that player.

### 4.3 The built-in HUD

The hotbar HUD is *not* a Lua screen. `inventory_sync::send_inventory_sync`
calls `ui::send_hud` (`server/src/ui.rs:62-106`) **only when the hotbar
actually changed**; it renders `assets/xml/hud.xml` (slot cells with
`block#`/`item#` previews) from a Rust-built `DataValue` and sends
`UiShow { id: "hud" }`, non-modal. Same pipeline, no mod code involved.

### 4.4 Receiving input: validation, then dispatch

`ui::dispatch_ui_packets` (`server/src/ui.rs:251-338`) is its own system in
`GameplaySet` — deliberately separate from `events::dispatch_incoming`,
which ignores `UiAction`/`UiDrag` entirely. Per packet it checks, in order:

1. `action == "client:close"` → dropped (the client handles it locally;
   sending it anyway means a stale/forged client, `server/src/ui.rs:276-278`).
2. `ui_id` non-empty, ≤ 64, **and currently open for this player** per
   `OpenScreens` (`validate_ids`, `:346-356`).
3. `element_id` non-empty ≤ 64; `action`/`data` ≤ 256.
4. For drags additionally: both ids well-formed, `source_id != target_id`.

Survivors become `UiActionRequested`/`UiDragRequested` messages. Everything
*semantic* — what a slot index refers to, whether a drop is legal — is
intentionally not decided here.

### 4.5 Order inside one server tick

```
net::drain_incoming (Receive)
  → events::dispatch_incoming            (movement/blocks/…; ignores UI)
  → ui::dispatch_ui_packets              (GameplaySet) → UiActionRequested
      → creative::apply_inventory_clicks (.before(forward_ui_action))
      → scripting::forward_ui_action / forward_ui_drag   (Lua on("ui_action"/"ui_drag"))
  → scripting::run_on_tick
  → scripting::drain_script_requests     (.before(flush_outgoing))
  → ui::track_open_screens               (watches the outgoing queue)
  → net::flush_outgoing (Send)
```

Two deliberate ordering guarantees live here:

- **Inventory clicks are applied in Rust before Lua re-renders.** For
  `ui_id == "inv"`, `creative::apply_inventory_clicks`
  (`server/src/creative.rs:142-210`) interprets `inventory:click`
  (parse slot/button from the token-mixed `data`, mutate the authoritative
  inventory + cursor stack) and `inventory:creative` (grab a full stack to
  the cursor), then pushes `InventorySync(Diff)`. Only afterwards does
  `forward_ui_action` refresh the Lua snapshot (`write_inv_snapshot`,
  `server/src/scripting.rs:1155-1210`) and dispatch `ui_action`, so the
  mod's handler always renders post-click state. `mods/main.lua` just
  re-sends `ui_show` with the fresh snapshot.
- **`track_open_screens` is anchored to the producer and the consumer** of
  the outgoing queue, not to transitive `GameplaySet` ordering, so
  `OpenScreens` is truthful before the next tick's validation.

## 5. Client side

### 5.1 Parser (`client/src/ui/parse.rs`)

Pure XML → AST, no Bevy types (`parse_ui`, `:158-171`). Exactly five tags:
`div`, `label`, `button`, `img`, `cursor` (`WidgetKind`, `:42-195`);
anything else is a hard `ParseError::UnknownElement`. Hard errors (bad XML,
DTD present — `allow_dtd: false`, `:162-167` — > 8 MiB, depth > 32,
> 32 768 roxmltree nodes) mean **the screen is not mounted and the previous
version stays**. Attribute problems are warnings only: unknown attributes
are logged and dropped against the `STYLE_ATTRS` allow-list (`:108-156`)
plus the behavioral attributes pulled into typed fields
(`id`, `on-click`, `on-secondary-click`/`on-right-click`, `on-pointer-enter`,
`on-pointer-leave`, `data`, `src`, `alt` — `:212-232`).

Leaf rules: `<label>` collects its text (whitespace-collapsed) and ignores
child elements; `<img>` ignores children; bare text inside `<div>`/`<button>`
becomes an implicit `<label>` child inheriting `color`/`font-size`
(`:269-293`). `<img src>` is sandboxed (`is_valid_img_src`, `:338-361`):
relative, `[A-Za-z0-9_-./]`, no empty/dot segments, `.png/.jpg/.jpeg` only —
plus the synthetic `block#ns:name` / `item#ns:name` previews (§7).

### 5.2 Styles (`client/src/ui/style.rs`)

`resolve(kind, attrs, warnings) -> ResolvedStyle` (`:178-379`) maps the
string attributes onto a Bevy `Node` plus side fields (colors, drag config,
scrollbar knobs, z-index, background image). It is the only file expected to
change when Bevy's UI style API moves. Parsers: lengths (`12`, `12px`,
`50%`, `vw`, `vh`, `auto`), CSS rect shorthand 1–4 values, colors
`#RGB(A)`/`#RRGGBB(AA)` + `transparent|white|black`. `radius` applies only
in `px`; a percentage is silently dropped (`:335-340`). Per-kind defaults:
div/cursor column, button row+centred, image `flex_shrink: 0`. The root
element's `anchor` is consumed here via `root_wrapper` (`:386-414`), which
builds the full-screen wrapper node.

> Attributes `virtual`, `item-height`, `overscan` are read by `style.rs`
> (`:372-377`) but are **not** in the parser's `STYLE_ATTRS` allow-list, so
> they never reach `style.rs` from XML — they warn as unknown and the
> defaults apply (§6.3).

### 5.3 Spawning (`client/src/ui/spawn.rs`)

`spawn_ui` (`:409-452`) creates the wrapper entity (`UiRoot`, full-screen
`Node`, `GlobalZIndex(100)`, `Pickable::IGNORE` so empty space still reaches
the world) and recursively spawns the widget tree. Every widget gets
`UiElement { ui_id, element_id }` where `element_id` is the explicit `id`
attribute or an auto structural path (`#0.2.1`, unfiltered child indices —
`<cursor>` children shift later siblings, `:546-548`). `<cursor>` subtrees
are hoisted to be direct children of the wrapper, after the screen tree,
because the custom renderer draws in child order (§7). `color`/`font-size`
inherit down the tree (`Inherited`, `:402-489`). Clickable widgets gain
`UiClickAction` + a `on_ui_click` picking observer; pointer-enter/leave and
draggable/droppable get their own components/observers (`:649-697`).

### 5.4 Events and routing (`client/src/ui/events.rs`)

Bevy picking observers (`on_ui_click`, `on_ui_pointer_enter`,
`on_ui_pointer_leave`) all start with the same gate: if the cursor is grabbed
for look-around, **no UI event fires** (`cursor_free`, `:33-38`). A routed
action then goes to exactly one of three destinations (`route`, `:40-79`):

1. **`client:close`** — handled locally (`hide`), nothing is sent. The
   server's `OpenScreens` still thinks the screen is open until a real
   `UiHide` arrives (§11).
2. **`clientui:*` screens** — `LocalUiAction`, consumed in-process by
   `client_ui::handle_actions` (main menu; never touches the network).
   Symmetrically, the client **drops any server-sent `UiShow`/`UiHide`
   whose id starts with `clientui:`** (`client/src/net.rs:166-175`), so a
   server cannot spoof the main menu.
3. **Everything else** — `ClientMessage::UiAction` on the reliable channel.

`build_action_data` (`:195-232`) prepends held modifiers/buttons as tokens
(`ctrl shift alt super left right middle`) **before** the widget's own
`data` — a ctrl+click on slot 7 reports `"ctrl left 7"`. Handlers must scan
tokens, not compare the whole string (see `parse_click` in
`server/src/creative.rs:126-140` for the canonical pattern). Oversized
action/data (> 256) is dropped client-side before sending.

### 5.5 Drag & drop (`client/src/ui/drag.rs`)

Mechanism only; authority stays on the server. `on_drag_start` (primary
button only) spawns a 40×40 ghost (`GlobalZIndex(200)`, `Pickable::IGNORE`)
and records the active drag; `on_drag_move` recentres it on the window
cursor; `on_drag_drop` — the only place a packet is sent — rejects
cross-screen drops, self-drops and group mismatches, then emits
`ClientMessage::UiDrag`. `on_drag_end` cleans up a missed drop, and
`cancel_drag_if_ui_hidden` despawns the ghost if the screen is hidden
mid-drag (`:244-254`). The client never moves an item itself.

## 6. Screen lifecycle (`client/src/ui/mod.rs`)

`UiManager` (resource, `:44-163`) owns `roots: ui_id → Entity`, the modal
set, per-screen scroll memory, and `last_xml`:

- **`show`** validates the id (≤ 64), enforces the 32-screen cap, and —
  important optimisation — **no-ops when the new XML is byte-identical to
  the mounted one** (`:108-116`): mods re-render on every forwarded click,
  so unchanged re-renders cost nothing and preserve hover/scroll/drag.
  On parse error the previous version is kept; on success the old tree is
  despawned then the new one spawned (replace semantics).
- **Modal** is exactly `modal="true"` on the root (`:129`). While any modal
  is open the cursor is released and `captures_input()` gates gameplay
  input (`gameplay_input_allowed` also requires the previous frame to have
  been allowed, so state doesn't flap, `:165-178`).
- **`escape_and_cursor`** (`:191-234`): Esc re-mounts the main menu if a
  client modal is open, closes all *remote* modals, or toggles the grab;
  when the last modal closes the cursor is re-grabbed automatically.
- **Scroll memory**: `remember_scroll`/`restore_scroll` (`:300-357`) save
  the first scroll area's offset per screen every frame and restore it on
  re-mount, so inventory re-renders don't jump to the top. Arrow keys
  scroll while a modal is open (`:272-298`).
- **Disconnect**: `hide_on_disconnect` hides all remote screens; local
  `clientui:` screens survive.

### 6.1 Scroll areas and virtualization

A widget with `overflow` scroll gains `UiScrollArea` + `ScrollPosition`;
scrollbars are spawned as rail/thumb children unless `scrollbar="false"`
(`spawn.rs:725-750`), thumbs sized/positioned every frame by
`update_scrollbar_thumbs`. Wheel input is handled by the `on_scroll`
observer. When `virtual_enabled` (default **true** via `style.rs`, since the
XML attributes can't reach it — §5.2) a scroll area also gets a
`UiVirtualList`: `update_virtual_lists` (PostUpdate, `spawn.rs:138-226`)
measures the first child (+ gap) as the item height when none is given,
computes the visible window with `compute_virtual_range` (overscan default
2), and `render_bridge::extract_ui` then only walks children inside
`[visible_start, visible_end)` (scrollbar rails always walk). This is what
keeps the ~1200-cell creative grid inside the node/extract budget.

## 7. Rendering bridge

Bevy UI does layout and text shaping; this engine does **not** use Bevy's
renderer. `UiRenderBridgePlugin` (`client/src/ui/render_bridge.rs:766-789`)
runs in `PostUpdate`, after `UiSystems::PostLayout`:

1. `sync_glyph_atlases` — uploads `bevy_text` font-atlas images as bindless
   sampled images.
2. `sync_ui_images` — uploads `<img>`/background images, at most
   **4 new images per frame** (`MAX_IMAGE_UPLOADS_PER_FRAME`); failures are
   recorded and never retried; bindless slots are never freed. Disk images
   come from the client's asset cache (`ui/` under the downloaded-asset
   directory, `img_assets.rs:24-27`), not the server tree. `block#` previews
   are rasterized on the CPU (`block_preview.rs`: 48×48 isometric cube from
   the baked model) and `item#` as a flat layer-0 icon.
3. `update_virtual_lists` — §6.1.
4. `extract_ui` — walks each `UiRoot` subtree in child order and emits
   `UiInstance` quads (background, border, image, glyphs) with Bevy's
   already-computed `CalculatedClip`, for the Vulkan `ui_pass`. Because it
   walks child order, **`z-index` has no effect** on stacking, and `<cursor>`
   overlays / drag ghost rely on being last / `GlobalZIndex` only insofar as
   the pass honours root ordering.

## 8. Local screens and dev tooling

- **Main menu** (`client_ui.rs`): two `clientui:` screens (standard / direct
  connect) mounted at Startup via synthetic `IncomingPacket`s, so they flow
  through the same `handle_ui_packets` path as remote screens. Esc from a
  client modal re-mounts the menu. Any server-sent screen reusing a
  `clientui:` id is dropped in `net::drain_incoming`.
- **Dev reload** (`dev_reload.rs`, debug builds only): F5 loads
  `assets/xml/ui.xml` from the workspace-root-relative path directly into
  `UiManager` as screen `dev` — bypasses server, network and template
  expansion entirely. Not part of the protocol.

## 9. Worked trace: the inventory screen

```
mods/main.lua: keybind inv:toggle (E) press
  → show_inv(): api.render_xml("inventory", inv_data(player_id))     [server template expand]
  → api.send(player, "ui_show", "inv", xml)                          [ScriptRequest queued]
  → drain_script_requests → build_server_message → UiShow (reliable)
  → track_open_screens: OpenScreens[player] += "inv"
  → client handle_ui_packets → UiManager::show("inv", xml)           [parse→style→spawn]
  → render_bridge draws; modal ⇒ cursor released, gameplay gated

user clicks slot_5 (ctrl+left)
  → on_ui_click → UiAction{ui_id:"inv", element_id:"slot_5", action:"inventory:click", data:"ctrl left 5"}
  → server dispatch_ui_packets (open? lengths? ✓) → UiActionRequested
  → creative::apply_inventory_clicks: Inventory::click(5, right=false) → InventorySyncDiff + send_hud
  → forward_ui_action: write_inv_snapshot (post-click!) → Lua on("ui_action", ev)
  → mods/main.lua sees inventory:click & inv open ⇒ show_inv() again
  → identical XML? no (counts changed) ⇒ full re-mount; scroll restored from memory
```

## 10. Limits (enforced on both sides)

| Limit | Value | Enforced in |
|---|---|---|
| XML payload | 8 MiB | common const; Lua `ui_show` check; client `parse_ui` |
| roxmltree nodes | 32 768 | client parser options |
| Tree depth | 32 | client parser |
| Open screens | 32 | `UiManager::show`; server `OpenScreens` cap |
| `ui_id` / `element_id` | 64 chars | client `show`; server `validate_ids` |
| `action` / `data` | 256 chars | client route; server dispatch |
| Drag ids | 64 chars | client `on_drag_drop`; server dispatch |
| `<img src>` | 128 chars, ≤ 4096 px | client sandbox / decoder |
| `block#`/`item#` name | 160 chars | client sandbox |
| Image uploads | 4 / frame | render bridge |

## 11. Known limitations (verified in code)

1. **TypeScript mods cannot drive SDUI today.** Three separate gaps:
   `render_xml(file)` renders with empty data (`ts_backend.rs:430`), so any
   `v-for`/`v-if` over data fails; `host_send(player, kind)` carries **no
   payload args** (`ts_backend.rs:857-871`), so a TS `send(.., "ui_show", ..)`
   reaches `build_server_message` without the `ui_id`/`xml` args it requires
   and is dropped with a warning; and although `ui_action`/`ui_drag`/
   `keybind_action` are declared in the TS `EVENTS` table
   (`ts_backend.rs:82-84`), **no forwarder system is registered** for them in
   `TsScriptingPlugin` (`:1841-1865`) — only join/leave/place/break/select
   are dispatched. Lua is the only working mod path for UI.
2. **Broadcast `UiShow`/`UiHide` are not tracked** by `OpenScreens`
   (`server/src/ui.rs:223-233`): actions for a broadcast-shown screen are
   rejected by validation. Every current call site targets one player.
3. **`client:close` and Esc-to-close are client-local.** The server keeps
   the screen in `OpenScreens` and the mod's own open-state (e.g.
   `IsInvOpen` in `mods/main.lua`) is not updated; a later `UiShow` for the
   same id simply re-mounts it.
4. **No incremental/diff updates.** A changed screen is a full re-parse +
   re-spawn (the byte-identical no-op in `UiManager::show` is the only
   shortcut). See `../plans/ui_incremental_update_plan.md`.
5. **Virtualization tuning attributes are unreachable from XML**
   (`virtual`/`item-height`/`overscan` filtered by the parser, §5.2): it is
   always on for scroll areas, always auto-measures item height, overscan
   is always 2.
6. **`font-weight` does not exist** (used in `assets/xml/inventory.xml`; it
   warns as unknown and does nothing), and **`on-pointer-left`** is only a
   stale doc comment for `on-pointer-leave`.
7. **Data payload is token soup** (§5.4): handlers that compare `data`
   verbatim break when modifiers are held.
8. **Bindless image/glyph slots are never freed** — a long session with many
   distinct icons accumulates GPU slots by design.
9. **Server template parser ≠ client parser strictness:** the server uses
   `roxmltree` defaults (`Document::parse`, `ui_template.rs:219`) while the
   client forbids DTDs and caps nodes/depth (§5.1). A template can expand
   fine on the server and still fail to mount on the client — in which case
   the previous screen version remains.
