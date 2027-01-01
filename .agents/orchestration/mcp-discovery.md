# MCP Discovery

chan-server exposes its MCP bridge over a Unix-domain socket or a Windows named pipe. It never edits an agent CLI's config files. Discovery through the environment of a chan-launched terminal is off by default because codex expects file-based config and a stray `CHAN_MCP_*` descriptor prevents startup. Opt in per server (`terminal.mcp_env`), per attach (`?mcp_env=on` on the terminal WebSocket) or per team (`mcp_env` in the team config or `cs terminal team new --mcp-env on`). Processes in that terminal then receive the following variables.

```text
CHAN_MCP_SERVER_NAME=chan
CHAN_MCP_SOCKET=...
CHAN_MCP_COMMAND=...
CHAN_MCP_COMMAND_JSON=...
CHAN_MCP_SERVER_JSON=...
```

An agent CLI launched from that terminal translates the descriptor into its own MCP configuration shape.

## Descriptor shape

The command descriptor points at the running chan binary itself running a bridge subcommand:

```
chan __mcp-proxy <socket-path>
```

The socket path is the server's bridge endpoint, rebound on each start; sessions get the live value through `CHAN_MCP_SOCKET` and `CHAN_MCP_SERVER_JSON`. chan-desktop exposes the same bridge as `chan-desktop __mcp-proxy`.

## Out of scope

- Publishing chan into global or user-scoped agent config files.
- Discovery for processes outside chan-launched terminal sessions.
