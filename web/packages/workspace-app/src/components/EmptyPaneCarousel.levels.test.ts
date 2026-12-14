// @vitest-environment jsdom
//
// The Search slide observes one directory stream per window. The canvas
// stand-in records the structure, coverage and live activity separately.

import { mount, tick, unmount, type ComponentProps } from "svelte";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

vi.mock("./GraphCanvas.svelte", async () =>
  (await import("../__tests__/graphPanel")).canvasProbeModule(),
);
type InspectorProps = { title: string; reserveSpace: boolean };
const inspector = vi.hoisted(() => ({ props: null as InspectorProps | null }));
vi.mock("./Inspector.svelte", () => ({
  default: (_anchor: unknown, props: InspectorProps) => {
    inspector.props = props;
  },
}));

vi.mock("../api/client", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../api/client")>();
  return {
    ...actual,
    api: {
      ...actual.api,
      indexingState: vi.fn(),
      buildInfo: vi.fn(async () => null),
    },
  };
});

import EmptyPaneCarousel from "./EmptyPaneCarousel.svelte";
import { canvas, installGraphDom, resetGraphServer } from "../__tests__/graphPanel";
import { api } from "../api/client";
import type GraphCanvas from "./GraphCanvas.svelte";
import type { IndexingStateNode } from "../api/types";
import { indexingCache } from "../state/indexingStatus.svelte";

installGraphDom();

const mounted: Array<Record<string, unknown>> = [];
let target: HTMLElement;

beforeEach(() => {
  vi.useFakeTimers();
  resetGraphServer();
  vi.mocked(api.indexingState).mockReset().mockImplementation(serveTree);
  inspector.props = null;
});

afterEach(() => {
  for (const app of mounted.splice(0)) unmount(app);
  document.body.innerHTML = "";
  indexingCache.tree = null;
  indexingCache.revision = undefined;
  indexingCache.error = null;
  vi.useRealTimers();
});

async function settle(): Promise<void> {
  for (let i = 0; i < 3; i += 1) {
    await tick();
    await vi.advanceTimersByTimeAsync(0);
  }
}

/// Mounts the carousel on its Search slide. `props` keeps its accessors, so a
/// test can stand in for a host that binds a prop and see what is written.
async function render(props: Record<string, unknown> = {}): Promise<void> {
  target = document.createElement("div");
  document.body.append(target);
  const all = Object.defineProperties({ slide: 1, autoRotate: false }, Object.getOwnPropertyDescriptors(props));
  mounted.push(mount(EmptyPaneCarousel, { target, props: all }));
  await settle();
}

function node(path: string, children_count = 0, indexable_files = 1, indexed_files = indexable_files): IndexingStateNode {
  const state = indexed_files && indexed_files === indexable_files ? "indexed" : "pending";
  return { path, state, children_count, indexable_files, indexed_files };
}

const rows = [node("", 2, 3, 2), node("docs", 1, 3, 2), node("notes", 0, 0), node("docs/api")];
const meta = { type: "meta", mode: "replace", root: "", activity: "idle", file: null } as const;
type Request = Parameters<typeof api.indexingState>[0];

async function serveTree({ onEvent, since }: Request): Promise<void> {
  onEvent({ ...meta, mode: since ? "unchanged" : "replace" });
  if (!since) onEvent({ type: "nodes", nodes: rows });
  onEvent({ type: "done", revision: "1" });
}

function graph() {
  return canvas.props as ComponentProps<typeof GraphCanvas>;
}

function drawn(): string[] {
  return graph().nodes.map((n) => n.id);
}

async function doubleClick(id: string): Promise<void> {
  canvas.props!.onSelect(id);
  await settle();
  canvas.props!.onSetAsScope();
  await settle();
}

const full = ["", "directory:docs", "directory:notes", "directory:docs/api"];

describe("the Search slide's directory overview", () => {
  test("shows the whole tree with separate coverage for pending, empty and indexed directories", async () => {
    await render();
    expect(drawn()).toEqual(full);
    expect(graph().treeLayout).toBe(true);
    expect(graph().directoryStates).toEqual(new Map([
      ["directory:docs", "pending"],
      ["directory:notes", "empty"],
      ["directory:docs/api", "indexed"],
    ]));
    const legend = target.querySelector(".indexing-legend")!.textContent;
    expect(legend).toContain("no indexable files");
    expect(legend).toContain("pending");
    expect(legend).not.toContain("indexing");
  });

  test("shows a partial tree with unknown coverage until the stream completes", async () => {
    let finish!: () => void;
    vi.mocked(api.indexingState).mockImplementationOnce(async ({ onEvent }) => {
      onEvent(meta);
      onEvent({ type: "nodes", nodes: rows.slice(0, 3) });
      await new Promise<void>((resolve) => { finish = resolve; });
      onEvent({ type: "nodes", nodes: rows });
      onEvent({ type: "done", revision: "1" });
    });
    await render();
    expect(drawn()).toEqual(full.slice(0, 3));
    expect(graph().directoryStates?.get("directory:docs")).toBe("unknown");
    expect(target.querySelector(".indexing-status")?.textContent).toContain("Reading directories");
    finish();
    await settle();
    expect(drawn()).toEqual(full);
    expect(graph().directoryStates?.get("directory:docs")).toBe("pending");
  });

  test("a double-click collapses or expands locally, fitting the reopened branch", async () => {
    await render();
    await doubleClick("directory:docs");
    expect(drawn()).toEqual(full.slice(0, 3));
    expect(graph().expansionFitRequest).toBeNull();
    expect(target.querySelector(".indexing-hint")?.textContent).toContain("collapse or expand");
    await doubleClick("directory:docs");
    expect(new Set(drawn())).toEqual(new Set(full));
    expect(graph().expansionFitRequest?.ids).toEqual(["directory:docs", "", "directory:docs/api"]);
    expect(api.indexingState).toHaveBeenCalledTimes(1);
  });

  test("remembers collapsed branches across stream refreshes", async () => {
    await render({ collapsedIndexDirs: ["docs"] });
    await vi.advanceTimersByTimeAsync(3000);
    expect(drawn()).toEqual(full.slice(0, 3));
    expect(graph().nodes.find((n) => n.id === "directory:docs")?.label).toBe("docs +");
  });

  test("leaves leaf directories and the root alone", async () => {
    await render();
    const original = graph().nodes;
    await doubleClick("directory:notes");
    await doubleClick("");
    expect(graph().nodes).toBe(original);
    expect(graph().expansionFitRequest).toBeNull();
  });

  test("a wide root gives room to a requested branch and zoom reveals more directories", async () => {
    const many = Array.from({ length: 800 }, (_, i) => node("d" + i));
    vi.mocked(api.indexingState).mockImplementationOnce(async ({ onEvent }) => {
      onEvent(meta);
      onEvent({ type: "nodes", nodes: [...rows, ...many] });
      onEvent({ type: "done", revision: "1" });
    });
    await render();
    expect(drawn()).toHaveLength(512);
    expect(drawn()).not.toContain("directory:docs/api");
    expect(target.querySelector(".indexing-status")?.textContent).toContain("292 directories grouped");
    await doubleClick("directory:docs");
    expect(drawn()).toHaveLength(512);
    expect(drawn()).toContain("directory:docs/api");
    graph().onZoom!(1, "directory:docs");
    await settle();
    expect(drawn()).toHaveLength(804);
    await doubleClick("directory:docs");
    graph().onZoom!(0.3, null);
    await settle();
    graph().onZoom!(1, "directory:docs");
    await settle();
    expect(drawn()).toHaveLength(803);
    expect(drawn()).not.toContain("directory:docs/api");
  });

  test("drops vanished expansion, collapse and selection only after a completed replacement", async () => {
    const written: unknown[] = [];
    let finish!: () => void;
    vi.mocked(api.indexingState).mockImplementationOnce(async ({ onEvent }) => {
      onEvent(meta);
      onEvent({ type: "nodes", nodes: [node("", 1)] });
      await new Promise<void>((resolve) => { finish = resolve; });
      onEvent({ type: "nodes", nodes: [node("docs")] });
      onEvent({ type: "done", revision: "1" });
    });
    let opened = ["doc", "docs"];
    let closed = ["notes"];
    let selected: string | null = "directory:notes";
    await render({
      get expandedIndexDirs() { return opened; },
      set expandedIndexDirs(value: string[]) { written.push(value); opened = value; },
      get collapsedIndexDirs() { return closed; },
      set collapsedIndexDirs(value: string[]) { written.push(value); closed = value; },
      get selectedIndexId() { return selected; },
      set selectedIndexId(value: string | null) { written.push(value); selected = value; },
    });
    expect(written).toEqual([]);
    finish();
    await settle();
    expect(opened).toEqual(["docs"]);
    expect(closed).toEqual([]);
    expect(selected).toBeNull();
  });
});

describe("live changes to the Search slide", () => {
  test("unchanged polls leave the layout untouched", async () => {
    await render();
    const { nodes, edges, visibleNodeIds } = graph();
    await vi.advanceTimersByTimeAsync(9000);
    expect(vi.mocked(api.indexingState).mock.calls.map(([r]) => r.since)).toEqual([undefined, "1", "1", "1"]);
    expect(graph().nodes).toBe(nodes);
    expect(graph().edges).toBe(edges);
    expect(graph().visibleNodeIds).toBe(visibleNodeIds);
  });

  test("a coverage patch and an active file change colours without replacing the topology", async () => {
    await render();
    const { nodes, edges } = graph();
    vi.mocked(api.indexingState).mockImplementationOnce(async ({ onEvent }) => {
      onEvent({ ...meta, mode: "patch", activity: "embedding", file: "docs/api/a.md" });
      onEvent({ type: "nodes", nodes: [node("", 2, 3), node("docs", 1, 3)] });
      onEvent({ type: "done", revision: "2" });
    });
    await vi.advanceTimersByTimeAsync(3000);
    await settle();
    expect(graph().directoryStates?.get("directory:docs")).toBe("indexed");
    expect(graph().activeDirs).toEqual(new Set(["directory:docs", "directory:docs/api"]));
    expect(target.querySelector(".indexing-legend")?.textContent).toContain("indexing");
    expect(graph().nodes).toBe(nodes);
    expect(graph().edges).toBe(edges);
    indexingCache.progress("docs/a.md");
    await vi.advanceTimersByTimeAsync(20);
    expect(graph().activeDirs).toEqual(new Set(["directory:docs"]));
    expect(graph().nodes).toBe(nodes);
    expect(graph().edges).toBe(edges);
  });

  test("a scan without a file updates the status without lighting the tree", async () => {
    vi.mocked(api.indexingState).mockImplementationOnce(async ({ onEvent }) => {
      onEvent({ ...meta, activity: "scanning" });
      onEvent({ type: "nodes", nodes: rows });
      onEvent({ type: "done", revision: "1" });
    });
    await render();
    expect(target.querySelector(".indexing-status")?.textContent).toContain("scanning");
    expect(graph().activeDirs?.size).toBe(0);
  });

  test("a failure before first paint shows the error and the next poll recovers", async () => {
    vi.mocked(api.indexingState).mockRejectedValueOnce(new Error("timed out"));
    await render();
    expect(target.querySelector(".indexing-stub")?.textContent).toContain("timed out");
    await vi.advanceTimersByTimeAsync(3000);
    expect(target.querySelector(".indexing-stub")).toBeNull();
    expect(drawn()).toEqual(full);
  });

  test("a failed refresh keeps the previous graph visible", async () => {
    await render();
    vi.mocked(api.indexingState).mockRejectedValueOnce(new Error("timed out"));
    await vi.advanceTimersByTimeAsync(3000);
    expect(target.querySelector(".indexing-status")?.textContent).toContain("timed out");
    expect(target.querySelector(".indexing-stub")).toBeNull();
    expect(drawn()).toEqual(full);
  });
});

describe("Details opened by a click on the Search slide", () => {
  function settling(): boolean {
    return target.querySelector(".indexing-row")!.classList.contains("details-settling");
  }

  test("lets the pointer through and leaves the canvas its width for the length of a double-click", async () => {
    await render();
    canvas.props!.onSelect("directory:docs");
    await settle();

    expect(inspector.props).toMatchObject({ title: "docs", reserveSpace: false });
    expect(settling()).toBe(true);

    await vi.advanceTimersByTimeAsync(499);
    expect(inspector.props!.reserveSpace).toBe(false);
    expect(settling()).toBe(true);

    await vi.advanceTimersByTimeAsync(1);
    await settle();
    expect(inspector.props!.reserveSpace).toBe(true);
    expect(settling()).toBe(false);
  });

  test("keeps its room when the selection moves to another directory", async () => {
    await render();
    canvas.props!.onSelect("directory:docs");
    await vi.advanceTimersByTimeAsync(500);
    await settle();

    canvas.props!.onSelect("directory:notes");
    await settle();

    expect(inspector.props).toMatchObject({ title: "notes", reserveSpace: true });
    expect(settling()).toBe(false);
  });

  test("takes its room at once for a selection its host restored", async () => {
    await render({ selectedIndexId: "directory:docs" });

    expect(inspector.props).toMatchObject({ title: "docs", reserveSpace: true });
    expect(settling()).toBe(false);
  });
});

describe("the Search slide's hint", () => {
  function hint(): string | null {
    return target.querySelector(".indexing-hint")?.textContent?.trim() ?? null;
  }

  test("names the double-click while a listed directory holds directories", async () => {
    await render();

    expect(hint()).toBe("double-click a directory to collapse or expand it");
  });

  test("is not shown when no listed directory holds one", async () => {
    vi.mocked(api.indexingState).mockImplementationOnce(async ({ onEvent }) => {
      onEvent(meta);
      onEvent({ type: "nodes", nodes: [node("", 1), node("notes")] });
      onEvent({ type: "done", revision: "1" });
    });
    await render();

    expect(hint()).toBeNull();
  });
});
