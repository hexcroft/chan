// @vitest-environment jsdom

import { afterEach, beforeEach, expect, test, vi } from "vitest";
import type { LanguageGraphDetail } from "../api/types";

vi.mock("./GraphCanvas.svelte", async () =>
  (await import("../__tests__/graphPanel")).canvasProbeModule(),
);
vi.mock("../api/client", async (importOriginal) => {
  const mod = (await import("../__tests__/graphPanel")).graphApiModule(
    await importOriginal<typeof import("../api/client")>(),
  );
  return { ...mod, api: { ...mod.api, languageFiles: vi.fn() } };
});

import GraphPanel from "./GraphPanel.svelte";
import { api } from "../api/client";
import { ApiError } from "../api/errors";
import {
  canvas, fsg, g, graphServer, graphTab, installGraphDom, mountGraphPanel,
  resetGraphServer, settle, unmountGraphPanels, visibleIds,
} from "../__tests__/graphPanel";
import { reportEvent } from "../state/codeReport.svelte";
import { invalidateGraph } from "../state/graphData.svelte";
import { trackTimers, type TimerTrack } from "../demo/timers";
import { layout } from "../state/tabs.svelte";

installGraphDom();

function report(): LanguageGraphDetail {
  return {
    language: "Rust", files: 45, code: 900,
    cocomo: {
      model: "organic", effort_person_months: 1, schedule_months: 1,
      developers: 1, estimated_cost_usd: 1,
    },
    directories: [
      { path: "client/src", label: "src", rank: 1, files: 40, code: 100 },
      { path: "server/src", label: "src", rank: 2, files: 4, code: 800 },
      { path: "", label: "/", rank: 3, files: 1, code: 0 },
    ],
  };
}

let timers: TimerTrack;
beforeEach(() => {
  timers = trackTimers();
  resetGraphServer();
  invalidateGraph();
  vi.clearAllMocks();
  graphServer.tree = "folders";
  graphServer.fs = { nodes: [fsg.dir("")], edges: [] };
  graphServer.view = { nodes: [g.dir("")], edges: [] };
  graphServer.languageDetail = report();
});

afterEach(() => {
  unmountGraphPanels();
  timers.release();
});

function open() {
  return mountGraphPanel(GraphPanel, layout, graphTab({ pendingSelectId: "language:Rust" }));
}

test("an over-cap opener gets the language from the report alone and shares it with Details", async () => {
  const { target, tab } = await open();
  expect(tab.selectedNodeId).toBe("language:Rust");
  expect(graphServer.graphStreamCalls).toBe(0);
  expect(tab.pendingSelectId).toBeNull();
  expect(target.querySelector(".inspector .info > .meta-grid")?.textContent).toContain("45");
  expect(api.languageGraph).toHaveBeenCalledTimes(1);
  expect(canvas.props?.treeLayout).toBe(true);
  expect(canvas.props?.focalAnchor).toBe("bounds");
  expect(canvas.props?.selectedId).toBeNull();
  expect(visibleIds()).toEqual(["", "directory:client", "directory:client/src", "directory:server", "directory:server/src"]);
  expect(canvas.props?.nodeWeights?.get("directory:client/src")).toBe(40);
  expect(canvas.props?.nodeWeights?.get("directory:client")).toBeUndefined();
  expect(canvas.props?.nodes.find((n) => n.id === "directory:server/src")?.label).toBe("server/src · 4");
  const size = target.querySelector<HTMLSelectElement>('[aria-label="Size directories by"]')!;
  size.value = "code";
  size.dispatchEvent(new Event("change", { bubbles: true }));
  await settle();
  expect(canvas.props?.nodeWeights?.get("directory:server/src")).toBe(800);
  expect(canvas.props?.nodeWeights?.get("")).toBe(0);
  expect(target.querySelector(".inspector .dir-name")?.textContent).toBe("server/src");
  expect(api.languageGraph).toHaveBeenCalledTimes(1);
  target.querySelector<HTMLButtonElement>('[aria-label="Leave language view"]')!.click();
  await settle();
  expect(graphServer.graphStreamCalls).toBe(1);
  expect(tab.selectedNodeId).toBeNull();
});

test("directory double-click drills into matching files and Directories restores the overview", async () => {
  vi.mocked(api.languageFiles).mockResolvedValue({ paths: ["server/src/a.rs"], more: false });
  const { target } = await open();
  canvas.props!.onSelect("directory:server/src");
  await settle();
  expect(canvas.props!.selectedId).toBe("directory:server/src");
  expect(api.languageFiles).not.toHaveBeenCalled();
  canvas.props!.onSetAsScope();
  await settle();
  expect(api.languageFiles).toHaveBeenCalledWith("Rust", "server/src", 0, expect.any(AbortSignal));
  expect(visibleIds()).toEqual(["", "directory:server", "directory:server/src", "server/src/a.rs"]);
  canvas.props!.onSelect("server/src/a.rs");
  await settle();
  expect(canvas.props!.selectedId).toBe("server/src/a.rs");
  canvas.props!.onSelect(null);
  await settle();
  expect(canvas.props!.selectedId).toBeNull();
  expect(visibleIds()).toContain("server/src/a.rs");
  const buttons = [...target.querySelectorAll<HTMLButtonElement>('[aria-label="Language view"] button')];
  buttons.find((b) => b.textContent === "Directories")!.click();
  await settle();
  expect(visibleIds()).not.toContain("server/src/a.rs");
  expect(visibleIds()).toContain("directory:client/src");
  expect(api.languageGraph).toHaveBeenCalledTimes(1);
});

test("page controls bound both the directory overview and matching file paths", async () => {
  const directories = Array.from({ length: 129 }, (_, i) => ({
    path: "dir" + i, label: "dir" + i, rank: i + 1, files: 1, code: 1,
  }));
  graphServer.languageDetail = { ...report(), directories, files: 129, code: 129 };
  const paths = directories.map(({ path }) => path + "/mod.rs");
  vi.mocked(api.languageFiles).mockImplementation(async (_, __, offset) => ({
    paths: paths.slice(offset, offset + 128), more: offset + 128 < paths.length,
  }));
  const { target } = await open();
  const next = () => target.querySelector<HTMLButtonElement>('[aria-label="Next page"]')!.click();
  expect(canvas.props!.nodeWeights?.size).toBe(128);
  expect(visibleIds()).not.toContain("directory:dir128");
  next();
  await settle();
  expect(visibleIds()).toEqual(["", "directory:dir128"]);
  const buttons = [...target.querySelectorAll<HTMLButtonElement>('[aria-label="Language view"] button')];
  buttons.find((b) => b.textContent === "Files")!.click();
  await settle();
  expect(api.languageFiles).toHaveBeenLastCalledWith("Rust", "", 0, expect.any(AbortSignal));
  expect(canvas.props!.nodeWeights?.size).toBe(128);
  expect(visibleIds()).not.toContain("dir128/mod.rs");
  next();
  await settle();
  expect(api.languageFiles).toHaveBeenLastCalledWith("Rust", "", 128, expect.any(AbortSignal));
  expect(visibleIds()).toEqual(["", "dir128/mod.rs", "directory:dir128"]);
});

test("a valid empty report retains the language without walking the graph", async () => {
  graphServer.languageDetail = { ...report(), files: 0, code: 0, directories: [] };
  const { target } = await open();
  expect(graphServer.graphStreamCalls).toBe(0);
  expect(target.querySelector('[aria-label="Language view"]')?.textContent).toContain("0 files");
  expect(visibleIds()).toEqual([""]);
});

test("a report toggle drops the language snapshot and restores it from a fresh request", async () => {
  const { target } = await open();
  expect(visibleIds()).toContain("directory:client/src");
  vi.mocked(api.languageGraph).mockRejectedValueOnce(new ApiError(409, "Code reports are disabled"));
  reportEvent("disabled");
  await settle();
  expect(visibleIds()).not.toContain("directory:client/src");
  expect(target.querySelector('[aria-label="Language view"]')?.textContent).toContain("Code reports are disabled.");
  reportEvent("idle");
  await settle();
  expect(visibleIds()).toContain("directory:client/src");
  expect(graphServer.graphStreamCalls).toBe(0);
});

test("a disabled report explains why the view is unavailable and lets the user leave", async () => {
  vi.mocked(api.languageGraph).mockRejectedValueOnce(new ApiError(409, "Code reports are disabled"));
  const { target, tab } = await open();
  expect(target.querySelector('[aria-label="Language view"]')?.textContent).toContain("Code reports are disabled.");
  expect(graphServer.graphStreamCalls).toBe(0);
  target.querySelector<HTMLButtonElement>('[aria-label="Leave language view"]')!.click();
  await settle();
  expect(tab.pendingSelectId).toBeNull();
  expect(graphServer.graphStreamCalls).toBe(1);
});

test("does not materialize the language's file fan while waiting for the report", async () => {
  graphServer.view = {
    nodes: [g.dir(""), g.language("Rust"), g.dir("src"), g.file("src/file.rs")],
    edges: [g.edge("language:Rust", "src/file.rs", "language")],
  };
  vi.mocked(api.languageGraph).mockImplementationOnce(() => new Promise(() => {}));
  await open();
  expect(visibleIds()).not.toContain("src/file.rs");
  const signal = vi.mocked(api.languageGraph).mock.calls[0][1];
  expect(signal?.aborted).toBe(false);
  unmountGraphPanels();
  await settle();
  expect(signal?.aborted).toBe(true);
});
