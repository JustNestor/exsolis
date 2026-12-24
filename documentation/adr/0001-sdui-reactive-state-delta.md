# ADR 0001: SDUI reactive state delta (client-side template evaluation)

- Date: 2026-12-24
- Status: Accepted

## Context
Current SDUI renders full XML on the server (`ui_template.rs`) and sends `UiShow { id, xml }`. The client rebuilds the whole screen when XML changes. This makes frequent UI updates expensive and couples rendering to server-side template expansion.

We need UI updates to reflect ECS/game state changes with minimal network and minimal node updates.

## Decision
Adopt a reactive SDUI model with hard protocol break:
- `UiMount(id, xml_template, initial_state)` mounts once.
- `UiPatch(id, patches)` updates state incrementally.
- `UiHide(id)` removes screen.
- Client evaluates `v-for`, `v-if`, and `{{path}}` against a typed `UiValue` state store.
- `v-for` requires `key` and uses keyed reconciliation.
- Server/state owners update explicit UI state mappings; state-store diffing emits patches automatically. Bevy change detection triggers mappings on Rust side.

## Alternatives considered
- Keep server-side rendering and send DOM/node diffs: conflicts with client-side `for/if` requirement.
- Reflection-based direct ECS binding from XML: too magical/fragile in Rust/Bevy; rejected.
- Keep legacy `UiShow(xml)` compatibility: rejected for this pass (explicit hard break chosen).

## Consequences
- `common` wire contract changes (high risk, coordinated update required).
- Client UI becomes a small reactive runtime (more logic, but targeted updates).
- Server UI code moves from XML string rendering to state mount/patch.
- Lua UI paths are not migrated (Lua planned for removal) but must not block compilation.

## Links
- Spec: `documentation/specs/sdui-reactive-delta/spec.md`
