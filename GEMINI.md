<!-- graft:start -->
## Graft — repo context graph

This repo is indexed in `graft/`: small linked markdown nodes that explain each
system and carry exact file:line spans, kept in sync with the code through git.

For ANY task here — understanding how something works, finding where code lives,
or scoping a change — get context from the graph before grepping or opening
source files. Re-ask freely (it's cheap) and reuse literal identifiers you
already have (symbol, error string, file name) as the query. New to this repo?
Run `graft map` first — a token-budgeted orientation (dir clusters, hubs,
hotspots), no LLM, no key.

- Run `graft ask "<your question>" --source` → ranked nodes with the relevant
  code spans inlined (each hit's ≤8-line crux by default; `--full` for whole
  definitions when the crux isn't enough). Match the tool to the task shape:
  for understanding or editing, the top node IS the answer — cite its
  `covers:` file:line spans and edit straight from `--source`. For
  exhaustive tasks ("every occurrence / every caller of this pattern"), ranked
  results are top-N, not complete — run `graft grep "<literal>"` instead
  (exhaustive over indexed files, grouped by enclosing symbol), falling back
  to raw `grep -rn` only for unindexed files.
- `graft skeleton <file>` → every definition's signature + span, ~10× cheaper
  than reading the file; use it to skim an API surface.
- `graft callers <symbol>` gives precomputed, exact edges — who calls this.
  Add `--direction out` for what it calls, or `--depth N` to walk
  transitively for the full blast radius. For structural questions, skip
  ranking and use this directly.
- Or browse: `graft/INDEX.md` lists every node; follow the links.
- Monorepos and folders of multiple repos rank fairly across sub-projects —
  hits carry `[scope/]` labels naming which one they're from. Narrow with
  `graft ask "<task>" --in <scope>/` once you know where you're working.

If a returned span is truncated ("+N more lines"), open the file at that exact
range before finalizing. Only open source files when a node genuinely lacks a
needed detail, and then at the exact file:line the node points to — never
re-read whole files.

After big code changes, refresh the graph with `graft build` (deterministic,
no API key, $0).
<!-- graft:end -->

<!-- codebase-memory-mcp:start -->
## Codebase Memory (codebase-memory-mcp)

Indexed MCP project: `home-nestor-prj-exsolis` (`/home/nestor/prj/exsolis`).

Use graph tools before grep for structural code questions.

### When to use Graft vs codebase-memory
- **Use Graft** for orientation and code-understanding questions: "how does X work / where is Y?" (`graft ask "<question>" --source`), file API skim (`graft skeleton <file>`), exact caller/callee edges (`graft callers <symbol>`), and repo map (`graft map`). Graft gives curated nodes with exact file:line spans.
- **Use codebase-memory** for structural evidence and impact analysis: symbol lookup (`search_graph`), call/data-flow tracing (`trace_path`), diff impact (`detect_changes`), architecture/hotspots/cycles (`get_architecture`), multi-hop audits (`query_graph`), and coverage-checked claims (`check_index_coverage`). Use it when you need graph-wide proof, not just a good starting point.
- **Use ripgrep/read** for string literals, config, non-code files, or when graph coverage is missing.

### Tool routing (codebase-memory)
- `search_graph` — find symbols (name/BM25/semantic/filters). Start here.
- `trace_path` — callers/callees/data flow; use after `search_graph` for exact names (`direction=both` for impact).
- `get_code_snippet` / `get_file_outline` — read symbol or file API.
- `search_code` — literal/regex search with graph ranking.
- `query_graph` — Cypher for multi-hop audits (add LIMIT).
- `detect_changes` — map git diff to affected symbols/modules before refactors.
- `get_architecture` — hotspots/boundaries/layers/cycles/deps.
- `check_index_coverage` — required before negative/exhaustive claims; clean != complete.
- `index_status` / `list_projects` — confirm project/freshness at session start; reindex after large refactors.

### Workflow
1. `list_projects` / `index_status` (confirm project + freshness).
2. `search_graph` to locate exact qualified names.
3. `trace_path` / `query_graph` / `detect_changes` for impact.
4. `get_code_snippet` for the exact code you cite.
5. `check_index_coverage` for every cited path/scope before “none/missing/dead/complete”.
6. Fall back to ripgrep only for string literals, config, non-code files, or reported coverage gaps.
<!-- codebase-memory-mcp:end -->

## Task tracking (Beads)

Use Beads (`bd`) for executable work tracking; keep design artifacts in `documentation/`.

- **Specs/plans** (`documentation/plans/` or `documentation/specs/`) = intent, scope, acceptance criteria.
- **ADRs** (`documentation/adr/`) = durable technical decisions.
- **Beads (`bd`)** = actionable tasks, dependencies, status, and handoff.
- Before coding a non-trivial feature: write/update a spec or plan, then break it into `bd` issues with dependencies.
- For quick fixes/small changes, a `bd` issue is enough; no spec required.
- Use `bd prime` when starting work or when beads context is stale.

## Engine / mod boundary (non-negotiable)

- Engine (`client/`, `server/`, `common/`, engine crates) provides **SDUI + scripting + very limited generic primitives** (net/chunk/world/block plumbing, generic data containers/components, events, UI runtime/transport).
- **No game mechanics in engine `.rs`.** Inventory/creative/hotbar UX, item/game rules, crafting/quests/mode flows, and similar gameplay behavior belong to **mods/scripts**.
- If a feature answers “how this game plays” -> mod. If it answers “how any mod can render UI / run scripts / sync generic state safely” -> engine primitive.
- Do not add “temporary” gameplay shortcuts in Rust; extend mod/script API instead.
- **TS is the canonical mod/scripting direction.** Do not add new Lua gameplay/mod code; Lua removal is tracked in Beads and documented in `documentation/architecture/engine-mod-boundary.md`.

## Agent skills

### Issue tracker
Beads (`bd`). See `docs/agents/issue-tracker.md`.

### Domain docs
Single-context (`documentation/`, ADRs in `documentation/adr/`, specs in `documentation/specs/`). See `docs/agents/domain.md`.

### Workflow
Use the `engine-workflow` skill for non-trivial work: Planner -> Implementer -> Reviewer, risk levels, and human-controlled sync.

## Knowledge capture

Accumulate durable knowledge in-repo; don't leave decisions only in chat.

- **Research/investigation** (crate comparisons, spikes, benchmarks, external API facts) -> `documentation/research/YYYY-MM-DD-<slug>.md` (see `documentation/research/README.md`).
- **Durable technical decision** -> `documentation/adr/NNNN-short-title.md` (see `documentation/adr/README.md`); link the research note.
- **Non-trivial feature intent/scope** -> `documentation/specs/<slug>/spec.md` (see `documentation/specs/README.md`).
- **Executable follow-up work** -> Beads (`bd create ...`, deps via `bd dep add`), not markdown TODO lists.
- **Small durable fact** -> `bd remember "..."` or the relevant `documentation/` doc.
- **Codebase structure/how code works** -> Graft/codebase-memory evidence; keep narrative docs in `documentation/`.

<!-- BEGIN BEADS INTEGRATION v:1 profile:minimal hash:cdcea925 -->
## Beads Issue Tracker

This project uses **bd (beads)** for issue tracking. Run `bd prime` to see full workflow context and commands.

### Quick Reference

```bash
bd ready              # Find available work
bd show <id>          # View issue details
bd update <id> --claim  # Claim work
bd close <id>         # Complete work
```

### Rules

- Use `bd` for ALL task tracking — do NOT use TodoWrite, TaskCreate, or markdown TODO lists
- Run `bd prime` for detailed command reference and session close protocol
- Use `bd remember` for durable project facts — not per-tool memory files, which fragment across accounts; keep per-operator preferences in your harness's own memory

**Architecture in one line:** issues live in a local Dolt DB; sync uses `refs/dolt/data` on your git remote; `.beads/issues.jsonl` is a passive export. See https://github.com/gastownhall/beads/blob/main/docs/core-concepts/sync-concepts.md for details and anti-patterns.

## Agent Context Profiles

The managed Beads block is task-tracking guidance, not permission to override repository, user, or orchestrator instructions.

- **Conservative (default)**: Use `bd` for task tracking. Do not run git commits, git pushes, or Dolt remote sync unless explicitly asked. At handoff, report changed files, validation, and suggested next commands.
- **Minimal**: Keep tool instruction files as pointers to `bd prime`; use the same conservative git policy unless active instructions say otherwise.
- **Team-maintainer**: Only when the repository explicitly opts in, agents may close beads, run quality gates, commit, and push as part of session close. A current "do not commit" or "do not push" instruction still wins.

## Session Completion

This protocol applies when ending a Beads implementation workflow. It is subordinate to explicit user, repository, and orchestrator instructions.

1. **File issues for remaining work** - Create beads for anything that needs follow-up
2. **Run quality gates** (if code changed) - Tests, linters, builds
3. **Update issue status** - Close finished work, update in-progress items
4. **Handle git/sync by active profile**:
   ```bash
   # Conservative/minimal/default: report status and proposed commands; wait for approval.
   git status

   # Team-maintainer opt-in only, unless current instructions forbid it:
   git pull --rebase
   git push
   git status
   ```
5. **Hand off** - Summarize changes, validation, issue status, and any blocked sync/commit/push step

**Critical rules:**
- Explicit user or orchestrator instructions override this Beads block.
- Do not commit or push without clear authority from the active profile or the current user request.
- If a required sync or push is blocked, stop and report the exact command and error.
<!-- END BEADS INTEGRATION -->

<!-- BEGIN BEADS CODEX SETUP: generated by bd setup codex -->
## Beads Issue Tracker

Use Beads (`bd`) for durable task tracking in repositories that include it. Use the `beads` skill at `.agents/skills/beads/SKILL.md` (project install) or `~/.agents/skills/beads/SKILL.md` (global install) for Beads workflow guidance, then use the `bd` CLI for issue operations.

### Quick Reference

```bash
bd ready                # Find available work
bd show <id>            # View issue details
bd update <id> --claim  # Claim work
bd close <id>           # Complete work
bd prime                # Refresh Beads context
```

### Rules

- Use `bd` for all task tracking; do not create markdown TODO lists.
- Run `bd prime` when Beads context is missing or stale. Codex 0.129.0+ can load Beads context automatically through native hooks; use `/hooks` to inspect or toggle them.
- Keep durable project facts in Beads via `bd remember` rather than in per-tool memory files, which fragment across accounts; per-operator preferences belong in your harness's own memory.

**Architecture in one line:** issues live in a local Dolt DB; sync uses `refs/dolt/data` on your git remote; `.beads/issues.jsonl` is a passive export. See https://github.com/gastownhall/beads/blob/main/docs/core-concepts/sync-concepts.md for details and anti-patterns.
<!-- END BEADS CODEX SETUP -->
