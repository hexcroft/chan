// @vitest-environment jsdom
//
// Escape drops Hybrid Nav's draft, and the pane hands each file tab's editor its tab from the layout, keyed by tab id, so the editor stays. The draft held that same tab, so a live-synced document keeps the text its editor shows: another writer's edit heard while Hybrid Nav was up stays in the tab, its hub and its editor, and nothing goes back to the server over it. The app is mounted over the demo workspace; the tab's read names an editable cap, which the demo's own reads do not, and its pump dials a document socket of the test's own.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";
import { EditorView } from "@codemirror/view";

import { demoSocketFactory } from "./demo/socket";
import { demoData, mountApp, press, settle, stubAppEnvironment, unmountApp } from "./__tests__/app";
import { peer } from "./__tests__/replicaPump";
import { blank, docSockets, goLive, installDocSocketsOver, load } from "./__tests__/replicaSync";
import { readTab, resetLayout } from "./__tests__/tabs";
import { hubFor, pumpBindingOf, resetTabDocsForTests } from "./state/tabDocs.svelte";
import { cancelPaneMode, paneMode } from "./state/tabs.svelte";

stubAppEnvironment();

/// Turns enough for an effect, a pump's turn and the frames it answers.
async function turns(): Promise<void> {
  for (let i = 0; i < 4; i += 1) {
    await settle();
    await new Promise((resolve) => setTimeout(resolve, 0));
  }
}

function editor(): EditorView {
  const content = document.querySelector<HTMLElement>(".editor-tab .cm-content");
  if (!content) throw new Error("no editor mounted");
  const view = EditorView.findFromDOM(content);
  if (!view) throw new Error("no EditorView found");
  return view;
}

beforeEach(async () => {
  await mountApp(demoData([{ path: "notes/a.md", kind: "document", size: 5, mtime: 100, content: "hello" }]));
  installDocSocketsOver(demoSocketFactory);
});

afterEach(async () => {
  cancelPaneMode();
  await unmountApp();
  resetTabDocsForTests();
  vi.restoreAllMocks();
  localStorage.clear();
});

describe("Escape over a live-synced document", () => {
  test("another writer's edit heard while Hybrid Nav is up stays in the tab, its hub and its editor, and nothing is pushed back", async () => {
    resetLayout([blank("doc", "notes/a.md")]);
    await load("doc", "hello");
    await turns();
    expect({ pumped: pumpBindingOf(readTab("doc")!) !== null, sockets: docSockets.length }).toEqual({ pumped: true, sockets: 1 });
    const socket = goLive();
    await turns();

    press({ key: ".", code: "Period", ctrlKey: true });
    await turns();
    expect(paneMode.active).toBe(true);
    socket.deliver(peer(5, { from: 5, insert: "!" }, 1));
    await turns();
    const heard = { editor: editor().state.doc.toString(), layout: readTab("doc")!.content };

    press({ key: "Escape", code: "Escape" });
    await turns();
    expect({
      heard, active: paneMode.active, editor: editor().state.doc.toString(), tab: readTab("doc")!.content, hub: hubFor("doc")?.text(),
      pushes: docSockets.flatMap((s) => s.pushes()), sockets: docSockets.length,
    }).toEqual({
      heard: { editor: "hello!", layout: "hello!" },
      active: false, editor: "hello!", tab: "hello!", hub: "hello!", pushes: [], sockets: 1,
    });
  });
});
