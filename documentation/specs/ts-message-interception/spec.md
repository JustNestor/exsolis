# TS Message Interception and Typed Messaging

- Status: draft
- Beads: implementation TBD (related: exsolis-zyy closures backlog)
- Date: 2026-12-28

## Problem

Engine-owned requests (block place/break/use etc.) are consumed directly by Rust systems. TS mods only receive post-fact callbacks and cannot prevent or take over default engine behavior. We need a generic, deterministic way for stateless TS mods to intercept messages before engine default handling, while keeping messages visible and enabling typed mod-defined messages.

## Goals

- Allow mods to intercept any registered interceptable message type with explicit priority.
- Guarantee interceptors run before engine default handlers.
- Keep messages visible to later systems even when handled/canceled.
- Support mutable payloads with explicit audit mark and typed attachments.
- Support mod-defined custom message types with `MessageReader/MessageWriter`.
- Fit ADR-0002: TS-first, stateless mods, ECS-only API, no gameplay in Rust.

## Non-goals

- Top-level module runtime state for queues/handlers.
- Reintroducing legacy `on_*` callback API.
- Full stock TypeScript runtime semantics.
- Same-pass re-entrant message delivery.

## Constraints / invariants

- Mods are stateless; no top-level `let/const` runtime state.
- Message handling is ECS system execution, not callback registration.
- Dispatch is two-phase: intercept phase completes before engine default phase.
- Default status is `Pass`.
- Status transitions are monotonic: `Pass -> Handled|Canceled` only.
- Engine default action runs only on `Pass`.
- `Handled/Canceled` do not hide message; later systems still observe it.
- Mutation is explicit (`mutate()`), not silent field writes.
- `MessageWriter` emits to next dispatch/tick (no same-pass loop).

## Proposed design

### User-facing behavior / API

#### Enums (authoring)
```ts
enum Priority { First, Early, Normal, Late, Last }
enum MessageStatus { Pass, Handled, Canceled }
```
Compiler transforms enum values/config into engine-understandable representation.

#### Mod-defined messages
```ts
export interface DamageMsg { target: Entity; amount: f64 }

export default {
  messages: [DamageMsg],
};
```
Compiler validates schema/layout and registers message type.

#### Reading/writing messages
```ts
export function producer(writer: MessageWriter<DamageMsg>): void {
  writer.write({ target: someEntity, amount: 1.0 });
}

export function consumer(reader: MessageReader<DamageMsg>): void {
  for (const msg of reader) {
    const data = msg.mutate(); // explicit mutable access + audit mark
    // read/mutate data...
    if (data.amount <= 0.0) {
      msg.set_status(MessageStatus.Canceled);
    }
  }
}
```

#### Intercept config (per message type)
```ts
export function protect_spawn(
  blocks: MessageReader<PlaceBlockRequested>,
  world: World,
): void {
  for (const ev of blocks) {
    const data = ev.mutate();
    if (is_protected(data.pos)) {
      ev.set_status(MessageStatus.Handled);
    }
  }
}

export default {
  intercept: [
    { system: protect_spawn, message: "PlaceBlockRequested", priority: Priority.Early },
  ],
};
```

Rules:
- `intercept` entry requires explicit `message` type key.
- `priority` defaults to `Priority.Normal` when omitted.
- If a system reads an interceptable message type without explicit config entry, it is auto-registered as interceptor with `Priority.Normal`.
- One system may have multiple intercept entries for different message types.

#### Message context API
For each item yielded by `MessageReader<T>`:
- `mutate()` -> mutable payload access; records audit mark (mod id, system, priority, message type).
- `set_status(MessageStatus.X)` -> explicit status transition (monotonic).
- `attach<TAttachment>(value)` -> attach typed value (per type, overwrite allowed).
- `get<TAttachment>() -> Option<TAttachment>` / `has<TAttachment>() -> bool`.
- payload is visible through context (exact field layout follows generated TS types).

Attachments example:
```ts
export interface ToolUsed { item: u32 }

for (const ev of blocks) {
  const data = ev.mutate();
  const tool = lookup_tool(data.player_id);
  if (tool.is_some()) {
    ev.attach<ToolUsed>({ item: tool.unwrap() });
  }
}

for (const ev of blocks) { // lower-priority system
  const tool = ev.get<ToolUsed>();
  if (tool.is_some()) {
    // use attachment
  }
}
```

### Internal design

#### Dispatch phases
For each registered message type:
1. Collect emitted messages into inbox.
2. Run intercept phase: all message systems registered for type, ordered by `(priority, mod_id, declaration_order)`, mutating shared message contexts.
3. Run engine default/final phase:
   - engine-owned types: Rust default handler runs after `Priority.Last`, acts only on `Pass`.
   - mod-owned types: no engine default action.
4. Messages remain inspectable with final status/attachments during their lifetime.

No plain shared reader race; phase order is engine-controlled.

#### Registration/validation
- Compiler collects `messages`, `intercept`, system signatures.
- Validates message type names/schemas, priority/status enum usage, duplicate/conflicting entries.
- Emits engine-understandable descriptors (IDs, layout hashes, priority values, intercept table).

#### Safety/boundary
- Engine exposes generic messaging/intercept plumbing only.
- No gameplay rules in Rust handlers beyond generic default behavior for engine-owned world actions.
- Audit marks record mutations for diagnostics/logging.

### Compatibility / migration

- Existing post-fact TS hooks (`on_place_block/on_break_block/...`) migrate to message systems over engine request messages.
- `CreativeGiveRequested` and `SelectHotbarRequested` are removed (per ECS transition spec).
- During migration, legacy hook path may coexist behind compatibility layer; final state is ECS-only/message-system API.

## Acceptance criteria

- [ ] Mod can register interceptor for engine request message type with `Priority` and explicit message key.
- [ ] Interceptors execute before engine default handler (deterministic order).
- [ ] `set_status(Handled/Canceled)` prevents engine default action; message remains visible with status.
- [ ] `mutate()` provides mutable payload access and records audit mark.
- [ ] Typed attachments (`attach/get/has`) are readable by lower-priority systems.
- [ ] Mods can declare custom message types (`messages: [T]`) and use `MessageReader<T>/MessageWriter<T>`.
- [ ] Auto-registration defaults to `Priority.Normal` when message type is read without explicit intercept config.
- [ ] No same-pass re-entrancy from `MessageWriter`.
- [ ] No top-level runtime state required in mods.

## Risks / open questions

- Exact runtime representation for message payload schemas (depends on TS schema/manifest path, ADR-0002/exsolis-cp0).
- How audit marks are surfaced (log, debug inspector, both).
- Whether engine default handlers are modeled internally as special terminal systems.
- API naming finalization (`MessageReader<T>` confirmed) and method names in tesjit stdlib.

## ADRs / related docs

- ADR: `documentation/adr/0003-ts-message-interception.md`
- ADR: `documentation/adr/0002-stateless-ts-mods-ecs-only-api.md`
- Spec: `documentation/specs/ts-ecs-api/spec.md`
- Backlog: `exsolis-zyy` (closures/lambdas for future ergonomics)
