# 0003 - TS Message Interception and Typed Messaging

- Status: proposed
- Date: 2026-12-28
- Related: ADR-0002 (stateless TS mods / ECS-only API), exsolis-zyy (closures backlog). Superseded by ADR-0005 / `documentation/specs/imessage/spec.md`.

## Context

Engine request/intent flows are currently Bevy messages consumed directly by Rust systems (e.g. `PlaceBlockRequested` -> `handle_place_block`), while TS mods get post-fact hooks (`on_place_block`). Mods cannot cancel or take over engine handling before default logic runs. As TS modding moves to ECS-only/stateless API (ADR-0002), we need a generic, deterministic mechanism for mods to observe/intercept engine messages and for mods to define their own typed messages.

## Decision

1. **Generic interceptable message stream (phased rollout).**
   - Model is generic for any registered engine/mod message type.
   - Initial scope: client intent/request messages (Place/Break/Use/Keybind/CreativeGive removal context, etc.), extensible to other registered domain messages.

2. **Two-phase dispatch (no reader/writer race).**
   - Phase A (`intercept`): message systems run in priority order over mutable message contexts.
   - Phase B (`handle`/default): after intercept pass completes, engine default handlers (and normal message consumers) observe final contexts. Engine default action executes only when status is `Pass`.
   - This is not a plain shared `MessageReader` race.

3. **One message-system model.**
   - No separate “interceptor system” kind. A message system is an ECS system that reads `MessageReader<T>` (and may use `MessageWriter<T>`, `World` read-only, `Query/Res/Commands` as allowed by ECS API).
   - Interception priority is metadata/config, not a different system signature.

4. **Priority and registration.**
   - Priority enum: `Priority.First`, `Priority.Early`, `Priority.Normal`, `Priority.Late`, `Priority.Last`.
   - Default priority is `Priority.Normal`.
   - If a system reads an interceptable message type with no explicit intercept config for that type, it is auto-registered as interceptor with `Priority.Normal`.
   - Explicit config is per message type:
     ```ts
     export default {
       intercept: [
         { system: my_system, message: "PlaceBlockRequested", priority: Priority.Early },
       ],
     };
     ```
   - `message` is required when an explicit intercept entry is declared (typed string literal at authoring; compiler validates/transforms). A system may have multiple entries for different message types.

5. **Deterministic order and monotonic status.**
   - Evaluation order: `(priority, mod_id, declaration_order)`.
   - Status enum: `MessageStatus.Pass`, `MessageStatus.Handled`, `MessageStatus.Canceled` (default `Pass`).
   - Transitions are monotonic: `Pass -> Handled` or `Pass -> Canceled`; terminal thereafter.
   - `Handled`/`Canceled` prevent engine default action; `Handled` means mod took responsibility, `Canceled` means denied/rejected. Message remains visible to later systems with final status.

6. **Mutable message context (explicit, auditable).**
   - Batch API: `MessageReader<T>` iterates message contexts.
   - Mutation is explicit: `ev.mutate()` returns mutable payload access and records audit mark (mod/priority/type).
   - Status is explicit: `ev.set_status(MessageStatus.Handled)`.
   - Attachments are typed keyed slots scoped to message lifetime: `ev.attach<T>(value)`, `ev.get<T>()`, `ev.has<T>()`; same-type attach overwrites.

7. **Custom mod messages.**
   - Mods may declare/register message types via manifest: `messages: [DamageMsg]`.
   - Compiler validates payload schema/layout and transforms declarations/enums/config to engine-understandable form.
   - `MessageWriter<T>` emits messages; emitted messages are queued for next dispatch/tick (no same-pass re-entrancy loop).

8. **Engine boundary.**
   - Engine default handlers are Rust final consumers after `Priority.Last` for engine-owned messages; they act only on `Pass`.
   - For mod-only messages there is no engine default action; status is a mod cooperation contract.
   - No gameplay logic in Rust; interception/messaging is generic plumbing.

## Alternatives considered

- **Keep post-fact hooks (`on_place_block`) only** - why not: cannot prevent default engine action.
- **Plain Bevy MessageReader/Writer shared by interceptors and engine** - why not: no ordering/phase guarantee; interceptors could run after engine.
- **Immutable messages** - why not: prevents legitimate normalization/enrichment; rejected in favor of explicit mutable+audit model.
- **Separate interceptor system kind** - why not: unnecessary complexity; one message-system model with priority metadata is simpler.

## Consequences

- Positive:
  - Deterministic pre-default interception for engine and mod messages.
  - Fits ADR-0002 stateless ECS-only model.
  - Typed mod-to-mod and engine-to-mod messaging foundation.

- Negative / tradeoffs:
  - Requires compiler/runtime support in tesjit (enums/config transform, message schemas, audit/mutation APIs).
  - Two-phase dispatch adds scheduling complexity.
  - Auto-normal registration means message-reading systems participate in intercept phase by default.

- Follow-up:
  - Implement `documentation/specs/imessage/spec.md` (superseding ts-message-interception).
  - Define exact wire/runtime representation for enums and message schemas.
  - Add closures later only as ergonomics (exsolis-zyy), not required.
