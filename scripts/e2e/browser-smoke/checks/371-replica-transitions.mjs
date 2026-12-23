// A replica tab keeps one hub and one numbered queue through every way its
// editor can be remounted or moved while a push of its is unanswered and a
// peer edits the same file, and the held edits go out under the numbers they
// were given.
//
// Engine: headless Chrome through puppeteer-core. It says nothing about
// WebKit.
//
// Page A loads through the fault proxy (`lib/doc-hold-proxy.mjs`) on a window
// of its own; peer page B, in a browser context of its own so neither page is
// ever hidden behind the other, opens the same Markdown file on the server's
// own origin, so only A's document socket crosses the proxy. A's first push is
// held. B moves its caret about once a second, so A's socket keeps hearing
// the server (the caret frames) and the pump's silence clock does not retire
// it: A must cross the proxy on exactly one socket while the push is held.
//
// A types a marker, which stays queued under the hub's client. B types a line
// of its own, which A shows. Then, as check 368 drives them: a switch to
// source, a move of the tab to a second pane through the strip's own drag
// handlers, Hybrid Nav with a swap and Enter, Hybrid Nav with a swap back and
// Escape, and a switch back to the rendered view. After each one, before
// anything is typed, A's editor, tab and hub hold the same text with B's line
// in it, the probe's hub keys and `{client, seq}` queues read exactly as
// before, and a mode switch or move mounted a new editor view. A then types a
// second marker, B a second line, and Ctrl+Z in A must take out A's second
// marker only: B's lines and A's first marker stay.
//
// The push is then released. Every push A sends from then on carries only
// numbers its queue held before the release (a retry is never renumbered),
// together covering that queue; the push the proxy held carried the queue as
// it stood when the first marker was typed. Every editor, hub and the disk
// end on the same text with the first marker and each of B's lines once and
// the undone marker absent, both hubs drained and saved. There is no PUT of
// the file (a forbid rule), no prompt and no recovery banner on either page
// at any time (the pages' whole prompt history, read after each transition
// and at the end), and the proxy's `verifyArms()` and `assertClean()` are
// clean. How many tries B's open from the Files tab took is in the details.
//
// The pre-replica client has no hub probe on a default page and fails at its
// first reading.

import { mkdirSync, rmSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { startDocHoldProxy } from "../lib/doc-hold-proxy.mjs";
import {
  check, consoleRecord, dispatchCommand, endMode, enterMode, paneList, readPanes, shellFor, sleep, swapInto, until,
  waitLayoutSaved,
} from "../lib/hybrid-nav-files.mjs";
import {
  assertQuiet, countIn, diskText, entriesOf, hubOf, insertAt, openAttempts, openFileInPage, openReplicaPage, peerInsert,
  proxiedUrl, queueIdentity, readHubs, readPrompts, waitSettled,
} from "../lib/replica-e2e.mjs";
import { maskTokens } from "../lib/token-mask.mjs";

const RUN = Date.now().toString(36);
const C2S = "client->server";
const VIEW_MARK = "__smoke371View";

/// The editor of the file tab at `path` (copied from check 368): the pane
/// whose strip holds it, and the one CodeMirror editor in that pane.
function readDoc(page, path) {
  return page.evaluate((wanted, mark) => {
    const strips = [...document.querySelectorAll(".pane .tab")].filter((el) => el.getAttribute("title") === wanted);
    const out = { strips: strips.length, mode: !!document.querySelector(".app.pane-mode") };
    const strip = strips[0];
    if (!strip) return out;
    const pane = strip.closest(".pane");
    out.paneId = pane?.getAttribute("data-pane-id") ?? null;
    out.selected = strip.classList.contains("active");
    out.dirty = !!strip.querySelector(".dirty.unsaved");
    const editors = [...(pane?.querySelectorAll(".editor-wrap .editor-tab") ?? [])].filter((el) => el.querySelector(".cm-content"));
    out.editors = editors.length;
    if (editors.length !== 1) return out;
    const editor = editors[0];
    out.surface = editor.querySelector(".md-source") ? "source" : editor.querySelector(".md-wysiwyg-cm6") ? "rendered" : null;
    const view = editor.querySelector(".cm-content")?.cmTile?.root?.view;
    if (!view) return out;
    out.doc = view.state.doc.toString();
    out.remounted = window[mark] ? window[mark] !== view : null;
    return out;
  }, path, VIEW_MARK);
}

async function markView(page, path) {
  const kept = await page.evaluate((wanted, mark) => {
    const strip = [...document.querySelectorAll(".pane .tab")].find((el) => el.getAttribute("title") === wanted);
    const view = strip?.closest(".pane")?.querySelector(".editor-wrap .editor-tab .cm-content")?.cmTile?.root?.view;
    window[mark] = view ?? null;
    return !!view;
  }, path, VIEW_MARK);
  check(kept, `no editor view of ${path} to keep`);
}

async function toggleTo(page, path, want) {
  await dispatchCommand(page, "app.editor.toggleMode");
  return until(`${path} in ${want}`, 15_000, async () => {
    const reading = await readDoc(page, path);
    return reading.surface === want && typeof reading.doc === "string" ? reading : null;
  }, () => readDoc(page, path));
}

/// Move the file tab at `path` to pane `target`'s strip through the strip's
/// own handlers with a replayed DataTransfer (copied from check 368).
function dragTabToPane(page, path, target) {
  return page.evaluate((wanted, paneId) => {
    const source = [...document.querySelectorAll(".pane .tab")].find((el) => el.getAttribute("title") === wanted);
    const strip = document.querySelector(`.pane[data-pane-id="${paneId}"] .tabs`);
    if (!source || !strip) return { source: !!source, strip: !!strip, claimed: false };
    const store = new Map();
    const transfer = (effect) => ({
      effectAllowed: effect,
      dropEffect: effect,
      files: [],
      items: [],
      setData: (type, value) => store.set(type, String(value)),
      getData: (type) => store.get(type) ?? "",
      setDragImage: () => {},
      get types() {
        return [...store.keys()];
      },
    });
    const fire = (node, type, dataTransfer) => {
      const event = new Event(type, { bubbles: true, cancelable: true });
      Object.defineProperty(event, "dataTransfer", { value: dataTransfer });
      node.dispatchEvent(event);
      return event;
    };
    fire(source, "dragstart", transfer(""));
    const over = transfer("move");
    fire(strip, "dragover", over);
    const drop = fire(strip, "drop", over);
    fire(source, "dragend", { dropEffect: drop.defaultPrevented ? "move" : "none", types: [], getData: () => "" });
    return { source: true, strip: true, claimed: drop.defaultPrevented };
  }, path, target);
}

/// Move B's caret between two lines about once a second, so the server has
/// a caret frame to send A while A's push is held.
function keepPeerCaretMoving(page, path) {
  let line = 3;
  let stopped = false;
  const timer = setInterval(() => {
    if (stopped) return;
    line = line === 3 ? 5 : 3;
    page.evaluate((wanted, at) => {
      const tab = [...document.querySelectorAll(".pane .tab")].find((el) => el.getAttribute("title") === wanted);
      const view = tab?.closest(".pane")?.querySelector(".editor-wrap .editor-tab .cm-content")?.cmTile?.root?.view;
      if (view) view.dispatch({ selection: { anchor: view.state.doc.line(Math.min(at, view.state.doc.lines)).from } });
    }, path, line).catch(() => {});
  }, 1_000);
  return () => { stopped = true; clearInterval(timer); };
}

function withAt(text, line, marker) {
  const lines = text.split("\n");
  lines[line - 1] += marker;
  return lines.join("\n");
}

export default {
  name: "replica-transitions",
  async run(ctx) {
    if (!ctx.controlSocket) ctx.skip("control socket not found for the server pid");
    const dir = `replica-371-${RUN}`;
    mkdirSync(join(ctx.workspaceDir, dir));
    const notes = `${dir}/notes-${RUN}.md`;
    const table = `${dir}/side-${RUN}.csv`;
    const stay = `${dir}/stay-${RUN}.csv`;
    const file = join(ctx.workspaceDir, notes);
    const seed = `# Transitions ${RUN}\n\nPeer line one.\n\nPeer line two.\n\nClosing paragraph.\n`;
    const tableSeed = "name,count\nfigs,1\n";
    const stayCsv = "name,count\npears,4\n";
    writeFileSync(file, seed);
    writeFileSync(join(ctx.workspaceDir, table), tableSeed);
    writeFileSync(join(ctx.workspaceDir, stay), stayCsv);
    const record = consoleRecord();
    const out = { steps: [] };
    const proxy = await startDocHoldProxy({ targetUrl: `${new URL(ctx.serverUrl).origin}/` });
    const pages = [];
    let stopCaret = () => {};
    let hold = null;
    let peer = null;
    try {
      proxy.forbid({ id: "no-put", method: "PUT", route: "fs", path: notes });
      const windowId = `replica-371-a-${RUN}`;
      const { page: a, wire } = await openReplicaPage(ctx.browser, proxiedUrl(ctx.serverUrl, proxy.url, windowId));
      pages.push(a);
      record.watch(a, "a");
      await ctx.waitWindowLive(windowId);
      const shell = shellFor(ctx, windowId);
      const first = (await paneList(shell, windowId)).panes[0]?.id;
      check(first, "window A lists no pane");
      out.panes = { first };
      // The first pane keeps a tab of its own, so moving the notes out of it
      // leaves two panes.
      await shell(["open", stay, "--window", windowId, "--pane", first, "--focus"]);
      await until("the first CSV in the first pane", 30_000, async () => (await readPanes(a)).panes.find((p) => p.id === first)?.tabs.includes(stay),
        () => readPanes(a));
      await shell(["open", notes, "--window", windowId, "--pane", first, "--focus"]);
      const tabA = await until("A's hub for the notes", 30_000, async () => {
        const hubs = (await readHubs(a)) ?? [];
        const hit = hubs.filter((h) => h.text === seed);
        return hit.length === 1 && (await readDoc(a, notes)).doc === seed ? hit[0].tabId : null;
      }, async () => ({ hubs: await readHubs(a), editor: await readDoc(a, notes) }));
      await waitSettled(a, { tabId: tabA, path: notes, want: seed, label: "A settled after the load" });

      // B gets a browser context, and so a window, of its own: a tab hidden
      // behind B for four seconds or more redials its sockets when it comes
      // back (the page's wake), which would end A's socket and its held push.
      peer = await ctx.browser.browser().createBrowserContext();
      const { page: b } = await openReplicaPage(peer, proxiedUrl(ctx.serverUrl, ctx.serverUrl, `replica-371-b-${RUN}`));
      pages.push(b);
      record.watch(b, "b");
      const tabB = await openFileInPage(b, notes, seed);
      out.openAttempts = openAttempts(b);
      await waitSettled(b, { tabId: tabB, path: notes, want: seed, label: "B settled after the load" });
      const connections = () => proxy.trace().filter((e) => e.event === "connection" && e.path === notes).length;
      check(connections() === 1, `A crossed the proxy on ${connections()} sockets before the hold`);

      out.visibility = { a: await a.evaluate(() => document.visibilityState), b: await b.evaluate(() => document.visibilityState) };
      check(out.visibility.a === "visible" && out.visibility.b === "visible", `a page is hidden before the hold: ${JSON.stringify(out.visibility)}`);
      hold = proxy.armFrame({ id: "hold-first-push", path: notes, direction: C2S, type: "push", action: "hold", deadlineMs: 60_000 });
      stopCaret = keepPeerCaretMoving(b, notes);
      const m1 = ` M1${RUN}m`;
      let want = withAt(seed, 1, m1);
      await insertAt(a, notes, 1, m1);
      await hold.waitForHeld(1, 15_000);
      const q1 = await until("the first marker queued in A's hub", 10_000, async () => {
        const hub = hubOf(await readHubs(a), tabA);
        return hub?.text === want && hub.queue.length > 0 ? hub.queue : null;
      }, async () => hubOf(await readHubs(a), tabA));
      const heldPush = wire.sent(notes, "push");
      check(heldPush.length === 1, `A sent ${heldPush.length} pushes for the first marker`);
      out.heldPush = entriesOf(heldPush[0].frame);
      out.q1 = q1;
      check(JSON.stringify(out.heldPush) === JSON.stringify(q1), `the held push differs from A's queue: ${JSON.stringify({ push: out.heldPush, queue: q1 })}`);

      const p1 = ` P1${RUN}p`;
      want = withAt(want, 3, p1);
      await peerInsert(b, notes, 3, p1);
      await until("B's line in A's editor and hub", 15_000, async () => {
        const hub = hubOf(await readHubs(a), tabA);
        return hub?.text === want && (await readDoc(a, notes)).doc === want;
      }, async () => ({ hub: hubOf(await readHubs(a), tabA), editor: await readDoc(a, notes) }));

      /// One transition: identity before, `act`, then the same identity, the
      /// text with B's line in the editor and the hub, and the push still held.
      const transition = async (stage, act, accept, mustRemount) => {
        const before = queueIdentity(await readHubs(a));
        await markView(a, notes);
        await act(before);
        const done = await until(`${stage}: A's editor and hub after`, 20_000, async () => {
          const reading = await readDoc(a, notes);
          if (reading.doc !== want || !accept(reading)) return null;
          const hubs = await readHubs(a);
          const hub = hubOf(hubs, tabA);
          return hub?.text === want && hub.content === want ? { reading, hubs } : null;
        }, async () => ({ editor: await readDoc(a, notes), hub: hubOf(await readHubs(a), tabA), want }));
        const after = queueIdentity(done.hubs);
        check(after === before, `${stage}: the hubs' keys or queues changed: ${JSON.stringify({ before: JSON.parse(before), after: JSON.parse(after) })}`);
        if (mustRemount) check(done.reading.remounted === true, `${stage}: no new editor view was mounted: ${JSON.stringify(done.reading)}`);
        check(hold.heldCount === 1, `${stage}: the held push is no longer held (${hold.heldCount})`);
        check(connections() === 1, `${stage}: A's socket was retired while its push was held (${connections()} sockets)`);
        await assertQuiet(a, `${stage}, A`);
        out.steps.push({ stage, surface: done.reading.surface, paneId: done.reading.paneId, identity: JSON.parse(after) });
        return done;
      };
      /// In Hybrid Nav, the draft shows the notes in `paneId` with the same hubs.
      const inDraft = async (stage, paneId, before) => {
        const draft = await until(`${stage}: the notes in the draft`, 20_000, async () => {
          const reading = await readDoc(a, notes);
          return reading.mode && reading.paneId === paneId && reading.doc === want ? reading : null;
        }, () => readDoc(a, notes));
        const during = queueIdentity(await readHubs(a));
        check(during === before, `${stage}: the hubs changed in the mode: ${JSON.stringify({ before: JSON.parse(before), during: JSON.parse(during) })}`);
        out.steps.push({ stage: `${stage}, in the mode`, paneId: draft.paneId });
      };

      await transition("switch to source", () => toggleTo(a, notes, "source"), (r) => r.surface === "source", true);
      const { stdout } = await shell(["pane", "split", "right", "--window", windowId, "--pane", first, "--focus"]);
      const second = String(stdout).trim();
      check(second && second !== first, `the split answered no new pane: ${JSON.stringify(String(stdout))}`);
      out.panes.second = second;
      await shell(["open", table, "--window", windowId, "--pane", second, "--focus"]);
      await until("the CSV in the second pane", 30_000, async () => (await readPanes(a)).panes.find((p) => p.id === second)?.tabs.includes(table),
        () => readPanes(a));
      await until("the CSV's hub", 15_000, async () => ((await readHubs(a)) ?? []).some((h) => h.text === tableSeed && h.queue.length === 0));
      await transition("move to the second pane", async () => {
        out.drag = await dragTabToPane(a, notes, second);
        check(out.drag.claimed, `the second pane's strip did not take the tab: ${JSON.stringify(out.drag)}`);
      }, (r) => r.paneId === second && r.selected, true);
      await waitLayoutSaved(a, windowId, [stay, table, notes], 2);
      await transition("Hybrid Nav committed", async (before) => {
        await enterMode(a);
        await swapInto(a, notes, first, second);
        await inDraft("Hybrid Nav committed", first, before);
        await endMode(a, "Enter");
      }, (r) => !r.mode && r.paneId === first, false);
      await waitLayoutSaved(a, windowId, [stay, table, notes], 2);
      await transition("Hybrid Nav cancelled", async (before) => {
        await enterMode(a);
        await swapInto(a, notes, second, first);
        await inDraft("Hybrid Nav cancelled", second, before);
        await endMode(a, "Escape");
      }, (r) => !r.mode && r.paneId === first, false);
      const notesPane = (await readDoc(a, notes)).paneId;
      await shell(["pane", "focus", notesPane, "--window", windowId]);
      await until("the notes' pane active", 10_000, async () => (await readPanes(a)).focused === notesPane, () => readPanes(a));
      await transition("switch back to rendered", () => toggleTo(a, notes, "rendered"),
        (r) => r.surface === "rendered" && r.paneId === notesPane, true);

      // A second marker, a second peer line, and undo in A.
      const m2 = ` M2${RUN}m`;
      const withM2 = withAt(want, 1, m2);
      await insertAt(a, notes, 1, m2);
      const q2 = await until("the second marker queued", 10_000, async () => {
        const hub = hubOf(await readHubs(a), tabA);
        return hub?.text === withM2 && hub.queue.length > q1.length ? hub.queue : null;
      }, async () => hubOf(await readHubs(a), tabA));
      out.q2 = q2;
      const p2 = ` P2${RUN}p`;
      const withP2 = withAt(withM2, 5, p2);
      await peerInsert(b, notes, 5, p2);
      await until("B's second line in A", 15_000, async () => (await readDoc(a, notes)).doc === withP2, () => readDoc(a, notes));
      want = withAt(want, 5, p2);
      await a.bringToFront();
      await a.evaluate((wanted) => {
        const tab = [...document.querySelectorAll(".pane .tab")].find((el) => el.getAttribute("title") === wanted);
        const pane = tab?.closest(".pane");
        (pane?.querySelector(".editor-wrap .editor-tab.active .cm-content") ?? pane?.querySelector(".editor-wrap .editor-tab .cm-content"))?.cmTile?.root?.view?.focus();
      }, notes);
      await sleep(150);
      await a.keyboard.down("Control");
      await a.keyboard.press("z");
      await a.keyboard.up("Control");
      const undone = await until("the undo taking out A's second marker only", 10_000, async () => {
        const hub = hubOf(await readHubs(a), tabA);
        return hub?.text === want && (await readDoc(a, notes)).doc === want ? hub : null;
      }, async () => ({ editor: (await readDoc(a, notes)).doc, want }));
      out.qBeforeRelease = undone.queue;
      check(hold.heldCount === 1 && connections() === 1, `the push is not held on A's one socket before the release: ${JSON.stringify({ held: hold.heldCount, sockets: connections() })}`);
      await assertQuiet(a, "after the undo, A");

      stopCaret();
      const releasedAt = Date.now();
      hold.release();
      for (const [label, page, tabId] of [["A", a, tabA], ["B", b, tabB]]) {
        const settled = await waitSettled(page, { tabId, path: notes, want, label: `${label} converged`, timeoutMs: 60_000 });
        out[`end${label}`] = { m1: countIn(settled.doc, m1.trim()), m2: countIn(settled.doc, m2.trim()), p1: countIn(settled.doc, p1.trim()), p2: countIn(settled.doc, p2.trim()) };
        out[`prompts${label}`] = await assertQuiet(page, label);
      }
      await until("the converged text on disk", 30_000, () => diskText(file) === want, () => ({ disk: diskText(file), want }));
      const pushed = wire.sent(notes, "push").filter((f) => f.at >= releasedAt).flatMap((f) => entriesOf(f.frame));
      out.pushedAfterRelease = pushed;
      const key = (e) => `${e.client}#${e.seq}`;
      const queued = new Set([...q1, ...out.qBeforeRelease].map(key));
      const renumbered = pushed.filter((e) => !queued.has(key(e)));
      check(renumbered.length === 0, `A pushed numbers its queue never held: ${JSON.stringify({ renumbered, queued: [...queued] })}`);
      const sent = new Set(pushed.map(key));
      const missing = out.qBeforeRelease.filter((e) => !sent.has(key(e)) && !q1.some((h) => key(h) === key(e)));
      check(missing.length === 0, `queued entries never went out after the release: ${JSON.stringify(missing)}`);
      for (const label of ["A", "B"]) {
        const end = out[`end${label}`];
        check(end.m1 === 1 && end.m2 === 0 && end.p1 === 1 && end.p2 === 1, `${label} ends with the markers ${JSON.stringify(end)}`);
      }
      out.putCount = proxy.putCount(notes);
      check(out.putCount === 0, `${out.putCount} PUT of the replica file`);
      out.arms = proxy.verifyArms();
      proxy.assertClean();
      const errors = record.entries.filter((e) => e.type === "error" || e.type === "pageerror");
      check(errors.length === 0, `the pages logged errors: ${JSON.stringify(errors.slice(0, 10))}`);
      return JSON.parse(maskTokens(JSON.stringify(out)));
    } catch (error) {
      stopCaret();
      for (const [i, page] of pages.entries()) {
        if (page.isClosed()) continue;
        await ctx.shot(`371-failure-${i}`, page).catch(() => {});
        out[`hubs${i}`] = await readHubs(page).catch(() => null);
        out[`prompts${i}`] = await readPrompts(page).catch(() => null);
      }
      out.console = record.entries.slice(0, 30);
      const trace = proxy.dumpTrace();
      writeFileSync(join(ctx.outDir, "371-proxy.json"), trace);
      out.trace = JSON.parse(trace).slice(-150);
      error.smokeDetails = JSON.parse(maskTokens(JSON.stringify(out)));
      throw error;
    } finally {
      stopCaret();
      hold?.release();
      for (const page of pages) if (!page.isClosed()) await page.close().catch(() => {});
      await peer?.close().catch(() => {});
      await proxy.close().catch(() => {});
      rmSync(join(ctx.workspaceDir, dir), { recursive: true, force: true });
    }
  },
};
