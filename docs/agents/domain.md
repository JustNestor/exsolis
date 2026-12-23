# Domain docs

## Layout

Single-context repo.

- **Project docs / design notes:** `documentation/` (topic docs, plans, ideas)
- **Specs:** `documentation/specs/<slug>/spec.md` (preferred for new non-trivial features); existing plans may live in `documentation/plans/`
- **ADRs:** `documentation/adr/NNNN-short-title.md`
- **Conventions:** `CONVENTIONS.md`
- **Agent instructions:** `AGENTS.md` (and `GEMINI.md` mirror)

## Rules for agents

- Read relevant `documentation/*.md` before changing a subsystem.
- Use the project's vocabulary (chunk, block, cell, mod, asset pak, tesjit, etc.) consistently.
- When a change introduces a durable technical decision (tradeoff, constraint, alternative chosen), write an ADR.
- When a non-trivial feature is requested, write/update a spec before implementation:
  - problem, goals/non-goals, constraints
  - UX/API/protocol changes
  - acceptance criteria
  - migration/compatibility
  - open questions
- Keep specs/docs concise and tied to real code paths. Do not invent stale file paths.
- Link specs/ADRs to Beads issue IDs when work is tracked.
