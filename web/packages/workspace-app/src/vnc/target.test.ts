// @vitest-environment jsdom

import { describe, expect, test } from "vitest";
import {
  DEFAULT_VNC_PORT,
  isVncUri,
  parseVncUri,
  validateVncTarget,
  vncTabShortLabel,
  vncTargetLabel,
  vncTargetUri,
  vncWsPath,
} from "./target";

describe("VNC URI parsing and formatting", () => {
  test("parses TCP URIs with default and explicit ports (strict TCP ports, no display shorthand)", () => {
    expect(isVncUri("vnc://127.0.0.1")).toBe(true);
    expect(isVncUri("VNC://localhost:5901")).toBe(true);
    expect(isVncUri("https://example.com")).toBe(false);

    expect(parseVncUri("vnc://127.0.0.1")).toEqual({
      ok: true,
      target: { kind: "tcp", host: "127.0.0.1", port: DEFAULT_VNC_PORT },
    });
    expect(parseVncUri("vnc://127.0.0.1:5901/")).toEqual({
      ok: true,
      target: { kind: "tcp", host: "127.0.0.1", port: 5901 },
    });
    // Strict port number: `:1` stays port 1, never rewritten to 5901.
    expect(parseVncUri("vnc://localhost:1")).toEqual({
      ok: true,
      target: { kind: "tcp", host: "localhost", port: 1 },
    });
    expect(parseVncUri("vnc://[::1]:5902")).toEqual({
      ok: true,
      target: { kind: "tcp", host: "::1", port: 5902 },
    });
    expect(parseVncUri("vnc://[::1]")).toEqual({
      ok: true,
      target: { kind: "tcp", host: "::1", port: DEFAULT_VNC_PORT },
    });
  });

  test("parses Unix socket URIs and enforces absolute socket paths", () => {
    expect(isVncUri("vnc+unix:///tmp/qemu.sock")).toBe(true);
    expect(parseVncUri("vnc+unix:///tmp/qemu.sock")).toEqual({
      ok: true,
      target: { kind: "unix", path: "/tmp/qemu.sock" },
    });
    expect(parseVncUri("vnc+unix://./qemu.sock").ok).toBe(false);
    expect(parseVncUri("vnc+unix:///tmp/").ok).toBe(false);
    expect(parseVncUri("vnc+unix:///tmp/qemu.sock?foo=1").ok).toBe(false);
  });

  test("refuses embedded credentials, port 0, paths, queries, and unbracketed IPv6", () => {
    for (const bad of [
      "vnc://",
      "vnc://.",
      "vnc://..",
      "vnc://-",
      "vnc://_",
      "vnc://a..b",
      "vnc://-bad.host",
      "vnc://bad-.host",
      "vnc+unix:///tmp/../a.sock",
      "vnc+unix:///" + "\u00e9".repeat(54),
      "vnc://user:secret@127.0.0.1:5900",
      "vnc://127.0.0.1:0",
      "vnc://127.0.0.1:70000",
      "vnc://127.0.0.1:abc",
      "vnc://127.0.0.1:5900/path",
      "vnc://127.0.0.1:5900?password=foo",
      "vnc://127.0.0.1:5900#frag",
      "vnc://::1:5900",
      "vnc://[::1",
      "http://127.0.0.1:5900",
    ]) {
      expect(parseVncUri(bad).ok, bad).toBe(false);
    }
  });

  test("validates wire targets and formats labels and WebSocket paths", () => {
    const tcp = validateVncTarget({ kind: "tcp", host: "127.0.0.1", port: 5901 });
    expect(tcp).toEqual({ kind: "tcp", host: "127.0.0.1", port: 5901 });
    expect(vncTargetLabel(tcp!)).toBe("127.0.0.1:5901");
    expect(vncTabShortLabel(tcp!)).toBe("127.0.0.1:5901");
    expect(vncTargetUri(tcp!)).toBe("vnc://127.0.0.1:5901");
    expect(vncWsPath(tcp!, "win-42")).toBe("/api/vnc/ws?host=127.0.0.1&port=5901&w=win-42");

    const ipv6 = validateVncTarget({ kind: "tcp", host: "::1", port: 5900 });
    expect(vncTargetLabel(ipv6!)).toBe("[::1]:5900");
    expect(vncTargetUri(ipv6!)).toBe("vnc://[::1]:5900");

    const unix = validateVncTarget({ kind: "unix", path: "/run/qemu/vm.sock" });
    expect(unix).toEqual({ kind: "unix", path: "/run/qemu/vm.sock" });
    expect(vncTargetLabel(unix!)).toBe("/run/qemu/vm.sock");
    expect(vncTabShortLabel(unix!)).toBe("vm.sock");
    expect(vncTargetUri(unix!)).toBe("vnc+unix:///run/qemu/vm.sock");
    expect(vncWsPath(unix!)).toBe("/api/vnc/ws?unix=%2Frun%2Fqemu%2Fvm.sock");

    expect(validateVncTarget({ kind: "tcp", host: "a@b", port: 5900 })).toBeNull();
    expect(validateVncTarget({ kind: "tcp", host: "127.0.0.1", port: 0 })).toBeNull();
    expect(validateVncTarget({ kind: "unix", path: "rel.sock" })).toBeNull();
  });
});
