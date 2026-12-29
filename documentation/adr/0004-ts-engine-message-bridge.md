# 0004 - Explicit Schemas for TS Engine Messages

- Status: accepted
- Date: 2026-12-29
- Related: `documentation/specs/ts-engine-message-types/spec.md`, ADR-0003,
  `exsolis-ry6`, `exsolis-e7i`

## Context

TS mods currently redeclare request interfaces that mirror private server POD
structs. The server also keeps a manual registry with per-message staging and
apply functions. That duplicates layouts and makes it easy to lose fields or
inter-mod state. A Bevy `Message` derive only provides ECS message behavior; it
does not guarantee a stable, safe TS memory layout, particularly for strings,
collections, enums, or nested Rust types.

## Decision

1. **Engine message exposure is explicit.** A Bevy message must also provide a
   TS schema and codec before it is exposed to TS. Fixed-layout payloads may
   derive the schema; non-POD fields require explicit conversion.
2. **Use one generic bridge path.** A registered message type supplies its
   schema and encode/apply behavior. Shared bridge code handles staging,
   dispatch, and result application instead of a bespoke stage/apply pair per
   message.
3. **Imports are type-only and registry-backed.** Engine message schemas are
   imported from `"exsolis"` and mod exports through deterministic
   `import type` resolution. Imported names bind to the registered schema;
   runtime module loading is not added.
4. **Do not auto-expose every Bevy message.** This avoids assuming arbitrary
   Rust layouts are safe and avoids making internal engine messages public by
   accident.
5. **Interceptors share one logical context.** TS systems across mods run in
   declared global order and each sees prior payload changes. The first
   terminal status is monotonic, and an unrelated mod cannot hide a later
   cancellation.

## Consequences

- New interceptable messages need an explicit TS schema/codec, but do not need
  custom scheduler or staging logic.
- The TS-visible representation can differ from the Rust struct and can
  convert values such as strings or enums explicitly.
- Generated declarations and compiler imports must use the same registered
  schemas to prevent stale or duplicate author-maintained interfaces.
- Existing local TS interfaces for mod-owned messages remain supported.
- Only TS-registered messages are exposed; `#[derive(Message)]` alone does not
  make a message interceptable.
