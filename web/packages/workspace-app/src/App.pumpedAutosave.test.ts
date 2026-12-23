// @vitest-environment jsdom
//
// The app's autosave effect arms nothing for a tab a pump holds, whatever unconfirmed text it holds: the pump is the tab's one writer. A classic tab that holds unsaved text beside it is armed and written as it always has been. The app is mounted over the demo workspace; the pumped tab's read names an editable cap, which the demo's own reads do not, and its pump dials a document socket of the test's own.

import { afterEach, expect, test, vi } from "vitest";

/// The tab id of each autosave the app's effect armed.
const armed = vi.hoisted(() => [] as string[]);
vi.mock("./state/tabs.svelte", async (importOriginal) => {
  const actual = await importOriginal<typeof import("./state/tabs.svelte")>();
  return {
    ...actual,
    scheduleAutosave: (...args: Parameters<typeof actual.scheduleAutosave>) => {
      armed.push(args[1]);
      actual.scheduleAutosave(...args);
    },
  };
});

import { api } from "./api/client";
import { demoData, mountApp, settle, stubAppEnvironment, unmountApp } from "./__tests__/app";
import { blank, docSockets, goLive, installDocSocketsOver, load } from "./__tests__/replicaSync";
import { readTab, resetLayout } from "./__tests__/tabs";
import { demoSocketFactory } from "./demo/socket";
import { pumpBindingOf, resetTabDocsForTests } from "./state/tabDocs.svelte";
import { holdsUnsavedText, setTabContentByPerson } from "./state/tabs.svelte";

stubAppEnvironment();

afterEach(async () => {
  await unmountApp();
  resetTabDocsForTests();
  vi.restoreAllMocks();
  localStorage.clear();
  armed.length = 0;
});

test("the autosave effect arms and writes a classic tab that holds unsaved text, and arms nothing for a pumped tab that holds unconfirmed text", async () => {
  await mountApp(demoData([
    { path: "notes/a.md", kind: "document", size: 6, mtime: 100, content: "hello\n" },
    { path: "notes/b.md", kind: "document", size: 6, mtime: 100, content: "hello\n" },
  ]));
  installDocSocketsOver(demoSocketFactory);
  localStorage.setItem("chan.docsync", "0");
  resetLayout([blank("classic", "notes/b.md"), blank("pumped", "notes/a.md")]);
  await load("classic", "hello\n");
  localStorage.removeItem("chan.docsync");
  await load("pumped", "hello\n");
  expect({ pumped: pumpBindingOf(readTab("pumped")!) !== null, sockets: docSockets.length }).toEqual({ pumped: true, sockets: 1 });
  goLive();
  await settle();
  const write = vi.spyOn(api, "write").mockResolvedValue({ mtime: 2, mtime_ns: "2000000000" });
  const sync = vi.spyOn(api, "docSync");
  armed.length = 0;

  expect(setTabContentByPerson(readTab("pumped")!, "hello!\n")).toBe("applied");
  expect(setTabContentByPerson(readTab("classic")!, "hello!\n")).toBe("applied");
  await settle();
  const unsaved = { pumped: holdsUnsavedText(readTab("pumped")!), classic: holdsUnsavedText(readTab("classic")!) };
  await new Promise((r) => setTimeout(r, 1100));
  await settle();

  expect({ unsaved, armed: [...new Set(armed)], writes: write.mock.calls.map((call) => [call[0], call[1]]), syncs: sync.mock.calls.length }).toEqual({
    unsaved: { pumped: true, classic: true },
    armed: ["classic"],
    writes: [["notes/b.md", "hello!\n"]],
    syncs: 0,
  });
});
