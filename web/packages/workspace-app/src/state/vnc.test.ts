// @vitest-environment jsdom

import { describe, expect, test } from "vitest";
import { privacy } from "@chan/web-shared/privacy";
import { sessionWindowId } from "../api/client";
import { onWatchEvent } from "./store.svelte";
import {
  adoptCrossWindowTab,
  allPaneTabs,
  layout,
  openVncInActivePane,
  paneModeLayoutsSemanticallyEqual,
  restoreLayout,
  serializeLayout,
  tabLabel,
  tabTooltip,
  type LeafNode,
  type SerLeaf,
  type VncTab,
} from "./tabs.svelte";
import { vncPlacements } from "./vncDock.svelte";
import { classifyTerminalLink } from "../terminal/linkTarget";
import { resetLayout } from "../__tests__/tabs";

describe("VNC tab lifecycle, persistence, docking, and terminal links", () => {
  test("pane mode compares Unix socket paths including trailing spaces", () => {
    const leaf = (vu: string): SerLeaf => ({ k: "l", t: [{ k: "v", vu }] });
    const baseline = leaf("/tmp/qemu.sock");
    expect(paneModeLayoutsSemanticallyEqual(baseline, leaf("/tmp/qemu.sock"))).toBe(true);
    expect(paneModeLayoutsSemanticallyEqual(baseline, leaf("/tmp/qemu.sock "))).toBe(false);
  });

  test("each open_vnc command opens a new individual VNC tab without replacing existing tabs", () => {
    resetLayout([], { id: "pane-1" });
    const winId = sessionWindowId();

    onWatchEvent({
      type: "window_command",
      window_id: winId,
      command: "open_vnc",
      target: { kind: "tcp", host: "127.0.0.1", port: 5900 },
    });
    onWatchEvent({
      type: "window_command",
      window_id: winId,
      command: "open_vnc",
      target: { kind: "tcp", host: "127.0.0.1", port: 5900 },
    });

    const pane = layout.nodes["pane-1"] as LeafNode;
    expect(pane.tabs).toHaveLength(2);
    expect(pane.tabs[0]!.kind).toBe("vnc");
    expect(pane.tabs[1]!.kind).toBe("vnc");
    expect(pane.tabs[0]!.id).not.toBe(pane.tabs[1]!.id);
    // Without `focus: true`, the second open does not steal focus from the first.
    expect(pane.activeTabId).toBe(pane.tabs[0]!.id);
    expect((pane.tabs[0] as VncTab).keyBarOpen).toBe(true);

    // With `focus: true`, a third open creates a third individual tab and focuses it.
    onWatchEvent({
      type: "window_command",
      window_id: winId,
      command: "open_vnc",
      target: { kind: "tcp", host: "127.0.0.1", port: 5900 },
      focus: true,
    });
    expect(pane.tabs).toHaveLength(3);
    expect(pane.activeTabId).toBe(pane.tabs[2]!.id);
  });

  test("serializes, restores, and adopts TCP and Unix VNC tabs without credentials", async () => {
    resetLayout([], { id: "pane-1" });
    const tcp = openVncInActivePane(
      { kind: "tcp", host: "127.0.0.1", port: 5901 },
      { scaleMode: "actual", viewOnly: true, keyBarOpen: false },
    )!;
    const unix = openVncInActivePane({ kind: "unix", path: "/run/qemu/vm.sock" })!;

    expect(tabLabel(tcp)).toBe("127.0.0.1:5901");
    expect(tabLabel(unix)).toBe("vm.sock");
    expect(tabTooltip(unix)).toBe("vnc+unix:///run/qemu/vm.sock");

    privacy.enabled = true;
    try {
      expect(tabLabel(tcp)).toBe("VNC");
      expect(tabTooltip(unix)).toBe("VNC");
    } finally {
      privacy.enabled = false;
    }

    const serialized = serializeLayout({ terminalSessions: true });
    expect(serialized).not.toBeNull();
    const rawJson = JSON.stringify(serialized);
    expect(rawJson).not.toContain("password");

    resetLayout([], { id: "pane-restored" });
    await restoreLayout(serialized!);
    const restoredPane = layout.nodes[layout.rootId] as LeafNode;
    const restoredVnc = allPaneTabs(restoredPane).filter((t): t is VncTab => t.kind === "vnc");
    expect(restoredVnc).toHaveLength(2);
    expect(restoredVnc[0]!.target).toEqual({ kind: "tcp", host: "127.0.0.1", port: 5901 });
    expect(restoredVnc[0]!.scaleMode).toBe("actual");
    expect(restoredVnc[0]!.viewOnly).toBe(true);
    expect(restoredVnc[0]!.keyBarOpen).toBe(false);
    expect(restoredVnc[1]!.target).toEqual({ kind: "unix", path: "/run/qemu/vm.sock" });
    expect(restoredVnc[1]!.scaleMode).toBe("fit");
    expect(restoredVnc[1]!.viewOnly).toBe(false);
    expect(restoredVnc[1]!.keyBarOpen).toBe(true);

    const placements = vncPlacements(layout, false);
    expect(placements).toHaveLength(2);
    expect(placements[1]!.active).toBe(true);
    expect(placements[1]!.focused).toBe(true);

    const adopted = adoptCrossWindowTab(restoredPane.id, {
      k: "v",
      vh: "::1",
      vp: 5905,
      vs: "a",
      vo: 1,
      vk: 0,
    });
    expect(adopted?.kind).toBe("vnc");
    expect((adopted as VncTab).target).toEqual({ kind: "tcp", host: "::1", port: 5905 });
  });

  test("classifies vnc:// and vnc+unix:// terminal links and refuses embedded credentials", async () => {
    const okTcp = await classifyTerminalLink("vnc://127.0.0.1:5901", async () => null);
    expect(okTcp).toEqual({
      kind: "vnc",
      url: "vnc://127.0.0.1:5901",
      label: "127.0.0.1:5901",
      target: { kind: "tcp", host: "127.0.0.1", port: 5901 },
      refusal: null,
    });

    const okUnix = await classifyTerminalLink("vnc+unix:///tmp/qemu.sock", async () => null);
    expect(okUnix).toEqual({
      kind: "vnc",
      url: "vnc+unix:///tmp/qemu.sock",
      label: "/tmp/qemu.sock",
      target: { kind: "unix", path: "/tmp/qemu.sock" },
      refusal: null,
    });

    const refused = await classifyTerminalLink("vnc://user:pass@127.0.0.1:5900", async () => null);
    expect(refused.kind).toBe("vnc");
    if (refused.kind === "vnc") {
      expect(refused.target).toBeNull();
      expect(refused.refusal).toContain("credentials");
    }
  });
});
