// @vitest-environment jsdom
//
// Download of a pumped tab on each shell, through the cross-shell transfer helper: the desktop saves the tab's own text to its Downloads folder and says why where that fails, the Android app, which cannot save bytes the page made, says so and saves nothing, and a pump that stopped still downloads the tab's text. None of them reads the server's copy. A pump bound to an earlier life of the tab's id is not the tab's: its text is never downloaded for the tab.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

const h = vi.hoisted(() => ({
  /// Whether the host runs the generated download, as the desktop does.
  transfer: false,
  /// Whether the WebView saves bytes the page made, as all but Android do.
  pageBytes: true,
  /// What the desktop's Downloads folder took, and the error it throws.
  desktop: [] as Array<[string, string]>,
  fail: null as Error | null,
}));

vi.mock("../../api/nativeVocabulary", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../../api/nativeVocabulary")>()),
  hostRunsTransfer: (command: string) => h.transfer && command === "begin_generated_download",
  hostSavesPageBytes: () => h.pageBytes,
}));
vi.mock("../../api/desktop", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../../api/desktop")>()),
  saveBytesToDownloads: async (bytes: Uint8Array, filename: string) => {
    if (h.fail !== null) throw h.fail;
    h.desktop.push([new TextDecoder().decode(bytes), filename]);
    return `/home/me/Downloads/${filename}`;
  },
}));
vi.mock("../../api/download", () => ({ downloadBytes: vi.fn(), downloadBlob: vi.fn() }));
vi.mock("../caretIndex");

import "../docSyncReplica.svelte";
import { blank, goLive, installDocSockets, lastDocSocket, load, turns } from "../../__tests__/replicaSync";
import { closeTabsAndForgetKeptDrafts, readTab, resetLayout } from "../../__tests__/tabs";
import { downloadBytes } from "../../api/download";
import { setSocketFactory } from "../../api/transport";
import { setNotifyHandler } from "../notify.svelte";
import { fileOps } from "../store.svelte";
import { replicaReading, resetTabDocsForTests } from "../tabDocs.svelte";
import { clearRecentlyClosedTabsForTest, setTabContentByPerson } from "../tabs.svelte";
import { downloadFile } from "./editor";

const TAB = "pumped-tab";
let notes: string[] = [];

beforeEach(async () => {
  vi.useFakeTimers();
  localStorage.setItem("chan.replica", "1");
  localStorage.setItem("chan.replica.sync", "1");
  h.transfer = false;
  h.pageBytes = true;
  h.desktop.length = 0;
  h.fail = null;
  notes = [];
  setNotifyHandler((msg) => notes.push(msg));
  vi.mocked(downloadBytes).mockClear();
  installDocSockets();
  resetLayout([blank(TAB)]);
  await load(TAB, "hello\n");
});

afterEach(async () => {
  resetTabDocsForTests();
  setSocketFactory(null);
  setNotifyHandler(() => {});
  vi.restoreAllMocks();
  localStorage.clear();
  clearRecentlyClosedTabsForTest();
  await closeTabsAndForgetKeptDrafts();
  vi.useRealTimers();
});

/// The tab's own edit, which the server has not confirmed, then a Download.
async function downloadEdited() {
  setTabContentByPerson(readTab(TAB)!, "hello, local\n");
  await turns();
  const server = vi.spyOn(fileOps, "downloadPathWithProgress").mockImplementation(() => {});
  await downloadFile(readTab(TAB)!);
  return {
    desktop: [...h.desktop],
    browser: vi.mocked(downloadBytes).mock.calls.map(([bytes, name]) => [new TextDecoder().decode(bytes), name]),
    server: server.mock.calls.length,
    notes,
  };
}

describe("Download of a pumped tab", () => {
  test("on the desktop saves the tab's own text to its Downloads folder", async () => {
    goLive();
    h.transfer = true;

    expect(await downloadEdited()).toEqual({ desktop: [["hello, local\n", "a.md"]], browser: [], server: 0, notes: [] });
  });

  test("on the desktop, where the save fails, says why", async () => {
    goLive();
    h.transfer = true;
    h.fail = new Error("no space left on device");

    expect(await downloadEdited()).toEqual({
      desktop: [], browser: [], server: 0, notes: ["Download of a.md failed: no space left on device."],
    });
  });

  test("in the Android app says it is not available and saves nothing", async () => {
    goLive();
    h.pageBytes = false;

    expect(await downloadEdited()).toEqual({
      desktop: [], browser: [], server: 0, notes: ["Download of a.md failed: not available in the Android app yet."],
    });
  });

  test("whose pump stopped saves the tab's own text in the browser", async () => {
    lastDocSocket().deliver({ type: "hello", caps: ["lineage"] });
    await turns();
    const stop = replicaReading(TAB)?.stop;

    expect({ stop, ...(await downloadEdited()) }).toEqual({
      stop: "older-server", desktop: [], browser: [["hello, local\n", "a.md"]], server: 0, notes: [],
    });
  });

  test("whose pump serves an earlier life of its id saves none of that pump's text", async () => {
    goLive();
    setTabContentByPerson(readTab(TAB)!, "hello, local\n");
    await turns();
    // The tab took a new life under the same id, as a reopen does; the pump bound to its earlier life is still there.
    readTab(TAB)!.tabLifetimeId = "another-life";
    const server = vi.spyOn(fileOps, "downloadPathWithProgress").mockImplementation(() => {});

    await downloadFile(readTab(TAB)!);

    expect({
      bound: replicaReading(TAB) !== null,
      browser: vi.mocked(downloadBytes).mock.calls.map(([bytes, name]) => [new TextDecoder().decode(bytes), name]),
      desktop: h.desktop,
      server: server.mock.calls.map(([path]) => path),
    }).toEqual({ bound: true, browser: [], desktop: [], server: ["notes/a.md"] });
  });
});
