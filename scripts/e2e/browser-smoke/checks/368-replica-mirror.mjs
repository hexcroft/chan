// With the page's `chan.replica` flag on, an eligible file tab keeps its
// text in a per-tab hub that every editor view of the tab mirrors: the tab
// opens no document socket and saves by the file route. The page then shows
// `globalThis.__chanReplicaProbe`, whose `hubs()` lists each hub's tab id,
// key, text, unsent `{client, seq}` queue and view count. This check drives
// one flow with the flag off and with it on.
//
// Engine: headless Chrome through puppeteer-core. It says nothing about
// WebKit.
//
// Flag off, on the check's own page, is today's path and the baseline. A
// Markdown file opened with `cs open` attaches a document socket; a marker
// typed in the rendered view, a switch to source, a second marker there and a
// switch back must leave the editor and the file holding exactly the typed
// text, with no probe on the page and no console error or page error.
//
// Flag on runs on a second page of the check's browser context, with a window
// id of its own and the flag put in storage before any page script runs. The
// two pages share that storage, so the flag-off arm finishes and closes its
// tab first. The window holds a CSV in its only pane; the probe must list its
// hub, the first reading the flag-on arm takes. A long Markdown file then
// opens at a remembered line: the line is put in the caret index the way
// `state/caretIndex.ts` stores it, and the Search panel's path row opens the
// file, an implicit open that lands the remembered caret as a link or a
// reopen does. Before any click the caret must be on that line and the
// keyboard in the editor, and a marker typed with the page's keyboard must
// land there. Then, each followed by a marker typed at the same line:
//
// - a switch to source;
// - a move of the tab to a second pane's strip, through the strip's own
//   dragstart, drop and dragend handlers with a replayed DataTransfer as
//   check 124 drives them;
// - Hybrid Nav entered, the tab's pane swapped with the other and Enter;
// - Hybrid Nav entered, swapped back and Escape.
//
// The mode switch and the move must each mount a new editor view, and every
// hub's key and queue must read the same before, in the mode, and after each
// of the four. Last, a cell of the first CSV is committed in its table.
//
// After every step the tab's hub text equals what its editor or table shows,
// and the pages show no console error, page error or failure card; the
// flag-on page never creates a document socket. Saves are the editor's
// autosave (a browser owns Ctrl+S): every PUT of a file must carry exactly
// the text the probe held for its tab when the page called fetch (a record
// installed before the page's scripts), the PUTs Chrome sent must carry the
// same bodies, and each edited file must end holding its final text.

import { mkdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import {
  check, consoleRecord, dialogText, dispatchCommand, endMode, enterMode, openInPane, paneList, readPanes,
  recordTraffic, shellFor, sleep, svelteDevBundle, swapInto, typeAtLineEnd, until, waitFile, waitLayoutSaved,
} from "../lib/hybrid-nav-files.mjs";

const RUN = Date.now().toString(36);
const FLAG = "chan.replica";
const SEARCH = '[role="dialog"][aria-label="Search"]';
const PUT_RECORD = "__smoke368Puts";
const VIEW_MARK = "__smoke368View";

/// The CodeMirror editor of the file tab at `path`, found through its strip
/// tab: the pane that holds the strip, and the one editor in that pane with a
/// CodeMirror content node. The flag-on layout keeps at most one such editor
/// per pane (the CSVs beside it draw tables). In Hybrid Nav the strip and
/// editor are the draft's. `remounted` compares the view with the one
/// `markView` last kept.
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

/// The probe's snapshot, or null when the page has no probe.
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

/// Wait until the editor of `path` holds `want` and the hub of `tabId` holds
/// the same text. Answers the reading and the snapshot.
async function settled(page, path, tabId, want, label, accept = () => true) {
  return until(label, 20_000, async () => {
    const reading = await readDoc(page, path);
    if (reading.doc !== want || !accept(reading)) return null;
    const hubs = await readHubs(page);
    const hub = hubOf(hubs, tabId);
    return hub?.text === want ? { reading, hub, hubs } : null;
  }, async () => ({ editor: await readDoc(page, path), hubs: await readHubs(page), want }));
}

/// Wait until the table of `path` draws `want` and the hub of `tabId` holds
/// `want`.
async function tableSettled(page, path, tabId, want, label) {
  return until(label, 20_000, async () => {
    const table = await readTable(page, path);
    if (table.editing || JSON.stringify(table.rows) !== JSON.stringify(cellsOf(want))) return null;
    const hub = hubOf(await readHubs(page), tabId);
    return hub?.text === want ? { table, hub } : null;
  }, async () => ({ table: await readTable(page, path), hubs: await readHubs(page), want }));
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

/// The flag-off baseline on the check's own page.
async function flagOffArm(ctx, record, pages, dir, result) {
  const page = ctx.page;
  const windowId = new URL(page.url()).searchParams.get("w");
  check(windowId, "the check's page has no window id");
  record.watch(page, "off");
  pages.push(["off", page]);
  const traffic = await recordTraffic(page);
  const path = `${dir}/baseline.md`;
  const file = join(ctx.workspaceDir, path);
  const lines = [`# Baseline notes ${RUN}`, "", "First paragraph of the baseline.", "", "Second paragraph of the baseline.", ""];
  writeFileSync(file, lines.join("\n"));
  const out = { path, windowId };
  result.off = out;
  try {
    out.opened = await openInPane(page, traffic, shellFor(ctx, windowId), windowId, null, path, lines.join("\n"), { live: true });
    // A live session's attach can replace the editor's state and move the
    // caret; type once its snapshot is in, as check 217 does.
    await sleep(300);
    const first = ` B1x${RUN}`;
    lines[2] += first;
    await typeAtLineEnd(page, path, 3, first);
    await until("the first baseline marker in the editor", 20_000, async () => (await readDoc(page, path)).doc === lines.join("\n"), () => readDoc(page, path));
    out.source = await toggleTo(page, path, "source");
    const second = ` B2x${RUN}`;
    lines[4] += second;
    await typeAtLineEnd(page, path, 5, second);
    await until("the second baseline marker in the editor", 20_000, async () => (await readDoc(page, path)).doc === lines.join("\n"), () => readDoc(page, path));
    await toggleTo(page, path, "rendered");
    const typed = lines.join("\n");
    out.rendered = await until("the typed text in the rendered view", 20_000, async () => {
      const reading = await readDoc(page, path);
      return reading.surface === "rendered" && reading.doc === typed ? reading : null;
    }, () => readDoc(page, path));
    await waitFile(file, typed, "the typed text in the baseline file");
    await ctx.shot("368-off-typed", page);
    out.probe = await page.evaluate(() => typeof globalThis.__chanReplicaProbe);
    check(out.probe === "undefined", `flag off: the page shows a replica probe (${out.probe})`);
    out.sockets = traffic.socketsFor(path);
    out.puts = traffic.putsFor(path);
    check(out.sockets >= 1, `flag off: no document socket opened for ${path}: ${JSON.stringify(traffic.summary(path))}`);
    await assertNoErrors(record, pages, "flag off");
    // The flag-on page writes the flag to storage this page shares, so this
    // page holds no file tab while that arm runs.
    await dispatchCommand(page, "app.tab.close");
    await until("the baseline tab closed", 10_000, async () => (await readDoc(page, path)).strips === 0,
      async () => ({ tab: await readDoc(page, path), dialog: await dialogText(page) }));
  } finally {
    await traffic.detach();
  }
}

/// A page on a window of its own with the replica flag and the PUT record in
/// place before any page script runs.
async function openReplicaWindow(ctx, record, windowId) {
  const page = await ctx.browser.newPage();
  record.watch(page, "on");
  await page.setViewport({ width: 1400, height: 900 });
  await page.evaluateOnNewDocument((key) => localStorage.setItem(key, "1"), FLAG);
  // Each PUT of a file, its body, and the probe's hubs at the moment the page
  // calls fetch for it. The app's transport calls the global fetch on every
  // request, so wrapping it here sees each save without changing it.
  await page.evaluateOnNewDocument((name) => {
    const native = window.fetch.bind(window);
    const record = (window[name] = []);
    window.fetch = function (input, init) {
      try {
        const method = String(init?.method ?? (input instanceof Request ? input.method : "GET")).toUpperCase();
        const url = new URL(input instanceof Request ? input.url : String(input), location.href);
        const at = url.pathname.indexOf("/api/fs/");
        if (method === "PUT" && at >= 0) {
          const hubs = globalThis.__chanReplicaProbe?.hubs() ?? null;
          record.push({
            path: decodeURIComponent(url.pathname.slice(at + "/api/fs/".length)),
            body: typeof init?.body === "string" ? init.body : null,
            hubs: hubs ? hubs.map(({ tabId, key, text }) => ({ tabId, key, text })) : null,
            at: Date.now(),
          });
        }
      } catch (error) {
        record.push({ error: String(error), at: Date.now() });
      }
      return native(input, init);
    };
  }, PUT_RECORD);
  const wire = [];
  page.on("request", (request) => {
    if (request.method() !== "PUT") return;
    let url;
    try { url = new URL(request.url()); } catch { return; }
    const at = url.pathname.indexOf("/api/fs/");
    if (at < 0) return;
    wire.push({ path: decodeURIComponent(url.pathname.slice(at + "/api/fs/".length)), body: request.postData() ?? null, at: Date.now() });
  });
  const traffic = await recordTraffic(page);
  const url = new URL(ctx.serverUrl);
  url.searchParams.set("w", windowId);
  await page.goto(url.href, { waitUntil: "domcontentloaded", timeout: 60_000 });
  await page.waitForSelector(".pane", { timeout: 30_000 });
  await ctx.waitWindowLive(windowId);
  return { page, traffic, wire };
}

/// Every PUT the page made: the bodies Chrome sent equal the bodies the page
/// handed fetch, path by path and in order, and each body equals the text the
/// probe held for that file's tab at the call.
function putFailures(wire, calls, tabIds) {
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
  for (const put of made) {
    const tabId = tabIds[put.path];
    if (!tabId) {
      failures.push(`a PUT of ${put.path}, which the check did not open`);
      continue;
    }
    const hub = hubOf(put.hubs, tabId);
    if (!hub) failures.push(`the probe listed no hub for ${put.path} when its PUT was made: ${JSON.stringify(put.hubs)}`);
    else if (hub.text !== put.body) failures.push(`a PUT of ${put.path} carried ${JSON.stringify(put.body)} while the probe held ${JSON.stringify(hub.text)}`);
  }
  return failures;
}

/// The flag-on arm.
async function flagOnArm(ctx, record, pages, dir, result) {
  const windowId = `replica-368-on-${RUN}`;
  const tableA = `${dir}/table-a.csv`;
  const tableB = `${dir}/table-b.csv`;
  const notes = `${dir}/notes.md`;
  const tableASeed = "name,count\napples,3\npears,4\n";
  const tableBSeed = "name,count\nfigs,1\nplums,2\n";
  const lines = [`# Replica notes ${RUN}`, ""];
  for (let i = 1; i <= 40; i++) lines.push(`Paragraph ${i} of the replica notes.`, "");
  const notesSeed = lines.join("\n");
  // A line far enough down that opening at it has to scroll.
  const line = lines.indexOf("Paragraph 30 of the replica notes.") + 1;
  const offset = lines.slice(0, line).join("\n").length;
  writeFileSync(join(ctx.workspaceDir, tableA), tableASeed);
  writeFileSync(join(ctx.workspaceDir, tableB), tableBSeed);
  writeFileSync(join(ctx.workspaceDir, notes), notesSeed);

  const on = { windowId, line, offset, steps: [] };
  result.on = on;
  const tabIds = {};
  on.tabIds = tabIds;
  const step = (label) => ctx.mark(`368:on:${label}`);
  const { page, traffic, wire } = await openReplicaWindow(ctx, record, windowId);
  pages.push(["on", page]);
  // The first marker is typed with no click and no focus call, so this page
  // takes the keyboard before anything opens in it.
  await page.bringToFront();
  on.traffic = traffic.traffic;
  on.wire = wire;
  const shell = shellFor(ctx, windowId);
  const noSockets = (stage) => check(traffic.traffic.sockets.length === 0,
    `flag on, ${stage}: the page created document sockets: ${JSON.stringify(traffic.traffic.sockets)}`);
  const afterStep = async (stage) => {
    noSockets(stage);
    await assertNoErrors(record, pages, `flag on, ${stage}`);
  };
  const notesText = () => lines.join("\n");
  let typed = 0;

  /// Type a marker at the end of the remembered line and wait until the
  /// editor, the hub and the file hold it; the keyboard must still be in
  /// the editor and the hub's queue must have grown.
  const resumeTyping = async (stage, { focusFirst = true } = {}) => {
    typed += 1;
    const marker = ` R${typed}x${RUN}`;
    lines[line - 1] += marker;
    const before = hubOf(await readHubs(page), tabIds[notes]);
    if (focusFirst) await typeAtLineEnd(page, notes, line, marker);
    else await page.keyboard.type(marker);
    const done = await settled(page, notes, tabIds[notes], notesText(), `${stage}: the marker in the editor and the hub`);
    check(done.reading.focused, `${stage}: the keyboard left the editor after typing: ${JSON.stringify(done.reading)}`);
    check(done.hub.queue.length > (before?.queue.length ?? 0),
      `${stage}: typing did not grow the hub's queue: ${JSON.stringify({ before: before?.queue, after: done.hub.queue })}`);
    await waitFile(join(ctx.workspaceDir, notes), notesText(), `${stage}: the saved text in the file`);
    // The file holds the text before the page has read the PUT's answer; the
    // next step starts once the tab reads saved.
    await until(`${stage}: the tab reading saved`, 20_000, async () => (await readDoc(page, notes)).dirty === false, () => readDoc(page, notes));
    on.steps.push({ stage, typed: marker, queue: done.hub.queue, views: done.hub.views, editor: done.reading });
    await afterStep(stage);
    return done;
  };

  /// Run `act`, which remounts or moves the tab, and require the same hub
  /// identity before and after it, with the editor and hub agreeing after.
  /// `act` gets the identity read before it, for readings it takes midway.
  const remount = async (stage, act, accept, { mustRemount }) => {
    const before = identity(await readHubs(page));
    await markView(page, notes);
    await act(before);
    const done = await settled(page, notes, tabIds[notes], notesText(), `${stage}: the editor and the hub after`, accept);
    const after = identity(done.hubs);
    check(after === before, `${stage}: the hubs' keys or queues changed: ${JSON.stringify({ before: JSON.parse(before), after: JSON.parse(after) })}`);
    if (mustRemount) check(done.reading.remounted === true, `${stage}: no new editor view was mounted: ${JSON.stringify(done.reading)}`);
    on.steps.push({ stage, identity: JSON.parse(after), editor: done.reading, views: done.hub.views });
    await afterStep(stage);
    return { before, done };
  };

  step("first csv");
  const first = (await paneList(shell, windowId)).panes[0]?.id;
  check(first, "the flag-on window lists no pane");
  on.panes = { first };
  await shell(["open", tableA, "--window", windowId, "--pane", first, "--focus"]);
  const tableAOpened = await until("the first CSV's table", 30_000, async () => {
    const table = await readTable(page, tableA);
    return table.paneId === first && JSON.stringify(table.rows) === JSON.stringify(cellsOf(tableASeed)) ? table : null;
  }, () => readTable(page, tableA));
  // The first probe reading: a page with no probe fails here.
  const tableAHub = await until("the probe listing a hub for the first CSV", 5_000, async () => {
    const hubs = await readHubs(page);
    const fresh = (hubs ?? []).filter((hub) => hub.text === tableASeed);
    return fresh.length === 1 ? fresh[0] : null;
  }, async () => ({ probe: await page.evaluate(() => typeof globalThis.__chanReplicaProbe), hubs: await readHubs(page) }));
  tabIds[tableA] = tableAHub.tabId;
  on.steps.push({ stage: "first csv", table: tableAOpened, hub: tableAHub });
  await afterStep("the first CSV opened");

  step("open at line");
  on.caretKey = await rememberCaret(page, notes, offset);
  const beforeNotes = await readHubs(page);
  on.searchRows = await openFromSearch(page, notes);
  const notesHub = await newHub(page, beforeNotes, notesSeed, "the probe listing a hub for the notes");
  tabIds[notes] = notesHub.tabId;
  const landed = await settled(page, notes, notesHub.tabId, notesSeed, "the notes in the editor and the hub",
    (reading) => reading.paneId === first && reading.line === line && reading.focused);
  on.steps.push({ stage: "open at line", hub: notesHub, editor: landed.reading });
  await ctx.shot("368-on-open-at-line", page);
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
  on.panes.second = second;
  const beforeTableB = await readHubs(page);
  await shell(["open", tableB, "--window", windowId, "--pane", second, "--focus"]);
  await until("the second CSV's table", 30_000, async () => {
    const table = await readTable(page, tableB);
    return table.paneId === second && JSON.stringify(table.rows) === JSON.stringify(cellsOf(tableBSeed)) ? table : null;
  }, () => readTable(page, tableB));
  tabIds[tableB] = (await newHub(page, beforeTableB, tableBSeed, "the probe listing a hub for the second CSV")).tabId;
  await afterStep("the second CSV opened");

  step("move");
  await remount("the move to the second pane", async () => {
    on.drag = await dragTabToPane(page, notes, second);
    check(on.drag.claimed, `the second pane's strip did not take the tab: ${JSON.stringify(on.drag)}`);
  }, (reading) => reading.paneId === second && reading.selected, { mustRemount: true });
  await resumeTyping("typing after the move");

  step("hybrid nav commit");
  await waitLayoutSaved(page, windowId, [tableA, tableB, notes], 2);
  /// In Hybrid Nav, the draft's editor and the hub agree with the tab in
  /// `paneId`, and the hubs read as they did before the mode.
  const inDraft = async (stage, paneId, before) => {
    const inMode = await settled(page, notes, tabIds[notes], notesText(), `${stage}: the notes in the draft`,
      (reading) => reading.mode && reading.paneId === paneId);
    const during = identity(inMode.hubs);
    check(during === before, `${stage}: the hubs' keys or queues changed in the mode: ${JSON.stringify({ before: JSON.parse(before), during: JSON.parse(during) })}`);
    on.steps.push({ stage: `${stage}, in the mode`, identity: JSON.parse(during), editor: inMode.reading, views: inMode.hub.views });
    await assertNoErrors(record, pages, `flag on, ${stage}, in the mode`);
  };
  await remount("Hybrid Nav committed", async (before) => {
    on.enterCommit = await enterMode(page);
    on.swapCommit = await swapInto(page, notes, first, second);
    await inDraft("Hybrid Nav committed", first, before);
    await endMode(page, "Enter");
  }, (reading) => !reading.mode && reading.paneId === first, { mustRemount: false });
  await resumeTyping("typing after the commit");

  step("hybrid nav cancel");
  await waitLayoutSaved(page, windowId, [tableA, tableB, notes], 2);
  await remount("Hybrid Nav cancelled", async (before) => {
    on.enterCancel = await enterMode(page);
    on.swapCancel = await swapInto(page, notes, second, first);
    await inDraft("Hybrid Nav cancelled", second, before);
    await endMode(page, "Escape");
  }, (reading) => !reading.mode && reading.paneId === first, { mustRemount: false });
  await resumeTyping("typing after the cancel");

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
  const cell = await tableSettled(page, tableA, tabIds[tableA], tableAWant, "the committed cell in the table and the hub");
  on.steps.push({ stage: "csv cell", table: cell.table, hub: cell.hub });
  await waitFile(join(ctx.workspaceDir, tableA), tableAWant, "the committed cell in the file");
  await afterStep("the CSV cell committed");

  step("save");
  // Every save has landed: each typed marker and the cell were waited for
  // in their files. The editors, hubs and files agree, and each PUT carried
  // its tab's hub text.
  const final = await settled(page, notes, tabIds[notes], notesText(), "the notes at the end");
  await tableSettled(page, tableB, tabIds[tableB], tableBSeed, "the second CSV at the end");
  await tableSettled(page, tableA, tabIds[tableA], tableAWant, "the first CSV at the end");
  on.final = { hubs: final.hubs, editor: final.reading };
  on.calls = await page.evaluate((name) => window[name] ?? null, PUT_RECORD);
  check(Array.isArray(on.calls), "the page's PUT record is missing");
  const failures = putFailures(wire, on.calls, tabIds);
  const putsOf = (path) => on.calls.filter((put) => put.path === path);
  if (putsOf(notes).length === 0) failures.push("the notes were never saved by PUT");
  if (putsOf(tableA).length === 0) failures.push("the first CSV was never saved by PUT");
  if (putsOf(notes).at(-1)?.body !== notesText()) failures.push(`the last PUT of the notes carried ${JSON.stringify(putsOf(notes).at(-1)?.body)}`);
  if (putsOf(tableA).at(-1)?.body !== tableAWant) failures.push(`the last PUT of the first CSV carried ${JSON.stringify(putsOf(tableA).at(-1)?.body)}`);
  const disk = (path) => readFileSync(join(ctx.workspaceDir, path), "utf8");
  if (disk(notes) !== notesText()) failures.push(`the notes file reads ${JSON.stringify(disk(notes))}`);
  if (disk(tableA) !== tableAWant) failures.push(`the first CSV file reads ${JSON.stringify(disk(tableA))}`);
  if (disk(tableB) !== tableBSeed) failures.push(`the second CSV file reads ${JSON.stringify(disk(tableB))}`);
  check(failures.length === 0, `flag on, the saves: ${failures.join("; ")}`);
  on.putCounts = Object.fromEntries([notes, tableA, tableB].map((path) => [path, putsOf(path).length]));
  await ctx.shot("368-on-saved", page);
  await afterStep("the saves");
  on.svelteDevBundle = await svelteDevBundle(page);
  on.warnings = record.entries.filter((entry) => entry.type === "warn" || entry.type === "warning");
}

export default {
  name: "replica-mirror",
  async run(ctx) {
    if (!ctx.controlSocket) ctx.skip("control socket not found for the server pid");
    const dir = `replica-368-${RUN}`;
    mkdirSync(join(ctx.workspaceDir, dir));
    const record = consoleRecord();
    const pages = [];
    const result = {};
    try {
      await flagOffArm(ctx, record, pages, dir, result);
      await flagOnArm(ctx, record, pages, dir, result);
      result.warnings = record.entries.filter((entry) => entry.type === "warn" || entry.type === "warning");
      return result;
    } catch (error) {
      for (const [label, page] of pages) {
        if (!page.isClosed()) await ctx.shot(`368-failure-${label}`, page).catch(() => {});
      }
      const on = pages.find(([label]) => label === "on")?.[1];
      error.smokeDetails = {
        ...result,
        console: record.entries.slice(0, 50),
        http: record.http.slice(-20),
        hubs: on && !on.isClosed() ? await readHubs(on).catch((e) => String(e)) : null,
        panes: on && !on.isClosed() ? await readPanes(on).catch((e) => String(e)) : null,
        calls: on && !on.isClosed() ? await on.evaluate((name) => window[name] ?? null, PUT_RECORD).catch((e) => String(e)) : null,
      };
      throw error;
    } finally {
      for (const [label, page] of pages) {
        if (label === "off" || page.isClosed()) continue;
        await page.evaluate((key) => localStorage.removeItem(key), FLAG).catch(() => {});
        await page.close().catch(() => {});
      }
      rmSync(join(ctx.workspaceDir, dir), { recursive: true, force: true });
    }
  },
};
