---
name: engine-workflow
description: Use when planning, implementing, or reviewing non-trivial Exsolis work. Defines the Planner/Implementer/Reviewer loop with Beads, specs/ADRs/research, Graft/codebase-memory evidence, risk levels, and human-controlled sync.
---

# Engine Workflow (Exsolis)

Use a 3-role loop: **Planner -> Implementer -> Reviewer**. Human owns architecture decisions and sync (`git push`, `bd dolt push`).

## Sources of truth
- **Code:** actual code + Graft/codebase-memory evidence.
- **Intent/decisions:** `documentation/specs/`, `documentation/adr/`, `documentation/research/`.
- **Execution state:** Beads (`bd`).

Do not treat chat as durable memory.

## Risk levels (choose first)
- **Low:** local bugfix/refactor/docs, one crate, no contract change. Need: bead/small note, targeted tests, review.
- **Medium:** subsystem behavior/API inside crate(s), no wire/save/mod-ABI break. Need: short spec/plan note, bead(s), tests, review.
- **High:** touches `common/` protocol, chunk/world format, asset format, mod API/tesjit ABI, save compatibility, renderer/client-server contract. Need: research (if unknown), spec, ADR, explicit contracts, serial/integration check, human decision on breaks.

## Planner
1. `bd prime`; check `bd ready` / open work.
2. Gather evidence before design:
   - Graft for orientation (`graft ask --source`, `graft callers`).
   - codebase-memory for structure/impact (`search_graph` -> `trace_path` -> `get_code_snippet` -> `check_index_coverage`).
3. Capture knowledge:
   - unknown crate/API choice -> `documentation/research/YYYY-MM-DD-<slug>.md`
   - durable tradeoff -> `documentation/adr/NNNN-<title>.md`
   - medium/high feature -> `documentation/specs/<slug>/spec.md`
4. Create Beads graph. Each bead must include: goal, scope/non-goals, acceptance criteria, spec/ADR/research links, likely files/symbols/crates, contract constraints, verification commands, deps.
5. Handoff: spec/ADR/research paths, bead IDs/deps, `bd ready` frontier, open decisions.

Exit: implementer can start one ready bead without product/architecture guessing.

## Implementer (one bead)
1. `bd show <id>` then `bd update <id> --claim`. Read linked spec/ADR/research.
2. Restate acceptance criteria and scope. If decision is missing, stop and report/block.
3. Locate exact code paths (Graft/codebase-memory), implement narrowly.
4. Verify targeted checks:
   - `cargo fmt --all -- --check` when cheap
   - `cargo check -p <crate>`
   - `cargo test -p <crate>` / specific test
   - `cargo clippy -p <crate> --all-targets -- -D warnings` for nontrivial Rust changes
   - workspace checks only for cross-crate/high-risk changes
5. Update docs if behavior changed. New follow-up work -> new beads (not TODOs).
6. Close only after verification: `bd close <id> --reason="Completed"`.

Handoff: bead id/status, files changed, what/why, commands run + results, risks, follow-up beads.

## Reviewer (independent, read-first)
1. Read bead/spec/ADR and inspect diff.
2. Check acceptance criteria one by one (PASS/FAIL/NOT VERIFIED).
3. Check impact with `trace_path`/`detect_changes`; use `check_index_coverage` before “no callers/unused” claims.
4. Rerun key targeted checks; full workspace/runtime checks for high-risk/integration work.
5. Verdict: **ACCEPT** / **CHANGES REQUESTED** / **FOLLOW-UP**. Findings must include severity, file:line evidence, required fix, verification.
6. No AI sync/merge. Human decides commit/push/`bd dolt push`.

## Integration check (only multi-bead/high-risk)
- Confirm interfaces match spec/ADR.
- `cargo check --workspace` and targeted tests across affected crates.
- Run server+client/manual runtime check when protocol/render/mod/loading/runtime behavior changed.
- Human approves merge/sync.

## Rules
- No overlapping ownership on `common/` contracts without planner-written contract.
- Parallelize only independent beads with disjoint files.
- No speculative abstractions.
- Performance is a correctness concern on hot paths (meshing/streaming, render upload/draw, ECS tick, script VM dispatch, asset load/pack).
