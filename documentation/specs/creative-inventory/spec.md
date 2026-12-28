# Creative Inventory UX

- Status: implementing
- Beads: exsolis-6n8.9
- Date: 2026-12-28

## Problem

The creative inventory UI mislabels its scrollable catalogue, shows poorly
aligned item icons, has an invisible close glyph, and does not provide the
expected cursor-stack and quick-move interactions.

## Goals

- Keep all unique creative items, including distinct armor variants; remove
  duplicate identifiers and animated compass-frame model entries.
- Center icons within their catalogue cells and make the close control visible.
  Block preview geometry must be centered within its 48x48 raster bounds.
- Remove the "(scroll)" hint while preserving catalogue scrolling.
- Warn when item model loading or block preview texture resolution drops an icon.
- A normal creative click picks up a stack on the cursor; right-click picks up
  one item; shift-click gives a stack directly to the inventory.
- Clicking the catalogue while holding an item clears the cursor stack.
- Shift-clicking an inventory slot quick-moves its stack between the hotbar and
  main inventory, merging compatible stacks before using empty slots.

## Non-goals

- Hiding or collapsing armor categories.
- Changing catalogue ordering, item assets, or scrolling/virtualization.
- Replacing existing inventory/container architecture.

## Constraints / invariants

- TypeScript mod code owns interaction decisions; Rust exposes safe inventory
  primitives and validates item names and stack counts.
- Preserve authoritative server-side inventory state and refresh the open UI
  after mutations.

## Proposed design

### User-facing behavior / API

Use the existing UI action modifier payload for shift/right-click. Keep the
catalogue virtual list unchanged apart from removing its visible scroll hint.

### Internal design

Expose a generic held-stack setter for the mod, route held-stack creation and
clearing through validated server requests, and use the existing generic
container-transfer primitive for quick moves.

### Compatibility / migration

The new script host primitive is additive. Existing inventory actions and
catalogue entries remain available.

## Acceptance criteria

- [ ] Catalogue templates no longer display "scroll" in their heading.
- [ ] Icon alignment and close control are visibly corrected.
- [ ] Duplicate catalogue names and compass-frame models are omitted while
  unique entries remain.
- [ ] Creative click, right-click, shift-click, cursor clearing, and inventory
  quick-move behavior are covered by focused tests or equivalent validation.

## Risks / open questions

- Flat item textures preserve their authored transparent padding; a remaining
  offset in those icons would come from the texture itself rather than UI layout.

## ADRs / related docs

- `documentation/specs/generic-containers-ui-input/spec.md`
