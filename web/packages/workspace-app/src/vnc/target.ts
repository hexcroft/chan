// VNC URI parsing, validation, display labels, and WebSocket path helpers.
//
// Mirrors `crates/chan-shell/src/vnc.rs` in lockstep:
//   - `vnc://host[:port]` uses explicit TCP ports (RFC 7869, default 5900),
//     never display-number shorthand.
//   - `vnc+unix:///abs/path` addresses a Unix domain socket on Unix hosts.
//   - Embedded credentials (`user:pass@`) are refused so passwords never land
//     in shell history, URL hashes, or saved layouts.

import { withTokenQuery } from "../api/transport";

export const VNC_URI_PREFIX = "vnc://";
export const VNC_UNIX_URI_PREFIX = "vnc+unix://";
export const DEFAULT_VNC_PORT = 5900;

const MAX_HOST_LEN = 255;
// The server checks its native sun_path limit. Linux permits up to 107
// bytes and macOS and FreeBSD may reject shorter paths.
const MAX_UNIX_PATH_LEN = 107;

export type VncTarget =
  | { kind: "tcp"; host: string; port: number }
  | { kind: "unix"; path: string };

export type VncParseResult =
  | { ok: true; target: VncTarget }
  | { ok: false; error: string };

function stripSchemeCi(input: string, prefix: string): string | null {
  if (input.length < prefix.length) return null;
  if (input.slice(0, prefix.length).toLowerCase() !== prefix) return null;
  return input.slice(prefix.length);
}

function hasControlOrSpace(text: string): boolean {
  for (let i = 0; i < text.length; i++) {
    const code = text.charCodeAt(i);
    if (code <= 0x20 || code === 0x7f) return true;
  }
  return false;
}

function hasControlOnly(text: string): boolean {
  for (let i = 0; i < text.length; i++) {
    const code = text.charCodeAt(i);
    if (code === 0 || code < 0x20 || code === 0x7f) return true;
  }
  return false;
}

function isValidIpv6Literal(host: string): boolean {
  if (!host.includes(":")) return false;
  try {
    const parsed = new URL(`http://[${host}]/`);
    return parsed.hostname.startsWith("[") && parsed.hostname.endsWith("]");
  } catch {
    return false;
  }
}

export function validateVncTcpHost(host: string): string | null {
  if (!host) return "VNC host is required";
  if (host.length > MAX_HOST_LEN) return `VNC host exceeds ${MAX_HOST_LEN} bytes`;
  if (host.includes("@")) {
    return "VNC URIs must not include credentials; enter passwords in the VNC tab prompt instead";
  }
  if (hasControlOrSpace(host)) return "VNC host contains whitespace or control characters";
  if (host.includes(":")) {
    return isValidIpv6Literal(host) ? null : `invalid IPv6 VNC host "${host}"`;
  }
  const name = host.endsWith(".") ? host.slice(0, -1) : host;
  if (name.split(".").some((label) =>
    !/^[A-Za-z0-9_-]+$/.test(label) || !/[A-Za-z0-9]/.test(label) ||
    label.startsWith("-") || label.endsWith("-")
  )) return "invalid VNC host";
  return null;
}

export function validateVncUnixPath(path: string): string | null {
  if (!path) return "Unix socket VNC path is required";
  if (path.split("/").includes("..") || path.endsWith("/.")) return "Invalid Unix socket VNC path";
  if (new TextEncoder().encode(path).length > MAX_UNIX_PATH_LEN) return `Unix socket VNC path exceeds ${MAX_UNIX_PATH_LEN} bytes`;
  if (!path.startsWith("/")) return "Unix socket VNC path must be absolute (start with /)";
  if (path === "/" || path.endsWith("/")) {
    return "Unix socket VNC path must name a socket file, not a directory";
  }
  if (hasControlOnly(path)) return "Unix socket VNC path contains invalid control characters";
  return null;
}

function parsePort(portStr: string): { ok: true; port: number } | { ok: false; error: string } {
  if (!/^[0-9]+$/.test(portStr)) {
    return {
      ok: false,
      error: `invalid VNC port "${portStr}"; expected a TCP port between 1 and 65535`,
    };
  }
  const port = Number(portStr);
  if (!Number.isInteger(port) || port < 1 || port > 65535) {
    return { ok: false, error: "VNC port must be between 1 and 65535" };
  }
  return { ok: true, port };
}

export function isVncUri(input: string): boolean {
  const trimmed = input.trim();
  return (
    stripSchemeCi(trimmed, VNC_URI_PREFIX) !== null ||
    stripSchemeCi(trimmed, VNC_UNIX_URI_PREFIX) !== null
  );
}

export function parseVncUri(input: string): VncParseResult {
  const trimmed = input.trim();
  const tcpRest = stripSchemeCi(trimmed, VNC_URI_PREFIX);
  if (tcpRest !== null) {
    if (!tcpRest) {
      return { ok: false, error: "vnc:// URI requires a host (for example vnc://127.0.0.1:5900)" };
    }
    if (hasControlOrSpace(tcpRest)) {
      return { ok: false, error: "vnc:// URI contains whitespace or control characters" };
    }
    if (tcpRest.includes("?") || tcpRest.includes("#")) {
      return { ok: false, error: "vnc:// URI must not include a query string or fragment" };
    }
    const authority = tcpRest.endsWith("/") ? tcpRest.slice(0, -1) : tcpRest;
    if (authority.includes("/")) {
      return {
        ok: false,
        error: "vnc:// URI must not include a path; use vnc+unix:///path for sockets",
      };
    }
    if (authority.includes("@")) {
      return {
        ok: false,
        error: "VNC URIs must not include credentials; enter passwords in the VNC tab prompt instead",
      };
    }

    if (authority.startsWith("[")) {
      const close = authority.indexOf("]");
      if (close < 0) return { ok: false, error: "unclosed IPv6 bracket in vnc:// URI" };
      const host = authority.slice(1, close);
      if (!host) return { ok: false, error: "empty IPv6 address in vnc:// URI" };
      if (!isValidIpv6Literal(host)) {
        return { ok: false, error: `invalid IPv6 address [${host}] in vnc:// URI` };
      }
      const tail = authority.slice(close + 1);
      if (tail === "") return { ok: true, target: { kind: "tcp", host, port: DEFAULT_VNC_PORT } };
      if (!tail.startsWith(":")) {
        return { ok: false, error: `unexpected trailing text "${tail}" in vnc:// URI` };
      }
      const parsedPort = parsePort(tail.slice(1));
      if (!parsedPort.ok) return parsedPort;
      return { ok: true, target: { kind: "tcp", host, port: parsedPort.port } };
    }

    const colons = authority.split(":").length - 1;
    if (colons > 1) {
      return {
        ok: false,
        error: "wrap IPv6 VNC hosts in brackets, for example vnc://[::1]:5900",
      };
    }
    if (colons === 1) {
      const idx = authority.indexOf(":");
      const host = authority.slice(0, idx);
      const portStr = authority.slice(idx + 1);
      const hostErr = validateVncTcpHost(host);
      if (hostErr) return { ok: false, error: hostErr };
      const parsedPort = parsePort(portStr);
      if (!parsedPort.ok) return parsedPort;
      return { ok: true, target: { kind: "tcp", host, port: parsedPort.port } };
    }

    const hostErr = validateVncTcpHost(authority);
    if (hostErr) return { ok: false, error: hostErr };
    return { ok: true, target: { kind: "tcp", host: authority, port: DEFAULT_VNC_PORT } };
  }

  const unixRest = stripSchemeCi(trimmed, VNC_UNIX_URI_PREFIX);
  if (unixRest !== null) {
    if (!unixRest) return { ok: false, error: "vnc+unix:// URI requires a socket path" };
    if (unixRest.includes("?") || unixRest.includes("#")) {
      return { ok: false, error: "vnc+unix:// URI must not include a query string or fragment" };
    }
    const err = validateVncUnixPath(unixRest);
    if (err) return { ok: false, error: err };
    return { ok: true, target: { kind: "unix", path: unixRest } };
  }

  return { ok: false, error: "VNC target must start with vnc:// or vnc+unix://" };
}

/// Validate a target decoded from a wire command or saved layout blob.
export function validateVncTarget(raw: unknown): VncTarget | null {
  if (!raw || typeof raw !== "object") return null;
  const candidate = raw as Record<string, unknown>;
  if (candidate.kind === "tcp") {
    const host = typeof candidate.host === "string" ? candidate.host.trim() : "";
    const port = typeof candidate.port === "number" ? candidate.port : DEFAULT_VNC_PORT;
    if (validateVncTcpHost(host) !== null) return null;
    if (!Number.isInteger(port) || port < 1 || port > 65535) return null;
    return { kind: "tcp", host, port };
  }
  if (candidate.kind === "unix") {
    const path = typeof candidate.path === "string" ? candidate.path : "";
    if (validateVncUnixPath(path) !== null) return null;
    return { kind: "unix", path };
  }
  return null;
}

export function vncTargetLabel(target: VncTarget): string {
  if (target.kind === "unix") return target.path;
  return target.host.includes(":")
    ? `[${target.host}]:${target.port}`
    : `${target.host}:${target.port}`;
}

export function vncTabShortLabel(target: VncTarget): string {
  if (target.kind === "tcp") return vncTargetLabel(target);
  const leaf = target.path.split("/").filter(Boolean).at(-1);
  return leaf || target.path;
}

export function vncTargetUri(target: VncTarget): string {
  if (target.kind === "unix") return `${VNC_UNIX_URI_PREFIX}${target.path}`;
  return `${VNC_URI_PREFIX}${vncTargetLabel(target)}`;
}

export function vncWsPath(target: VncTarget, windowId?: string): string {
  const params = new URLSearchParams();
  if (target.kind === "tcp") {
    params.set("host", target.host);
    params.set("port", String(target.port));
  } else {
    params.set("unix", target.path);
  }
  const win = windowId?.trim();
  if (win) params.set("w", win);
  return `/api/vnc/ws?${params.toString()}`;
}

export function vncWsUrl(target: VncTarget, windowId?: string): string {
  const path = withTokenQuery(vncWsPath(target, windowId));
  if (typeof window === "undefined") return path;
  const proto = window.location.protocol === "https:" ? "wss:" : "ws:";
  return `${proto}//${window.location.host}${path}`;
}
