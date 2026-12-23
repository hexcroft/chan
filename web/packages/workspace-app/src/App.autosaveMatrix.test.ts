// @vitest-environment jsdom
//
// The app's autosave effect arms nothing for a pumped tab, with no live-sync key stored, at any point of its life: before its first attach is answered, while a push of its edit is out with no answer, and after a socket that lost such an answer was dialed again. Its text goes out only as the pump's pushes, never whole. A classic tab beside it, loaded while the page opted out of live sync, is armed and written whole as it always has been, so the spies see a write where one is made. The app is mounted over the demo workspace; the pumped tab's read names an editable cap, which the demo's own reads do not, and its pump dials a document socket of the test's own.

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
import { setSocketFactory } from "./api/transport";
import { demoData, mountApp, settle, stubAppEnvironment, unmountApp } from "./__tests__/app";
import { echo, hello, resume } from "./__tests__/replicaPump";
import { blank, DocSocket, docSockets, L1, load } from "./__tests__/replicaSync";
import { readTab, resetLayout } from "./__tests__/tabs";
import { demoSocketFactory } from "./demo/socket";
import { WS_RETRY_MIN_MS } from "./state/replica/pump";
import { pumpBindingOf, resetTabDocsForTests } from "./state/tabDocs.svelte";
import { setTabContentByPerson } from "./state/tabs.svelte";

stubAppEnvironment();

afterEach(async () => {
  await unmountApp();
  resetTabDocsForTests();
  vi.restoreAllMocks();
  localStorage.clear();
  armed.length = 0;
});

/// Only a document socket is the test's: every other socket the demo's backend answers.
function documentSocketsOverTheDemo(): void {
  docSockets.length = 0;
  setSocketFactory((url) => {
    if (!new URL(url).pathname.endsWith("/api/doc/ws")) return demoSocketFactory(url);
    const s = new DocSocket(url);
    docSockets.push(s);
    return s as unknown as WebSocket;
  });
}

function sleep(ms: number): Promise<void> {
  return new Promise((r) => setTimeout(r, ms));
}

test.each(["before attach", "push in doubt", "after reconnect"] as const)("%s: the autosave effect arms nothing for a pumped tab and writes nothing whole; a classic tab beside it is armed and written", async (phase) => {
  await mountApp(demoData([
    { path: "notes/a.md", kind: "document", size: 6, mtime: 100, content: "hello\n" },
    { path: "notes/b.md", kind: "document", size: 6, mtime: 100, content: "hello\n" },
  ]));
  documentSocketsOverTheDemo();
  localStorage.setItem("chan.docsync", "0");
  resetLayout([blank("classic", "notes/b.md"), blank("pumped", "notes/a.md")]);
  await load("classic", "hello\n");
  localStorage.removeItem("chan.docsync");
  await load("pumped", "hello\n");
  await settle();
  const write = vi.spyOn(api, "write").mockResolvedValue({ mtime: 2, mtime_ns: "2000000000" });
  const sync = vi.spyOn(api, "docSync");
  const first = docSockets.at(-1);
  if (phase !== "before attach") first?.deliver(hello(), resume(1, L1));
  await settle();
  armed.length = 0;

  setTabContentByPerson(readTab("pumped")!, "hello!\n");
  setTabContentByPerson(readTab("classic")!, "hello!\n");
  await settle();
  if (phase === "after reconnect") {
    const sent = first?.pushes().at(-1);
    first?.onclose?.({ code: 1006 });
    await sleep(WS_RETRY_MIN_MS + 100);
    await settle();
    const next = docSockets.at(-1);
    if (next !== first && sent !== undefined) next?.deliver(hello(), echo(sent));
    await settle();
    setTabContentByPerson(readTab("pumped")!, "hello!!\n");
    await settle();
  }
  await sleep(1_100);
  await settle();

  expect({
    pumped: pumpBindingOf(readTab("pumped")!) !== null,
    armed: [...new Set(armed)],
    writes: write.mock.calls.map((call) => [call[0], call[1]]),
    syncs: sync.mock.calls.length,
    pushes: docSockets.map((s) => s.pushes().length),
  }).toEqual({
    pumped: true,
    armed: ["classic"],
    writes: [["notes/b.md", "hello!\n"]],
    syncs: 0,
    pushes: { "before attach": [0], "push in doubt": [1], "after reconnect": [1, 1] }[phase],
  });
});
