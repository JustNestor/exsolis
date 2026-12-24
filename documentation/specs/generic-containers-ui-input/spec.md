# Spec: Generic Containers, Mod-Owned UI/Input

Status: planned (direction approved 2026-04-24)

## Context

Inventory/creative/hotbar UI flow was moved to TS mod (exsolis-4o2.5), but engine still owns inventory-specific concepts:
- fixed `Inventory` model (36 slots, 0..9 hotbar, selected slot, click semantics) in `common/src/inventory.rs` and server components;
- hotbar-specific wire messages (`InventorySync`/`InventorySyncDiff`, `SelectHotbar`) in `common/src/lib.rs`, `server/src/inventory_sync.rs`, `client/src/streaming.rs`;
- client hardcodes hotbar selection input and selected item for placement (`client/src/interaction.rs`);
- TS host APIs expose inventory-shaped primitives (`inventory_slot_*`, `inventory_click`, `select_hotbar_slot`, etc.).

This prevents modders from freely adding slots/tabs/equipment/crafting/hotbar variants without engine changes.

## Decisions (approved)

- Engine provides **generic authoritative containers/item stacks + generic replication + generic UI primitives**.
- Inventory/hotbar/equipment/crafting are **mod schemas/flows** on top of containers.
- **Step C (wire direction):** client receives generic UI/state changes (SDUI/replicated UI state), not hotbar-slot-specific messages. Server receives client input intents (wheel/number key/action) as generic input events; mod decides meaning.
- Default server/mod pack may ship with default mods that provide base "API"/gameplay building blocks; building games on top of default mods is an accepted model.
- Block placement/item use (including animations/shaders/FX) should move to mod-controlled behavior (UI/animation/shader/event), not hardcoded client mechanics.
- Add optional declarative client-prediction rules (backlog).

## Target model

### Engine primitives
- Generic `Container`/`ItemStack` storage: container id, slot count, get/set/swap/move/split/merge/transfer.
- Generic replicated container state/patch messages (`container_id`, changed slots/snapshot), not hotbar-only.
- Generic input intents from client: keybind actions, number keys, scroll/wheel delta, pointer actions; no `SelectHotbar` semantic message.
- Generic selected/active item query hook for interaction primitives, but selection meaning owned by mod/container schema.
- Server-authoritative mutations; mods request mutations through generic APIs.

### Mod responsibilities
- Define player containers/layout (main/hotbar/equipment/crafting/backpack tabs).
- Define HUD/inventory screens and mapping from container state to SDUI.
- Define meaning of number keys/wheel/clicks/drag.
- Define gameplay behavior for use/place/item animations as mod-driven UI/animation/shader/event flow.

## Migration phases

- **A.** Introduce generic container model/API alongside current inventory; TS mod uses generic API.
- **B.** Generic container snapshot/patch replication + mod-driven HUD consumes it; remove hotbar-specific UI assumptions.
- **C.** Replace hotbar-specific wire/input: remove `InventorySync*`/`SelectHotbar` semantics; client sends generic input intents (number/wheel) and receives generic UI/container patches.
- **D.** Move click/stacking/selection rules to mod where safe; engine keeps primitive safe operations and authority checks.
- **E.** Move block place/item use/animations/FX hooks to mod-controlled behavior.

## Backlog (explicit)

- Block placement, item use, item animations, FX/shaders as mod area (not hardcoded client mechanics).
- Optional declarative client-prediction rules for mod-defined actions.

## Acceptance direction

- Modder can add/remove slots/tabs/containers by changing mod + container schema, not engine.
- No hotbar-specific wire message required for UI update; generic UI/container patch used.
- Client reports input intents; server/mod interprets.
