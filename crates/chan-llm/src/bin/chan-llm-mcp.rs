//! `chan-llm-mcp`: standalone MCP server binary.
//!
//! Any MCP client (Claude Desktop, Claude Code, Cursor, Continue,
//! ...) can spawn this process to gain chan-workspace-sandboxed access
//! to a chan workspace's read/write/list/search tools.
//!
//! Usage:
//!
//!     chan-llm-mcp --workspace /path/to/workspace [--config /path/to/config.toml]
//!                  [--max-media-bytes N]
//!
//! `write_file` writes apply immediately through chan-workspace's
//! sandbox; the MCP client is responsible for any user
//! confirmation before invoking the tool.
//!
//! `--max-media-bytes N` overrides the per-response cap on
//! `read_media` (default 10 MiB). The standalone binary keeps this
//! as a CLI flag so it can stay independent of app settings.

use std::path::PathBuf;
use std::process::ExitCode;

use chan_llm::mcp::Server;
use chan_workspace::Library;

fn main() -> ExitCode {
    // Note: rmcp uses `tracing` for protocol logging but we don't
    // install a subscriber here to keep the binary dep-light. When
    // an MCP client integration breaks, the eprintln paths below
    // surface the actual error; deeper protocol traces are a
    // follow-up (add `tracing-subscriber` under the `mcp` feature).

    let args: Args = match Args::parse(std::env::args().skip(1)) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("chan-llm-mcp: {e}");
            eprintln!();
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };

    if args.help {
        println!("{USAGE}");
        return ExitCode::SUCCESS;
    }

    let Some(workspace_root) = args.workspace else {
        eprintln!("chan-llm-mcp: --workspace is required");
        eprintln!();
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    };

    let config = args
        .config
        .unwrap_or_else(chan_workspace::paths::global_config_path);
    let Some(home) = config.parent() else {
        eprintln!("chan-llm-mcp: --config must name a file");
        return ExitCode::from(2);
    };
    let _writer = match chan_workspace::home_writer_guard::HomeWriterGuard::acquire_shared_in(home)
    {
        Ok(writer) => writer,
        Err(e) => {
            eprintln!("chan-llm-mcp: {e}");
            return ExitCode::FAILURE;
        }
    };
    let lib = match Library::open_at(config) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("chan-llm-mcp: open library: {e}");
            return ExitCode::FAILURE;
        }
    };

    let workspace = match lib.open_workspace(&workspace_root) {
        Ok(d) => d,
        Err(e) => {
            eprintln!(
                "chan-llm-mcp: open workspace {}: {e}",
                workspace_root.display()
            );
            eprintln!(
                "(if the path isn't registered yet, run `chan workspace add {}` first.)",
                workspace_root.display()
            );
            return ExitCode::FAILURE;
        }
    };

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(r) => r,
        Err(e) => {
            eprintln!("chan-llm-mcp: build runtime: {e}");
            return ExitCode::FAILURE;
        }
    };

    let mut server = Server::new(workspace);
    if let Some(cap) = args.max_media_bytes {
        server = server.with_max_media_bytes(cap);
    }
    if let Err(e) = runtime.block_on(server.serve_stdio()) {
        eprintln!("chan-llm-mcp: {e}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

const USAGE: &str = "\
chan-llm-mcp - MCP server exposing chan workspace tools over stdio

USAGE:
    chan-llm-mcp --workspace <path> [--config <path>]
                 [--max-media-bytes <N>]

OPTIONS:
    --workspace <path>           Absolute path of the chan workspace to expose.
                             Must already be registered
                             (use `chan workspace add`).
    --config <path>          Override for the chan-workspace registry config
                             (defaults to ~/.chan/config.toml).
    --max-media-bytes <N>    Hard cap on a single read_media response,
                             in bytes. Default 10 MiB. Oversized files
                             error with `media too large` instead of
                             being silently downscaled.
    -h, --help               Print this help.
";

#[derive(Default)]
struct Args {
    workspace: Option<PathBuf>,
    config: Option<PathBuf>,
    max_media_bytes: Option<u64>,
    help: bool,
}

impl Args {
    fn parse<I: Iterator<Item = String>>(mut it: I) -> Result<Self, String> {
        let mut out = Args::default();
        while let Some(arg) = it.next() {
            match arg.as_str() {
                "--workspace" => {
                    let v = it.next().ok_or("--workspace needs a value")?;
                    out.workspace = Some(PathBuf::from(v));
                }
                "--config" => {
                    let v = it.next().ok_or("--config needs a value")?;
                    out.config = Some(PathBuf::from(v));
                }
                "--max-media-bytes" => {
                    let v = it.next().ok_or("--max-media-bytes needs a value")?;
                    let n: u64 = v
                        .parse()
                        .map_err(|_| format!("--max-media-bytes: not a u64: {v}"))?;
                    out.max_media_bytes = Some(n);
                }
                "-h" | "--help" => out.help = true,
                other => return Err(format!("unknown argument: {other}")),
            }
        }
        Ok(out)
    }
}
