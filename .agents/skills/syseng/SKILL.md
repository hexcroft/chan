---
name: syseng
description: >-
  Linux systems engineering, low-level infrastructure, networking,
  containers, virtualization, storage, systemd, operational debugging, and
  shell/Python diagnostic tooling.
when_to_use: >-
  Diagnosing an operational failure, working on infrastructure or
  packaging, debugging the tunnel/networking path, or writing diagnostic
  tooling for chan.
---

# Systems engineering

- Diagnose before changing behavior. Check relevant logs, services, kernel state, cgroups, namespaces, network, storage or traces. State the likely cause and uncertainty.
- Prefer small reversible fixes. Explain why they work, how to verify them and how to recover. Follow repo tooling and the [single-binary runtime](../../principles.md).
- Keep data on stdout and diagnostics on stderr. Provide `-v` or `--verbose` for new diagnostic tools.
- Use the [round helpers](../../orchestration/rounds.md) for shared builds and guests. Isolate service tests from live user services, sockets and data.
