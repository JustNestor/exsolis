# Issue tracker: Beads (`bd`)

This project tracks work with **Beads** (`bd`) — a local Dolt-backed issue tracker.

## Where issues live

- Issues live in the Beads database (`.beads/`), managed by the `bd` CLI.
- The durable source of truth is the Beads DB / Dolt sync state, not markdown TODO lists.
- `.beads/issues.jsonl` is a passive export, not the source of truth.

## Core commands

```bash
bd prime                         # load workflow context (run at session start / when stale)
bd ready                         # find unblocked work
bd list --status=open            # open issues
bd list --status=in_progress     # active work
bd show <id>                     # inspect an issue
bd update <id> --claim           # claim work atomically
bd create "Title" --description="..." --type=task --priority=2
bd close <id> --reason="Completed"
bd dep add <blocked-id> <blocker-id>   # blocker blocks blocked-id
bd remember "durable project fact"
```

## Rules for agents

- Use `bd` for ALL task tracking. Do not create markdown TODO files as the source of truth.
- Do not use `bd edit` (interactive). Use `bd update` flags.
- Prefer `--json` when parsing output programmatically.
- Claim before working (`bd update <id> --claim`); close only when actually complete.
- For specs/plans, write the design artifact in `documentation/` and create/link a Beads issue or epic for execution tracking.

## Mapping for skills

- **to-tickets**: create Beads issues (`bd create ...`) and wire dependencies with `bd dep add`. Put the full ticket body in the issue description.
- **to-spec / grill-me / grill-with-docs**: write spec/docs in `documentation/specs/<slug>/spec.md` (or relevant `documentation/` path); record durable decisions as ADRs in `documentation/adr/`; create a Beads epic/task for the work.
- **implement / implement-spec**: pick work from `bd ready`, claim with `bd update <id> --claim`, close with `bd close <id> --reason="Completed"`.
- **handoff**: include `bd list --status=in_progress` and `bd ready` state.
- **code-review**: reference the Beads issue id in commits/notes when applicable.

## PRs / commits

No PR/label workflow is configured by default. Follow repository/user instructions for git commits/pushes. Do not push or sync Dolt remotes unless explicitly asked.
