// A live tab's unconfirmed edits come back once, by the history that made
// them, after the page that held them is gone or loses its copy's lock.
//
// Engine: headless Chrome through puppeteer-core; the result names the
// browser's version. It says nothing about WebKit.
//
// Every page loads through the document relay (`lib/doc-hold-proxy.mjs`), so
// all of a leg's pages share one origin, its storage and its Web Locks, and
// the relay holds, drops or passes each document frame and sync request. No
// leg may write the file over the files route: a `PUT /api/fs/<path>` of a
// leg's file fails it. What each page showed is read from the shared prompt
// history (`readPrompts`), which keeps every question and banner a page
// showed, however briefly, across its reloads.
//
// Crash and reopen, twice. One window shows one file in two panes, a live
// tab in each. With every push of the file dropped by the relay (never
// forwarded), one marker is typed into each tab, so each tab's recovery copy
// is a protected `kind: "replica"` copy under its own id and history, its
// queue unsent. The tabs' sockets stay answered, so neither falls back to a
// sync request; one sent before the crash fails the leg. Chrome's renderer is
// then crashed (`Page.crash`) and the same window id is opened again. Each
// history must resume exactly once: the first two attaches carry the two
// crashed tabs' head ids (`client=X`), one each, no later attach names
// either, and each resumed run is sent under its own id with its own marker
// alone. Each tab's next edit goes out under a fresh id from seq 1. No
// question, prompt or recovery offer is shown, every tab settles, and the
// file holds each marker once. The second run types into the panes in the
// other order, so the newer copy belongs to the other pane. The loads pair
// the copies newest first in the order they began, the first pane's first,
// so the first pane resumes the second pane's copy in the first run and its
// own in the second: each run pins that pairing. A resumed tab's copies,
// written under the id its later edit goes out under, carry the run it took
// over in their lineage and name the claimed copy's key as superseded; the
// page's storage writes are recorded (ids and keys, no text) to read them.
//
// Two windows race for one copy. A writer types a marker whose push is
// dropped, its copy X is stored, and its renderer is crashed. Two windows
// then open the file at once (`Promise.all`). Exactly one attach across both
// windows' sockets and sync requests names `client=X`, X's run is sent only
// by that window, and the other window's first push is its own edit under
// its own attach id at seq 1. Each marker lands once and neither window
// shows a prompt, question or banner.
//
// A frozen holder's lock is stolen. A window types a marker under its
// allocator F and is frozen (`Page.setWebLifecycleState`), a stand-in for a
// page parked in the back/forward cache. Another window of the origin steals
// `chan:copy:F` and keeps it. Thawed, the holder must ask for F's name back,
// show the wait behind another window's hold (in either of its two
// wordings: it may first say it waits on the name it attaches under, then on
// the copy's hold), and make no attach under F and no push while the other
// window holds it; every attach made then is checked. Once that window lets
// go, the holder's first attach is under F with `snapshot=1` (the attach
// names the head run's id, which is F while F's distrusted run leads the
// queue), and it proves F spent (`chan:recovery-spent:F` through the queued
// seq). Every push after the thaw goes out under one fresh id F2, named by
// nothing before the thaw and numbered from 1, and every other attach after
// the thaw names F2. Where the server holds the marker already (the push
// went through and only the answers on that socket were dropped) the tab
// settles with no question, keeps no copy of a text not chosen and never
// sends the marker again; where it never arrived (the push was dropped) the
// tab asks the unknown-outcome question and nothing else, and Keep my edits
// lands the marker once as F2's first push, leaving exactly one seven-day
// copy, of the server's text it did not choose. What the holder showed is
// read once it settles and again at the leg's end: its wait, and in the
// second case that question and the copy's banner, each with its own
// buttons, and nothing more. The WebKitGTK back/forward cache leg is a named
// skip in the result.
//
// A page that resumed one copy into both tabs, or into neither, fails on the
// attaches by id or on the marker counts, and one that paired the copies
// with the panes the other way on the pairing; one that let both racing
// windows attach under X fails on the X attach count; one that kept
// numbering under F after losing its lock, or attached first under another
// id once it held F again, fails on the attaches and pushes after the thaw.
// A page that
// keeps only text copies (no replica copy with its unsent run) fails at the
// first wait for a replica copy in every leg.
//
// `SMOKE_376_LEGS` (comma-separated leg names) runs a subset; an empty
// selection or an unknown name fails the check.

import { readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { startDocHoldProxy } from "../lib/doc-hold-proxy.mjs";
import { consoleRecord, paneList, shellFor } from "../lib/hybrid-nav-files.mjs";
import { readPrompts, selectLegs, watchPrompts } from "../lib/replica-e2e.mjs";
import { maskTokens } from "../lib/token-mask.mjs";

const RUN = Date.now().toString(36);
const C2S = "client->server";
const S2C = "server->client";
const COPY_PREFIX = "chan:recovery:";
const SPENT_PREFIX = "chan:recovery-spent:";
const RESTORE = "Restore copy (may overwrite others' edits)";
const KEEP_MINE = "Keep my edits";
// From FileEditorTab.svelte: the wait behind another window's hold, and the
// seven-day copy of the text a question's answer did not choose. A thawed
// holder that finds its copy taken first says it waits on the owner of the
// name it attaches under, then on the copy's hold: either is its wait.
const SUSPENDED = "Another window of this browser still holds some of this tab's earlier edits";
const AWAITING = "Sending this tab's edits waits until another window of this browser lets go of them";
const isWait = (x) => x.kind === "banner" && (x.text.startsWith(SUSPENDED) || x.text.startsWith(AWAITING));
const NOT_CHOSEN = "This is the text you did not choose";
const WAIT_BUTTONS = ["Keep my text as a copy", "Download"];
const NOT_CHOSEN_BUTTONS = [RESTORE, "Discard recovery copy"];
// The question an unknown outcome asks, as the probe reads it and as its
// banner words it.
const UNKNOWN_ASKED = { why: "unknown-outcome", unknownOutcome: true };
const UNKNOWN_QUESTION = "The server could not confirm which of this tab's edits it received, and the file now holds other text. Some of your edits may already be on the server. Keep your edits, or use the current text shown below.";
const QUESTION_BUTTONS = [KEEP_MINE, "Use the current text", "Download"];
const sameList = (a, b) => Array.isArray(a) && a.length === b.length && a.every((x, i) => x === b[i]);
const ARM_MS = 180_000;
/// The pump redials a socket that stays silent this long after a push.
const SILENCE_MS = 4_000;
const GAPS = {
  "c3-webkitgtk-bfcache": "skipped: this guest runs Chrome only; a WebKitGTK page revoked in the back/forward cache is not reachable from this harness",
};

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
const count = (text, needle) => (typeof text === "string" ? text.split(needle).length - 1 : 0);

class LegError extends Error {}
function check(condition, message) {
  if (!condition) throw new LegError(message);
}

/// Poll `probe` until it answers a truthy value; on the deadline the error
/// names `label` and what `describe` reads then.
async function until(label, timeoutMs, probe, describe = null) {
  const deadline = Date.now() + timeoutMs;
  let lastError = null;
  for (;;) {
    try {
      const value = await probe();
      if (value) return value;
      lastError = null;
    } catch (error) {
      lastError = error;
    }
    if (Date.now() > deadline) {
      let state = "";
      if (describe) {
        try {
          state = `; ${maskTokens(JSON.stringify(await describe()))}`;
        } catch (error) {
          state = `; describe failed: ${error?.message ?? error}`;
        }
      }
      throw new LegError(`timed out after ${timeoutMs}ms waiting for ${label}${lastError ? ` (${lastError.message})` : ""}${state}`);
    }
    await sleep(150);
  }
}

/// Every marker of the check, so a recorded frame or body can say which it
/// carries without keeping its text.
const MARKERS = [];
function marker(name) {
  const m = `${name}${RUN}q`;
  MARKERS.push(m);
  return m;
}
const markersIn = (text) => MARKERS.filter((m) => typeof text === "string" && text.includes(m));

/// The page's document sockets with their attach fields, the frames each
/// sent and took (pushes by their entries' ids and numbers), its sync
/// requests by their fields, and its file writes. Read through the
/// browser's own network events, so it is what the page did, before the
/// relay.
async function watchWire(page) {
  const wire = { sockets: [], sent: [], received: [], syncs: [], puts: [] };
  const byId = new Map();
  const cdp = await page.createCDPSession();
  const updatesOf = (frame) => (Array.isArray(frame?.updates) ? frame.updates.map((u) => ({ client: u?.clientID, seq: u?.seq })) : []);
  cdp.on("Network.webSocketCreated", ({ requestId, url }) => {
    let parsed;
    try { parsed = new URL(url); } catch { return; }
    if (!parsed.pathname.endsWith("/api/doc/ws")) return;
    const q = parsed.searchParams;
    const row = {
      id: requestId, n: wire.sockets.length + 1, at: Date.now(), path: q.get("path"), client: q.get("client"),
      snapshot: q.get("snapshot"), epoch: q.has("epoch"), version: q.get("version"), base: q.has("base_sha256"), closedAt: null,
    };
    byId.set(requestId, row);
    wire.sockets.push(row);
  });
  cdp.on("Network.webSocketClosed", ({ requestId }) => {
    const row = byId.get(requestId);
    if (row) row.closedAt = Date.now();
  });
  const frame = (list) => ({ requestId, response }) => {
    const row = byId.get(requestId);
    if (!row || list.length >= 20_000) return;
    let parsed = null;
    try { parsed = JSON.parse(response.payloadData); } catch {}
    list.push({ socket: row.n, path: row.path, at: Date.now(), type: parsed?.type ?? null, updates: updatesOf(parsed), markers: markersIn(response.payloadData) });
  };
  cdp.on("Network.webSocketFrameSent", frame(wire.sent));
  cdp.on("Network.webSocketFrameReceived", frame(wire.received));
  cdp.on("Network.requestWillBeSent", ({ request }) => {
    let url;
    try { url = new URL(request.url); } catch { return; }
    if (request.method === "POST" && url.pathname.endsWith("/api/doc/sync")) {
      let body = null;
      try { body = JSON.parse(request.postData ?? "null"); } catch {}
      wire.syncs.push({
        at: Date.now(), path: body?.path ?? null, client: body?.client ?? null, snapshot: body?.snapshot ?? null,
        push: updatesOf(body?.push), flush: body?.flush === true, markers: markersIn(request.postData ?? ""),
      });
    }
    const at = url.pathname.indexOf("/api/fs/");
    if (request.method === "PUT" && at >= 0) wire.puts.push({ path: decodeURIComponent(url.pathname.slice(at + 8)), at: Date.now() });
  });
  await cdp.send("Network.enable");
  return { wire, cdp };
}

/// Every attach the page made for `path`: its sockets and its sync requests,
/// in the order they began, each with the id it named.
function attachesOf(wire, path, since = 0) {
  return [
    ...wire.sockets.filter((s) => s.path === path && s.at >= since).map((s) => ({ via: "ws", at: s.at, client: s.client, snapshot: s.snapshot, socket: s.n })),
    ...wire.syncs.filter((s) => s.path === path && s.at >= since).map((s) => ({ via: "sync", at: s.at, client: s.client, snapshot: s.snapshot === 1 ? "1" : null })),
  ].sort((a, b) => a.at - b.at);
}

/// Every update the page sent for `path`, on sockets and in sync requests,
/// in order, each with the markers its push carried.
function sentUpdates(wire, path, since = 0) {
  const out = [];
  for (const f of wire.sent) {
    if (f.path === path && f.type === "push" && f.at >= since) out.push({ via: "ws", at: f.at, socket: f.socket, updates: f.updates, markers: f.markers });
  }
  for (const s of wire.syncs) {
    if (s.path === path && s.push.length && s.at >= since) out.push({ via: "sync", at: s.at, updates: s.push, markers: s.markers });
  }
  return out.sort((a, b) => a.at - b.at);
}

/// Every question, prompt and banner the page showed, from its first
/// document on and across its reloads, as one list; fails when the page has
/// no watcher.
async function seenOn(page) {
  const seen = await readPrompts(page);
  check(seen && Array.isArray(seen.prompts) && Array.isArray(seen.banners) && seen.live === "read", `the page's prompt history cannot be read: ${JSON.stringify(seen && { live: seen.live, documents: seen.documents })}`);
  return [...seen.prompts, ...seen.banners].map(({ kind, text, buttons, at, load }) => ({ kind, text, buttons, at, load }));
}

/// Record, from the first parse of each document the page loads, every
/// recovery copy it writes: its id, history and kind, the ids its lineage
/// names and the keys it supersedes, never its text.
async function watchCopyWrites(page) {
  await page.evaluateOnNewDocument((prefix) => {
    const log = [];
    globalThis.__c376CopyWrites = log;
    const set = Storage.prototype.setItem;
    Storage.prototype.setItem = function (key, value) {
      if (this === globalThis.localStorage && typeof key === "string" && key.startsWith(prefix) && log.length < 5_000) {
        try {
          const v = JSON.parse(value);
          log.push({
            id: v?.id ?? null, history: v?.history ?? null, kind: v?.kind ?? null, gen: v?.gen ?? null, at: Date.now(),
            lineage: Array.isArray(v?.lineage) ? v.lineage.map((l) => l?.id ?? null) : [], preds: Array.isArray(v?.preds) ? v.preds.map((p) => p?.key ?? null) : [],
          });
        } catch {
          log.push({ id: null, history: null, kind: null, gen: null, at: Date.now(), lineage: [], preds: [] });
        }
      }
      return set.call(this, key, value);
    };
  }, COPY_PREFIX);
}

const readCopyWrites = (page) => page.evaluate(() => globalThis.__c376CopyWrites ?? null);

/// The probe's hubs for `path`'s tabs (by text the tab holds), or null when
/// the page has no probe.
function readHubs(page) {
  return page.evaluate(() => {
    const probe = globalThis.__chanReplicaProbe;
    if (!probe) return null;
    return probe.hubs().map((h) => ({
      tabId: h.tabId, text: h.text, content: h.content, queue: h.queue, status: h.pump?.reading?.status ?? null,
      stop: h.pump?.reading?.stop ?? null, awaitingOwner: h.pump?.reading?.awaitingOwner ?? null, question: h.question ?? null,
    }));
  });
}

/// Each pane's id, the titles in its strip and its editor's text.
function readPanes(page) {
  return page.evaluate(() => [...document.querySelectorAll(".pane")].map((pane) => {
    const view = pane.querySelector(".editor-wrap .editor-tab .cm-content")?.cmTile?.root?.view;
    return {
      id: pane.getAttribute("data-pane-id"),
      tabs: [...pane.querySelectorAll(".tab")].map((t) => t.getAttribute("title")),
      doc: view ? view.state.doc.toString() : null,
      dirty: !!pane.querySelector(".tab.active .dirty.unsaved"),
    };
  }));
}

async function paneText(page, paneId) {
  const panes = await readPanes(page);
  return (paneId === null ? panes[0] : panes.find((p) => p.id === paneId))?.doc ?? null;
}

/// Insert `text` at the end of `line` of the editor in pane `paneId` (the
/// first editor when null) as one edit, so it travels as one push.
async function insertAt(page, paneId, line, text) {
  await page.bringToFront();
  const placed = await page.evaluate((id, at) => {
    const pane = id ? document.querySelector(`.pane[data-pane-id="${id}"]`) : document.querySelector(".pane");
    const view = pane?.querySelector(".editor-wrap .editor-tab .cm-content")?.cmTile?.root?.view;
    if (!view) return false;
    view.dispatch({ selection: { anchor: view.state.doc.line(at).to } });
    view.focus();
    return true;
  }, paneId, line);
  check(placed, `no editor in pane ${paneId ?? "(first)"} to type into`);
  await sleep(100);
  const cdp = await page.createCDPSession();
  try {
    await cdp.send("Input.insertText", { text });
  } finally {
    await cdp.detach().catch(() => {});
  }
}

/// Every format-2 copy of the file `path` in the page's origin, and which of
/// them are current: no copy names it in `preds` at its generation, and no
/// later generation of its history replaced it.
async function readCopies(page, path) {
  const stored = await page.evaluate((prefix) => {
    const pairs = [];
    for (let i = 0; i < localStorage.length; i++) {
      const key = localStorage.key(i);
      if (key?.startsWith(prefix)) pairs.push([key, localStorage.getItem(key)]);
    }
    return pairs;
  }, COPY_PREFIX);
  const copies = [];
  for (const [key, raw] of stored) {
    let value;
    try { value = JSON.parse(raw ?? "null"); } catch { continue; }
    if (value?.format !== 2 || typeof value.history !== "string" || !Number.isSafeInteger(value.gen)) continue;
    copies.push({ ...value, key });
  }
  const named = new Set();
  const top = new Map();
  for (const c of copies) {
    for (const p of Array.isArray(c.preds) ? c.preds : []) named.add(`${p?.key}#${p?.gen}`);
    top.set(c.history, Math.max(top.get(c.history) ?? -1, c.gen));
  }
  return copies.filter((c) => c.draft === false && c.part === path && !named.has(`${c.key}#${c.gen}`) && c.gen === top.get(c.history));
}

/// Every format-2 copy of the file `path` in the page's origin, current or
/// not, whatever its kind.
async function readStored(page, path) {
  const raw = await page.evaluate((prefix) => {
    const out = [];
    for (let i = 0; i < localStorage.length; i++) {
      const key = localStorage.key(i);
      if (key?.startsWith(prefix)) out.push(localStorage.getItem(key));
    }
    return out;
  }, COPY_PREFIX);
  const copies = [];
  for (const r of raw) {
    let value;
    try { value = JSON.parse(r ?? "null"); } catch { continue; }
    if (value?.format === 2 && value.draft === false && value.part === path) copies.push(value);
  }
  return copies;
}

/// A copy as a result may hold it: no text, its queue by id and number.
function copySummary(c) {
  const body = c.kind === "replica" ? c.copy : null;
  return {
    kind: c.kind, id: c.id, history: c.history, gen: c.gen, lock: c.lock, writtenAt: c.writtenAt,
    markers: markersIn(JSON.stringify(c)), queue: body?.queue?.map((u) => ({ client: u.client, seq: u.seq })) ?? null,
    nextSeq: body?.nextSeq ?? null, lineage: c.lineage,
  };
}

const readSpent = (page, id) => page.evaluate((key) => {
  const raw = localStorage.getItem(key);
  try { return raw === null ? null : JSON.parse(raw); } catch { return { unreadable: true }; }
}, SPENT_PREFIX + id);

/// A page of the relay's origin on window `w`, its prompts and wire watched
/// from its first document.
async function openPage(ctx, proxy, record, w, label) {
  const page = await ctx.browser.newPage();
  record.watch(page, label);
  await page.setViewport({ width: 1400, height: 900 });
  await watchPrompts(page);
  await watchCopyWrites(page);
  const { wire, cdp } = await watchWire(page);
  const url = new URL(ctx.serverUrl);
  url.port = new URL(proxy.url).port;
  url.searchParams.set("w", w);
  return {
    page, wire, cdp, w, label,
    async load() {
      await page.goto(url.href, { waitUntil: "domcontentloaded", timeout: 60_000 });
      await page.waitForSelector(".pane", { timeout: 30_000 });
      await ctx.waitWindowLive(w);
    },
  };
}

/// Open `path` in pane `paneId` of window `w` through the shell.
async function openIn(ctx, w, path, paneId = null) {
  const args = ["open", path, "--window", w, "--focus"];
  if (paneId) args.push("--pane", paneId);
  await shellFor(ctx, w)(args);
}

/// The page's attach to `path` answered with a snapshot or a resume.
async function waitAttached(win, path, label, since = 0) {
  await until(label, 30_000, () => win.wire.received.some((f) => f.path === path && f.at >= since && (f.type === "snapshot" || f.type === "updates")),
    () => ({ sockets: win.wire.sockets, received: win.wire.received.slice(-10).map((f) => f.type) }));
}

/// Crash the page's renderer and wait until puppeteer hears of it.
async function crash(win) {
  const crashed = new Promise((resolve) => win.page.once("error", resolve));
  const cdp = await win.page.createCDPSession();
  cdp.send("Page.crash").catch(() => {});
  await Promise.race([crashed, sleep(10_000).then(() => { throw new LegError("the renderer did not report its crash within 10 s"); })]);
  await win.page.close({ runBeforeUnload: false }).catch(() => {});
}

/// Every hub of `path` has an empty queue, reads saved and asks nothing.
async function waitSettled(win, path, want, label, timeoutMs = 45_000) {
  return until(label, timeoutMs, async () => {
    const hubs = (await readHubs(win.page)) ?? [];
    const mine = hubs;
    if (mine.length === 0) return null;
    const ok = mine.every((h) => h.queue.length === 0 && h.status === "saved" && h.question === null && h.text === want);
    return ok ? mine : null;
  }, async () => ({ hubs: await readHubs(win.page) }));
}

async function waitDisk(file, want, label, timeoutMs = 45_000) {
  return until(label, timeoutMs, () => readFileSync(file, "utf8") === want, () => ({ disk: readFileSync(file, "utf8"), want }));
}

function onceEach(text, markers) {
  return Object.fromEntries(markers.map((m) => [m, count(text, m)]));
}

function assertOnce(text, markers, where) {
  const counts = onceEach(text, markers);
  check(Object.values(counts).every((n) => n === 1), `${where} does not hold each marker once: ${JSON.stringify(counts)}`);
}

/// Bring the relay up for one leg, forbid file writes of `doc`, run `body`,
/// and require the relay's arms resolved and nothing forbidden.
async function withProxy(ctx, doc, out, body) {
  const proxy = await startDocHoldProxy({ targetUrl: `${new URL(ctx.serverUrl).origin}/` });
  proxy.forbid({ id: "no-classic-write", method: "PUT", route: "fs", path: doc });
  try {
    await body(proxy);
    out.arms = proxy.verifyArms();
    proxy.assertClean();
    out.puts = proxy.putCount(doc);
  } catch (error) {
    out.trace = JSON.parse(proxy.dumpTrace()).slice(-200);
    out.proxyErrors = proxy.errors();
    throw error;
  } finally {
    await proxy.close().catch(() => {});
  }
}

/// The per-path number of the one socket of `path` the relay holds open,
/// or null when none or more than one is.
function liveConnection(proxy, path) {
  const open = new Map();
  for (const e of proxy.trace()) {
    if (e.event === "connection" && e.path === path) open.set(e.connection, e.pathConnection);
    if ((e.event === "close" || e.event === "retire" || e.event === "refused") && e.path === path) open.delete(e.connection);
  }
  return open.size === 1 ? [...open.values()][0] : null;
}

// ---- Crash and reopen ----

async function crashLeg(ctx, record, n, reversed, out) {
  const doc = `copy-resume-${RUN}-c1-${n}.md`;
  const file = join(ctx.workspaceDir, doc);
  const seed = `c1 head ${RUN} ${n}\n\nc1 middle\n\nc1 tail ${RUN} ${n}\n`;
  writeFileSync(file, seed);
  const w = `copy-resume-c1-${n}-${RUN}`;
  const m1 = marker(` C1a${n}`);
  const m2 = marker(` C1b${n}`);
  const n1 = marker(` C1c${n}`);
  const n2 = marker(` C1d${n}`);
  out.doc = doc;
  out.reversed = reversed;
  const pages = [];
  try {
    await withProxy(ctx, doc, out, async (proxy) => {
      const win = await openPage(ctx, proxy, record, w, `c1-${n}-before`);
      pages.push(win);
      await win.load();
      const first = (await paneList(shellFor(ctx, w), w)).panes[0]?.id;
      check(first, "the window lists no pane");
      await openIn(ctx, w, doc, first);
      await until("the file in the first pane", 30_000, async () => (await paneText(win.page, first)) === seed, () => readPanes(win.page));
      const { stdout } = await shellFor(ctx, w)(["pane", "split", "right", "--window", w, "--pane", first, "--focus"]);
      const second = String(stdout).trim();
      check(second && second !== first, `the split answered no new pane: ${JSON.stringify(String(stdout))}`);
      await openIn(ctx, w, doc, second);
      await until("the file in the second pane too", 30_000, async () => {
        const panes = await readPanes(win.page);
        return panes.length === 2 && panes.every((p) => p.doc === seed && p.tabs.length === 1 && p.tabs[0] === doc);
      }, () => readPanes(win.page));
      await until("two document sockets answered", 30_000, () => {
        const answered = new Set(win.wire.received.filter((f) => f.path === doc && (f.type === "snapshot" || f.type === "updates")).map((f) => f.socket));
        return answered.size >= 2;
      }, () => ({ sockets: win.wire.sockets.length, received: win.wire.received.map((f) => f.type).slice(-10) }));
      const savedLayout = await until("the server holding the two-pane layout", 20_000, () => win.page.evaluate(async ({ id, doc }) => {
        const url = new URL("api/session", `${location.origin}${location.pathname}`);
        url.searchParams.set("w", id);
        const token = sessionStorage.getItem("chan.token") ?? new URLSearchParams(location.search).get("t") ?? "";
        const r = await fetch(url, { headers: token ? { authorization: `Bearer ${token}` } : {} });
        if (!r.ok) return null;
        const text = JSON.stringify((await r.json()).layout ?? null);
        // The split can be saved before the second pane opens its file.
        return (text.match(/"k":"l"/g) ?? []).length === 2 && text.split(JSON.stringify(doc)).length - 1 === 2
          ? text.length : null;
      }, { id: w, doc }));
      out.layoutChars = savedLayout;

      // Nothing the tabs push reaches the server. A held push would be
      // abandoned at each silence redial, so every push is dropped instead:
      // never forwarded either way. The tabs' sockets stay answered, so they
      // do not fall back to sync; a sync request seen before the crash fails.
      const pushes = proxy.armFrame({ id: `c1-${n}-push`, path: doc, direction: C2S, type: "push", action: "drop", count: Infinity, deadlineMs: ARM_MS });
      const [paneA, paneB] = reversed ? [second, first] : [first, second];
      out.panes = { first, second, typedFirst: paneA };
      await insertAt(win.page, paneA, reversed ? 5 : 1, reversed ? m2 : m1);
      await pushes.waitForHit(1, 15_000);
      await insertAt(win.page, paneB, reversed ? 1 : 5, reversed ? m1 : m2);
      await pushes.waitForHit(2, 15_000);
      const copies = await until("two current replica copies, one per marker, distinct in id and history", 20_000, async () => {
        const current = (await readCopies(win.page, doc)).filter((c) => c.kind === "replica" && c.lock === true);
        const a = current.filter((c) => markersIn(JSON.stringify(c.copy)).join() === m1);
        const b = current.filter((c) => markersIn(JSON.stringify(c.copy)).join() === m2);
        if (a.length !== 1 || b.length !== 1) return null;
        if (a[0].id === b[0].id || a[0].history === b[0].history) return null;
        if (!a[0].copy.queue.length || !b[0].copy.queue.length) return null;
        return [a[0], b[0]];
      }, async () => (await readCopies(win.page, doc)).map(copySummary));
      out.copies = copies.map(copySummary);
      check(proxy.syncCount(doc) === 0 && win.wire.syncs.length === 0, `a tab sent ${proxy.syncCount(doc)} sync requests while its pushes went unanswered`);
      check(readFileSync(file, "utf8") === seed, `the file changed while every push was held: ${JSON.stringify(readFileSync(file, "utf8"))}`);
      const ids = copies.map((c) => c.id);
      const heads = copies.map((c) => c.copy.queue[0].client);
      out.dropped = { pushes: pushes.hits, sockets: win.wire.sockets.length };
      await crash(win);
      pushes.disable();
      check(readFileSync(file, "utf8") === seed, "the file changed at the crash: a dropped push was forwarded");

      const again = await openPage(ctx, proxy, record, w, `c1-${n}-after`);
      pages.push(again);
      const reopenedAt = Date.now();
      await again.load();
      const both = `${seed.split("\n")[0]}${m1}\n\nc1 middle\n\nc1 tail ${RUN} ${n}${m2}\n`;
      await waitDisk(file, both, "the file holding both resumed markers");
      await waitSettled(again, doc, both, "both tabs settled on both markers");
      const attaches = attachesOf(again.wire, doc, reopenedAt);
      out.attaches = attaches.map(({ via, client, snapshot, socket }) => ({ via, client: ids.includes(client) ? `copy${ids.indexOf(client) + 1}` : client === null ? null : "fresh", snapshot, socket }));
      for (const [i, head] of heads.entries()) {
        const named = attaches.filter((a) => a.client === head);
        check(named.length === 1, `history ${i + 1}'s head id was attached ${named.length} times: ${JSON.stringify(out.attaches)}`);
      }
      check(attaches.length >= 2 && new Set(attaches.slice(0, 2).map((a) => a.client)).size === 2 && attaches.slice(0, 2).every((a) => heads.includes(a.client)),
        `the first two attaches are not one per history under its head id: ${JSON.stringify(out.attaches)}`);
      const resumedRuns = sentUpdates(again.wire, doc, reopenedAt);
      for (const [i, c] of copies.entries()) {
        const carrying = resumedRuns.filter((p) => p.updates.some((u) => u.client === c.copy.queue[0].client));
        check(carrying.length >= 1 && carrying.every((p) => p.markers.join() === [m1, m2][i]),
          `history ${i + 1}'s run was not sent once under its own id with its own marker: ${JSON.stringify(carrying)}`);
      }

      // The next edit of each tab goes out under a fresh id from 1.
      const reopened = (await readPanes(again.page)).map((p) => p.id);
      out.reopenedPanes = reopened;
      check(reopened.length === 2, `the reopened window shows ${reopened.length} panes`);
      const nextAt = Date.now();
      await insertAt(again.page, reopened[0], 3, n1);
      await insertAt(again.page, reopened[1], 3, n2);
      const final = `${seed.split("\n")[0]}${m1}\n\nc1 middle${n1}${n2}\n\nc1 tail ${RUN} ${n}${m2}\n`;
      const finalAlt = `${seed.split("\n")[0]}${m1}\n\nc1 middle${n2}${n1}\n\nc1 tail ${RUN} ${n}${m2}\n`;
      const landed = await until("the file holding the later edits", 45_000, () => {
        const disk = readFileSync(file, "utf8");
        return disk === final || disk === finalAlt ? disk : null;
      }, () => ({ disk: readFileSync(file, "utf8") }));
      await waitSettled(again, doc, landed, "both tabs settled after the later edits");
      const later = sentUpdates(again.wire, doc, nextAt);
      out.later = later.map((p) => ({ via: p.via, updates: p.updates.map((u) => ({ client: ids.includes(u.client) || heads.includes(u.client) ? "old" : "fresh", seq: u.seq })), markers: p.markers }));
      for (const m of [n1, n2]) {
        const first = later.find((p) => p.markers.includes(m));
        check(first, `the later edit ${m.trim()} was never pushed`);
        const u = first.updates[0];
        check(!ids.includes(u.client) && !heads.includes(u.client) && u.seq === 1,
          `the later edit ${m.trim()} went out as ${JSON.stringify(out.later)}, not under a fresh id from 1`);
      }
      assertOnce(readFileSync(file, "utf8"), [m1, m2, n1, n2], "the file");

      // Which copy each pane resumed: a tab writes its copies under the id
      // that numbers its edits, and a resumed tab's copy carries the run it
      // took over in its lineage and names the claimed copy's key as
      // superseded, so the copies written under the id its later edit went
      // out under name the copy it resumed. The loads pair the copies newest
      // first, in the order they began: the first pane's load begins first,
      // so it takes the newer copy, which is the second marker's in the
      // first run and the first marker's in the reversed one.
      const writes = await readCopyWrites(again.page);
      check(Array.isArray(writes), "the reopened page has no copy-write log");
      const newest = copies[0].writtenAt > copies[1].writtenAt ? 0 : 1;
      check(copies[0].writtenAt !== copies[1].writtenAt, `the two copies were written at the same time: ${JSON.stringify(out.copies)}`);
      check(newest === (reversed ? 0 : 1), `the copy typed last is not the newer one: ${JSON.stringify(out.copies)}`);
      out.pairing = [];
      for (const [i, m] of [n1, n2].entries()) {
        const id = later.find((p) => p.markers.includes(m)).updates[0].client;
        const mine = writes.filter((x) => x.id === id);
        const named = copies.flatMap((c, k) => (mine.some((x) => x.lineage.includes(c.id) || x.preds.includes(c.key)) ? [`copy${k + 1}`] : []));
        out.pairing.push({ pane: reopened[i], writes: mine.length, resumed: named });
      }
      const wantPairing = [[`copy${newest + 1}`], [`copy${2 - newest}`]];
      check(JSON.stringify(out.pairing.map((p) => p.resumed)) === JSON.stringify(wantPairing),
        `the panes did not resume the copies newest first in pane order (want ${JSON.stringify(wantPairing)}): ${JSON.stringify(out.pairing)}`);

      const seen = await seenOn(again.page);
      out.prompts = seen;
      check(seen.length === 0, `the reopened window showed a prompt, question or banner: ${JSON.stringify(seen)}`);
      check(again.wire.puts.length === 0, `the reopened window wrote the file ${again.wire.puts.length} times`);
    });
  } finally {
    for (const p of pages) if (!p.page.isClosed()) await p.page.close({ runBeforeUnload: false }).catch(() => {});
  }
}

// ---- Two windows race for one copy ----

async function raceLeg(ctx, record, out) {
  const doc = `copy-resume-${RUN}-c2.md`;
  const file = join(ctx.workspaceDir, doc);
  const seed = `c2 head ${RUN}\n\nc2 middle\n\nc2 tail ${RUN}\n`;
  writeFileSync(file, seed);
  const mx = marker(" C2x");
  const mp = marker(" C2p");
  const mq = marker(" C2q");
  out.doc = doc;
  const pages = [];
  try {
    await withProxy(ctx, doc, out, async (proxy) => {
      let writing = true;
      const drop = proxy.armFrame({ id: "c2-writer-push", path: doc, direction: C2S, type: "push", action: "drop", count: Infinity, deadlineMs: ARM_MS, match: () => writing });
      const writer = await openPage(ctx, proxy, record, `copy-resume-c2-w-${RUN}`, "c2-writer");
      pages.push(writer);
      await writer.load();
      await openIn(ctx, writer.w, doc);
      await until("the writer's file", 30_000, async () => (await paneText(writer.page, null)) === seed, () => readPanes(writer.page));
      await waitAttached(writer, doc, "the writer's attach");
      await insertAt(writer.page, null, 1, mx);
      await drop.waitForHit(1, 15_000);
      const x = await until("the writer's replica copy holding its marker", 20_000, async () => {
        const c = (await readCopies(writer.page, doc)).find((c) => c.kind === "replica" && c.lock === true && markersIn(JSON.stringify(c.copy)).includes(mx));
        return c?.copy.queue.length ? c : null;
      }, async () => (await readCopies(writer.page, doc)).map(copySummary));
      out.copy = copySummary(x);
      const xId = x.copy.queue[0].client;
      await crash(writer);
      writing = false;
      check(readFileSync(file, "utf8") === seed, "the file changed before the race: the dropped push arrived");

      const p = await openPage(ctx, proxy, record, `copy-resume-c2-p-${RUN}`, "c2-p");
      const q = await openPage(ctx, proxy, record, `copy-resume-c2-q-${RUN}`, "c2-q");
      pages.push(p, q);
      const raceAt = Date.now();
      await Promise.all([p, q].map(async (win) => {
        await win.load();
        await openIn(ctx, win.w, doc);
      }));
      const withX = `c2 head ${RUN}${mx}\n\nc2 middle\n\nc2 tail ${RUN}\n`;
      await waitDisk(file, withX, "the file holding the copy's marker");
      await Promise.all([p, q].map((win) => waitSettled(win, doc, withX, `${win.label} settled on the copy's marker`)));
      const attaches = { p: attachesOf(p.wire, doc, raceAt), q: attachesOf(q.wire, doc, raceAt) };
      const label = (a) => ({ via: a.via, client: a.client === xId ? "X" : "fresh", snapshot: a.snapshot });
      out.attaches = { p: attaches.p.map(label), q: attaches.q.map(label) };
      const xs = [...attaches.p, ...attaches.q].filter((a) => a.client === xId);
      check(xs.length === 1, `${xs.length} attaches across both windows named the copy's id: ${JSON.stringify(out.attaches)}`);
      const [winner, loser] = attaches.p.some((a) => a.client === xId) ? [p, q] : [q, p];
      out.winner = winner.label;
      const winnerRun = sentUpdates(winner.wire, doc, raceAt).filter((s) => s.updates.some((u) => u.client === xId));
      check(winnerRun.length >= 1 && winnerRun.every((s) => s.markers.join() === mx), `the copy's run was not sent with its marker: ${JSON.stringify(winnerRun)}`);
      check(sentUpdates(loser.wire, doc, raceAt).every((s) => s.updates.every((u) => u.client !== xId)), "the other window sent under the copy's id");

      await insertAt(loser.page, null, 5, mq);
      await insertAt(winner.page, null, 3, mp);
      const want = (a, b) => `c2 head ${RUN}${mx}\n\nc2 middle${a}\n\nc2 tail ${RUN}${b}\n`;
      const end = want(mp, mq);
      await waitDisk(file, end, "the file holding both windows' edits");
      await Promise.all([p, q].map((win) => waitSettled(win, doc, end, `${win.label} settled on every edit`)));
      const loserFirst = sentUpdates(loser.wire, doc, raceAt)[0];
      const loserAttach = attaches[loser === p ? "p" : "q"][0];
      out.loserFirstPush = loserFirst && { via: loserFirst.via, updates: loserFirst.updates.map((u) => ({ client: u.client === xId ? "X" : u.client === loserAttach?.client ? "own" : "other", seq: u.seq })), markers: loserFirst.markers };
      check(loserFirst && loserFirst.markers.join() === mq && loserFirst.updates[0].client !== xId && loserFirst.updates[0].client === loserAttach?.client && loserFirst.updates[0].seq === 1,
        `the other window's first push is not its own edit under its own id at 1: ${JSON.stringify(out.loserFirstPush)}`);
      const winnerNext = sentUpdates(winner.wire, doc, raceAt).find((s) => s.markers.includes(mp));
      check(winnerNext && winnerNext.updates[0].client !== xId, `the winner's next edit went out under the copy's id: ${JSON.stringify(winnerNext)}`);
      assertOnce(readFileSync(file, "utf8"), [mx, mp, mq], "the file");
      for (const win of [p, q]) {
        const seen = await seenOn(win.page);
        check(seen.length === 0, `${win.label} showed a prompt, question or banner: ${JSON.stringify(seen)}`);
        check(win.wire.puts.length === 0, `${win.label} wrote the file over the files route`);
      }
    });
  } finally {
    for (const p of pages) if (!p.page.isClosed()) await p.page.close({ runBeforeUnload: false }).catch(() => {});
  }
}

// ---- A frozen holder's lock is stolen ----

async function stealLeg(ctx, record, mode, out) {
  const doc = `copy-resume-${RUN}-c3-${mode}.md`;
  const file = join(ctx.workspaceDir, doc);
  const seed = `c3 head ${RUN} ${mode}\n\nc3 tail\n`;
  writeFileSync(file, seed);
  const ma = marker(` C3${mode.slice(0, 1)}`);
  const withMark = `c3 head ${RUN} ${mode}${ma}\n\nc3 tail\n`;
  out.doc = doc;
  out.mode = mode;
  const pages = [];
  try {
    await withProxy(ctx, doc, out, async (proxy) => {
      const a = await openPage(ctx, proxy, record, `copy-resume-c3-${mode}-a-${RUN}`, `c3-${mode}-a`);
      const b = await openPage(ctx, proxy, record, `copy-resume-c3-${mode}-b-${RUN}`, `c3-${mode}-b`);
      pages.push(a, b);
      await b.load();
      await a.load();
      await openIn(ctx, a.w, doc);
      await until("the holder's file", 30_000, async () => (await paneText(a.page, null)) === seed, () => readPanes(a.page));
      await waitAttached(a, doc, "the holder's attach");
      // A page brought to the front checks its holds and may attach again:
      // the holder is brought forward first, and the rule is armed on the
      // socket that stands once its tab reads saved.
      await a.page.bringToFront();
      // Read from the strip, not the probe: a page with no live replicas
      // (the base this check is run against) must fail on what the contract
      // adds, the replica copy below, not on a missing probe.
      await until("the holder's tab saved before typing", 20_000, async () => {
        const [pane] = await readPanes(a.page);
        return pane?.doc === seed && !pane.dirty;
      }, () => readPanes(a.page));
      // A load's first socket can give way to a second at once: the rule
      // waits for the newest socket to have been answered and left standing
      // for a moment, and for the relay to agree it is the one open.
      const connection = await until("one answered document socket standing", 15_000, () => {
        const last = a.wire.sockets.filter((x) => x.path === doc).at(-1);
        const answered = a.wire.received.find((f) => f.socket === last?.n && (f.type === "snapshot" || f.type === "updates"));
        if (!last || last.closedAt !== null || !answered || Date.now() - answered.at < 300) return null;
        const live = liveConnection(proxy, doc);
        return live === a.wire.sockets.filter((x) => x.path === doc).length ? live : null;
      }, () => ({ sockets: a.wire.sockets, live: liveConnection(proxy, doc) }));
      out.armedOn = connection;
      const arm = mode === "consumed"
        // The push reaches the server; nothing the server sends on that socket comes back.
        ? proxy.armFrame({ id: "c3-answers", path: doc, direction: S2C, connection, action: "drop", count: Infinity, deadlineMs: ARM_MS })
        : proxy.armFrame({ id: "c3-push", path: doc, direction: C2S, connection, type: "push", action: "drop", count: Infinity, deadlineMs: ARM_MS });
      await insertAt(a.page, null, 1, ma);
      const pushed = await proxy.waitFor((e) => e.event === "frame" && e.path === doc && e.direction === C2S && e.type === "push", 10_000);
      const pushedAt = Date.now();
      if (mode === "consumed") await waitDisk(file, withMark, "the server writing the forwarded push", 10_000).catch(() => {});
      const f = await until("the holder's replica copy holding its marker", 10_000, async () => {
        const c = (await readCopies(a.page, doc)).find((c) => c.kind === "replica" && c.lock === true && markersIn(JSON.stringify(c.copy)).includes(ma));
        return c?.copy.queue.length ? c : null;
      }, async () => (await readCopies(a.page, doc)).map(copySummary));
      out.copy = copySummary(f);
      const fId = f.id;
      const upTo = Math.max(...f.copy.queue.filter((u) => u.client === fId).map((u) => u.seq));
      check(fId === f.copy.queue[0].client, "the copy's queue is not under its own id");
      await a.cdp.send("Page.setWebLifecycleState", { state: "frozen" });
      out.frozeAfterPushMs = Date.now() - pushedAt;
      out.pushFrame = pushed.seq;
      if (out.frozeAfterPushMs >= SILENCE_MS) {
        throw new LegError(`the holder froze ${out.frozeAfterPushMs} ms after its push, past its ${SILENCE_MS} ms silence redial: the leg proves nothing`);
      }
      const stolen = await b.page.evaluate((name) => new Promise((resolve) => {
        navigator.locks.request(name, { steal: true }, () => {
          resolve(true);
          return new Promise((release) => { globalThis.__c376Release = release; });
        }).catch((error) => resolve(String(error)));
      }), `chan:copy:${fId}`);
      check(stolen === true, `the steal was not granted: ${stolen}`);
      const thawAt = Date.now();
      await a.cdp.send("Page.setWebLifecycleState", { state: "active" });
      // The thawed page needs F's name again only to prove F spent: the steal
      // is let go once it asks, or once it attached anew.
      const asked = await until("the thawed holder asking for F or attaching anew", 20_000, async () => {
        const pending = await b.page.evaluate(async (name) => (await navigator.locks.query()).pending.some((l) => l.name === name), `chan:copy:${fId}`);
        if (pending) return "asked";
        return attachesOf(a.wire, doc, thawAt).length > 0 ? "attached" : null;
      });
      out.thawedThen = asked;
      check(asked === "asked", "the thawed holder attached before asking for F's name back");
      // While the other window holds F, the holder waits on it: no attach
      // and no push may name F.
      const waiting = await until("the holder waiting on F's name", 10_000, async () =>
        ((await readHubs(a.page)) ?? []).find((h) => h.awaitingOwner === fId) ?? null, () => readHubs(a.page));
      out.waitingReading = { status: waiting.status, queue: waiting.queue.map((u) => ({ client: u.client === fId ? "F" : "fresh", seq: u.seq })) };
      const shown = await until("the holder's wait shown", 10_000, async () => (await seenOn(a.page)).find(isWait), () => seenOn(a.page));
      out.waitShown = { wait: shown.text.startsWith(SUSPENDED) ? "suspended" : "awaiting", buttons: shown.buttons };
      // Every attach the holder made while the other window held F, read
      // just before that window lets go of it.
      const underSteal = attachesOf(a.wire, doc, thawAt);
      out.attachesUnderSteal = underSteal.map((x) => ({ via: x.via, client: x.client === fId ? "F" : "other", snapshot: x.snapshot }));
      check(underSteal.every((x) => x.client !== fId), `the holder attached under F while another window held it: ${JSON.stringify(out.attachesUnderSteal)}`);
      check(sentUpdates(a.wire, doc, thawAt).length === 0, "the holder pushed while another window held F");
      const releaseAt = Date.now();
      await b.page.evaluate(() => globalThis.__c376Release?.());
      const attach = await until("the thawed holder's first attach after the release", 30_000, () => attachesOf(a.wire, doc, thawAt)[underSteal.length]);
      out.attachAfterRelease = { via: attach.via, client: attach.client === fId ? "F" : "other", snapshot: attach.snapshot, afterRelease: attach.at >= releaseAt };
      // The attach names the head run's id, which is F while F's distrusted
      // run leads the queue, only once the page holds F again, and asks for
      // a snapshot.
      check(attach.client === fId && attach.at >= releaseAt && attach.snapshot === "1",
        `the thawed holder's first attach after the release is not under F with a snapshot: ${JSON.stringify(out.attachAfterRelease)}`);
      const spent = await until("F's spent record", 30_000, async () => {
        const s = await readSpent(a.page, fId);
        return s && s.id === fId && Number.isSafeInteger(s.upTo) && s.upTo >= upTo ? s : null;
      }, () => readSpent(a.page, fId));
      out.spent = { format: spent.format, upTo: spent.upTo, queuedUpTo: upTo };

      // What the holder may show: its wait, in either wording, and in the
      // unspent case the one question an unknown outcome asks and the
      // seven-day copy of the text its answer did not choose.
      const allowed = (x) =>
        (isWait(x) && sameList(x.buttons, WAIT_BUTTONS)) ||
        (mode === "unspent" && x.kind === "question-banner" && x.text.startsWith(UNKNOWN_QUESTION) && sameList(x.buttons, QUESTION_BUTTONS)) ||
        (mode === "unspent" && x.kind === "probe-question" && x.text.endsWith(` ${JSON.stringify(UNKNOWN_ASKED)}`)) ||
        (mode === "unspent" && x.kind === "banner" && x.text.startsWith(NOT_CHOSEN) && sameList(x.buttons, NOT_CHOSEN_BUTTONS));
      const checkShown = async (when) => {
        const seen = await seenOn(a.page);
        check(seen.every(allowed), `${when}, the holder showed more than ${mode === "consumed" ? "its wait though the server held its text" : "its wait, its unknown-outcome question and the copy of the text not chosen"}: ${JSON.stringify(seen)}`);
        if (mode === "unspent") check(seen.some((x) => x.kind === "question-banner"), `${when}, no question banner was seen: ${JSON.stringify(seen)}`);
        return seen;
      };
      // The text the question's answer did not choose: the server's, which
      // never got the marker. The consumed holder asks nothing, so it keeps
      // no such copy.
      let notChosenWant = 0;
      const checkNotChosen = async (when) => {
        const kept = (await readStored(a.page, doc)).filter((c) => c.kind === "not-chosen");
        check(kept.length === notChosenWant && kept.every((c) => c.text === seed),
          `${when}, the not-chosen copies are not ${notChosenWant === 0 ? "none" : "one of the server's text"}: ${JSON.stringify(kept.map((c) => ({ id: c.id, isSeed: c.text === seed, markers: markersIn(c.text) })))}`);
        return kept.length;
      };

      if (mode === "consumed") {
        await waitDisk(file, withMark, "the file holding the forwarded marker");
        await waitSettled(a, doc, withMark, "the holder settled with no question");
        out.prompts = await checkShown("once settled");
        await checkNotChosen("once settled");
      } else {
        const asking = await until("the holder's unknown-outcome question", 30_000, async () => {
          const hub = ((await readHubs(a.page)) ?? []).find((h) => h.question !== null);
          return hub ?? null;
        }, () => readHubs(a.page));
        out.question = asking.question;
        check(JSON.stringify(asking.question) === JSON.stringify(UNKNOWN_ASKED), `the question is not the unknown-outcome one: ${JSON.stringify(asking.question)}`);
        check(readFileSync(file, "utf8") === seed, "the marker reached the file before the question was answered");
        await checkNotChosen("before the answer");
        const clicked = await a.page.evaluate((label) => {
          const button = [...document.querySelectorAll(".recovery-banner-question button")].find((x) => x.textContent?.trim() === label);
          button?.click();
          return !!button;
        }, KEEP_MINE);
        check(clicked, `the question shows no ${KEEP_MINE} button: ${JSON.stringify(await seenOn(a.page))}`);
        await waitDisk(file, withMark, "the file holding the kept marker");
        await waitSettled(a, doc, withMark, "the holder settled after its answer");
        out.prompts = await checkShown("once settled after the answer");
        notChosenWant = 1;
        await until("one not-chosen copy of the server's text", 10_000, async () => (await readStored(a.page, doc)).some((c) => c.kind === "not-chosen"),
          async () => (await readStored(a.page, doc)).map((c) => ({ kind: c.kind, id: c.id })));
        await checkNotChosen("once settled after the answer");
      }
      const nextMark = marker(` C3n${mode.slice(0, 1)}`);
      const nextAt = Date.now();
      await insertAt(a.page, null, 3, nextMark);
      const withNext = `c3 head ${RUN} ${mode}${ma}\n\nc3 tail${nextMark}\n`;
      await waitDisk(file, withNext, "the file holding the holder's next edit");
      await waitSettled(a, doc, withNext, "the holder settled after its next edit");
      const next = sentUpdates(a.wire, doc, nextAt).find((x) => x.markers.includes(nextMark));
      check(next, "the holder's next edit was never pushed");
      // F2: the fresh id the holder numbers under once F is lost. No attach
      // or push before the thaw named it.
      const f2 = next.updates[0].client;
      const beforeThaw = new Set([
        ...attachesOf(a.wire, doc).filter((x) => x.at < thawAt).map((x) => x.client),
        ...sentUpdates(a.wire, doc).filter((x) => x.at < thawAt).flatMap((x) => x.updates.map((u) => u.client)),
      ]);
      const idName = (id) => (id === fId ? "F" : id === f2 ? "F2" : "other");
      const after = sentUpdates(a.wire, doc, thawAt);
      out.pushesAfterThaw = after.map((s) => ({ via: s.via, updates: s.updates.map((u) => ({ client: idName(u.client), seq: u.seq })), markers: s.markers }));
      out.freshSeqs = [...new Set(after.flatMap((x) => x.updates).map((u) => u.seq))];
      check(f2 && f2 !== fId && !beforeThaw.has(f2), `the holder's next edit is not under a fresh id: ${JSON.stringify(out.pushesAfterThaw)}`);
      check(after.every((s) => s.updates.every((u) => u.client === f2)), `the thawed holder pushed under another id than its fresh one: ${JSON.stringify(out.pushesAfterThaw)}`);
      check(out.freshSeqs.every((n, i) => n === i + 1), `the fresh id is not numbered from 1 in order: ${JSON.stringify(out.pushesAfterThaw)}`);
      // The unspent holder's kept marker goes out first, under F2 at 1; the
      // consumed holder never sends it again.
      if (mode === "unspent") {
        check(after[0]?.markers.join() === ma && after[0].updates[0].seq === 1, `the kept marker was not the fresh id's first push: ${JSON.stringify(out.pushesAfterThaw)}`);
      } else {
        check(after.every((s) => !s.markers.includes(ma)), `the consumed holder sent its marker again: ${JSON.stringify(out.pushesAfterThaw)}`);
      }
      const attachesAfter = attachesOf(a.wire, doc, thawAt);
      out.attachesAfterThaw = attachesAfter.map((x) => ({ via: x.via, client: idName(x.client), snapshot: x.snapshot, afterRelease: x.at >= releaseAt }));
      check(attachesAfter.every((x) => x.client === f2 || (x.client === fId && x.at >= releaseAt)),
        `an attach after the thaw named neither F after the release nor the fresh id: ${JSON.stringify(out.attachesAfterThaw)}`);
      out.promptsAtEnd = await checkShown("at the end");
      await checkNotChosen("at the end");
      assertOnce(readFileSync(file, "utf8"), [ma, nextMark], "the file");
      check(a.wire.puts.length === 0, "the holder wrote the file over the files route");
    });
  } finally {
    for (const p of pages) if (!p.page.isClosed()) await p.page.close({ runBeforeUnload: false }).catch(() => {});
  }
}

const LEG_NAMES = ["c1-crash-reopen", "c1-crash-reopen-reversed", "c2-race", "c3-steal-consumed", "c3-steal-unspent"];

export default {
  name: "replica-copy-resume",
  async run(ctx) {
    const selected = selectLegs("SMOKE_376_LEGS", LEG_NAMES);
    if (!ctx.controlSocket) ctx.skip("control socket not found for the server pid");
    const record = consoleRecord();
    const result = { browser: await ctx.browser.browser().version(), legs: {}, gaps: GAPS };
    const legs = [
      ["c1-crash-reopen", (out) => crashLeg(ctx, record, 1, false, out)],
      ["c1-crash-reopen-reversed", (out) => crashLeg(ctx, record, 2, true, out)],
      ["c2-race", (out) => raceLeg(ctx, record, out)],
      ["c3-steal-consumed", (out) => stealLeg(ctx, record, "consumed", out)],
      ["c3-steal-unspent", (out) => stealLeg(ctx, record, "unspent", out)],
    ];
    const failed = [];
    for (const [name, leg] of legs) {
      if (!selected.includes(name)) continue;
      const out = {};
      result.legs[name] = out;
      const started = Date.now();
      try {
        await leg(out);
        out.status = "pass";
      } catch (error) {
        out.status = "fail";
        out.error = maskTokens(error?.message ?? String(error)).slice(0, 4_000);
        failed.push(name);
        console.log(`[smoke]   ${name} failed: ${out.error.slice(0, 600)}`);
      }
      out.ms = Date.now() - started;
    }
    result.console = record.entries.slice(0, 40);
    if (failed.length) {
      const error = new Error(`legs failed: ${failed.map((n) => `${n}: ${result.legs[n].error.slice(0, 300)}`).join(" | ")}`);
      error.smokeDetails = JSON.parse(maskTokens(JSON.stringify(result)));
      throw error;
    }
    return JSON.parse(maskTokens(JSON.stringify(result)));
  },
};
