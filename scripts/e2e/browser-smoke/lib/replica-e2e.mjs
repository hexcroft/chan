// Shared helpers for the replica checks: pages on a fault proxy's origin, the
// document wire as the page saw it, the hub probe, prompts, and a server the
// check owns and can restart over the same home.
//
// API (stable; checks import these names):
//
//   proxiedUrl(serverUrl, proxyUrl, windowId)  the server's tokenized URL on
//       the proxy's origin with `w` set.
//   openReplicaPage(browserContext, url, { viewport })  a new page with the
//       wire recorder and the prompt history in place before any page
//       script, loaded and showing a pane. Answers { page, wire }; a page
//       that fails to load is closed before the error is thrown.
//   watchPrompts(page)  install the prompt history on a page the check
//       opened itself, before its first navigation (openReplicaPage does).
//   recordDocWire(page)  every document socket the page creates (its attach
//       query, token left out) and every frame it sends and receives, parsed.
//       Answers { sockets, frames, socketsFor(path), framesOf(socketId),
//       sent(path, type), received(path, type), detach() }.
//   openFromFiles(page, path)  open `path` from the Files tab, retried.
//       Answers the attempt that opened it.
//   openAttempts(page)  every openFromFiles on the page (openFileInPage
//       uses it): { path, attempts, ms, errors }, for a check's details.
//   openFileInPage(page, path, want)  open `path` from the Files tab and wait
//       until its editor holds `want` and the hub probe lists a new hub
//       holding it. Answers the hub's tab id.
//   readHubs(page), hubOf(hubs, tabId)  the `__chanReplicaProbe` snapshot.
//   readEditor(page, path)  the editor text of the file tab titled `path`
//       (its pane's active CodeMirror editor where it holds several).
//   insertAt(page, path, line, text)  one editor edit at the end of `line`
//       (1-based), made through CDP `Input.insertText`, so it is one push.
//   focusAt(page, path, line)  focus the editor of `path` with its caret at
//       the end of `line`; the page sends its caret to the server.
//   peerInsert(page, path, line, text)  the same edit as a view transaction,
//       for a peer page that need not hold the keyboard.
//   waitSettled(page, { tabId, path, want, label, timeoutMs })  the editor,
//       the hub and the tab hold `want`, the queue is empty, the pump reads
//       saved and the strip shows no unsaved dot. With `tabId` null the
//       page's one hub is read, for a tab the page may load again under a
//       new id. Answers the reading, with the hub's `tabId`.
//   readPrompts(page)  the page's prompt history, kept in Node across every
//       document the page loads, merged with a scan of the current document
//       at call time. Answers { prompts, banners, documents, overflow, live,
//       undelivered, ingestErrors } or null for a page with no history. `prompts` holds every confirm
//       question, conflict modal, replica question banner and probe
//       question; `banners` every other replica banner. Each entry is
//       { kind, text, buttons, at, load, url, source }: `kind` is confirm,
//       conflict, question-banner, probe-question, probe-error or overflow
//       (in prompts) or banner; `text` a banner's message (without its
//       buttons); `buttons` the button labels shown; `at` ms since epoch;
//       `load` the document's number in the page (1 for the first). An entry
//       is one per document: a re-render is not another, the same banner
//       after a reload is. Past 500 entries the rest are dropped and an
//       overflow entry in `prompts` says so, so no quiet assertion passes.
//       `live` is "read", "no-watcher", "closed" or the read's failure.
//       `undelivered` lists, per document read, reports its binding failed
//       to deliver (the read at call time takes them back from the
//       document); `ingestErrors` reports Node could not take.
//   assertNoPrompt(page, label)  throws when the history lists any prompt,
//       when the current document could not be read (no watcher, closed, or
//       a failed read), or when a report was not delivered or not taken.
//   assertQuiet(page, label, { allowBanner })  assertNoPrompt, and throws on
//       any banner `allowBanner(entry)` does not accept (none by default).
//       The history's rules are tested with a fake page in
//       prompt-history.test.mjs.
//   countIn(text, needle), diskText(file)
//   attachQuery(url), entriesOf(frame), consecutive(seqs), queueIdentity(hubs)
//       pure readers (tested in replica-e2e.test.mjs).
//   launchServerAt(chanBin, { workspaceDir, chanHome, log })  `chan serve`
//       over a given workspace and CHAN_HOME, so a second launch over the same
//       pair reuses the store and the token. Answers { child, url, stderrLines,
//       stop() }.

import { spawn } from "node:child_process";
import { mkdirSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { createInterface } from "node:readline";
import { openFileTab, showFiles } from "./files.mjs";
import { sleep, until } from "./hybrid-nav-files.mjs";
import { maskTokens } from "./token-mask.mjs";

const PROMPT_BINDING = "__smokeReplicaPromptReport";
const PROMPT_SCAN = "__smokeReplicaPromptScan";
const HISTORY_LIMIT = 500;
const FRAME_LIMIT = 20_000;
const promptHistories = new WeakMap();
const openTries = new WeakMap();

/// The legs a check runs, in the check's order: every leg when `envName` is
/// unset, else the comma-separated names it gives. A selection that names no
/// leg, or names one the check does not have, throws before anything runs,
/// so a mistyped filter cannot pass by running nothing.
export function selectLegs(envName, known, env = process.env) {
  const raw = env[envName];
  if (raw === undefined) return [...known];
  const names = raw.split(",").map((name) => name.trim()).filter(Boolean);
  const unknown = names.filter((name) => !known.includes(name));
  if (names.length === 0 || unknown.length > 0) {
    const what = names.length === 0 ? "no leg" : `unknown legs ${unknown.join(", ")}`;
    throw new Error(`${envName}=${JSON.stringify(raw)} selects ${what}; the legs are ${known.join(", ")}`);
  }
  return known.filter((name) => names.includes(name));
}

export function countIn(text, needle) {
  return typeof text === "string" ? text.split(needle).length - 1 : 0;
}

export function diskText(file) {
  return readFileSync(file, "utf8");
}

/// The attach query a document socket URL carries, without its token.
export function attachQuery(raw) {
  const url = new URL(raw);
  const get = (name) => url.searchParams.get(name);
  const out = { path: get("path"), w: get("w"), client: get("client") };
  for (const name of ["epoch", "version", "base_sha256", "snapshot", "mtime_ns"]) {
    if (url.searchParams.has(name)) out[name] = get(name);
  }
  return out;
}

/// The `{ client, seq }` of each update a `push` or `updates` frame carries.
export function entriesOf(frame) {
  return Array.isArray(frame?.updates)
    ? frame.updates.map((u) => ({ client: u?.clientID ?? null, seq: u?.seq ?? null }))
    : [];
}

/// Whether `seqs` is a nonempty run of integers, each one more than the last.
export function consecutive(seqs) {
  return seqs.length > 0 && seqs.every((s, i) => Number.isSafeInteger(s) && (i === 0 || s === seqs[i - 1] + 1));
}

/// Every hub's tab id, key and queue in tab id order, as one string: what a
/// remount must leave exactly as it was.
export function queueIdentity(hubs) {
  return JSON.stringify((hubs ?? [])
    .map(({ tabId, key, queue }) => ({ tabId, key, queue }))
    .sort((a, b) => (a.tabId < b.tabId ? -1 : a.tabId > b.tabId ? 1 : 0)));
}

export function proxiedUrl(serverUrl, proxyUrl, windowId) {
  const url = new URL(serverUrl);
  url.port = new URL(proxyUrl).port;
  url.searchParams.set("w", windowId);
  return url.href;
}

/// Runs in each document the page loads, before its scripts (top frame
/// only). It reports to Node, through the page binding `report`, every prompt
/// a person would have to answer and every replica banner the document shows:
/// once at document start, at DOMContentLoaded, load and pagehide, on every
/// DOM mutation (elements added and removed again before the observer ran
/// are looked at too), and every 50 ms for the hub probe's questions. An
/// entry is reported once per document: a banner that re-renders with the
/// same kind, text and buttons is one entry, the same banner in the next
/// document is another. `globalThis[scanKey]()` scans at once and answers
/// every entry it reported and how many reports its binding failed to
/// deliver, for a read at assertion time.
function promptObserver(report, scanKey, limit) {
  if (window.top !== window || typeof window[report] !== "function" || window[scanKey]) return;
  const send = window[report];
  const docId = `${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 10)}`;
  const seen = new Set();
  let seq = 0;
  let full = false;
  // Every entry this document reported, for the read at call time, and the
  // binding's failures, which that read hands to Node.
  const all = [];
  let undelivered = 0;
  let lastUndelivered = null;
  const fail = (error) => {
    undelivered++;
    lastUndelivered = String(error?.message ?? error).slice(0, 200);
  };
  const post = (entries) => {
    try {
      Promise.resolve(send(JSON.stringify({ doc: docId, url: location.href, entries }))).catch(fail);
    } catch (error) {
      fail(error);
    }
  };
  const clean = (s) => (s ?? "").replace(/\s+/g, " ").trim().slice(0, 300);
  const within = (root, sel) => [...(root.matches?.(sel) ? [root] : []), ...root.querySelectorAll(sel)];
  const labels = (el) => [...el.querySelectorAll("button")].map((b) => clean(b.textContent)).filter(Boolean);
  const look = (root, out) => {
    for (const title of within(root, "#confirm-title")) {
      const modal = title.closest(".modal") ?? title;
      out.push({ kind: "confirm", text: clean(modal.textContent), buttons: labels(modal) });
    }
    for (const el of within(root, '[aria-labelledby="conflict-title"]')) out.push({ kind: "conflict", text: clean(el.textContent), buttons: labels(el) });
    for (const el of within(root, ".recovery-banner")) {
      out.push({
        kind: el.classList.contains("recovery-banner-question") ? "question-banner" : "banner",
        text: clean((el.querySelector(".recovery-banner-text") ?? el).textContent),
        buttons: labels(el),
      });
    }
  };
  const probe = (out) => {
    try {
      for (const hub of globalThis.__chanReplicaProbe?.hubs() ?? []) {
        if (hub.question) out.push({ kind: "probe-question", text: `${hub.tabId} ${JSON.stringify(hub.question)}`, buttons: [] });
      }
    } catch (error) {
      out.push({ kind: "probe-error", text: String(error), buttons: [] });
    }
  };
  const scan = (source, roots, withProbe) => {
    const found = [];
    for (const root of roots) look(root, found);
    if (withProbe) probe(found);
    const fresh = [];
    for (const entry of found) {
      const key = JSON.stringify([entry.kind, entry.text, entry.buttons]);
      if (seen.has(key)) continue;
      if (seen.size >= limit) {
        if (!full) fresh.push({ kind: "overflow", text: `the document showed more than ${limit} prompts and banners; later ones were not recorded`, buttons: [] });
        full = true;
        continue;
      }
      seen.add(key);
      fresh.push(entry);
    }
    const at = Date.now();
    const out = fresh.map((entry) => ({ ...entry, at, doc: docId, seq: ++seq, source }));
    if (out.length) {
      all.push(...out);
      post(out);
    }
    return out;
  };
  window[scanKey] = () => {
    scan("read", [document], true);
    return { doc: docId, url: location.href, entries: all.slice(), undelivered, lastUndelivered };
  };
  post([]);
  scan("start", [document], true);
  new MutationObserver((records) => {
    const roots = [document];
    for (const record of records) {
      for (const node of record.addedNodes ?? []) if (node.nodeType === 1 && !node.isConnected) roots.push(node);
    }
    scan("mutation", roots, false);
  }).observe(document, { childList: true, subtree: true, characterData: true, attributes: true, attributeFilter: ["class"] });
  document.addEventListener("DOMContentLoaded", () => scan("ready", [document], true));
  window.addEventListener("load", () => scan("load", [document], true));
  window.addEventListener("pagehide", () => scan("pagehide", [document], true), true);
  setInterval(() => scan("interval", [document], true), 50);
}

/// The Node side of a page's prompt history: append-only, across every
/// document the page loads. `documents` counts the documents that reported.
function newHistory() {
  return { prompts: [], banners: [], ids: new Set(), docs: new Map(), dropped: 0, undelivered: new Map(), ingestErrors: [] };
}

/// Take one report (`{ doc, url, entries }`) into `history`. An entry already
/// taken (the same document and number, as a live read and the binding both
/// answer it) is skipped; past `HISTORY_LIMIT` entries are counted as dropped.
function ingestPrompts(history, report) {
  if (!report || typeof report.doc !== "string") return;
  if (!history.docs.has(report.doc)) history.docs.set(report.doc, { load: history.docs.size + 1, url: maskTokens(String(report.url ?? "")) });
  const { load, url } = history.docs.get(report.doc);
  if (Number(report.undelivered) > 0) {
    history.undelivered.set(report.doc, { load, count: Number(report.undelivered), error: String(report.lastUndelivered ?? "") });
  }
  for (const raw of Array.isArray(report.entries) ? report.entries : []) {
    const id = `${report.doc}#${raw?.seq}`;
    if (history.ids.has(id)) continue;
    history.ids.add(id);
    if (history.prompts.length + history.banners.length >= HISTORY_LIMIT) {
      history.dropped++;
      continue;
    }
    const entry = {
      kind: String(raw.kind), text: String(raw.text ?? ""), buttons: Array.isArray(raw.buttons) ? raw.buttons.map(String) : [],
      at: Number(raw.at) || Date.now(), load, url, source: raw.source ?? null,
    };
    (entry.kind === "banner" ? history.banners : history.prompts).push(entry);
  }
}

function promptSnapshot(history, live) {
  const prompts = history.prompts.map((e) => ({ ...e, buttons: [...e.buttons] }));
  if (history.dropped > 0) {
    prompts.push({ kind: "overflow", text: `the prompt history keeps ${HISTORY_LIMIT} entries; ${history.dropped} more were dropped`, buttons: [], at: Date.now(), load: null, url: null, source: "history" });
  }
  return {
    prompts,
    banners: history.banners.map((e) => ({ ...e, buttons: [...e.buttons] })),
    documents: history.docs.size,
    overflow: history.dropped > 0,
    live,
    undelivered: [...history.undelivered.values()].map((u) => ({ ...u })),
    ingestErrors: [...history.ingestErrors],
  };
}

/// Install the prompt history on `page`, before its first navigation. Once
/// per page; a second call is a no-op.
export async function watchPrompts(page) {
  if (promptHistories.has(page)) return;
  const history = newHistory();
  promptHistories.set(page, history);
  await page.exposeFunction(PROMPT_BINDING, (payload) => {
    try {
      ingestPrompts(history, JSON.parse(payload));
    } catch (error) {
      history.ingestErrors.push(String(error?.message ?? error).slice(0, 200));
    }
  });
  await page.evaluateOnNewDocument(promptObserver, PROMPT_BINDING, PROMPT_SCAN, HISTORY_LIMIT);
}

/// Scan the page's current document now and take every entry it reported.
/// Answers "read", "no-watcher" (the document has no observer), "closed", or
/// the failure (a document still departing after a few tries); the history
/// is complete to the departing document's last mutation either way, but
/// only "read" proves the current document was looked at.
async function livePromptRead(page, history) {
  for (let attempt = 1; ; attempt++) {
    if (page.isClosed()) return "closed";
    try {
      const report = await page.evaluate((key) => (typeof globalThis[key] === "function" ? globalThis[key]() : null), PROMPT_SCAN);
      if (report === null) return "no-watcher";
      ingestPrompts(history, report);
      return "read";
    } catch (error) {
      if (page.isClosed()) return "closed";
      if (attempt >= 5) return `failed: ${String(error?.message ?? error).slice(0, 200)}`;
      await sleep(200);
    }
  }
}

/// Every prompt and banner the page showed since `watchPrompts`, across its
/// reloads, with what its current document shows now. Null for a page with
/// no history.
export async function readPrompts(page) {
  const history = promptHistories.get(page);
  if (!history) return null;
  return promptSnapshot(history, await livePromptRead(page, history));
}

export async function assertNoPrompt(page, label) {
  const seen = await readPrompts(page);
  if (seen === null) throw new Error(`${label}: the page has no prompt watcher`);
  if (seen.live === "no-watcher") throw new Error(`${label}: the page's document has no prompt watcher`);
  if (seen.prompts.length) throw new Error(`${label}: the page asked: ${JSON.stringify(seen.prompts)}`);
  if (seen.live !== "read") throw new Error(`${label}: the page's current document could not be read (${seen.live})`);
  if (seen.undelivered.length || seen.ingestErrors.length) {
    throw new Error(`${label}: the prompt history missed reports: ${JSON.stringify({ undelivered: seen.undelivered, ingestErrors: seen.ingestErrors })}`);
  }
  return seen;
}

/// `assertNoPrompt`, and no banner either unless `allowBanner(entry)` says
/// the leg causes it.
export async function assertQuiet(page, label, { allowBanner = () => false } = {}) {
  const seen = await assertNoPrompt(page, label);
  const unexpected = seen.banners.filter((b) => !allowBanner(b));
  if (unexpected.length) {
    throw new Error(`${label}: the page showed a banner: ${JSON.stringify(unexpected.map(({ text, buttons, load }) => ({ text, buttons, load })))}`);
  }
  return seen;
}

export async function recordDocWire(page) {
  const sockets = [];
  const frames = [];
  const byId = new Map();
  const cdp = await page.createCDPSession();
  cdp.on("Network.webSocketCreated", ({ requestId, url }) => {
    let parsed;
    try { parsed = new URL(url); } catch { return; }
    if (!parsed.pathname.endsWith("/api/doc/ws")) return;
    const row = { id: requestId, path: parsed.searchParams.get("path"), query: attachQuery(url), url: maskTokens(url), at: Date.now(), closedAt: null };
    byId.set(requestId, row);
    sockets.push(row);
  });
  cdp.on("Network.webSocketClosed", ({ requestId }) => {
    const row = byId.get(requestId);
    if (row) row.closedAt = Date.now();
  });
  const frame = (direction) => ({ requestId, response }) => {
    const row = byId.get(requestId);
    if (!row || frames.length >= FRAME_LIMIT) return;
    let parsed = null;
    try { parsed = JSON.parse(response.payloadData); } catch {}
    frames.push({ socket: requestId, path: row.path, direction, type: parsed?.type ?? null, frame: parsed, at: Date.now() });
  };
  cdp.on("Network.webSocketFrameSent", frame("sent"));
  cdp.on("Network.webSocketFrameReceived", frame("received"));
  await cdp.send("Network.enable");
  return {
    sockets,
    frames,
    socketsFor: (path) => sockets.filter((s) => s.path === path),
    framesOf: (id) => frames.filter((f) => f.socket === id),
    sent: (path, type) => frames.filter((f) => f.path === path && f.direction === "sent" && (type === undefined || f.type === type)),
    received: (path, type) => frames.filter((f) => f.path === path && f.direction === "received" && (type === undefined || f.type === type)),
    detach: () => cdp.detach().catch(() => {}),
  };
}

export async function openReplicaPage(browserContext, url, { viewport = { width: 1400, height: 900 } } = {}) {
  const page = await browserContext.newPage();
  try {
    await page.setViewport(viewport);
    await watchPrompts(page);
    const wire = await recordDocWire(page);
    await page.goto(url, { waitUntil: "domcontentloaded", timeout: 60_000 });
    await page.waitForSelector(".pane", { timeout: 30_000 });
    return { page, wire };
  } catch (error) {
    // The caller never holds a page that failed to open, so it is closed here.
    await page.close().catch(() => {});
    throw error;
  }
}

export function readHubs(page) {
  return page.evaluate(() => globalThis.__chanReplicaProbe?.hubs() ?? null);
}

export function hubOf(hubs, tabId) {
  return hubs?.find((hub) => hub.tabId === tabId) ?? null;
}

/// The strip tab titled `path`, its unsaved dot, and the text of its pane's
/// CodeMirror editor: the active one where the pane holds more than one.
function readTab(page, path) {
  return page.evaluate((wanted) => {
    const strip = [...document.querySelectorAll(".pane .tab")].find((el) => el.getAttribute("title") === wanted);
    if (!strip) return { strips: 0, doc: null, dirty: null };
    const pane = strip.closest(".pane");
    const editors = [...(pane?.querySelectorAll(".editor-wrap .editor-tab") ?? [])].filter((el) => el.querySelector(".cm-content"));
    const editor = editors.length === 1 ? editors[0] : editors.find((el) => el.classList.contains("active"));
    const view = editor?.querySelector(".cm-content")?.cmTile?.root?.view;
    return { strips: 1, editors: editors.length, doc: view ? view.state.doc.toString() : null, dirty: !!strip.querySelector(".dirty.unsaved") };
  }, path);
}

export async function readEditor(page, path) {
  return (await readTab(page, path)).doc;
}

/// Open `path` from the Files tab. The listing can re-render under the path
/// entry as well as under a row, so the whole open is tried up to three times.
/// Answers the attempt that opened it; `openAttempts(page)` keeps every open's
/// count, time and failed tries, so a retry shows in a check's details.
export async function openFromFiles(page, path) {
  const tries = openTries.get(page) ?? [];
  openTries.set(page, tries);
  const row = { path, attempts: 0, ms: 0, errors: [] };
  tries.push(row);
  const started = Date.now();
  for (let attempt = 1; attempt <= 3; attempt++) {
    row.attempts = attempt;
    try {
      await showFiles(page);
      await openFileTab(page, path);
      row.ms = Date.now() - started;
      return attempt;
    } catch (error) {
      row.errors.push(String(error?.message ?? error).slice(0, 300));
      await page.keyboard.press("Escape").catch(() => {});
      await sleep(300);
    }
  }
  row.ms = Date.now() - started;
  throw new Error(`${path} did not open from the Files tab in 3 tries: ${row.errors.at(-1)}`);
}

/// Every `openFromFiles` on `page`, in order: `{ path, attempts, ms, errors }`.
export function openAttempts(page) {
  return (openTries.get(page) ?? []).map((row) => ({ ...row, errors: [...row.errors] }));
}

export async function openFileInPage(page, path, want) {
  const before = new Set(((await readHubs(page)) ?? []).map((hub) => hub.tabId));
  await openFromFiles(page, path);
  await until(`${path} in its editor`, 30_000, async () => (await readEditor(page, path)) === want, () => readTab(page, path));
  const hub = await until(`the probe listing a hub for ${path}`, 15_000, async () => {
    const fresh = ((await readHubs(page)) ?? []).filter((h) => !before.has(h.tabId) && h.text === want);
    return fresh.length === 1 ? fresh[0] : null;
  }, async () => ({ probe: await page.evaluate(() => typeof globalThis.__chanReplicaProbe), hubs: await readHubs(page) }));
  return hub.tabId;
}

export async function focusAt(page, path, line) {
  const placed = await page.evaluate((wanted, at) => {
    const tab = [...document.querySelectorAll(".pane .tab")].find((el) => el.getAttribute("title") === wanted);
    const pane = tab?.closest(".pane");
    const content = pane?.querySelector(".editor-wrap .editor-tab.active .cm-content") ?? pane?.querySelector(".editor-wrap .editor-tab .cm-content");
    const view = content?.cmTile?.root?.view;
    if (!view) return false;
    view.dispatch({ selection: { anchor: view.state.doc.line(at).to } });
    view.focus();
    return true;
  }, path, line);
  if (!placed) throw new Error(`no editor holds ${path}`);
}

export async function insertAt(page, path, line, text) {
  await page.bringToFront();
  await focusAt(page, path, line);
  await sleep(150);
  const cdp = await page.createCDPSession();
  try {
    await cdp.send("Input.insertText", { text });
  } finally {
    await cdp.detach();
  }
}

export async function peerInsert(page, path, line, text) {
  const done = await page.evaluate((wanted, at, insert) => {
    const tab = [...document.querySelectorAll(".pane .tab")].find((el) => el.getAttribute("title") === wanted);
    const pane = tab?.closest(".pane");
    const content = pane?.querySelector(".editor-wrap .editor-tab.active .cm-content") ?? pane?.querySelector(".editor-wrap .editor-tab .cm-content");
    const view = content?.cmTile?.root?.view;
    if (!view) return false;
    const to = view.state.doc.line(at).to;
    view.dispatch({ changes: { from: to, insert }, selection: { anchor: to + insert.length }, userEvent: "input.type" });
    return true;
  }, path, line, text);
  if (!done) throw new Error(`no editor holds ${path} on the peer page`);
}

export async function waitSettled(page, { tabId, path, want, label, timeoutMs = 30_000 }) {
  const read = async () => {
    const tab = await readTab(page, path);
    const hubs = await readHubs(page);
    const hub = tabId == null ? (hubs?.length === 1 ? hubs[0] : null) : hubOf(hubs, tabId);
    return { tabId: hub?.tabId ?? null, doc: tab.doc, dirty: tab.dirty, hubText: hub?.text ?? null, content: hub?.content ?? null, queue: hub?.queue ?? null, status: hub?.pump?.reading?.status ?? null, reading: hub?.pump?.reading ?? null };
  };
  return until(label, timeoutMs, async () => {
    const r = await read();
    return r.doc === want && r.hubText === want && r.content === want && r.queue?.length === 0 && r.status === "saved" && r.dirty === false ? r : null;
  }, async () => ({ want, ...(await read()) }));
}

export function launchServerAt(chanBin, { workspaceDir, chanHome, log }) {
  const runtimeDir = join(chanHome, "runtime");
  mkdirSync(runtimeDir, { recursive: true, mode: 0o700 });
  const child = spawn(chanBin, ["serve", "--here", "--port", "0", workspaceDir], {
    env: { ...process.env, CHAN_NO_DEVSERVER_HANDOFF: "1", CHAN_HOME: chanHome, XDG_RUNTIME_DIR: runtimeDir },
    stdio: ["ignore", "pipe", "pipe"],
  });
  const stderrLines = [];
  const exited = new Promise((resolve) => child.once("exit", resolve));
  const url = new Promise((resolve, reject) => {
    let done = false;
    const timer = setTimeout(() => { done = true; reject(new Error("chan serve: no URL after 60s")); }, 60_000);
    const scan = (line) => {
      if (!line.trim()) return;
      if (stderrLines.length < 500) stderrLines.push(maskTokens(line));
      log?.(`[server2] ${maskTokens(line)}`);
      const m = line.match(/https?:\/\/[^\s]+/);
      if (m && !done) { done = true; clearTimeout(timer); resolve(m[0]); }
    };
    createInterface({ input: child.stderr, crlfDelay: Infinity }).on("line", scan);
    createInterface({ input: child.stdout, crlfDelay: Infinity }).on("line", scan);
    child.on("error", (error) => { if (!done) { done = true; clearTimeout(timer); reject(error); } });
    child.on("exit", (code) => { if (!done) { done = true; clearTimeout(timer); reject(new Error(`chan serve exited early (${code})`)); } });
  });
  url.catch(() => {});
  async function stop() {
    if (child.exitCode !== null || child.signalCode !== null) return;
    child.kill("SIGTERM");
    let timer = null;
    const late = new Promise((resolve) => { timer = setTimeout(() => resolve(false), 5_000); });
    const killed = await Promise.race([exited.then(() => true), late]);
    clearTimeout(timer);
    if (!killed) {
      child.kill("SIGKILL");
      await exited;
    }
  }
  return { child, url, stderrLines, stop };
}
