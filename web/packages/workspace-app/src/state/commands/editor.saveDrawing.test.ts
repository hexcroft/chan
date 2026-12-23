// @vitest-environment jsdom
//
// Save file on a drawing whose board holds a stroke it has not handed to the tab yet: the board serializes its scene into the tab's buffer after a debounce, and Save file commits it first, so the write carries the stroke the person sees, not the drawing before it. The board is the canvas the tab mounts, over the library stand-in.

import { mount, unmount } from "svelte";
import { afterEach, beforeEach, expect, test, vi } from "vitest";

const { render } = vi.hoisted(() => ({ render: vi.fn() }));
vi.mock("react-dom/client", () => ({ createRoot: () => ({ render, unmount: () => {} }) }));
vi.mock("react", () => ({
  Component: class {
    props: unknown;
    state: Record<string, unknown> = {};
    constructor(props: unknown) { this.props = props; }
  },
  createElement: (type: unknown, props: Record<string, unknown>, child?: unknown) =>
    ({ type, props: child === undefined ? props : { ...props, children: child } }),
}));
vi.mock("@excalidraw/excalidraw", async () => (await import("../../__tests__/excalidrawLibrary")).excalidrawModule);
vi.mock("../../editor/excalidrawAssets", () => ({ configureExcalidrawAssets: () => {} }));
// The drawing stays a classic tab: no live scene session takes it.
vi.mock("../sceneSync.svelte", async (original) => {
  const actual = await original<typeof import("../sceneSync.svelte")>();
  return { ...actual, isSceneSyncEligible: () => false };
});

import FileEditorTab from "../../components/FileEditorTab.svelte";
import { boardPropsFromRender, excalidrawBoard, type BoardProps } from "../../__tests__/excalidrawLibrary";
import { fileTab, readTab, resetLayout } from "../../__tests__/tabs";
import { installEditorDom } from "../../__tests__/wysiwyg";
import { api } from "../../api/client";
import { commandById } from "../commands";
import { setNotifyHandler } from "../notify.svelte";
import { clearRecentlyClosedTabsForTest } from "../tabs.svelte";

import "./editor";

installEditorDom();

const PATH = "notes/board.excalidraw";
const INITIAL = '{"type":"excalidraw","version":2,"source":"chan","elements":[],"appState":{},"files":{}}';
const mounted: ReturnType<typeof mount>[] = [];

beforeEach(() => {
  render.mockReset();
  setNotifyHandler(() => {});
});

afterEach(async () => {
  for (const component of mounted.splice(0)) await unmount(component);
  vi.useRealTimers();
  document.body.innerHTML = "";
  resetLayout([]);
  clearRecentlyClosedTabsForTest();
  setNotifyHandler(() => {});
  vi.restoreAllMocks();
});

test("Save file writes a drawing's stroke its board has not yet handed to the tab", async () => {
  resetLayout([fileTab({ id: "board", path: PATH, fileKind: "text", mode: "canvas", content: INITIAL, saved: INITIAL, savedMtimeNs: "1000000001" })]);
  const tab = readTab("board")!;
  const write = vi.spyOn(api, "write").mockResolvedValue({ mtime: 2, mtime_ns: "2000000002", disk_conflicted: false });
  const ready = new Promise<BoardProps>((resolve) => {
    render.mockImplementation((element: unknown) => resolve(boardPropsFromRender(element)));
  });
  const target = document.body.appendChild(document.createElement("div"));
  mounted.push(mount(FileEditorTab, { target, props: { tab, active: true, focused: true } }));
  await ready;
  const board = excalidrawBoard(() => render.mock.calls.at(-1)![0] as unknown);
  vi.useFakeTimers();
  await board.start();
  board.stroke({ id: "last-stroke", version: 1 });
  vi.advanceTimersByTime(50);
  expect(readTab("board")!.content, "the stroke still waits on the board's debounce").toBe(INITIAL);

  commandById("app.file.save")!.run();
  await vi.advanceTimersByTimeAsync(0);
  await vi.waitFor(() => expect(write).toHaveBeenCalled());

  const written = write.mock.calls.map((call) => call[1] as string);
  expect({ writes: written.length, stroke: written[0]?.includes("last-stroke") }).toEqual({ writes: 1, stroke: true });
});
