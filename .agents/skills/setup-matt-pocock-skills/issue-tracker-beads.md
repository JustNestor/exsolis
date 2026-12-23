# Issue tracker: Beads (`bd`)

This project tracks work with **Beads** (`bd`).

## Where issues live
- Issues live in the Beads DB (`.beads/`), managed by `bd`.
- Source of truth is Beads/Dolt state, not markdown TODO lists.

## Commands
- `bd prime` — load context
- `bd ready` — frontier (unblocked work)
- `bd show <id>` — inspect
- `bd update <id> --claim` — claim
- `bd create "Title" --description="..." --type=task --priority=2` — create
- `bd dep add <blocked> <blocker>` — blocking edge
- `bd close <id> --reason="Completed"` — close

## Agent rules
- Use `bd` for task tracking; no markdown TODO source of truth.
- No `bd edit` (interactive). Prefer `--json` for parsing.
- Write specs/docs in `documentation/`; record durable decisions as ADRs in `documentation/adr/`; link Beads IDs.
