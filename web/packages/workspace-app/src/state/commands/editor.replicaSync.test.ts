// @vitest-environment jsdom
//
// The Download command on a pumped tab saves the text the tab holds, which
// the server may lack, through the cross-shell transfer helper, never the
// server's copy. A tab no pump holds downloads the server's copy as before.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

vi.mock("../caretIndex");
vi.mock("../../api/download", () => ({ downloadBytes: vi.fn(), downloadBlob: vi.fn() }));

import "../docSyncReplica.svelte";
import { blank, goLive, installDocSockets, load, turns } from "../../__tests__/replicaSync";
import { closeTabsAndForgetKeptDrafts, readTab, resetLayout } from "../../__tests__/tabs";
import { downloadBytes } from "../../api/download";
import { setSocketFactory } from "../../api/transport";
import { fileOps } from "../store.svelte";
import { resetTabDocsForTests } from "../tabDocs.svelte";
import { clearRecentlyClosedTabsForTest, setTabContentByPerson } from "../tabs.svelte";
import { downloadFile } from "./editor";

const TAB = "pumped-tab";

beforeEach(() => {
  vi.useFakeTimers();
  localStorage.setItem("chan.replica", "1");
  installDocSockets();
  vi.mocked(downloadBytes).mockClear();
});

afterEach(async () => {
  resetTabDocsForTests();
  setSocketFactory(null);
  vi.restoreAllMocks();
  localStorage.clear();
  clearRecentlyClosedTabsForTest();
  await closeTabsAndForgetKeptDrafts();
  vi.useRealTimers();
});

describe("Download", () => {
  test("of a pumped tab saves the tab's own text, which the server lacks, and reads no server copy", async () => {
    localStorage.setItem("chan.replica.sync", "1");
    resetLayout([blank(TAB)]);
    await load(TAB, "hello\n");
    goLive();
    setTabContentByPerson(readTab(TAB)!, "hello, local\n");
    await turns();
    const server = vi.spyOn(fileOps, "downloadPathWithProgress").mockImplementation(() => {});

    await downloadFile(readTab(TAB)!);

    const calls = vi.mocked(downloadBytes).mock.calls;
    expect({
      saved: calls.map(([bytes, name, mime]) => [new TextDecoder().decode(bytes), name, mime]),
      server: server.mock.calls.length,
    }).toEqual({ saved: [["hello, local\n", "a.md", "text/plain"]], server: 0 });
  });

  // A guard: a classic hub's tab downloads the server's copy as it always has.
  test("of a classic hub's tab reads the server's copy", async () => {
    resetLayout([blank(TAB)]);
    await load(TAB, "hello\n");
    const server = vi.spyOn(fileOps, "downloadPathWithProgress").mockImplementation(() => {});

    await downloadFile(readTab(TAB)!);

    expect({ local: vi.mocked(downloadBytes).mock.calls.length, server: server.mock.calls.map((c) => c[0]) })
      .toEqual({ local: 0, server: ["notes/a.md"] });
  });
});
