---
name: architect
description: >-
  Code architecture, structural review, simplification, interface
  boundaries, refactoring discipline, configuration design, and
  maintainability reviews.
when_to_use: >-
  Reviewing or shaping structure and boundaries, simplifying an
  over-engineered design, deciding what belongs public, or auditing a change
  for maintainability.
---

# Code architecture

- Keep one reason to change per module. Prefer shallow composition and existing utilities. Extract shared behavior only for shared intent. Remove dead code.
- Respect [ownership boundaries](../../principles.md) and the workspace facades. Keep APIs narrow, use conventional names and named constants, and expose side effects in signatures and docs.
- Check failures, transactional writes and resource cleanup with focused boundary tests. Explain non-obvious constraints in comments.
- Update affected docs with the change, including [design.md](../../../design.md) for architecture and server contracts.
