// An eligible file tab of a default page is a replica: its text lives in a
// per-tab hub that every editor view of the tab mirrors, and its edits travel
// as numbered pushes on its document socket, never as a PUT of the file. The
// page shows `globalThis.__chanReplicaProbe`, whose `hubs()` lists each
// hub's tab id, key, text, unsent `{client, seq}` queue and view count, and
// the text of the tab the layout holds for that id. A page whose storage has
// the check-only key `chan.tabTextProbe` on when a file tab's body mounts
// shows `globalThis.__chanTabTextProbe`, whose `tabs()` lists each mounted
// file tab's id, path and text as the layout holds the tab while the key is
// on, and nothing once it is off; no other page has it. This check drives
// one flow twice: on a default page, and on a page that opted out of live
// sync (`chan.docsync` stored as "0" before its tabs load), whose tabs are
// classic, hold no hub and save by PUT. At its end it takes both keys out of
// storage and the tab text probe off the page.
//
// Engine: headless Chrome through puppeteer-core. It says nothing about
// WebKit.
//
// The replica arm runs first, on a second page of the check's browser
// context with a window id of its own, loaded through a relay
// (`lib/doc-hold-proxy.mjs`) that forbids every PUT of a file and can hold
// what the server sends. The classic arm, the control, runs last on the
// check's own page, which has held no file tab until then: it puts the
// opt-out and the tab text key, and never anything else, in storage before
// anything opens, and reads each tab's text from that probe.
//
// The flow, over each arm's own files: a CSV opens in the window's only
// pane. A long Markdown file then opens at a remembered line: the line is put
// in the caret index the way `state/caretIndex.ts` stores it, and the Search
// panel's path row opens the file, an implicit open that lands the
// remembered caret as a link or a reopen does. Before any click the caret
// must be on that line and in view and the keyboard in the editor, and a
// marker typed with the page's keyboard must land there. Then, each followed
// by a marker typed at the same line:
//
// - a switch to source;
// - a move of the tab to a second pane's strip, which holds a second CSV,
//   through the strip's own dragstart, drop and dragend handlers with a
//   replayed DataTransfer as check 124 drives them;
// - Hybrid Nav entered, the tab's pane swapped with the other and Enter;
// - Hybrid Nav entered, swapped back and Escape;
// - a switch back to the rendered view.
//
// The mode switches and the move must each mount a new editor view. Last, a
// cell of the first CSV is committed in its table.
//
// After each transition, before anything is typed, and after every marker,
// the tab's text as the layout holds it equals what its editor or table
// shows, and the pages show no console error, page error or failure card.
// On the replica arm the tab's hub holds that text too, and every hub's key
// and queue read the same before, in the mode, and after each mode switch,
// move and Hybrid Nav step. Each marker is typed with the server's answers
// on the notes' socket held by the relay, so the echo cannot settle it
// first: the hub's queue must then name the marker's edits under one client,
// numbered on from the last marker's. The page sends no PUT of any file,
// and the notes and the first CSV each attach a document socket. On the
// classic arm the page shows no hub probe at any step and opens no document
// socket.
//
// Saves are the editor's own (a browser owns Ctrl+S). On both arms a record
// wrapped round the page's fetch keeps each PUT of a file with the probes'
// readings at the call. On the classic arm every such PUT must carry exactly
// the text its one mounted tab held then, from the tab text probe, while the
// page shows no hub probe; a later PUT that writes the right text does not
// excuse an earlier one. The PUTs Chrome sent must carry the same bodies,
// and the notes and the first CSV must each have been saved by PUT, the last
// PUT carrying the final text. On both arms each file ends holding its final
// text.
//
// A page whose default tab is no replica (one from before replicas were the
// default) fails the replica arm at its first hub reading.

import { mkdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import {
  check, consoleRecord, dispatchCommand, endMode, enterMode, paneList, readPanes, recordTraffic, shellFor, sleep,
  svelteDevBundle, swapInto, typeAtLineEnd, until, waitFile, waitLayoutSaved,
} from "../lib/hybrid-nav-files.mjs";
import { startDocHoldProxy } from "../lib/doc-hold-proxy.mjs";
import { maskTokens } from "../lib/token-mask.mjs";

const RUN = Date.now().toString(36);
/// The opt-out the classic arm stores before its tabs load.
const OPT_OUT = "chan.docsync";
const S2C = "server->client";
const TAB_TEXT_KEY = "chan.tabTextProbe";
const SEARCH = '[role="dialog"][aria-label="Search"]';
const PUT_RECORD = "__smoke368Puts";
const VIEW_MARK = "__smoke368View";

/// The CodeMirror editor of the file tab at `path`, found through its strip
/// tab: the pane that holds the strip, and the one editor in that pane with a
/// CodeMirror content node. The flow keeps at most one such editor per pane
/// (the CSVs beside it draw tables). In Hybrid Nav the strip and editor are
/// the draft's. `remounted` compares the view with the one `markView` last
/// kept.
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
    const content = editor.querySelector(".cm-content");
    const view = content?.cmTile?.root?.view;
    if (!view) return out;
    const head = view.state.selection.main.head;
    out.doc = view.state.doc.toString();
    out.head = head;
    out.line = view.state.doc.lineAt(head).number;
    // `view.hasFocus` also asks `document.hasFocus()`, which a headless page
    // need not answer true; the keyboard follows the active element.
    out.focused = content.contains(document.activeElement);
    const caret = view.coordsAtPos(head);
    const scroller = view.scrollDOM.getBoundingClientRect();
    out.caretInView = !!caret && caret.top >= scroller.top && caret.bottom <= scroller.bottom;
    out.remounted = window[mark] ? window[mark] !== view : null;
    return out;
  }, path, VIEW_MARK);
}

/// Keep the current view of the tab at `path`, so the next reading says
/// whether a step mounted a new one.
async function markView(page, path) {
  const kept = await page.evaluate((wanted, mark) => {
    const strip = [...document.querySelectorAll(".pane .tab")].find((el) => el.getAttribute("title") === wanted);
    const view = strip?.closest(".pane")?.querySelector(".editor-wrap .editor-tab .cm-content")?.cmTile?.root?.view;
    window[mark] = view ?? null;
    return !!view;
  }, path, VIEW_MARK);
  check(kept, `no editor view of ${path} to keep`);
}

/// The table of the CSV tab at `path` as its cells draw it, by row and column.
function readTable(page, path) {
  return page.evaluate((wanted) => {
    const strip = [...document.querySelectorAll(".pane .tab")].find((el) => el.getAttribute("title") === wanted);
    if (!strip) return { strips: 0 };
    const pane = strip.closest(".pane");
    const tables = [...(pane?.querySelectorAll(".editor-wrap .editor-tab .csv-table") ?? [])];
    const out = { strips: 1, paneId: pane?.getAttribute("data-pane-id") ?? null, tables: tables.length };
    if (tables.length !== 1) return out;
    const rows = [];
    for (const button of tables[0].querySelectorAll("button.cell[data-cell]")) {
      const [r, c] = button.getAttribute("data-cell").split(":").map(Number);
      (rows[r] ??= [])[c] = button.textContent.trim();
    }
    out.rows = rows;
    out.editing = !!tables[0].querySelector("input");
    return out;
  }, path);
}

/// The cells a CSV text holds. The check's CSVs quote nothing.
function cellsOf(text) {
  return text.split("\n").filter((line) => line !== "").map((line) => line.split(","));
}

/// The hub probe's snapshot, or null when the page has no hub probe.
function readHubs(page) {
  return page.evaluate(() => globalThis.__chanReplicaProbe?.hubs() ?? null);
}

function hubOf(hubs, tabId) {
  return hubs?.find((hub) => hub.tabId === tabId) ?? null;
}

/// Every hub's tab id, key and queue, in tab id order: what a remount must
/// leave exactly as it was.
function identity(hubs) {
  return JSON.stringify((hubs ?? [])
    .map(({ tabId, key, queue }) => ({ tabId, key, queue }))
    .sort((a, b) => (a.tabId < b.tabId ? -1 : a.tabId > b.tabId ? 1 : 0)));
}

/// The text of the file tab at `path` as the layout holds the tab now. On
/// the replica arm it is read from the hub probe, in the same snapshot as
/// the tab's hub; on the classic arm, from the tab text probe, by path.
async function readLive(arm, path) {
  if (arm.replica) {
    const hubs = await readHubs(arm.page);
    const hub = hubOf(hubs, arm.tabIds[path]);
    return { hubs, hub, content: hub?.content ?? null };
  }
  const tabs = await arm.page.evaluate(() => globalThis.__chanTabTextProbe?.tabs() ?? null);
  const held = (tabs ?? []).filter((tab) => tab.path === path);
  return { tabs: held, content: held.length === 1 ? held[0].content : null };
}

/// The tab holds `want`, and on the replica arm so does its hub.
function agrees(arm, live, want) {
  return live.content === want && (!arm.replica || live.hub?.text === want);
}

/// Wait until the editor of `path` holds `want` and the tab, and on the
/// replica arm its hub, hold the same text. Answers the reading and the tab's.
async function settled(arm, path, want, label, accept = () => true) {
  return until(label, 20_000, async () => {
    const reading = await readDoc(arm.page, path);
    if (reading.doc !== want || !accept(reading)) return null;
    const live = await readLive(arm, path);
    return agrees(arm, live, want) ? { reading, ...live } : null;
  }, async () => ({ editor: await readDoc(arm.page, path), live: await readLive(arm, path), want }));
}

/// Wait until the table of `path` draws `want` and the tab, and on the
/// replica arm its hub, hold `want`.
async function tableSettled(arm, path, want, label) {
  return until(label, 20_000, async () => {
    const table = await readTable(arm.page, path);
    if (table.editing || JSON.stringify(table.rows) !== JSON.stringify(cellsOf(want))) return null;
    const live = await readLive(arm, path);
    return agrees(arm, live, want) ? { table, ...live } : null;
  }, async () => ({ table: await readTable(arm.page, path), live: await readLive(arm, path), want }));
}

/// The one hub the probe lists that `before` did not, once its text is
/// `want`.
async function newHub(page, before, want, label) {
  const known = new Set((before ?? []).map((hub) => hub.tabId));
  return until(label, 20_000, async () => {
    const hubs = await readHubs(page);
    const fresh = (hubs ?? []).filter((hub) => !known.has(hub.tabId));
    return fresh.length === 1 && fresh[0].text === want ? fresh[0] : null;
  }, async () => ({ before, now: await readHubs(page), want }));
}

/// Console errors and page errors (warnings are kept as evidence only), and
/// any failure card a page shows.
async function assertNoErrors(record, pages, stage) {
  const errors = record.entries.filter((entry) => entry.type === "error" || entry.type === "pageerror" || entry.type === "assert");
  const cards = [];
  for (const [label, page] of pages) {
    if (page.isClosed()) continue;
    const failed = await page.evaluate(() => [...document.querySelectorAll(".pane-failed")]
      .map((el) => el.textContent.replace(/\s+/g, " ").trim().slice(0, 500)));
    for (const text of failed) cards.push({ page: label, text });
  }
  check(errors.length === 0 && cards.length === 0,
    `${stage}: the pages logged ${errors.length} console or page error(s) and show ${cards.length} failure card(s): ${JSON.stringify({ errors: errors.slice(0, 20), cards })}`);
}

async function toggleTo(page, path, want) {
  await dispatchCommand(page, "app.editor.toggleMode");
  return until(`${path} in ${want}`, 15_000, async () => {
    const reading = await readDoc(page, path);
    return reading.surface === want && typeof reading.doc === "string" ? reading : null;
  }, () => readDoc(page, path));
}

/// Open `path` from the Search panel's path row: the panel lists the row for
/// a typed path first, and Enter opens it in the active pane.
async function openFromSearch(page, path) {
  await dispatchCommand(page, "app.search.toggle");
  await page.waitForSelector(`${SEARCH} .search input`, { visible: true, timeout: 15_000 });
  await page.click(`${SEARCH} .search input`, { count: 3 });
  await page.keyboard.press("Backspace");
  await page.type(`${SEARCH} .search input`, path);
  const readRows = () => page.evaluate((panel) => [...document.querySelectorAll(`${panel} .hits li`)].map((li) => ({
    label: li.querySelector(".row1 .path")?.textContent?.trim() ?? "",
    active: li.getAttribute("data-active") === "true",
  })), SEARCH);
  const rows = await until(`the path row for ${path} first and active`, 20_000, async () => {
    const read = await readRows();
    return read[0]?.label === path && read[0].active ? read : null;
  }, readRows);
  await page.keyboard.press("Enter");
  await page.waitForSelector(SEARCH, { hidden: true, timeout: 10_000 });
  return rows.slice(0, 3);
}

/// Put a remembered caret for `path` in the page's caret index, as the
/// editor leaves one: key `chan:caret-index:<workspace root>:<path>`, value
/// `{from, to, updatedAt, path}` (`state/caretIndex.ts`).
function rememberCaret(page, path, offset) {
  return page.evaluate(async (wanted, at) => {
    const token = sessionStorage.getItem("chan.token") ?? new URLSearchParams(location.search).get("t") ?? "";
    const url = new URL("api/workspace", `${location.origin}${location.pathname}`);
    const response = await fetch(url, { headers: token ? { authorization: `Bearer ${token}` } : {} });
    if (!response.ok) throw new Error(`GET api/workspace answered ${response.status}`);
    const { root } = await response.json();
    const key = `chan:caret-index:${root}:${wanted}`;
    localStorage.setItem(key, JSON.stringify({ from: at, to: at, updatedAt: Date.now(), path: wanted }));
    return key;
  }, path, offset);
}

/// Move the file tab at `path` to the end of pane `target`'s strip through the
/// strip's own handlers: dragstart on the tab, dragover and drop on the
/// target strip with the payload dragstart wrote, then dragend on the tab
/// with the effect an accepted drop reports.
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
    const types = [...store.keys()];
    const over = transfer("move");
    fire(strip, "dragover", over);
    const drop = fire(strip, "drop", over);
    // The tab element has left the source strip by now; the browser still
    // ends the drag on it, and its handler still runs.
    fire(source, "dragend", { dropEffect: drop.defaultPrevented ? "move" : "none", types: [], getData: () => "" });
    return { source: true, strip: true, claimed: drop.defaultPrevented, types };
  }, path, target);
}

/// Run in the page: wrap the global fetch to keep, in `window[name]`, each
/// PUT of a file, its body, and what the hub probe and the tab text probe
/// read at the moment the page calls fetch for it. The app's transport looks
/// the global fetch up on every request, so a wrapper put in before the page's
/// scripts or later, before the flow opens anything, sees each save without
/// changing it.
function recordPutCalls(name) {
  const native = window.fetch.bind(window);
  const record = (window[name] = []);
  window.fetch = function (input, init) {
    try {
      const method = String(init?.method ?? (input instanceof Request ? input.method : "GET")).toUpperCase();
      const url = new URL(input instanceof Request ? input.url : String(input), location.href);
      const at = url.pathname.indexOf("/api/fs/");
      if (method === "PUT" && at >= 0) {
        const hubs = globalThis.__chanReplicaProbe?.hubs() ?? null;
        const tabs = globalThis.__chanTabTextProbe?.tabs() ?? null;
        record.push({
          path: decodeURIComponent(url.pathname.slice(at + "/api/fs/".length)),
          body: typeof init?.body === "string" ? init.body : null,
          hubs: hubs ? hubs.map(({ tabId, key, text, content }) => ({ tabId, key, text, content })) : null,
          tabs: tabs ? tabs.map(({ tabId, path, content }) => ({ tabId, path, content })) : null,
          at: Date.now(),
        });
      }
    } catch (error) {
      record.push({ error: String(error), at: Date.now() });
    }
    return native(input, init);
  };
}

/// The PUTs of files Chrome sends for `page`, with their bodies, from now
/// until `stop`.
function recordWire(page) {
  const puts = [];
  const listen = (request) => {
    if (request.method() !== "PUT") return;
    let url;
    try { url = new URL(request.url()); } catch { return; }
    const at = url.pathname.indexOf("/api/fs/");
    if (at < 0) return;
    puts.push({ path: decodeURIComponent(url.pathname.slice(at + "/api/fs/".length)), body: request.postData() ?? null, at: Date.now() });
  };
  page.on("request", listen);
  return { puts, stop: () => page.off("request", listen) };
}

/// A default page on a window of its own, loaded through the relay at
/// `relayPort`, with the PUT record in place before any page script runs.
async function openReplicaWindow(ctx, record, windowId, relayPort) {
  const page = await ctx.browser.newPage();
  record.watch(page, "replica");
  await page.setViewport({ width: 1400, height: 900 });
  await page.evaluateOnNewDocument(recordPutCalls, PUT_RECORD);
  const wire = recordWire(page).puts;
  const traffic = await recordTraffic(page);
  const url = new URL(ctx.serverUrl);
  url.port = String(relayPort);
  url.searchParams.set("w", windowId);
  await page.goto(url.href, { waitUntil: "domcontentloaded", timeout: 60_000 });
  await page.waitForSelector(".pane", { timeout: 30_000 });
  await ctx.waitWindowLive(windowId);
  return { page, traffic, wire };
}

/// Every PUT the page made: the bodies Chrome sent equal the bodies the page
/// handed fetch, path by path and in order. A replica page makes none. On a
/// classic page each body equals the text the tab text probe lists for the
/// one mounted tab at the path at the call, and the page shows no hub probe.
function putFailures(wire, calls, arm) {
  const failures = [];
  for (const call of calls) if (call.error) failures.push(`the PUT record failed: ${call.error}`);
  const made = calls.filter((call) => !call.error);
  const paths = new Set([...wire.map((put) => put.path), ...made.map((put) => put.path)]);
  for (const path of paths) {
    const sent = wire.filter((put) => put.path === path).map((put) => put.body);
    const handed = made.filter((put) => put.path === path).map((put) => put.body);
    if (JSON.stringify(sent) !== JSON.stringify(handed)) {
      failures.push(`the PUTs of ${path} on the wire differ from the ones the page made: ${JSON.stringify({ sent, handed })}`);
    }
  }
  if (arm.replica) {
    if (wire.length > 0 || made.length > 0) {
      failures.push(`the replica page sent ${wire.length} PUT(s) of files (${made.length} through fetch): ${JSON.stringify(wire.map((put) => put.path))}`);
    }
    return failures;
  }
  for (const put of made) {
    if (put.hubs !== null) failures.push(`the page showed a hub probe when the PUT of ${put.path} was made: ${JSON.stringify(put.hubs)}`);
    const held = (put.tabs ?? []).filter((tab) => tab.path === put.path);
    if (held.length !== 1) failures.push(`the tab text probe listed ${held.length} tab(s) for ${put.path} when its PUT was made: ${JSON.stringify(put.tabs)}`);
    else if (held[0].content !== put.body) failures.push(`a PUT of ${put.path} carried ${JSON.stringify(put.body)} while its tab held ${JSON.stringify(held[0].content)}`);
  }
  return failures;
}

/// The flow both arms run, over files of the arm's own under `dir`. `arm`
/// names the page, its window and traffic record, whether its tabs are
/// replicas, the relay a replica page loads through, and `out`, where the
/// arm's readings go.
async function runFlow(ctx, record, pages, dir, arm) {
  const { name, replica, page, traffic, windowId, out, proxy } = arm;
  const tableA = `${dir}/${name}-table-a.csv`;
  const tableB = `${dir}/${name}-table-b.csv`;
  const notes = `${dir}/${name}-notes.md`;
  const tableASeed = "name,count\napples,3\npears,4\n";
  const tableBSeed = "name,count\nfigs,1\nplums,2\n";
  const lines = [`# Replica notes ${RUN} ${name}`, ""];
  for (let i = 1; i <= 40; i++) lines.push(`Paragraph ${i} of the replica notes.`, "");
  const notesSeed = lines.join("\n");
  // A line far enough down that opening at it has to scroll.
  const line = lines.indexOf("Paragraph 30 of the replica notes.") + 1;
  const offset = lines.slice(0, line).join("\n").length;
  writeFileSync(join(ctx.workspaceDir, tableA), tableASeed);
  writeFileSync(join(ctx.workspaceDir, tableB), tableBSeed);
  writeFileSync(join(ctx.workspaceDir, notes), notesSeed);

  Object.assign(out, { windowId, line, offset, files: { tableA, tableB, notes }, steps: [], tabIds: arm.tabIds });
  const step = (label) => ctx.mark(`368:${name}:${label}`);
  // The first marker is typed with no click and no focus call, so this page
  // takes the keyboard before anything opens in it.
  await page.bringToFront();
  const shell = shellFor(ctx, windowId);
  const afterStep = async (stage) => {
    if (replica) {
      check(arm.wire.length === 0, `replica, ${stage}: the page sent a PUT of a file: ${JSON.stringify(arm.wire.map((put) => put.path))}`);
    } else {
      const probe = await page.evaluate(() => typeof globalThis.__chanReplicaProbe);
      check(probe === "undefined", `classic, ${stage}: the page shows a hub probe (${probe})`);
      check(traffic.traffic.sockets.length === 0,
        `classic, ${stage}: the page created document sockets: ${JSON.stringify(traffic.traffic.sockets)}`);
    }
    await assertNoErrors(record, pages, `${name}, ${stage}`);
  };
  const notesText = () => lines.join("\n");
  /// What a step keeps of the tab's own reading.
  const kept = (live) => (replica ? { content: live.content, queue: live.hub?.queue, views: live.hub?.views } : { content: live.content, tabs: live.tabs });
  let typed = 0;
  // The highest number the notes' hub queued so far, and its client.
  let lastSeq = 0;
  let notesClient = null;

  /// Type a marker at the end of the remembered line and wait until the
  /// editor, the tab (and on the replica arm its hub) and the file hold it;
  /// the keyboard must still be in the editor. On the replica arm the
  /// server's first answer on the notes' socket is held while the marker is
  /// typed, so the hub's queue must name the marker's edits under one client,
  /// numbered consecutively on from the last marker's, before the hold ends.
  const resumeTyping = async (stage, { focusFirst = true } = {}) => {
    typed += 1;
    const marker = ` ${replica ? "R" : "B"}${typed}x${RUN}`;
    lines[line - 1] += marker;
    const before = replica ? hubOf(await readHubs(page), arm.tabIds[notes]) : null;
    const answer = replica ? proxy.armFrame({
      id: `notes-answer-${typed}`, path: notes, direction: S2C, count: 1,
      match: (frame) => frame?.type === "updates" || frame?.type === "push-ok",
    }) : null;
    let done;
    try {
      if (focusFirst) await typeAtLineEnd(page, notes, line, marker);
      else await page.keyboard.type(marker);
      if (answer) {
        await answer.waitForHeld(1, 5_000).catch((error) => {
          throw new Error(`${stage}: the server did not answer the marker's push: ${error.message}`);
        });
      }
      done = await settled(arm, notes, notesText(), `${stage}: the marker in the editor and the tab`);
      check(done.reading.focused, `${stage}: the keyboard left the editor after typing: ${JSON.stringify(done.reading)}`);
      if (replica) {
        const queue = done.hub.queue;
        const seqs = queue.map((entry) => entry.seq);
        const clients = [...new Set(queue.map((entry) => entry.client))];
        notesClient ??= clients[0] ?? null;
        const consecutive = seqs.every((seq, i) => i === 0 || seq === seqs[i - 1] + 1);
        check(queue.length > 0 && clients.length === 1 && clients[0] === notesClient && seqs[0] === lastSeq + 1 && consecutive,
          `${stage}: with the echo held the hub's queue does not name the marker's edits after number ${lastSeq} under ${notesClient}: ${JSON.stringify({ before: before?.queue, after: queue })}`);
        lastSeq = seqs.at(-1);
      }
    } finally {
      answer?.release();
    }
    await waitFile(join(ctx.workspaceDir, notes), notesText(), `${stage}: the saved text in the file`);
    // The file holds the text before the page has read the save's answer;
    // the next step starts once the tab reads saved.
    await until(`${stage}: the tab reading saved`, 20_000, async () => (await readDoc(page, notes)).dirty === false, () => readDoc(page, notes));
    out.steps.push({ stage, typed: marker, editor: done.reading, ...kept(done), ...(replica ? { lastSeq } : {}) });
    await afterStep(stage);
    return done;
  };

  /// Run `act`, which remounts or moves the tab, then require, before
  /// anything is typed, the editor and the tab agreeing and, on the replica
  /// arm, the same hub identity as before it. `act` gets the identity read
  /// before it, for readings it takes midway.
  const remount = async (stage, act, accept, { mustRemount }) => {
    const before = replica ? identity(await readHubs(page)) : null;
    await markView(page, notes);
    await act(before);
    const done = await settled(arm, notes, notesText(), `${stage}: the editor and the tab after, before typing`, accept);
    if (replica) {
      const after = identity(done.hubs);
      check(after === before, `${stage}: the hubs' keys or queues changed: ${JSON.stringify({ before: JSON.parse(before), after: JSON.parse(after) })}`);
    }
    if (mustRemount) check(done.reading.remounted === true, `${stage}: no new editor view was mounted: ${JSON.stringify(done.reading)}`);
    out.steps.push({ stage, editor: done.reading, ...kept(done), ...(replica ? { identity: JSON.parse(identity(done.hubs)) } : {}) });
    await afterStep(stage);
    return done;
  };

  /// In Hybrid Nav, the draft's editor and the tab agree in `paneId` and, on
  /// the replica arm, the hubs read as they did before the mode.
  const inDraft = async (stage, paneId, before) => {
    const inMode = await settled(arm, notes, notesText(), `${stage}: the notes in the draft`,
      (reading) => reading.mode && reading.paneId === paneId);
    if (replica) {
      const during = identity(inMode.hubs);
      check(during === before, `${stage}: the hubs' keys or queues changed in the mode: ${JSON.stringify({ before: JSON.parse(before), during: JSON.parse(during) })}`);
    }
    out.steps.push({ stage: `${stage}, in the mode`, editor: inMode.reading, ...kept(inMode) });
    await assertNoErrors(record, pages, `${name}, ${stage}, in the mode`);
  };

  step("first csv");
  const first = (await paneList(shell, windowId)).panes[0]?.id;
  check(first, `${name}: the window lists no pane`);
  out.panes = { first };
  await shell(["open", tableA, "--window", windowId, "--pane", first, "--focus"]);
  await until("the first CSV's table", 30_000, async () => {
    const table = await readTable(page, tableA);
    return table.paneId === first && JSON.stringify(table.rows) === JSON.stringify(cellsOf(tableASeed)) ? table : null;
  }, () => readTable(page, tableA));
  if (replica) {
    // The first probe reading: a page whose default tab is no replica shows
    // no hub probe, and fails here.
    const tableAHub = await until("the probe listing a hub for the first CSV", 5_000, async () => {
      const hubs = await readHubs(page);
      const fresh = (hubs ?? []).filter((hub) => hub.text === tableASeed);
      return fresh.length === 1 ? fresh[0] : null;
    }, async () => ({ probe: await page.evaluate(() => typeof globalThis.__chanReplicaProbe), hubs: await readHubs(page) })).catch(() => null);
    check(tableAHub !== null,
      `replica: the first CSV's tab holds no replica hub on a default page: ${JSON.stringify({ probe: await page.evaluate(() => typeof globalThis.__chanReplicaProbe), hubs: await readHubs(page) })}`);
    check(tableAHub.pump !== undefined, `replica: the first CSV's hub has no pump: ${JSON.stringify(tableAHub)}`);
    arm.tabIds[tableA] = tableAHub.tabId;
  } else {
    // The first tab text reading: a page that put up no tab text probe
    // fails here, not in a wait on the table.
    await until("the tab text probe listing the first CSV", 5_000,
      async () => (await readLive(arm, tableA)).content !== null,
      async () => ({ probe: await page.evaluate(() => typeof globalThis.__chanTabTextProbe), live: await readLive(arm, tableA) }));
  }
  const tableAOpened = await tableSettled(arm, tableA, tableASeed, "the first CSV in its table and its tab");
  out.steps.push({ stage: "first csv", table: tableAOpened.table, ...kept(tableAOpened) });
  await afterStep("the first CSV opened");

  step("open at line");
  out.caretKey = await rememberCaret(page, notes, offset);
  const beforeNotes = replica ? await readHubs(page) : null;
  out.searchRows = await openFromSearch(page, notes);
  if (replica) {
    const notesHub = await newHub(page, beforeNotes, notesSeed, "the probe listing a hub for the notes");
    arm.tabIds[notes] = notesHub.tabId;
    // The first attach answer lands in the hub, not the editor's state, so
    // the caret reading need not wait for it; the hub's pump reads saved
    // once the socket answered.
    await until("the notes' hub attached and saved", 20_000, async () => {
      const hub = hubOf(await readHubs(page), notesHub.tabId);
      return hub?.pump?.reading?.status === "saved" && traffic.socketsFor(notes) > 0;
    }, async () => ({ hub: hubOf(await readHubs(page), notesHub.tabId), sockets: traffic.summary(notes) }));
  }
  const landed = await settled(arm, notes, notesSeed, "the notes at the remembered line, in view and focused, before typing",
    (reading) => reading.paneId === first && reading.line === line && reading.focused && reading.caretInView);
  if (!replica) arm.tabIds[notes] = landed.tabs[0]?.tabId ?? null;
  out.steps.push({ stage: "open at line", editor: landed.reading, ...kept(landed) });
  await ctx.shot(`368-${name}-open-at-line`, page);
  await afterStep("open at line");

  step("type at the line");
  // Typed with no click and no focus call: the open must have left the
  // keyboard in the editor with the caret on the remembered line.
  await resumeTyping("typing at the remembered line", { focusFirst: false });

  step("mode switch");
  await remount("the switch to source", () => toggleTo(page, notes, "source"),
    (reading) => reading.surface === "source", { mustRemount: true });
  await resumeTyping("typing in source");

  step("second pane");
  const { stdout } = await shell(["pane", "split", "right", "--window", windowId, "--pane", first, "--focus"]);
  const second = String(stdout).trim();
  check(second && second !== first, `the split answered no new pane: ${JSON.stringify(String(stdout))}`);
  out.panes.second = second;
  const beforeTableB = replica ? await readHubs(page) : null;
  await shell(["open", tableB, "--window", windowId, "--pane", second, "--focus"]);
  await until("the second CSV's table", 30_000, async () => {
    const table = await readTable(page, tableB);
    return table.paneId === second && JSON.stringify(table.rows) === JSON.stringify(cellsOf(tableBSeed)) ? table : null;
  }, () => readTable(page, tableB));
  if (replica) arm.tabIds[tableB] = (await newHub(page, beforeTableB, tableBSeed, "the probe listing a hub for the second CSV")).tabId;
  const tableBOpened = await tableSettled(arm, tableB, tableBSeed, "the second CSV in its table and its tab");
  out.steps.push({ stage: "second csv", table: tableBOpened.table, ...kept(tableBOpened) });
  await afterStep("the second CSV opened");

  step("move");
  await remount("the move to the second pane", async () => {
    out.drag = await dragTabToPane(page, notes, second);
    check(out.drag.claimed, `the second pane's strip did not take the tab: ${JSON.stringify(out.drag)}`);
  }, (reading) => reading.paneId === second && reading.selected, { mustRemount: true });
  await resumeTyping("typing after the move");

  step("hybrid nav commit");
  await waitLayoutSaved(page, windowId, [tableA, tableB, notes], 2);
  await remount("Hybrid Nav committed", async (before) => {
    out.enterCommit = await enterMode(page);
    out.swapCommit = await swapInto(page, notes, first, second);
    await inDraft("Hybrid Nav committed", first, before);
    await endMode(page, "Enter");
  }, (reading) => !reading.mode && reading.paneId === first, { mustRemount: false });
  await resumeTyping("typing after the commit");

  step("hybrid nav cancel");
  await waitLayoutSaved(page, windowId, [tableA, tableB, notes], 2);
  await remount("Hybrid Nav cancelled", async (before) => {
    out.enterCancel = await enterMode(page);
    out.swapCancel = await swapInto(page, notes, second, first);
    await inDraft("Hybrid Nav cancelled", second, before);
    await endMode(page, "Escape");
  }, (reading) => !reading.mode && reading.paneId === first, { mustRemount: false });
  await resumeTyping("typing after the cancel");

  step("mode switch back");
  // The switch acts on the active pane's tab, and typing focuses an editor
  // without making its pane the active one.
  const notesPane = (await readDoc(page, notes)).paneId;
  await shell(["pane", "focus", notesPane, "--window", windowId]);
  await until("the notes' pane active", 10_000, async () => (await readPanes(page)).focused === notesPane, () => readPanes(page));
  await remount("the switch back to rendered", () => toggleTo(page, notes, "rendered"),
    (reading) => reading.surface === "rendered" && reading.paneId === notesPane, { mustRemount: true });
  await resumeTyping("typing in rendered");

  step("csv cell");
  // The first CSV is now alone in the second pane, since the commit swapped
  // the panes' contents.
  const tableAt = (await readTable(page, tableA)).paneId;
  check(tableAt === second, `the first CSV is not in the second pane: ${JSON.stringify(await readPanes(page))}`);
  const tableAWant = "name,count\napples-edit,3\npears,4\n";
  await page.click(`.pane[data-pane-id="${second}"] .editor-tab.active button.cell[data-cell="1:0"]`);
  await page.waitForSelector(`.pane[data-pane-id="${second}"] .csv-table td input`, { visible: true, timeout: 10_000 });
  await page.keyboard.press("End");
  await page.keyboard.type("-edit");
  await page.keyboard.press("Enter");
  const cell = await tableSettled(arm, tableA, tableAWant, "the committed cell in the table and the tab");
  out.steps.push({ stage: "csv cell", table: cell.table, ...kept(cell) });
  await waitFile(join(ctx.workspaceDir, tableA), tableAWant, "the committed cell in the file");
  await afterStep("the CSV cell committed");

  step("save");
  // Every save has landed: each typed marker and the cell were waited for
  // in their files. The editors, tables, tabs and files agree.
  const final = await settled(arm, notes, notesText(), "the notes at the end");
  await tableSettled(arm, tableB, tableBSeed, "the second CSV at the end");
  await tableSettled(arm, tableA, tableAWant, "the first CSV at the end");
  out.final = { editor: final.reading, ...kept(final), ...(replica ? { hubs: final.hubs } : {}) };
  const failures = [];
  const disk = (path) => readFileSync(join(ctx.workspaceDir, path), "utf8");
  if (disk(notes) !== notesText()) failures.push(`the notes file reads ${JSON.stringify(disk(notes))}`);
  if (disk(tableA) !== tableAWant) failures.push(`the first CSV file reads ${JSON.stringify(disk(tableA))}`);
  if (disk(tableB) !== tableBSeed) failures.push(`the second CSV file reads ${JSON.stringify(disk(tableB))}`);
  // A replica page made no PUT; each PUT of a classic page carried the text
  // its tab held when it was made.
  out.calls = await page.evaluate((key) => window[key] ?? null, PUT_RECORD);
  check(Array.isArray(out.calls), "the page's PUT record is missing");
  failures.push(...putFailures(arm.wire, out.calls, arm));
  const putsOf = (path) => out.calls.filter((put) => put.path === path);
  out.putCounts = Object.fromEntries([notes, tableA, tableB].map((path) => [path, putsOf(path).length]));
  out.sockets = Object.fromEntries([notes, tableA, tableB].map((path) => [path, traffic.socketsFor(path)]));
  if (replica) {
    if (out.sockets[notes] < 1) failures.push(`no document socket opened for ${notes}: ${JSON.stringify(traffic.summary(notes))}`);
    if (out.sockets[tableA] < 1) failures.push(`no document socket opened for ${tableA}: ${JSON.stringify(traffic.summary(tableA))}`);
  } else {
    if (putsOf(notes).length === 0) failures.push("the notes were never saved by PUT");
    if (putsOf(tableA).length === 0) failures.push("the first CSV was never saved by PUT");
    if (putsOf(notes).at(-1)?.body !== notesText()) failures.push(`the last PUT of the notes carried ${JSON.stringify(putsOf(notes).at(-1)?.body)}`);
    if (putsOf(tableA).at(-1)?.body !== tableAWant) failures.push(`the last PUT of the first CSV carried ${JSON.stringify(putsOf(tableA).at(-1)?.body)}`);
  }
  check(failures.length === 0, `${name}, the saves: ${failures.join("; ")}`);
  await ctx.shot(`368-${name}-saved`, page);
  await afterStep("the saves");
  out.svelteDevBundle = await svelteDevBundle(page);
}

/// The replica arm, on a default page of its own loaded through a relay,
/// which it leaves closed.
async function replicaArm(ctx, record, pages, dir, result) {
  const windowId = `replica-368-${RUN}`;
  const out = {};
  result.replica = out;
  const proxy = await startDocHoldProxy({ targetUrl: `${new URL(ctx.serverUrl).origin}/`, deadlineMs: 60_000 });
  let failed = true;
  try {
    proxy.forbid({ id: "no-put", method: "PUT", route: "fs" });
    const { page, traffic, wire } = await openReplicaWindow(ctx, record, windowId, new URL(proxy.url).port);
    pages.push(["replica", page]);
    out.traffic = traffic.traffic;
    out.wire = wire;
    try {
      await runFlow(ctx, record, pages, dir, { name: "replica", replica: true, page, traffic, wire, windowId, out, tabIds: {}, proxy });
    } finally {
      await traffic.detach();
    }
    out.puts = proxy.httpRecords().filter((entry) => entry.method === "PUT").length;
    out.arms = proxy.verifyArms();
    proxy.assertClean();
    await page.close();
    failed = false;
  } finally {
    if (failed) {
      const trace = maskTokens(proxy.dumpTrace());
      out.traceTail = JSON.parse(trace).slice(-80);
      try {
        out.traceFile = `368-replica-trace-${RUN}.json`;
        writeFileSync(join(ctx.outDir, out.traceFile), trace);
      } catch { /* The details hold its tail. */ }
    }
    await proxy.close().catch(() => {});
  }
}

/// The classic control on the check's own page: its tabs load after the
/// page opted out of live sync.
async function classicArm(ctx, record, pages, dir, result) {
  const page = ctx.page;
  const windowId = new URL(page.url()).searchParams.get("w");
  check(windowId, "the check's page has no window id");
  const out = {};
  result.classic = out;
  // Each tab's load reads the opt-out as it starts, and the page reads the
  // tab text key when a file tab's body registers; it holds no tab yet, so
  // both keys are in storage before any load or body can read them.
  out.before = await page.evaluate((key, optOut) => {
    localStorage.setItem(key, "1");
    localStorage.setItem(optOut, "0");
    return {
      hubProbe: typeof globalThis.__chanReplicaProbe,
      tabProbe: typeof globalThis.__chanTabTextProbe,
      bodies: document.querySelectorAll(".editor-wrap .editor-tab").length,
    };
  }, TAB_TEXT_KEY, OPT_OUT);
  check(out.before.hubProbe === "undefined" && out.before.tabProbe === "undefined" && out.before.bodies === 0,
    `classic: the page is not an ordinary one with no file tab before the arm: ${JSON.stringify(out.before)}`);
  // The page has loaded, so the PUT record goes in now, before the flow
  // opens anything to save.
  await page.evaluate(recordPutCalls, PUT_RECORD);
  const wire = recordWire(page);
  out.wire = wire.puts;
  const traffic = await recordTraffic(page);
  try {
    await runFlow(ctx, record, pages, dir, { name: "classic", replica: false, page, traffic, wire: wire.puts, windowId, out, tabIds: {} });
  } finally {
    wire.stop();
    await traffic.detach();
  }
}

export default {
  name: "replica-mirror",
  async run(ctx) {
    if (!ctx.controlSocket) ctx.skip("control socket not found for the server pid");
    const dir = `replica-368-${RUN}`;
    mkdirSync(join(ctx.workspaceDir, dir));
    const record = consoleRecord();
    // The check's own page is watched from the start: it is open and idle
    // while the replica arm runs.
    record.watch(ctx.page, "classic");
    const pages = [["classic", ctx.page]];
    const result = {};
    try {
      await replicaArm(ctx, record, pages, dir, result);
      await classicArm(ctx, record, pages, dir, result);
      result.warnings = record.entries.filter((entry) => entry.type === "warn" || entry.type === "warning");
      return result;
    } catch (error) {
      for (const [label, page] of pages) {
        if (!page.isClosed()) await ctx.shot(`368-failure-${label}`, page).catch(() => {});
      }
      const on = pages.find(([label]) => label === "replica")?.[1];
      const open = pages.filter(([, page]) => !page.isClosed());
      error.smokeDetails = {
        ...result,
        console: record.entries.slice(0, 50),
        http: record.http.slice(-20),
        hubs: on && !on.isClosed() ? await readHubs(on).catch((e) => String(e)) : null,
        tabs: Object.fromEntries(await Promise.all(open.map(async ([label, page]) => [label,
          await page.evaluate(() => globalThis.__chanTabTextProbe?.tabs() ?? null).catch((e) => String(e))]))),
        panes: Object.fromEntries(await Promise.all(open.map(async ([label, page]) => [label, await readPanes(page).catch((e) => String(e))]))),
        calls: Object.fromEntries(await Promise.all(open.map(async ([label, page]) => [label,
          await page.evaluate((key) => window[key] ?? null, PUT_RECORD).catch((e) => String(e))]))),
      };
      throw error;
    } finally {
      for (const [label, page] of pages) {
        if (label === "classic" || page.isClosed()) continue;
        await page.close().catch(() => {});
      }
      // With its key out of storage the tab text probe lists nothing, and
      // with the global gone the page holds no probe a later reader can call.
      // The opt-out leaves storage too, so later loads of this origin are
      // default again.
      await ctx.page.evaluate((key, optOut) => {
        localStorage.removeItem(key);
        localStorage.removeItem(optOut);
        delete globalThis.__chanTabTextProbe;
      }, TAB_TEXT_KEY, OPT_OUT).catch(() => {});
      rmSync(join(ctx.workspaceDir, dir), { recursive: true, force: true });
    }
  },
};
