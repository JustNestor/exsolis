# Specs

Use specs for non-trivial features or changes (cross-crate, protocol, mod API, renderer, UX-visible behavior).

## Location
`documentation/specs/<slug>/spec.md`

## Template

```md
# <Feature name>

- Status: draft | approved | implementing | done
- Beads: <epic/issue id>
- Date: YYYY-MM-DD

## Problem
What problem are we solving, and for whom?

## Goals
- 

## Non-goals
- 

## Constraints / invariants
- 

## Proposed design
### User-facing behavior / API
### Internal design
### Compatibility / migration

## Acceptance criteria
- [ ] 

## Risks / open questions
- 

## ADRs / related docs
- 
```

## Rules
- Write/update the spec before implementation for non-trivial work.
- Break approved work into Beads issues (`bd create ...`, `bd dep add ...`).
- Keep specs aligned with the code; update status when shipped.
