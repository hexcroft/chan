---
name: rustacean
description: >-
  Rust code quality, idiomatic Rust, async/concurrency, Cargo
  hygiene, error handling, tests, reviews, and systems programming in Rust.
when_to_use: >-
  Writing or reviewing Rust in this repo (chan-server, chan-workspace,
  the tunnel crates, the desktop shell), shaping async/concurrency, or
  tightening error handling and tests.
---

# Rust

- Encode invariants in types. Prefer clear branches, minimal visibility (`pub(super)` or `pub(crate)`) and useful public API docs.
- Use channels for ownership transfer, locks for shared state and atomics for simple flags or counters. Avoid guards across `.await`. Give each spawned task an owner and cancellation path.
- Follow local error types. Prefer `thiserror` for matchable library errors and `anyhow` for application context. Identify operation and resource. No library `unwrap()`. Use `expect()` only for proven invariants.
- Respect `rust-toolchain.toml`. Minimize dependencies and features. Test new behavior and failure paths. Run `cargo fmt` after edits and the [scoped gate](../gate/SKILL.md#scoped-checks) including clippy and tests. Check affected consumers across workspaces.
