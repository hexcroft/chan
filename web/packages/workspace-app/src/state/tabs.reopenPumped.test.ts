// @vitest-environment jsdom
//
// Reopen closed tab of a tab a pump held, in a page with Web Locks and recovery copies. The reopened tab is a tab opened to load: none of the closed tab's text is replayed into it, and its load binds a pump. Text the closed tab held that the server had not confirmed stays on this device as its recovery copy, which the reopen's load takes back as the tab's own unconfirmed edits; they go to the server once, by the new pump's push, and nothing writes the text whole. Each page is a simulated one through the real tab, registry, offers and sync modules, with the server's part played on the page's own socket doubles.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import { FakeLockManager } from "../__tests__/fakeLocks";
import { copyIdOf, DISK, pumpedPage, pushesOf, queueOf, TAB, tabOf, typeText } from "../__tests__/pumpedPage";
import { closePages, settle, type Page } from "../__tests__/recoveryHarness";

let manager: FakeLockManager;

beforeEach(() => {
  manager = new FakeLockManager();
  localStorage.clear();
});

afterEach(() => {
  closePages();
  vi.restoreAllMocks();
  localStorage.clear();
});

/// Closes the page's one tab with no question, as a forced close does.
async function close(p: Page): Promise<void> {
  await p.tabs.closeTab(p.tabs.layout.rootId, TAB, { force: true });
  await settle(p);
}

/// What the reopened tab holds: its text and saved text, whether it still loads, and whether a pump is bound to its life.
function held(p: Page) {
  const t = tabOf(p);
  return { content: t.content, saved: t.saved, loading: t.loading, pump: p.tabDocs.pumpBindingOf(t) !== null };
}

/// The numbers the tab's hub still has queued, or null where the tab holds no hub.
function queued(p: Page): string[] | null {
  return p.tabDocs.hubFor(TAB) === undefined ? null : queueOf(p);
}

/// Each document socket dialed from the `from`th on: the id it attaches under, with `names` standing for ids a test cannot spell, the version it names, and whether the page has closed it.
function dialed(p: Page, from: number, names: Record<string, string>) {
  return p.sync!.docSockets.slice(from).map((s) => {
    const client = s.param("client") ?? "";
    return { client: names[client] ?? client, version: s.param("version"), closed: s.closed };
  });
}

describe("Reopen closed tab of a pumped tab", () => {
  test("closed with an edit the server had not confirmed: the reopen loads the file, takes the kept copy back as the tab's unconfirmed edit, and that edit lands once by the new pump's push, with nothing written whole", async () => {
    const p = await pumpedPage(manager, "a");
    p.sync!.goLive();
    await settle(p);
    await typeText(p, `typed ${DISK}`);
    const closedLife = tabOf(p).tabLifetimeId;
    const closedId = copyIdOf(p);
    const sent = pushesOf(p);
    expect(p.copies.storeCopyNow(closedLife).stored, "the closed tab's text is on this device").toBe(true);
    const write = vi.spyOn(p.client.api, "write");

    await close(p);
    const sockets = p.sync!.docSockets.length;
    expect(p.tabs.reopenClosedTab()).toBe(true);
    const reopened = held(p);
    await settle(p);
    const loaded = { ...held(p), newLife: tabOf(p).tabLifetimeId !== closedLife, queue: queued(p), unsaved: p.tabs.holdsUnsavedText(tabOf(p)) };
    p.sync!.goLive();
    await settle(p);
    const resent = pushesOf(p).slice(sent.length);
    p.sync!.land();
    await settle(p);

    expect({
      reopened, loaded, sent, resent,
      landed: { content: tabOf(p).content, text: p.tabDocs.hubFor(TAB)?.text() ?? null, queue: queued(p), unsaved: p.tabs.holdsUnsavedText(tabOf(p)) },
      dialed: dialed(p, sockets, { [closedId]: "closed tab's id", [copyIdOf(p)]: "reopened tab's id" }),
      writes: write.mock.calls.length,
    }).toEqual({
      reopened: { content: "", saved: "", loading: true, pump: false },
      loaded: { content: `typed ${DISK}`, saved: DISK, loading: false, pump: true, newLife: true, queue: sent[0], unsaved: true },
      sent: [sent[0]],
      // The run goes again under the number the closed tab gave it, so a server that already took it lands it once.
      resent: [sent[0]],
      landed: { content: `typed ${DISK}`, text: `typed ${DISK}`, queue: [], unsaved: false },
      // One pump, dialing twice: an attachment pushes only the run of the id it attached under, so the reopened tab's pump attaches under the closed tab's id to send the kept run again, and once that run lands it leaves that socket and attaches under the reopened tab's own id, at the version the landing moved to. The load's own pump, which the kept copy replaced before the load ended, dials nothing.
      dialed: [
        { client: "closed tab's id", version: "1", closed: true },
        { client: "reopened tab's id", version: "2", closed: false },
      ],
      writes: 0,
    });
  });

  test("closed with nothing unconfirmed: the reopen loads the file under a new pump and leaves no copy to take", async () => {
    const p = await pumpedPage(manager, "a");
    p.sync!.goLive();
    await settle(p);
    const write = vi.spyOn(p.client.api, "write");

    await close(p);
    const sockets = p.sync!.docSockets.length;
    expect(p.tabs.reopenClosedTab()).toBe(true);
    const reopened = held(p);
    await settle(p);

    expect({
      reopened,
      loaded: { ...held(p), queue: queued(p), unsaved: p.tabs.holdsUnsavedText(tabOf(p)) },
      dialed: dialed(p, sockets, { [copyIdOf(p)]: "reopened tab's id" }),
      writes: write.mock.calls.length,
    }).toEqual({
      reopened: { content: "", saved: "", loading: true, pump: false },
      loaded: { content: DISK, saved: DISK, loading: false, pump: true, queue: [], unsaved: false },
      // With no run to send again, the pump attaches once, under the reopened tab's own id.
      dialed: [{ client: "reopened tab's id", version: "1", closed: false }],
      writes: 0,
    });
  });
});
