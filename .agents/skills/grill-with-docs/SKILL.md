---
name: grill-with-docs
description: A relentless interview to sharpen a plan or design, which also creates docs (ADR's and glossary) as we go.
disable-model-invocation: true
---

Call the Skill tool twice, for "grilling" and "domain-modeling".

When decisions are made, persist them:
- write/update specs in `documentation/specs/<slug>/spec.md` (or relevant `documentation/` doc)
- write ADRs for durable technical decisions in `documentation/adr/` (see `documentation/adr/README.md`)
- track execution work in Beads (`bd create` / `bd update` / `bd close`), not markdown TODO lists
- link Beads issue IDs from specs/ADRs where useful
