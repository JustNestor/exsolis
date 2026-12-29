# 0005 - IMessage: Unified Interceptable Message Infra

- Status: proposed
- Date: 2026-12-29
- Related: ADR-0002 (stateless TS mods / ECS-only API), ADR-0003 (TS message interception), ADR-0004 (TS engine message bridge), documentation/specs/imessage/spec.md, exsolis-1yq (generated TS declarations consolidation)

## Context

ADR-0003 introduced TS-side interception for engine request messages with a generic Rust `InterceptInbox/Context` and a hardcoded TS bridge (`ENGINE_INTERCEPT_BRIDGES`) for three engine messages (`Place/Break/UseBlockRequested`). This proved the model (priority-ordered intercept phase before engine default, monotonic Pass/Handled/Canceled, mutable context + attachments), but it does not scale:

- Adding an interceptable engine message requires manual wiring across layers (message type, inbox/resources, schedule phase, default-handler ordering, TS bridge vtable/codec/schema/registration).
- Rust interception handlers and TS interception are split across two mechanisms (Rust callback registry vs TS runtime bridge), with different ergonomics.
- Engine defaults manually read inbox and check `is_pass()`.
- TS type/bridge declarations are partly manual / split.

We want every server/mod message to be interceptable with one coherent model, while keeping the ADR-0002/0003 invariants (deterministic, stateless TS, no gameplay in engine plumbing).

## Decision

1. **`#[derive(IMessage)]` replaces `#[derive(Message)]` on server/mod messages.**
   - `IMessage` is our own message trait/infra inspired by Bevy messages, not Bevy `Message` compatible.
   - Derive generates message metadata plus TS-facing schema/codec/layout information embedded in the binary.
   - Scope now: server and mod messages; client not included.

2. **Every server/mod-registered message is interceptable.**
   - `app.add_imessage::<M>()` replaces `add_message::<M>()` and installs message storage/inbox/dispatch resources.
   - Dispatch wiring is explicit (builder/set API, e.g. `add_imessage_in_set`/builder), not hidden default ordering.
   - No same-pass reentrancy: `IMessageWriter<M>` enqueues to a pending outbox drained at dispatch point.

3. **Interceptors are real systems; Rust and TS use different execution bridges with the same contract.**
   - `add_imessage::<M>()` installs one dispatch system for `M` at the declared schedule point.
   - The Rust dispatcher drains pending writes into message contexts, then runs Rust-registered interceptor systems for that message in priority order.
   - Non-Final interceptors run in deterministic order. For Rust dispatcher systems this is `(priority, registration order)`. `Final` runs after non-Final; multiple `Final` handlers are allowed and their relative order is not guaranteed.
   - TS engine-message interceptors currently run in a global TS bridge window (`ts_tick_system`): engine inboxes are staged, TS update systems run in global deterministic order `(priority, mod_name, declaration_order)`, and resulting status/payload updates are applied back to message records. This preserves the same status/payload semantics but is not per-message Rust dispatcher registration.
   - Interceptors are full systems in their runtime (`Query/Res/ResMut/Commands/World` for Rust systems; TS ECS/runtime host access for TS systems).

4. **Priority is carried by `IMessageReader<M, P>` type signature.**
   - Rust: `fn sys(msgs: IMessageReader<MyMsg, Early>, q: Query<...>)`.
   - Rust default priority is `Final` (`IMessageReader<M>` = `IMessageReader<M, Final>`) by intentional choice.
   - TS default priority is `Normal` by intentional choice.
   - `IMessageReader<M, Final>` yields only `Pass` records. Non-Final readers yield all records (including Handled/Canceled). Final can read attachments/context.
   - `app.add_imessage_system(sys)` infers message type and priority from the system signature; no redundant interceptor registration args.

5. **Context-first interception API.**
   - Reader yields mutable context items (not raw payload only).
   - Context API: `mutate()` (explicit mutable access + audit mark), `set_status(Pass|Handled|Canceled)` (monotonic), typed `attach/get/has<T>()`, payload access.
   - Engine default behavior is modeled as `Final` interceptor(s); no special default-handler API.

6. **TS signature-first registration, generated declarations.**
   - TS uses matching names: `IMessageReader<M, P>`, `IMessageWriter<M>`, typed `Priority`/status values (`Early`, not `"Early"`).
   - No manifest intercept registration. Exported TS systems are discovered; compiler infers message/priority from function signature.
   - Engine Rust messages: derive embeds type info in binary; server startup writes/updates `exsolis.d.ts` in the mod directory (single generated declarations file). No manual TS message type declarations for engine messages.
   - Mod-declared TS messages are TS-only for now.

## Consequences

- Positive:
  - One interception model for Rust and TS server/mod messages.
  - Removes hardcoded per-message bridge/wiring boilerplate.
  - Makes engine default gating (`Final` sees only `Pass`) explicit in signatures.
  - Keeps deterministic intercept semantics and context/audit/attachments.

- Negative / tradeoffs:
  - Intentional Rust/TS default-priority asymmetry (Final vs Normal) must be documented clearly.
  - Dispatcher-run systems are a custom execution model (not plain independent Bevy event listeners).
  - Replacing all server `Message` usages is a mechanical but wide migration (22 types / 134 usages at proposal time).
  - Startup-generated `exsolis.d.ts` requires stable type metadata emission and careful file ownership.

- Follow-up:
  - Consolidate generated TS declarations into a single startup-written `exsolis.d.ts` (exsolis-1yq).
  - Migrate server messages/default handlers to IMessage/Final.
  - Define TS type representation for Priority generic/typed param and reader/writer stdlib signatures.
