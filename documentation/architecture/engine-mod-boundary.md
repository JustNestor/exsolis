# Engine / Mod Boundary (Non-Negotiable)

Status: active principle (2026-04-24)

## Principle

Exsolis engine code (`client/`, `server/`, `common/`, engine crates) provides:

- SDUI rendering/transport primitives (mount/patch/hide, input routing, layout/widgets).
- Scripting runtime and host APIs.
- Very limited, generic game primitives (network/session/chunk/block/world plumbing, generic data containers/components, events).

Exsolis engine code must **not** own game mechanics or game-specific UI flows.

Game mechanics and game UI belong to mods/scripts (TS mods are the canonical direction; see Lua removal note below). Examples of game mechanics that must live in mods, not in `.rs`:

- Creative inventory/catalog UI and behavior.
- Player inventory screen flow, slot click rules, hotbar HUD presentation/behavior.
- Crafting, quests, skill trees, item rules, mode-specific gameplay loops.

If a feature answers "how this game plays", it belongs to a mod. If it answers "how any mod can safely render UI / run scripts / sync generic state", it may belong to engine.

## Allowed engine primitives (examples)

- Generic inventory/container data model and generic mutation/sync primitives, when they are reusable and not tied to a specific game screen/flow.
- Keybind registration/dispatch, UI event delivery, action/drag routing.
- SDUI protocol/runtime, widget evaluation, render bridge.
- Block/chunk/entity/world/net infrastructure.

## Forbidden in engine `.rs` (examples)

- Hardcoded screen IDs/flows like `inv`/HUD as game UX ownership.
- Creative catalog assembly, creative give UX rules, inventory click gameplay rules.
- Mod/game-specific keybind behavior beyond dispatching to scripts.
- "Temporary" gameplay shortcuts in Rust; add/extend a mod API instead.

## Current known violations (to migrate)

- `server/src/creative.rs` — owns inventory screen mount/refresh, creative catalog, click/give flow, inv keybind behavior. Should be removed/migrated to mod.
- `server/src/ui.rs` — contains hardcoded HUD sync/state for hotbar (`sync_hud`, `hud_state`).
- `server/src/inventory_sync.rs` + `server/src/main.rs` wiring mixes protocol sync with game-specific HUD/UI behavior.
- `mods/player_inventory.lua` exists but is only partial; canonical mod implementation should move to TS.

## Lua removal plan (next-session visible)

Decision: **remove Lua from the project**.

- TS is the canonical scripting/mod language.
- Do not add new Lua gameplay/mod code.
- Migration plan: port remaining Lua mods (`mods/*.lua`) to TS mods, migrate runtime/API/tests/docs, then delete Lua runtime integration and Lua assets.
- Track execution in Beads (see bead created for Lua removal plan).

## Documentation rule

When planning a feature, explicitly classify it as **engine primitive** or **mod game mechanic**. If unclear, default to mod/API extension and record the decision in spec/ADR.

## Default mods / API layering

- It is acceptable for the server distribution to ship with **default mods** that provide base gameplay APIs/building blocks.
- Building a game on top of default mods is an accepted model.
- Default mods are still mods: engine must not hardcode their mechanics; engine provides generic primitives and mod APIs.

## Direction: mod-owned gameplay surface

- Block placement, item use, item animations, FX/shaders, sounds/feedback, and similar gameplay reactions should be **mod-controlled**, not hardcoded engine/client mechanics.
- Preferred model: engine exposes generic primitives/events (input intents, authoritative world/container mutations, animation/shader/UI hooks). Mods express gameplay reactions as **SDUI state changes** and/or **animation/shader/effect triggers**.
- Avoid client-server "magic" mechanic messages that encode a specific gameplay mechanic in the client (e.g. "play inventory-open mechanic", "do hardcoded place-item animation"). Prefer generic mod-controlled outputs.
- Client should report input intents (keys/wheel/actions) to server/mod; server/mod decides meaning.
- Default server distribution may ship default mods that provide base gameplay APIs/building blocks; games can be built on top of those mods, but mechanics still live in mods, not engine.
- Optional future: declarative client-prediction rules for mod-defined actions (backlog).
