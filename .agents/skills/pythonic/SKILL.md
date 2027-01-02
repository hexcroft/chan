---
name: pythonic
description: >-
  Python, asyncio, typed Python, data processing, SQL, pandas,
  document extraction, notebooks, scraping, APIs, and scientific computing.
when_to_use: >-
  Writing or reviewing Python for tooling, data work, or quick
  prototypes around chan; pushing work to the right engine (SQL, NumPy/pandas,
  asyncio).
---

# Python tooling

Run the relevant [Makefile](../../../Makefile) checks, such as `make build-matrix-check` or `make path-gate-walk-check`. Test parsing boundaries, regressions and failures. Follow existing Python tooling.

- Type public signatures and complex structures. Use dataclasses for records and validate shape and types at boundaries. Use Pydantic where already adopted or warranted by complexity.
- Use context managers for files, sockets, database connections and temporary resources. Catch specific exceptions and re-raise with context.
- Own tasks with `asyncio.TaskGroup` on Python 3.11+. Track all tasks. Async I/O does not parallelize CPU work.
- Use parameterized SQL for set operations, filtering and aggregation. Never interpolate user input. In NumPy or pandas prefer vectorized operations to row-wise `apply`.
