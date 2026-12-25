# chan-llm design

`chan-llm` is how coding agents reach a chan workspace: a small set of file, search and report tools, sandboxed through `chan-workspace`, and an MCP server that exposes them. Agents connect over MCP and nothing else. There is no in-app chat, no agent transcript, no model or provider configuration, and no HTTP surface; chan spawns no agent and writes no agent CLI's config file.

## What it is and where it sits

The crate sits between `chan-workspace` below it and three hosts above it. The standalone `chan-llm-mcp` binary, and the hidden `chan __mcp` subcommand, open a workspace through the registry and serve MCP on stdio for any client that spawns a process (Claude Code, Codex, Cursor and the like). chan-server's MCP bridge hosts the same service in-process over a local socket (a Unix-domain socket, a named pipe on Windows), and `chan __mcp-proxy` pipes an agent's stdio to that socket. The bridge exists because the serving process already holds the workspace's writer lock: a second process reopening the workspace would be refused, so the tools must run where the lock is.

In scope: one description per tool shared by every surface; JSON tool dispatch through `tools::execute`; the MCP service over stdio or any async read/write pair, behind the `mcp` feature; media reads capped by server policy; and typed passthroughs for the chan-workspace errors a host branches on.

Out of scope: routes and frontend state (chan-server), API keys and model choice (nothing in chan holds them), transcripts, and spawning or supervising agent processes (the terminal and Team Work do that, through `cs`).

## Architecture

```mermaid
flowchart TD
    Client["MCP client / agent host"]

    subgraph standalone["Standalone (no server holds the lock)"]
        Stdio["chan __mcp / chan-llm-mcp"]
        OpenWs["open_workspace (takes the writer lock)"]
        ServeStdio["serve_stdio: stdio -> serve_io"]
    end

    subgraph inproc["In-process (chan-server holds the lock)"]
        Proxy["chan __mcp-proxy"]
        Sock["Unix socket / named pipe"]
        Bridge["bridge accept loop (reuses the held lock)"]
    end

    ServeIo["serve_io(reader, writer)"]
    Sniff{"sniff first byte"}
    NDJSON["NDJSON JSON-RPC (pass-through)"]
    Framed["Content-Length frames (duplex pump)"]
    Rmcp["rmcp serve -> tools::execute"]
    Ws[("Workspace (strong owner in each running tool)")]

    Client --> Stdio
    Client --> Proxy
    Stdio --> OpenWs
    OpenWs --> ServeStdio
    ServeStdio --> ServeIo
    Proxy --> Sock
    Sock --> Bridge
    Bridge --> ServeIo
    ServeIo --> Sniff
    Sniff -->|"other byte"| NDJSON
    Sniff -->|"C / c"| Framed
    NDJSON --> Rmcp
    Framed --> Rmcp
    Rmcp --> Ws
```

*Both entry paths converge on `serve_io`, which sniffs the framing and dispatches tool calls on the blocking pool, except a hosted server's text tools, which run on the request's task through the server's adapter.*

The server accepts either newline-delimited JSON-RPC or LSP-style `Content-Length` frames by sniffing the first byte of the stream; framed clients are adapted through an internal duplex pump. Clients of both conventions exist, and asking the user to configure which one their client speaks would be a wiring failure waiting to happen.

## Workspace ownership

`mcp::Server` holds a workspace resolver rather than a workspace. `Server::new(Arc<Workspace>)` captures an owner for the standalone paths; chan-server's bridge passes a lookup into the tenant's workspace cell, so a reset or a metadata import that replaces the workspace is seen by the next tool call. A tool resolves the workspace as it runs, in async code, and only then takes a thread of the blocking pool for its body, which drops the strong handle when it returns: a resolver that waits for a swap of the cell waits without a thread of the pool, so tools never fill the pool a swap's own work needs. Requests waiting in the resolver, idle sessions and stalled response writes retain nothing; a request queued for a thread of the pool holds the workspace it resolved, as a running body does; and a cleared cell answers `workspace is closed`. Tool bodies run on the blocking pool, never on the async transport task; a hosted server's `read_file` and `write_file` are the exception, below.

A hosted server is built with `Server::hosted(resolver, text)`. There `read_file` and `write_file` go to `text`, a `HostedText` adapter the hosting chan server implements over its live document and drawing sessions, and never to the resolver, which keeps serving the other tools. The live sessions own each document's lineage, unsaved edits and settlement, so a hosted write must go through them rather than past them to the file. chan-server depends on chan-llm, so the boundary carries only chan-llm types and std values: a path, an offset, content, the optional `HostedBase` precondition, the optional expected mtime and an `Arc<AtomicBool>` cancel flag. The adapter returns a boxed `Send` future that borrows it, the same shape as rmcp's tool futures borrowing the server, so a call needs no `'static` copy of tenant state. `new`, `from_resolver` and `from_async_resolver` install no adapter: the standalone binary and `chan __mcp` write through `tools::execute` as outside authors.

## Tools

The JSON tools are `read_file`, `write_file`, `list_files`, `resolve_path`, `workspace_search` and `repo_report`, dispatched by name through `tools::execute`, which tests and hosts can also call directly; a hosted server answers `read_file` and `write_file` through its adapter instead. `read_media` is MCP-only because it returns image content blocks or embedded PDF resources rather than JSON text; it accepts PNG, JPEG, GIF, WebP, SVG, AVIF and PDF.

Every content tool except a hosted server's `read_file` and `write_file` routes through `chan_workspace::Workspace`, so the path sandbox, the special-file refusal, the editable-text gate and atomic writes apply without the tool doing anything. `write_file` replaces a whole file and accepts an expected mtime for compare-and-swap; a conflict surfaces as `WriteConflict` so the agent re-reads before retrying. `resolve_path` is metadata-only: it maps a public path to the host path for a shell tool that needs a working directory, without reading or writing. `workspace_search` is a mechanical translation of one typed request into the core's unified search, so agents, the HTTP routes and `cs` get identical results; its parameter type generates both the standard schema and the rmcp schema, and a test pins them equal.

Responses are capped so a runaway call cannot bloat a model turn: `read_file` pages text (256 KiB per page, with `truncated` and `next_offset` when bytes follow, and, on a standalone server, the whole file's size from its stat), `read_media` refuses a file past the media cap rather than downscaling it, `list_files` and `repo_report` truncate their lists and say so, and `write_file` rejects content over its flat 2 MiB cap before any path check or, on a hosted server, before the adapter sees it. A tool never reads a file to learn its size; every read is bounded by its tool's cap, not the file's length.

On a hosted server a page of a document carries a `base`: the document's canonical path, its history `epoch` (32 lowercase hex digits), the head `version` and the `checkpoint` last proved on disk, or null. A caller passes the base back as `expected_base` to read later pages of the same version, or to make a write apply only while that version is current. The comparison is whole-value, so a difference in the checkpoint alone answers `stale_base`; drawings and cold files without document authority carry no base, so a supplied one is stale there too. `size` and offsets count bytes of the text served, which for a document is its current text with LF line endings and can differ from the disk bytes; `tools::text_page` cuts such text exactly where the bounded disk read would cut the same bytes. A top-level `mtime_ns` appears only where the adapter can prove the disk holds the served or written bytes at that time, and chan-llm drops any time its base's checkpoint does not back. A standalone server has no lineage to compare against, so it refuses a supplied `expected_base` rather than ignore a precondition; an explicit null is the same as no base.

A base decodes strictly: a JSON object with only the known keys, no type coercion, and the rules chan-server's lineage holds its own bases to (a canonical workspace path with one meaning on every host, integers within 2^53 - 1, canonical decimal times, lowercase hex). A malformed base fails parameter decoding with a fixed text that names the field, never its value, and the same checks apply to every base an adapter returns.

Tool descriptions are constants in `prompts` shared by the schemas and the MCP server. The rmcp macros accept only string literals, so the descriptions are duplicated inside the `#[tool]` attributes and a test pins the copies together; drift breaks the build rather than the agent's understanding of a tool.

## Cancellation

```mermaid
sequenceDiagram
  participant C as MCP client
  participant S as rmcp service
  participant B as tool body (blocking pool)
  participant W as Workspace
  C->>S: tools/call
  S->>B: spawn_blocking with the request's cancellation token
  B->>B: token cancelled? answer "request cancelled"
  B->>W: resolve the workspace (waits behind a reset)
  B->>B: token cancelled? answer "request cancelled"
  B->>W: run the tool with a shared cancel flag
  C-->>S: notifications/cancelled, or the transport closes
  S-->>B: token fires: set the flag
  W-->>B: next walked entry, report file or search seed reads the flag
  B-->>S: "request cancelled", workspace handle dropped
```

*Cancellation is cooperative: the flag is read at tool-defined boundaries, and whatever unit is in flight runs to completion.*

A tool body checks the request's token before resolving the workspace and again after a potentially blocked cell read, so a cancelled request never starts its workspace operation. Once the body runs, the token firing, or the request future being dropped (including at shutdown), sets the body's cancel flag. `list_files`, `workspace_search` and `repo_report` read the flag at walked-entry, report-file and search-seed boundaries and answer `request cancelled`; a body that finishes answers its result, so a write that landed is reported even when its request was cancelled.

A hosted text call has no body on the pool: its adapter future is polled on the request's own task, and the token is checked first on every poll. Once the token fires, the cancel flag is set before the adapter runs again, so an adapter parked just before it issues a mutation reads the flag at its issue point and refuses. An adapter that already issued owns the mutation in a task of its own and settles it, so its landing is still answered; dropping the request sets the flag before the adapter future drops.

What runs to completion: one graph or search query with the pass over its rows, one report load or snapshot, one bounded read, a lock wait, and any individual filesystem call. None of these gains in-flight cancellation; each is bounded by its tool's cap rather than the file's size, and together they bound how long a cancelled request can delay the release of its workspace, which matters to a bridge that is unmounting a tenant. A dropped MCP service cancels its requests, and a peer that closes the transport without a cancel notification gets a short drain of pending responses first.

## Configuration

The library has no model or provider configuration. The one policy knob is the media cap: `DEFAULT_MCP_MEDIA_MAX_BYTES` by default, `Server::with_max_media_bytes` for a host, `--max-media-bytes` on the standalone binary. `chan-llm-mcp --config` points at the chan-workspace registry, not at any LLM settings.

## Error boundary

`LlmError` is deliberately small: `Tool`, `Core`, `WriteConflict`, `WriteTooLarge`, `ListingTooLarge`, `PathRefused`, `Io` and `Mcp`. The typed passthroughs preserve the chan-workspace kinds a host branches on (a reload prompt for a conflict, a too-large dialog for a budget), and every other core error flattens into `Core` with its display text.

The MCP layer scrubs outgoing error strings. chan-workspace's display text can carry host absolute paths (a refused special file, a symlink escape), and the MCP client may be a third-party process, so across that boundary an error surfaces as its category plus the numbers an agent can act on (sizes, mtimes, caps), never the host's filesystem layout.

A hosted adapter fails with `HostedTextError`. Its four typed outcomes answer -32603 with a fixed message and a `data.code` a client branches on: `stale_base` with the current base or null, `path_busy`, `write_unflushed` with the applied base or null (applied, disk publication unconfirmed: never replay), and `write_unrecorded` (outcome unknown: re-read first). They pass through a cancelled request, since each states an outcome. `Cancelled` and `Closed` answer the resolver path's texts, and `Other` carries an `LlmError` through a stricter scrub than the standalone one, because an adapter builds `Tool` and `WriteTooLarge` text itself; every other tool failure carries no `data`, and parameter decoding keeps -32602. A base that fails the lineage checks never crosses: it degrades to null, to a failed page, or to a write answered as a success without its evidence.
