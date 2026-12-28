# Plan: TS ECS-only + Message Interception (2026-12-28)

## Scope (this plan)
Implements ADR-0002 and ADR-0003 incrementally. No gameplay mechanics in Rust; TS-first; mods stateless.

## Phases / Beads
1. **exsolis-??? (P1)** tesjit: reject top-level runtime `let/const/var` declarations in mods (compile error with span). Allow type/import/export declarations only. Add tests.
2. **(P1)** tesjit/compiler: parse+validate `export default` manifest fields `messages` and `intercept` (`system`, `message`, `priority` enum), validate Priority/MessageStatus enum usage; emit engine-understandable descriptors.
3. **(P1)** tesjit/server API: add `MessageReader<T>`, `MessageWriter<T>`, message context (`mutate`, `set_status`, `attach/get/has`), custom message registration plumbing.
4. **(P1)** server: two-phase interceptable message dispatch for engine-owned request messages; engine default handlers run after Priority.Last only on Pass.
5. **(P2)** migrate mods/hooks: remove `on_*`/row API usage, migrate to message systems; remove `CreativeGiveRequested` and `SelectHotbarRequested`.
6. **(P2, existing exsolis-cp0)** remove DWARF analyzer from TS ECS/component layout pipeline.

## Verification baseline
- `cargo fmt --all -- --check` (when cheap)
- `cargo check -p tesjit`
- `cargo test -p tesjit`
- targeted server/common checks for touched crates

## Notes
- High-risk area: mod API / tesjit ABI / server scripting contract.
- Human decides commits/push/sync.
