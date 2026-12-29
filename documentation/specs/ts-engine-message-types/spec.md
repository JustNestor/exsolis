# Typed Engine Messages for TS Mods

- Status: done
- Date: 2026-12-29
- Beads: exsolis-ry6, exsolis-e7i

## Problem

TS mods currently redeclare engine request payload interfaces to match private
POD bridge structs. The server bridge is a hand-maintained list of message
names and per-message stage/apply functions. This duplicates schemas, makes
messages with non-POD fields lossy, and means one mod can accidentally hide
another mod's cancellation or mutation.

## Goals

- Import engine-provided message types rather than duplicating their layout in
  each mod.
- Allow a message to be exposed to TS through an explicit schema and codec,
  while keeping engine-owned Rust message types as the source of truth.
- Make registered engine messages extensible without adding separate dispatch
  plumbing for every message.
- Preserve the interception contract across mods: global priority order,
  shared mutations, and monotonic terminal status.
- Keep type imports compile-time-only and validate their layouts against the
  registered schema.

## Non-goals

- Automatically exposing every Bevy `Message` to mods.
- Treating arbitrary Rust memory, pointers, `String`, or `Vec` as a TS payload.
- Changing network or save formats.

## Contract

### Typed imports

- Engine message schemas are imported with `import type` from the engine
  module, for example:

  ```ts
  import type { PlaceBlockRequested } from "exsolis";
  ```

- Cross-mod imports remain type-only and resolve deterministically through
  registered mod exports. Existing component imports remain supported; a
  registered mod message schema can also be imported by its exported name.
- The import binds the imported name to the authoritative registered layout.
  Missing, duplicate, or incompatible schemas produce a compile diagnostic;
  mods do not provide shadow interfaces for engine-owned messages.

### Engine message bridge

- `Message` derive alone does not define a safe or stable TypeScript ABI.
  A message is available to mods only when it also has an explicit TS schema
  and codec implementation.
- Fixed-layout payloads may use a derive for their schema/codec. Messages with
  strings, enums, nested engine types, or other non-POD fields use an explicit
  codec; their TS view must not expose Rust implementation details.
- A generic bridge owns staging, dispatch, and result application. Adding a
  message supplies its message type, schema, and codec rather than a new pair
  of per-message stage/apply implementations.
- Generated declarations and compiler imports use the same schema metadata.
  The compiler checks the imported struct layout against the registered type.
- Every mutable payload field in the registered TS view round-trips back to
  the engine message. Unsupported fields must be rejected or intentionally
  omitted with a documented immutable view; they must never be silently
  dropped when a message claims to be mutable.

### Multi-mod dispatch

- Each engine message is a shared logical context across all intercepting mods.
- Systems execute in `(priority, mod_id, declaration_order)` order.
- Each system sees mutations made by earlier systems in that order.
- Status starts at `Pass`; the first terminal status (`Handled` or `Canceled`)
  remains terminal across later systems and is respected by the default
  handler.
- An unrelated loaded mod with no reader for that message cannot mask another
  mod's result.

## Acceptance criteria

- [x] `spawn_protect.ts` imports Place/Break request types and declares no local
  duplicate POD interfaces.
- [x] Placing and breaking in protected coordinates is canceled by the
  `spawn_protect` mod even when unrelated mods load before it.
- [x] A later interceptor sees the payload mutation of an earlier interceptor,
  and the final applied payload contains both sequential changes.
- [x] Engine message layouts are generated/registered once and imported by
  name; missing or incompatible imports fail compilation clearly.
- [x] A second engine message can be exposed by implementing/deriving its
  schema and codec, without writing separate staging and apply functions.
- [x] A bridged message with a non-POD field round-trips that field through an
  explicit codec.
- [x] Cross-mod `import type` resolution remains deterministic and reports
  unknown exported types.
- [x] Targeted server and tesjit tests pass; perform a server integration check
  for same-tick cancellation before default handling.

## Related decisions

- `documentation/adr/0003-ts-message-interception.md`
- `documentation/adr/0004-ts-engine-message-bridge.md`
- `documentation/specs/ts-ecs-api/spec.md`
