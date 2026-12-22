// @vitest-environment jsdom
//
// Copies offered beside the tab's own text however that text reads: the side of an answered question its answer did not keep, offered as an alternative in every tab of its path, the answering page's included, even where it equals the text the tab loaded; and the copy a waiting tab kept of its text to let its names go, which names numbered edits and so is offered even where its text equals the file's. The seven-day sweep at app load removes an alternative.
//
// Each page is loaded through `openPage` (fresh module instances over the one jsdom localStorage and one FakeLockManager), with pumped loads on where a test needs a replica.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import { FakeLockManager } from "../__tests__/fakeLocks";
import { closePages, liveReplica, openPage, plantText, replicaHost, settle, storageEvent, type Page } from "../__tests__/recoveryHarness";
import { L1 } from "../__tests__/replicaPump";
import type { FileResponse } from "../api/types";
import { RECOVERY_PREFIX } from "./recoveryCodec";
import type { FileTab } from "./tabs.svelte";

const PATH = "notes/a.md";
const DISK = "hello\n";
const CAP = 2_097_152;
const DAY = 24 * 60 * 60 * 1000;

let manager: FakeLockManager;

beforeEach(() => {
  manager = new FakeLockManager();
  localStorage.clear();
});

afterEach(() => {
  closePages();
  vi.useRealTimers();
  vi.restoreAllMocks();
  localStorage.clear();
});

function tab(p: Page, id = "t1"): FileTab {
  const t = p.harness.readTab(id);
  if (!t) throw new Error(`no tab ${id}`);
  return t;
}

/// What tab `id` offers, first to last: text, source and whether it is worded as an alternative.
function shown(p: Page, id = "t1") {
  return p.offers.copyOffers(tab(p, id).tabLifetimeId).map((o) => ({ text: o.text, source: o.source, alternative: o.alternative === true }));
}

function plantAlternative(text: string, writtenAt = Date.now()): string {
  return plantText({ path: PATH, id: `alt-${writtenAt}`, keyGen: 1, kind: "not-chosen", text, writtenAt });
}

describe("an alternative", () => {
  test("is offered as an alternative in a tab whose saved text it equals", async () => {
    plantAlternative(DISK);
    const b = await openPage(manager, "b");
    b.harness.resetLayout([b.harness.fileTab({ id: "t1", path: PATH, content: DISK, saved: DISK, mode: "source" })]);
    await settle(b);

    expect(shown(b)).toEqual([{ text: DISK, source: "loose", alternative: true }]);
  });

  test("is offered as an alternative in a pumped tab whose loaded text it equals", async () => {
    plantAlternative(DISK);
    const b = await openPage(manager, "b", { sync: true });
    b.harness.resetLayout([b.harness.fileTab({ id: "t1", path: PATH, content: "", saved: "", savedMtime: null, savedMtimeNs: null, loading: true, mode: "source" })]);
    await settle(b);
    const read: FileResponse = {
      path: PATH, content: DISK, mtime: 2, mtime_ns: "2000", authority_version: 1, authority_epoch: L1, writable: true, max_editable_bytes: CAP,
    };
    vi.spyOn(b.client.api, "readStream").mockResolvedValue(read);
    await b.tabs.reloadTabFromDisk("t1");
    await settle(b);

    expect({ pumped: b.tabDocs.hubFor("t1") !== undefined, shown: shown(b) }).toEqual({ pumped: true, shown: [{ text: DISK, source: "loose", alternative: true }] });
  });

  // Control: the seven-day sweep treats an alternative as it treats any other copy past its age.
  test("is removed by the seven-day sweep at app load", async () => {
    const old = plantAlternative("other\n", Date.now() - 8 * DAY);
    const fresh = plantAlternative("newer\n", Date.now() - DAY);
    await openPage(manager, "b");

    expect({ old: localStorage.getItem(old) !== null, fresh: localStorage.getItem(fresh) !== null }).toEqual({ old: false, fresh: true });
  });
});

describe("the copy a waiting tab kept of its text", () => {
  test("is offered in that tab even where its text equals the saved text, since it names numbered edits", async () => {
    vi.useFakeTimers();
    const b = await openPage(manager, "b");
    const host = replicaHost(b);
    b.harness.resetLayout([b.harness.fileTab({ id: "t1", path: PATH, content: DISK, saved: DISK, mode: "source" })]);
    await settle(b);
    const lifetime = tab(b).tabLifetimeId;
    const hub = host.bind("t1", liveReplica(b, DISK, b.copies.copyFieldsOf(lifetime).copyId!));
    b.flush();
    // An edit and its undo: the text is the file's again, with two numbers queued.
    hub.personWrite(`mine\n${DISK}`);
    hub.personWrite(DISK);
    b.flush();
    const kept = b.copies.keepTextAsCopy(lifetime);
    const key = Object.keys(localStorage).find((k) => k.startsWith(RECOVERY_PREFIX) && (JSON.parse(localStorage.getItem(k)!) as { kind: string }).kind === "text");
    storageEvent(b, key ?? null, null, key === undefined ? null : localStorage.getItem(key));
    await settle(b);

    expect({ kept, shown: shown(b) }).toEqual({ kept: "kept", shown: [{ text: DISK, source: "loose", alternative: false }] });
  });
});
