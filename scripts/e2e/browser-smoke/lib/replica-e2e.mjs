// Shared helpers for the replica checks: pages on a fault proxy's origin, the
// document wire as the page saw it, the hub probe, prompts, and a server the
// check owns and can restart over the same home.
//
// API (stable; checks import these names):
//
//   proxiedUrl(serverUrl, proxyUrl, windowId)  the server's tokenized URL on
//       the proxy's origin with `w` set.
//   openReplicaPage(browserContext, url, { viewport })  a new page with the
//       wire recorder and the prompt watcher in place before any page script,
//       loaded and showing a pane. Answers { page, wire }.
//   recordDocWire(page)  every document socket the page creates (its attach
//       query, token left out) and every frame it sends and receives, parsed.
//       Answers { sockets, frames, socketsFor(path), framesOf(socketId),
//       sent(path, type), received(path, type), detach() }.
//   openFromFiles(page, path)  open `path` from the Files tab, retried.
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
//   readPrompts(page)  every prompt the watcher saw since load: a confirm
//       question, the conflict modal, a replica question banner or a probe
//       question. `banners` lists every other replica banner text seen.
//   assertNoPrompt(page, label)  throws when `readPrompts` lists any prompt.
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

const PROMPTS = "__smokeReplicaPrompts";
const FRAME_LIMIT = 20_000;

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

/// Runs in the page before its scripts: samples, every 50 ms, the prompts a
/// person would have to answer and every replica banner shown.
function promptWatcher(key) {
  const seen = { prompts: [], banners: [] };
  window[key] = seen;
  const note = (list, entry) => {
    if (list.length < 200 && !list.some((e) => e.kind === entry.kind && e.text === entry.text)) list.push({ ...entry, at: Date.now() });
  };
  const text = (el) => (el?.textContent ?? "").replace(/\s+/g, " ").trim().slice(0, 300);
  setInterval(() => {
    const confirm = document.querySelector("#confirm-title");
    if (confirm) note(seen.prompts, { kind: "confirm", text: text(confirm.closest(".modal") ?? confirm) });
    const conflict = document.querySelector('[aria-labelledby="conflict-title"]');
    if (conflict) note(seen.prompts, { kind: "conflict", text: text(conflict) });
    for (const banner of document.querySelectorAll(".recovery-banner")) {
      if (banner.classList.contains("recovery-banner-question")) note(seen.prompts, { kind: "question-banner", text: text(banner) });
      else note(seen.banners, { kind: "banner", text: text(banner) });
    }
    try {
      for (const hub of globalThis.__chanReplicaProbe?.hubs() ?? []) {
        if (hub.question) note(seen.prompts, { kind: "probe-question", text: `${hub.tabId} ${JSON.stringify(hub.question)}` });
      }
    } catch (error) {
      note(seen.prompts, { kind: "probe-error", text: String(error) });
    }
  }, 50);
}

export async function readPrompts(page) {
  return page.evaluate((key) => window[key] ?? null, PROMPTS);
}

export async function assertNoPrompt(page, label) {
  const seen = await readPrompts(page);
  if (seen === null) throw new Error(`${label}: the page has no prompt watcher`);
  if (seen.prompts.length) throw new Error(`${label}: the page asked: ${JSON.stringify(seen.prompts)}`);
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
  await page.setViewport(viewport);
  await page.evaluateOnNewDocument(promptWatcher, PROMPTS);
  const wire = await recordDocWire(page);
  await page.goto(url, { waitUntil: "domcontentloaded", timeout: 60_000 });
  await page.waitForSelector(".pane", { timeout: 30_000 });
  return { page, wire };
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
export async function openFromFiles(page, path) {
  let last = null;
  for (let attempt = 1; attempt <= 3; attempt++) {
    try {
      await showFiles(page);
      await openFileTab(page, path);
      return attempt;
    } catch (error) {
      last = error;
      await page.keyboard.press("Escape").catch(() => {});
      await sleep(300);
    }
  }
  throw new Error(`${path} did not open from the Files tab in 3 tries: ${last?.message}`);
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
    const killed = await Promise.race([exited.then(() => true), sleep(5_000).then(() => false)]);
    if (!killed) {
      child.kill("SIGKILL");
      await exited;
    }
  }
  return { child, url, stderrLines, stop };
}
