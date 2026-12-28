# 0002 - Stateless TS Mods and ECS-Only Mod API

- Status: proposed
- Date: 2026-12-28
- Related: exsolis-cp0 (DWARF removal backlog), mods/ts/*, server/src/ts_backend.rs, server/src/ts_ecs.rs, crates/tesjit/*

## Context

Exsolis mods are written in TypeScript (tesjit JIT, TS-first direction; Lua runtime removed). The current TS mod surface is hybrid:

- legacy host-function/callback API (`on_tick/on_*`, `get_block/set_block/player_*`, `query_players/row_get_*`),
- partial ECS API (`Query/Mut/Res/Commands/World/Entity`, Added/Changed/With/Without, `commands.spawn`, `world.get`) wired through tesjit + server ECS bridge.

The hybrid model makes state ownership unclear, encourages gameplay logic through ad-hoc host globals, and creates two execution paths. It also conflicts with the engine/mod boundary: engine provides generic SDUI + scripting + ECS/net/world plumbing; gameplay/mod behavior belongs to mods/scripts.

## Decision

1. **Mods are stateless code units.**
   - No top-level mutable or immutable runtime state in TS mods (`let`/`const` at module top level is disallowed).
   - No hidden module-global mutable caches as gameplay state.
   - Any persistent or cross-tick state must live in ECS: components or resources.

2. **Mod API transitions to ECS-only.**
   - Systems are the only gameplay entrypoint. Systems declare explicit ECS parameters (`Query`, `Res/ResMut`, `Commands`, `World` read-only, and future `Events/Messages` params).
   - World reads/mutations happen through ECS access only: query iteration, `World.get` (read-only), and `Commands` (structural changes).
   - Engine events (join/leave/input/block/UI actions) are exposed as ECS messages/events, not ad-hoc `on_*` callbacks as the primary API.
   - Host functions remain only as narrow engine capabilities/resources where a value is not world state (e.g. logging/debug, UI capability bridge during migration), not as gameplay state channels.

3. **TS is the canonical mod language/runtime direction.**
   - No Lua runtime reintroduction.
   - New mod-facing capabilities are added as generic ECS/script primitives, not game-mechanic shortcuts in Rust.

## Alternatives considered

- **Keep hybrid API (callbacks + host globals + partial ECS)** - why not: preserves ambiguity, duplicate execution paths, and makes mod behavior hard to reason/test; encourages state outside ECS.
- **Allow top-level `const` for config but not `let`** - why not: still creates module state/lifecycle semantics and hidden coupling; config should be explicit data (resource/component/manifest), not executable module memory.
- **Expose more host functions for convenience** - why not: bypasses ECS visibility/scheduling/change detection and erodes engine/mod boundary.

## Consequences

- Positive:
  - Deterministic mental model: system inputs/outputs are visible in signature.
  - Better hot-reload/reproducibility: no hidden TS module state to preserve incorrectly.
  - Cleaner engine/mod boundary and easier multi-mod composition.
  - Easier testing/profiling: state is inspectable in ECS.

- Negative / tradeoffs:
  - Requires migration of existing TS mods (`example.ts`, `typed_rows.ts`, `player_inventory.ts`, etc.).
  - Needs compiler/runtime work (module-level restrictions, system registration, events/messages, commands expansion).
  - Some ergonomic helpers may feel verbose until ECS APIs mature.

- Follow-up:
  - Implement spec `documentation/specs/ts-ecs-api/spec.md`.
  - Unify ECS execution path (remove frame/demo split; keep one linked ECS system runner).
  - Replace DWARF-based layout extraction with explicit TS schema/manifest metadata (exsolis-cp0).
  - Add compile-time diagnostics for forbidden top-level runtime state.
