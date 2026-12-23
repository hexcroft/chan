// @vitest-environment jsdom
//
// The outline's marker follows the editor's scroll in a tab no hub holds, in the source and the rendered editor alike: a scroll marks the heading of the line the editor then shows at its top (its last line, once scrolled to the end), and the person's next move of the caret hands the marker back to the caret's own heading.

import { EditorView } from "@codemirror/view";
import { mount, tick, unmount } from "svelte";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import FileEditorTab from "./FileEditorTab.svelte";
import { fileTab } from "../__tests__/tabs";
import { installDemoWorkspace, uninstallDemoWorkspace } from "../demo/install";
import { trackTimers, type TimerTrack } from "../demo/timers";
import { refreshWorkspace } from "../state/store.svelte";
import { hubFor } from "../state/tabDocs.svelte";
import { layout, type FileTab, type LeafNode } from "../state/tabs.svelte";

class TestResizeObserver {
  observe() {}
  unobserve() {}
  disconnect() {}
}
globalThis.ResizeObserver = TestResizeObserver as unknown as typeof ResizeObserver;
Range.prototype.getClientRects = () => [] as unknown as DOMRectList;
Range.prototype.getBoundingClientRect = () => new DOMRect(0, 0, 0, 0);
Element.prototype.scrollIntoView = () => {};
Object.defineProperty(window, "matchMedia", {
  configurable: true,
  value: (query: string) => ({
    matches: false,
    media: query,
    onchange: null,
    addEventListener() {},
    removeEventListener() {},
    addListener() {},
    removeListener() {},
    dispatchEvent: () => false,
  }),
});

const PANE = "outline-pane";
const PATH = "notes/outline.md";
const TEXT = "# One\n\nfirst\n\n# Two\n\nsecond\n";
const mounted: Array<Record<string, unknown>> = [];
let timers: TimerTrack;

beforeEach(async () => {
  timers = trackTimers();
  installDemoWorkspace({
    metadata: { workspaceRoot: "demo", label: "demo", generatedAt: 1_700_000_000_000, fileCount: 1, textCount: 1 },
    files: [{ path: PATH, kind: "document", size: TEXT.length, mtime: 100, content: TEXT }],
  });
  await refreshWorkspace();
});

afterEach(async () => {
  for (const app of mounted.splice(0)) unmount(app);
  document.body.innerHTML = "";
  await settle(2);
  uninstallDemoWorkspace();
  timers.release();
  localStorage.clear();
  vi.restoreAllMocks();
});

async function settle(turns = 6): Promise<void> {
  for (let i = 0; i < turns; i += 1) {
    await tick();
    await new Promise((r) => setTimeout(r, 0));
  }
}

/// Seats `seed` alone in a pane and mounts its body.
async function host(seed: FileTab): Promise<{ target: HTMLElement; tab: FileTab }> {
  layout.nodes = { [PANE]: { kind: "leaf", id: PANE, tabs: [seed], activeTabId: seed.id } };
  layout.rootId = PANE;
  layout.activePaneId = PANE;
  const tab = (layout.nodes[PANE] as LeafNode).tabs[0] as FileTab;
  const target = document.body.appendChild(document.createElement("div"));
  mounted.push(mount(FileEditorTab, { target, props: { tab, active: true, focused: false } }));
  await settle();
  return { target, tab };
}

function editorOf(target: HTMLElement): EditorView {
  return EditorView.findFromDOM(target.querySelector<HTMLElement>(".cm-content")!)!;
}

/// The heading the outline marks.
function marked(target: HTMLElement): string | null {
  return target.querySelector("li.active")?.textContent?.trim() ?? null;
}

describe("the outline of a tab no hub holds", () => {
  test.each(["source", "wysiwyg"] as const)("marks the heading the %s editor scrolled to, until the caret moves", async (mode) => {
    const { target, tab } = await host(fileTab({ id: "outline-tab", path: PATH, mode, content: TEXT, saved: TEXT, outlineOpen: true, caret: { from: 0, to: 0 } }));
    const view = editorOf(target);
    const atCaret = marked(target);
    // jsdom lays nothing out, so the editor reads as scrolled to its end.
    view.scrollDOM.dispatchEvent(new Event("scroll"));
    // The editor reads the scroll position at its next measure, a frame later.
    await vi.waitFor(() => expect(marked(target)).not.toBe(atCaret), { timeout: 2_000 }).catch(() => {});
    const scrolled = marked(target);
    view.dispatch({ selection: { anchor: 1 } });
    await settle();

    expect({ hub: hubFor(tab.id) !== undefined, atCaret, scrolled, moved: marked(target) }).toEqual({ hub: false, atCaret: "One", scrolled: "Two", moved: "One" });
  });
});
