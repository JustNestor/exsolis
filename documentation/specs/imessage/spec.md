# IMessage Unified Interceptable Messages

- Status: draft (proposal confirmed in chat, 2026-12-29)
- Beads: exsolis-1yq (generated TS declarations consolidation/check)
- Date: 2026-12-29

## Problem

Current interception is a partial bridge: only `PlaceBlockRequested`, `BreakBlockRequested`, and `UseBlockRequested` are interceptable through a hardcoded `EngineInterceptBridge` list and manual schedule wiring (`server/src/ts_backend.rs`, `server/src/interaction.rs`). Rust intercept handlers and TS intercept handlers use different mechanisms. Default handlers manually read `InterceptInbox<M>` and skip non-`Pass`. Engine/mod message types still use Bevy `#[derive(Message)]` and manual TS schema/bridge code.

This makes interception non-scalable and inconsistent as we add messages/mod APIs.

## Goals

- Replace server `#[derive(Message)]` with `#[derive(IMessage)]` for server/mod messages.
- Make every server/mod-registered message interceptable by default.
- Provide one interception model for Rust and TS (same concepts: priority, context, status, attachments).
- Make engine default actions explicit `Final` interceptors that only see `Pass`.
- Infer interceptor registration from system signature (`IMessageReader<M, P>`), no redundant priority/message registration args.
- Generate TS message/type declarations from Rust binary metadata on server startup (single `exsolis.d.ts`).

## Non-goals

- Client-side message interception (for now).
- Bevy `Message` compatibility layer.
- Same-pass reentrant message dispatch.
- Sandboxing interceptors from world access (they are real systems).
- Making mod-declared TS messages visible to Rust in this phase (TS-only for now).

## Constraints / invariants

- No same-pass reentrancy: `IMessageWriter<M>` enqueues; dispatch drains pending outbox at dispatch point.
- Deterministic non-Final ordering: `(priority, registration_order)` (plus mod identity for TS as applicable).
- `Final` runs after non-Final. Multiple `Final` handlers allowed; relative order among `Final` handlers is not guaranteed.
- `MessageStatus` is monotonic: `Pass -> Handled|Canceled` only.
- `IMessageReader<M, Final>` sees only `Pass` records. Non-Final readers see all records.
- `mutate()` is explicit and records audit mark.
- Interceptors are full Bevy systems executed by dispatcher (Query/Res/Commands/World allowed).

## Confirmed decisions

1. **Scope:** server + mod messages; every message registered in server or mod is interceptable. Client later.
2. **Macro/infra:** `#[derive(IMessage)]` replaces `#[derive(Message)]` in server. Own infra inspired by Bevy messages, not Bevy `Message` compatible.
3. **Registration/wiring:** `app.add_imessage::<M>()` replaces `add_message::<M>()`. Dispatch placement is explicit via builder/set API (e.g. `add_imessage_in_set`/builder), no hidden ordering.
4. **Dispatch model:** one dispatch system per message type, installed by `add_imessage`. It drains pending writes into contexts and executes Rust-registered interceptor systems for that message in priority order. TS engine-message interception currently uses a global TS bridge window (stage inboxes -> run TS update systems in global order -> apply results) with the same monotonic status/payload contract.
5. **Rust interceptor API:** real Bevy systems; `app.add_imessage_system(sys)` infers `M` and priority from `IMessageReader<M, P>` param. No message/priority registration args. The `IMessageReader` must be the first system parameter.
6. **Priority defaults:** Rust default is `Final` (`IMessageReader<M>` = `IMessageReader<M, Final>`). TS default is `Normal`. Intentional asymmetry.
7. **Reader semantics:** `IMessageReader<M, Final>` yields only `Pass` contexts; non-Final yields all contexts (including Handled/Canceled). Final can access attachments/context.
8. **Writer semantics:** `IMessageWriter<M>` enqueues to pending outbox; drained at dispatch point; no same-pass reentrancy.
9. **Context API:** context items expose payload, `mutate()` (audited), `set_status(...)` (monotonic), typed `attach/get/has<T>()`.
10. **Engine default:** no special default-handler API. Engine default is a normal interceptor registered as `Final`.
11. **TS API:** names match Rust (`IMessageReader`, `IMessageWriter`, `Priority`, `MessageStatus`). Priority is typed (`Early`, not `"Early"`). No manifest intercept registration; exported systems are enough and compiler infers from signature.
12. **TS declarations:** engine Rust messages generate schema/codec metadata in binary and server startup writes/updates a single `exsolis.d.ts` in the mod directory. No manual TS message type declarations for engine messages. Mod-declared TS messages are TS-only for now.
13. **Migration:** mechanical one-pass server migration (replace 22 message derives / 134 usages at proposal time), convert place/break/use defaults to `Final` interceptors.

## Proposed design

### Rust message definition

```rust
#[derive(IMessage, Clone, Debug)]
pub struct PlaceBlockRequested {
    pub player_id: PlayerId,
    pub pos: BlockPos,
    pub kind: String,
    pub face: Face,
}
```

`IMessage` derive (own infra) provides:
- message identity/name,
- storage/outbox/inbox integration,
- schema/layout/codec metadata for TS bridge,
- startup TS declaration fragment.

### App wiring

```rust
app.add_imessage_in_set::<PlaceBlockRequested>(GameplaySet)
    .after(dispatch_incoming);

app.add_imessage_system(place_guard);      // IMessageReader<PlaceBlockRequested, Early>
app.add_imessage_system(place_audit);      // IMessageReader<PlaceBlockRequested, Normal>
app.add_imessage_system(handle_place);     // IMessageReader<PlaceBlockRequested, Final> (default)
```

`add_imessage_*` installs:
- pending outbox + inbox/context storage,
- one dispatch system for `M` at declared schedule location.

`add_imessage_system` inspects the system signature and registers it with dispatcher for inferred `(M, Priority)`.

### Dispatch algorithm (per message type)

1. Drain `IMessageWriter<M>` pending outbox into fresh dispatch records (`status = Pass`).
2. Run non-Final interceptors in deterministic order `(priority, registration_order)`.
3. Run Final interceptors (order not guaranteed) with reader filtered to `Pass` records only.
4. Keep records/context available for audit/debug as needed by runtime (minimum: during dispatch; exact retention TBD).

No writes are delivered reentrantly into the active dispatch pass.

### Reader/context behavior

```rust
fn place_guard(
    mut msgs: IMessageReader<PlaceBlockRequested, Early>,
    world: Res<ChunkWorld>,
) {
    for msg in &mut msgs {
        let p = msg.mutate(); // audited
        if denied(&world, p.pos) {
            msg.set_status(MessageStatus::Canceled);
        }
        msg.attach(Reason("denied".into()));
    }
}

fn handle_place(mut msgs: IMessageReader<PlaceBlockRequested, Final>, /* Query/ResMut */) {
    for msg in &mut msgs {
        // only Pass records arrive here
        let p = msg.payload();
        // apply engine default action
    }
}
```

### TS API (signature-first)

```ts
export function protect_spawn(
    msgs: IMessageReader<PlaceBlockRequested, Early>,
    world: World,
): void {
    for (const msg of msgs) {
        const p = msg.mutate();
        if (is_protected(p.pos)) msg.set_status(MessageStatus.Handled);
    }
}

export function on_place(msgs: IMessageReader<PlaceBlockRequested>): void {
    // default TS priority = Normal
}

export default [protect_spawn, on_place];
```

Compiler infers message type + priority from signature. No manifest intercept entry.

### Generated TS declarations

- Rust `#[derive(IMessage)]` embeds TS declaration/schema metadata in binary.
- On server startup (type registry/init), server writes/updates a single `mods/exsolis.d.ts` containing generated engine message/component/type declarations.
- Updating server binary updates generated declarations automatically on next startup.
- Mod-declared TS messages remain TS-only for now.

## Migration plan

1. Introduce IMessage trait/derive/storage/dispatcher/readers/writers in server infrastructure.
2. Add startup single-`exsolis.d.ts` generation (consolidate existing generated declarations) (exsolis-1yq).
3. Migrate 3 existing intercepted engine messages (`Place/Break/UseBlockRequested`) to new infra; convert handlers to `Final` interceptors.
4. Mechanically migrate remaining server `#[derive(Message)]` types/usages.
5. Remove old `InterceptInbox`/`ENGINE_INTERCEPT_BRIDGES` path once unused.
6. Update TS stdlib/compiler for `IMessageReader/MWriter/Priority` typed signatures.

## Acceptance criteria

- [ ] `#[derive(IMessage)]` replaces server `#[derive(Message)]` for migrated types.
- [ ] `add_imessage`/`add_imessage_system` wires dispatch without per-message manual bridge boilerplate.
- [ ] Dispatcher runs non-Final in deterministic order and Final after non-Final; Final sees only `Pass`.
- [ ] `IMessageWriter` has no same-pass reentrancy.
- [ ] Context supports mutate/status/typed attachments with monotonic status.
- [ ] Rust and TS can register interceptors for server/mod messages; TS uses signature inference and typed priority.
- [ ] Server startup writes/updates single `mods/exsolis.d.ts` from binary metadata.
- [ ] Place/Break/Use behavior preserved with default engine action as `Final`.

## Risks / open questions

- Rust default Final vs TS default Normal is intentional but must be prominent in docs and linting.
- “Real Bevy systems executed by dispatcher” needs a concrete Bevy 0.19-safe execution mechanism (stored systems/system IDs) without losing Query/Res ergonomics.
- Generated `.d.ts` ownership: avoid stomping hand-written sections (single-file strategy must define header/sections).
- Typed TS generic priority (`IMessageReader<M, Early>`) depends on tesjit/compiler support.
- Audit record retention/lifetime and exposure surface are TBD.
- Mod-declared TS->Rust-visible messages are deferred.

## Related

- ADR: `documentation/adr/0005-imessage-unified-interceptable-messages.md`
- Supersedes/extends: `documentation/adr/0003-ts-message-interception.md` (and the deleted `ts-message-interception` spec)
- Related: `documentation/adr/0004-ts-engine-message-bridge.md`, `documentation/specs/ts-engine-message-types/spec.md`
- Beads: `exsolis-1yq`
