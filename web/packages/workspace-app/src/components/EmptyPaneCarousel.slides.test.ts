// @vitest-environment jsdom
//
// The Dashboard carousel's slides, mounted: the Search slide's indexing graph
// survives a flip because the carousel seeds it from a shared cache, and the
// Workspace slide shows the read-only dashboard view of the workspace
// inspector. GraphCanvas is replaced by the graph helpers' stand-in, so the
// test reads the nodes the slide hands it.

import { mount, tick, unmount } from "svelte";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

vi.mock("./GraphCanvas.svelte", async () =>
  (await import("../__tests__/graphPanel")).canvasProbeModule(),
);

vi.mock("../api/client", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../api/client")>();
  return {
    ...actual,
    api: {
      ...actual.api,
      indexingState: vi.fn(),
      inspector: vi.fn(async () => null),
      reportDir: vi.fn(async () => null),
      graphStream: vi.fn(async () => ({ nodes: [], edges: [] })),
    },
  };
});

import EmptyPaneCarousel from "./EmptyPaneCarousel.svelte";
import { canvas, installGraphDom, resetGraphServer } from "../__tests__/graphPanel";
import { api } from "../api/client";
import { IndexSpine } from "../graph/indexingSpine";
import { trackTimers, type TimerTrack } from "../demo/timers";
import { graphData } from "../state/graphData.svelte";
import { indexingCache } from "../state/indexingStatus.svelte";

installGraphDom();

const mounted: Array<Record<string, unknown>> = [];
let timers: TimerTrack;

beforeEach(() => {
  timers = trackTimers();
  resetGraphServer();
  graphData.view = { nodes: [], edges: [] };
  graphData.partial = false;
  vi.mocked(api.indexingState).mockReset().mockImplementation(() => new Promise(() => {}));
});

afterEach(() => {
  for (const app of mounted.splice(0)) unmount(app);
  document.body.innerHTML = "";
  indexingCache.revision = undefined;
  indexingCache.tree = null;
  timers.release();
});

async function render(slide: number): Promise<HTMLElement> {
  const target = document.createElement("div");
  document.body.append(target);
  mounted.push(mount(EmptyPaneCarousel, { target, props: { slide, autoRotate: false } }));
  for (let i = 0; i < 4; i += 1) {
    await tick();
    await new Promise((r) => setTimeout(r, 0));
  }
  return target;
}

const rows = [
  { path: "", state: "indexed" as const, children_count: 1, indexable_files: 1, indexed_files: 1 },
  { path: "notes", state: "indexed" as const, children_count: 0, indexable_files: 1, indexed_files: 1 },
];

function seed(): void {
  const tree = new IndexSpine();
  for (const row of rows) tree.put(row);
  indexingCache.tree = tree;
  indexingCache.revision = "1";
}

describe("the Search slide", () => {
  test("draws the cached indexing graph at once, before its first poll answers", async () => {
    seed();
    const target = await render(1);

    expect(target.querySelector(".slide-indexing .indexing-stub"), "no loading stub").toBeNull();
    expect(canvas.props?.nodes.map((n) => n.id)).toEqual(expect.arrayContaining(["", "directory:notes"]));
  });

  test("frames the spine's box in the canvas, with the root as its focal", async () => {
    seed();
    await render(1);

    expect(canvas.props?.focalAnchor).toBe("bounds");
    expect(canvas.props?.focalIds).toEqual([""]);
  });

  test("a second mount shows the last complete tree while a refresh is outstanding", async () => {
    vi.mocked(api.indexingState).mockImplementationOnce(async ({ onEvent }) => {
      onEvent({ type: "meta", root: "", mode: "replace", activity: "idle", file: null });
      onEvent({ type: "nodes", nodes: rows });
      onEvent({ type: "done", revision: "42" });
    });
    await render(1);
    await unmount(mounted.pop()!);
    await render(1);
    expect(vi.mocked(api.indexingState).mock.calls.map(([request]) => request.since)).toEqual([undefined, "42"]);
    expect(canvas.props?.nodes.map((n) => n.id)).toEqual(["", "directory:notes"]);
  });
});

describe("the Workspace slide", () => {
  test("shows the workspace inspector's dashboard view, without its action row", async () => {
    const target = await render(0);
    const slide = target.querySelector(".slide-workspace");
    expect(slide?.querySelector(".kind-chip.workspace")).not.toBeNull();
    expect(slide?.querySelector(".actions-section")).toBeNull();
  });
});
