# Architecture Decision Records (ADRs)

Use ADRs for durable technical decisions with real tradeoffs.

## When to write an ADR
- A decision constrains future work (protocol, format, architecture, ownership boundary).
- There were meaningful alternatives.
- The "why" would be hard to recover from code alone.

## Naming
`NNNN-short-title.md` (zero-padded number, kebab-case).

## Template

```md
# NNNN - Title

- Status: proposed | accepted | superseded | deprecated
- Date: YYYY-MM-DD
- Related: beads issue / spec / PR / doc

## Context
What problem or force requires a decision?

## Decision
What did we decide?

## Alternatives considered
- Option A - why not
- Option B - why not

## Consequences
- Positive:
- Negative / tradeoffs:
- Follow-up:
```

## Rules
- Keep ADRs short and factual.
- New decision that replaces an old one: add a new ADR and mark the old one `superseded`.
- Link ADRs from specs/plans/docs that depend on them.
