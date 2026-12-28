# TS ECS-Only Mod API

- Status: draft
- Beads: exsolis-cp0 (related: DWARF removal); implementation beads TBD
- Date: 2026-12-28

## Problem

TS modding currently exposes a hybrid API: legacy event callbacks and host globals (`on_*`, `row_*`, `get_block/set_block/player_*`) coexist with a partial ECS system API (`Query/Res/Mut/Commands/World`). This creates two execution models, unclear state ownership, and makes it easy for mod state/logic to bypass ECS.

We need a single, explicit, ECS-only mod API where mod code is stateless and all persistent state lives in ECS.

## Goals

- Make TS mods stateless: no module top-level runtime state.
- Make ECS system signatures the only mod gameplay entrypoint.
- Provide a complete-enough ECS API for real mods (query/mutate/spawn/events/resources).
- Keep engine/mod boundary: engine exposes generic primitives; gameplay rules stay in mods/scripts.

## Non-goals

- Adding gameplay mechanics in Rust engine code.
- Reintroducing Lua.
- Supporting full TypeScript language/runtime semantics.
- Backward compatibility for legacy mod API after migration window.

## Constraints / invariants

- **No top-level `let`/`const` runtime state in mods.** Module scope may contain type/import/export declarations only (and other compile-time constructs allowed by tesjit), not persistent runtime values.
- **Mods are stateless between/through systems except ECS state.** Any state that survives a call must be stored in ECS components/resources (or engine-owned world state exposed via ECS).
- **Single execution model:** ECS systems scheduled by engine; no primary callback/global-state API.
- **Change detection stays honest:** `World.get` is read-only; mutations go through `Mut<T>` query terms or `Commands`.
- **Engine boundary:** no gameplay-specific shortcuts in `server/src`/`client/src`/`common/src` Rust; expose generic capabilities.
- **TS-first:** new mod API work targets tesjit/TS pipeline.

## Proposed design

### User-facing behavior / API

#### Module shape
```ts
import type { PlayerPosition, PlayerLook } from "./exsolis.generated";

export function move_players(
  q: Query<[Entity, Mut<PlayerPosition>, PlayerLook]>,
  time: Res<Time>,
): void {
  for (const [e, pos, look] of q) {
    // mutate pos; no module globals
  }
}

export default {
  update: [move_players],
};
```

Rules:
- top-level `let`/`const` -> compile error.
- only ECS-typed system params are allowed for scheduled systems.
- `on_tick`/legacy `on_*` handlers are migration shims only, then removed.

#### System parameters (target)
- `Query<Row, Filter?>` where row is component, `Entity`, `Mut<T>`, or tuple.
- Filters: `With<T>`, `Without<T>`, `Added<T>`, `Changed<T>`.
- `Res<T>` / `ResMut<T>` (or existing `Mut<T>` resource param convention; pick one and standardize).
- `Commands` for structural changes.
- `World` read-only handle (`get<T>(entity)` only).
- `Events<T>` / `Messages<T>` reader/writer params for engine/mod messages (replaces `on_*` callbacks).

#### Commands (target MVP)
- Existing: `spawn(...)`.
- Add: `despawn(entity)`, `insert(entity, component)`, `remove<T>(entity)`.
- Apply point remains deterministic (after system pass / command flush point).

#### Events/messages
Engine emits typed messages into ECS-visible queues/resources:
- `PlayerJoined { id }`
- `PlayerLeft { id }`
- `BlockPlaced { id, x, y, z, block }`
- `BlockBroken { id, x, y, z, block }`
- `UiAction { player_id, screen, action, payload }` (generic)

Mods consume these via ECS params, not callback exports.

Explicit removals (not part of ECS target API): `CreativeGiveRequested` and `SelectHotbarRequested` are removed; no equivalent legacy request/message should be carried forward.

#### Component/resource declarations
- Engine components/resources are generated into `exsolis.generated.d.ts`.
- Mod-defined components/resources are declared by explicit TS schema/manifest (no DWARF). Compiler validates layout/hash; host registers layouts before system compilation.
- Cross-mod type imports (`import type`) remain allowed only for registered component layouts.

### Internal design

1. **Single ECS runtime path**
   - Remove/retire split between frame/demo `invoke_update_systems` packing and linked `QuerySystem` execution.
   - One system linker/executor over real Bevy world state for all scheduled TS systems.

2. **Compiler checks**
   - Reject top-level runtime state declarations.
   - Validate system param kinds/layouts/conflicting access.
   - Keep layout-hash checks for components/resources.

3. **Schema/metadata**
   - Replace `tesjit_dwarf`/DWARF lookup in TS ECS registration with explicit schema/manifest or generated metadata (see exsolis-cp0).
   - Generate `.d.ts` from registered schemas.

4. **Engine capability resources**
   - Expose narrow generic capabilities as resources/command queues (UI, keybind registration, logging/debug) where needed.
   - Keep gameplay semantics out of Rust.

### Compatibility / migration

Phase 1 (introduce):
- Document ECS-only direction; mark legacy host functions/callbacks deprecated in `mods/exsolis.d.ts`.
- Add compile-time lint/error for top-level `let/const`.
- Support named scheduled systems with ECS params.

Phase 2 (migrate mods):
- Rewrite `mods/ts/example.ts`, `typed_rows.ts`, `component_access.ts`, `phase2_smoke.ts`, `player_inventory.ts`, `fly.ts` to ECS systems/resources/messages.
- Provide message/resource replacements for player/block/ui flows.

Phase 3 (remove legacy):
- Remove `row_*`/`query_players`/callback-primary API and old execution path.
- Delete DWARF-based component layout extraction path.

## Acceptance criteria

- [ ] Tesjit rejects top-level runtime `let`/`const` in mod modules with clear diagnostics.
- [ ] TS mods can register/run named systems via schedule export with ECS params (not only legacy `on_tick`).
- [ ] Engine gameplay-facing events used by mods are consumable as ECS messages/events.
- [ ] Commands support at least `spawn/despawn/insert/remove` (or documented staged equivalent) with deterministic apply.
- [ ] Legacy callback/row host API is removed or disabled by default after mod migration.
- [ ] No gameplay mechanics added to engine Rust; new primitives are generic ECS/script/UI plumbing.
- [ ] Existing migrated mods have no module-global runtime state.

## Risks / open questions

- Which message API shape fits tesjit best: `Events<T>` param sugar vs `Res<Messages<T>>`?
- How to represent optional query terms ergonomically in current TS subset.
- Resource mutability naming (`Mut<T>` vs `ResMut<T>`) should be standardized.
- Hot-reload semantics for mod-defined component/resource schemas need a deterministic policy.
- UI/keybind are engine capabilities; decide whether they stay host calls behind a capability handle or become command queues.

## ADRs / related docs

- ADR: `documentation/adr/0002-stateless-ts-mods-ecs-only-api.md`
- ADR: `documentation/adr/0003-ts-message-interception.md`
- Spec: `documentation/specs/ts-message-interception/spec.md`
- `documentation/specs/README.md`
- `docs/agents/domain.md`
- Beads: `exsolis-cp0` (DWARF analyzer removal)
