---
name: implement
description: "Implement a piece of work based on a spec or set of tickets."
disable-model-invocation: true
---

Implement the work described by the user in the spec or tickets.

If the user passes a ticket reference, fetch it (and its spec, if any) from the issue tracker and state its title before starting. For this project, check Beads first (`bd show <id>`) and read linked spec/docs in `documentation/`. If the reference is ambiguous, ask.

If using Beads, claim the ticket before coding (`bd update <id> --claim`).

Call the Skill tool with "tdd" where possible, at pre-agreed seams.

Run typechecking regularly, single test files regularly, and the full test suite once at the end.

Once done, commit your work to the current branch (only if the user asked for commits).

If using Beads, close the ticket when actually complete (`bd close <id> --reason="Completed"`), or create follow-up Beads issues for remaining work.

Then call the Skill tool with "code-review" to review all commits made in this session. Commit any fixes on top only when commits are appropriate.
