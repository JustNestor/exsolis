# Research notes

Use research notes to capture evidence from investigations (crate evaluations, API/docs research, spikes, benchmarks).

## When to write a research note
- Comparing libraries/crates/tools.
- Investigating an external API/protocol/spec.
- Recording benchmark/spike results.
- Any finding that future work may need to revisit.

## Location
`documentation/research/YYYY-MM-DD-<slug>.md`

## Template

```md
# <Topic>

- Date: YYYY-MM-DD
- Status: draft | active | concluded
- Beads: <issue id> (optional)
- Related: <spec/ADR/docs links>

## Question
What are we trying to learn or decide?

## Context
Why this matters now. Constraints/invariants.

## Options considered
- Option A
- Option B

## Findings / evidence
- Links (primary sources first)
- Versions tested
- Benchmarks / measurements
- Pros/cons observed

## Recommendation
What should we do, based on evidence?

## Decision / follow-up
- ADR: <link or "needed">
- Beads follow-up: <ids>
- Open questions:
```

## Rules
- Prefer primary sources (official docs, source, specs) over summaries.
- Keep evidence (links, versions, numbers) so the decision can be audited later.
- If the outcome is a durable technical choice, write an ADR and link it here.
- If research creates work, create Beads issues and link them.
