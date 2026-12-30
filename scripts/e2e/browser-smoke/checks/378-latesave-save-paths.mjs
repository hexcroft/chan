// No save path of a live tab writes whole text over the files route, and the
// tab says whether its text is saved from its replica alone.
//
// Engine: headless Chrome through puppeteer-core. It says nothing about
// WebKit.
//
// Every leg loads a fresh page of its own through a relay
// (`lib/doc-hold-proxy.mjs`) on a file of its own, with `PUT /api/fs` of that
// file forbidden, and devtools reading the page's own requests and document
// frames. The legs:
//
// Save paths. Autosave (a typed marker), Save file run from the command
// launcher, and the tab's close, each in three phases:
//
// - before attach: the relay drops every frame the server sends on the
//   file's sockets until the path runs (the Save request is out, the close
//   is asked for, or the autosave marker is in the editor), so no attach is
//   answered before it; the page must have heard no frame, sent no push and
//   no sync request, and read offline as the path runs;
// - during an uncertain push: the relay drops everything the server sends
//   on the first socket once the tab is attached, and a first marker is
//   typed, so its push is forwarded and never answered; the path must run
//   while that socket is still the only one and nothing confirmed the push;
// - after a reconnect: the relay cuts the socket right after a first
//   marker's push, and the tab reattaches and settles before the path runs.
//
// Each must end with every marker once in the file and the tab saved, no
// PUT and no create. A Save takes the request offset just before it runs
// and must send exactly one sync request with `flush: true` after it, named
// by the tab's `client`, with no push in the first two phases (attach-only);
// that exchange must complete with HTTP 200 at the page and at the relay,
// its answer end in its own error-free final flush, and a document socket
// opened after it must hear a `hello` (the tab goes back to the socket). A
// push a Save after a reconnect carries must be the tab's own M2. A close
// may ask first, as the drain is bounded; Keep editing then lets the tab
// settle and close.
//
// Save carrying a push after a reconnect: on a live socket M2's push goes
// out on it before a Save runs, so the Save has nothing left to carry. Once
// the tab has reattached and settled, a first Save runs and the relay holds
// its answer; while that exchange is open the tab pushes nothing, so M2 is
// typed and stays queued, and a second Save waits for the first. The held
// answer is then released. The second Save must be the one sync request
// after it, `flush: true`, named by the tab's `client`, with a push holding
// M2's queued `{client, seq}`; both Saves complete with HTTP 200 at the page
// and the relay, the second ends in its own clean final flush (`dirty:
// false`, no error), and a socket dialed after it hears a `hello`.
//
// Save here: the file is deleted under a settled tab, under one that
// reattached after a cut, and under one whose push is uncertain. For the
// uncertain one the relay drops only the server's echo of M1 and its push
// reply on the first socket, so the `removed` that follows reaches the
// page there while M1 is unconfirmed, and starts the tab's absence check.
// Just before Save here the check must have dialed at least once more, all
// after that `removed`. A named attach refused with `attach-failed` proves
// absence without confirming M1, which must stay queued. A check that
// resumes instead must confirm M1 exactly once and hear `removed` on a
// check socket or in a sync answer. Either way M1 goes out only once,
// the check's sockets push nothing and no sync request carries a push
// or a flush (an attach-only one may go). Save here must send
// exactly one exclusive create, `POST /api/fs {path, is_dir: false, content:
// T}` with T the tab's text and no overwrite, answered 201 at the page and
// the relay, and the file must end holding T; after it no push carries M1's
// number again, the tab dials under another client, and its queue is empty.
//
// Overwrite disk and Use disk text: a disk conflict is made by writing (or
// deleting) the file from outside within the server's flush debounce after
// a push. Overwrite must resolve with `action: "overwrite"`, `disk_side` the
// conflict's side, and `disk_mtime_ns` its time (null for a deletion), and
// no text; Use disk text with `action: "reload"` and neither disk field.
// Each resolution must be answered 200 at the page and the relay. Use disk
// text keeps the outside bytes as written, checks they are on disk and
// differ from the tab's text before it is pressed, and requires exactly
// those bytes in the file and the editor after it. Overwrite runs on a
// settled tab, on one that reattached after a cut, and before attach: a
// second page on the server's own origin holds the session and its
// conflict, and the leg's page opens the file with every frame the server
// sends its first socket dropped, so its pump holds the conflict its load's
// read named and the resolution goes out before any frame reached it. The
// page dials again once the resolution is answered, and the live text must
// end in both pages and the file.
//
// Readings, from the probe's `pump.reading` and the strip:
//
// - saved: an attached, settled tab;
// - unsaved: a marker whose push is unanswered on a live socket;
// - offline: a marker typed while the first attach is unanswered;
// - `.copy-warning`: a marker typed, unanswered, with the origin's
//   localStorage full, so its recovery copy cannot be stored;
// - a flush error: a Save whose sync answer is the server's own frames from
//   the previous Save with its final flush replaced by two `dirty: true,
//   error` flushes (the retained error restated after the resume's disk
//   state, then the Save's own final flush), as a server whose write fails
//   answers. The socket the Save dials next has its flush dropped, so no
//   clean flush clears the error while it is read. The tab must read
//   unsaved, its banner name the error and offer no Save a copy, and its
//   save line not call the outcome unknown. A real Save then saves it.
//
// The relay's `create` and `resolve` routes must agree: one create of the
// path, not a directory, whose content hashes to T, and a resolve record
// with the same fields and no text.
//
// The cells of the save-path matrix this check does not drive are listed in
// its result details (`gaps`).
//
// `SMOKE_378_LEGS` (comma-separated leg names) runs only those legs; an empty
// selection or an unknown name fails the check.

import { readFileSync, writeFileSync, mkdirSync, rmSync, existsSync } from "node:fs";
import { join } from "node:path";
import { createHash } from "node:crypto";
import { openFileTab, showFiles } from "../lib/files.mjs";
import { waitFor } from "../lib/drafts.mjs";
import { dispatchCommand, selectLauncherCommand } from "../lib/pane-strip.mjs";
import { startDocHoldProxy } from "../lib/doc-hold-proxy.mjs";
import { maskTokens } from "../lib/token-mask.mjs";
import { openReplicaPage, readPrompts, selectLegs } from "../lib/replica-e2e.mjs";

const RUN = Date.now().toString(36);
const SEED = "first line\n\nlast line\n";
const FLUSH_ERROR = "No space left on device (os error 28)";
const OVERWRITE = "Overwrite disk (revert external edits)";
const USE_DISK = "Use disk text (replace everyone's live edits)";
const EDITOR = ".editor-tab.active";
const S2C = "server->client";
const C2S = "client->server";
// What the server sends a pusher about its push: the echo of its entries,
// then the reply.
const CONFIRMING = new Set(["updates", "push-ok", "push-stale", "push-failed"]);
const PUSH_REPLIES = new Set(["push-ok", "push-stale", "push-failed"]);
// The tab gives up on a sync exchange unanswered this long (`SYNC_TIMEOUT_MS` in the pump).
const SYNC_TIMEOUT_MS = 8_000;

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
const count = (text, needle) => (text ?? "").split(needle).length - 1;
const masked = (value) => JSON.parse(maskTokens(JSON.stringify(value ?? null)));
const sha256 = (text) => createHash("sha256").update(text, "utf8").digest("hex");
const isCreate = (r) => r.route === "fs" && r.method === "POST";
const isPut = (r) => r.route === "fs" && r.method === "PUT";
const pushesOf = (traffic) => traffic.sent.filter((f) => f.type === "push");

/// A page URL on the server's origin for window `w`, optionally with its
/// port swapped for the relay's.
function pageUrl(serverUrl, w, port = null) {
  const url = new URL(serverUrl);
  if (port !== null) url.port = String(port);
  url.searchParams.set("w", w);
  return url.href;
}

/// The relay's upstream: the server's bare origin.
function upstreamOf(serverUrl) {
  return `${new URL(serverUrl).origin}/`;
}

function parseJson(text) {
  try {
    return JSON.parse(text);
  } catch {
    return null;
  }
}

/// The page's own document sockets (query without the token), the frames
/// each sent and received (parsed), and its requests to the files, sync and
/// resolve routes (method, path, parsed body, status, a sync's parsed
/// answer, when it finished), each with when it happened, read through
/// devtools.
async function recordTraffic(page) {
  const t = { sockets: [], sent: [], received: [], requests: [] };
  const byId = new Map();
  const requests = new Map();
  const cdp = await page.createCDPSession();
  await cdp.send("Network.enable", { maxPostDataSize: 4 * 1024 * 1024 });
  cdp.on("Network.webSocketCreated", ({ requestId, url }) => {
    const parsed = new URL(url);
    if (!parsed.pathname.endsWith("/api/doc/ws")) return;
    const socket = {
      id: requestId, n: t.sockets.length + 1, at: Date.now(), closedAt: null,
      path: parsed.searchParams.get("path"),
      query: Object.fromEntries([...parsed.searchParams].filter(([name]) => name !== "t")),
    };
    byId.set(requestId, socket);
    t.sockets.push(socket);
  });
  cdp.on("Network.webSocketClosed", ({ requestId }) => {
    const socket = byId.get(requestId);
    if (socket) socket.closedAt = Date.now();
  });
  const frame = (list) => ({ requestId, response }) => {
    const socket = byId.get(requestId);
    if (!socket) return;
    const body = parseJson(response.payloadData);
    list.push({ socket: socket.n, path: socket.path, at: Date.now(), type: body?.type ?? null, body });
  };
  cdp.on("Network.webSocketFrameSent", frame(t.sent));
  cdp.on("Network.webSocketFrameReceived", frame(t.received));
  cdp.on("Network.requestWillBeSent", ({ requestId, request }) => {
    const url = new URL(request.url);
    const fs = url.pathname.indexOf("/api/fs");
    let route = null;
    if (fs >= 0) route = "fs";
    else if (url.pathname.endsWith("/api/doc/sync")) route = "sync";
    else if (url.pathname.endsWith("/api/session-conflicts/resolve")) route = "resolve";
    if (route === null) return;
    let path = null;
    if (route === "fs") {
      const raw = url.pathname.slice(fs + "/api/fs".length).replace(/^\//, "");
      try {
        path = decodeURIComponent(raw);
      } catch {
        path = raw;
      }
    }
    const body = request.postData === undefined ? null : parseJson(request.postData);
    if (path === "" && typeof body?.path === "string") path = body.path;
    if (route !== "fs" && typeof body?.path === "string") path = body.path;
    const entry = { route, method: request.method, path, at: Date.now(), body, status: null, doneAt: null };
    requests.set(requestId, entry);
    t.requests.push(entry);
  });
  cdp.on("Network.responseReceived", ({ requestId, response }) => {
    const entry = requests.get(requestId);
    if (entry) entry.status = response.status;
  });
  // A sync answer's frames, kept so a check can read the final flush, or
  // answer a later sync with the frames the server gave this one.
  cdp.on("Network.loadingFinished", ({ requestId }) => {
    const entry = requests.get(requestId);
    if (!entry) return;
    entry.doneAt = Date.now();
    if (entry.route !== "sync") return;
    cdp.send("Network.getResponseBody", { requestId })
      .then(({ body, base64Encoded }) => { entry.answer = parseJson(base64Encoded ? Buffer.from(body, "base64").toString("utf8") : body); })
      .catch(() => {});
  });
  cdp.on("Network.loadingFailed", ({ requestId, errorText }) => {
    const entry = requests.get(requestId);
    if (entry) entry.failed = errorText;
  });
  return t;
}

/// Each update entry of `frames` (push or updates) with the frame's socket
/// and type, and whether its changes insert `needle`.
function entriesOf(frames, needle = null) {
  const out = [];
  for (const frame of frames) {
    const updates = frame.body?.updates;
    if (!Array.isArray(updates)) continue;
    for (const update of updates) {
      out.push({
        socket: frame.socket, type: frame.type, at: frame.at, clientID: update?.clientID ?? null, seq: update?.seq ?? null,
        carries: needle === null ? null : JSON.stringify(update?.changes ?? null).includes(JSON.stringify(needle)),
      });
    }
  }
  return out;
}

/// The active editor's text, whether its tab reads unsaved, and every
/// question, dialog and banner the page shows.
function readTab(page) {
  return page.evaluate((selector) => {
    const tab = document.querySelector(selector);
    const view = tab?.querySelector(".cm-content")?.cmTile?.root?.view;
    const texts = (sel) => [...document.querySelectorAll(sel)].map((el) => el.textContent?.trim() ?? "");
    return {
      open: !!tab,
      doc: view ? view.state.doc.toString() : null,
      unsaved: !!document.querySelector(".tabs .tab.active .dirty.unsaved"),
      saveLine: tab?.querySelector(".editor-toolbar .error")?.textContent?.trim() ?? null,
      confirm: texts("#confirm-title"),
      conflict: texts('[aria-labelledby="conflict-title"]'),
      banners: texts(".recovery-banner[role=alert]"),
      copyWarning: texts(".copy-warning"),
      missing: texts(".missing-file-state .missing-title"),
    };
  }, EDITOR);
}

/// Every hub the replica probe lists, or null on a page without one.
function readHubs(page) {
  return page.evaluate(() => {
    const probe = globalThis.__chanReplicaProbe;
    if (!probe) return null;
    return probe.hubs().map((hub) => ({
      tabId: hub.tabId, key: hub.key, text: hub.text, content: hub.content, queue: hub.queue, views: hub.views,
      load: hub.pump?.load ?? null, reading: hub.pump?.reading ?? null, question: hub.question ?? null,
    }));
  });
}

/// The one hub of the page, or null.
async function hubNow(page) {
  const hubs = (await readHubs(page)) ?? [];
  return hubs.length === 1 ? hubs[0] : null;
}

/// Put the caret at the end of `line` (1-based) of the active editor and
/// insert `text` there as one edit, as typing does.
async function insertAtLineEnd(page, text, line = 1) {
  await page.bringToFront();
  await page.evaluate((selector, at) => {
    const view = document.querySelector(`${selector} .cm-content`)?.cmTile?.root?.view;
    if (!view) throw new Error("editor view unavailable");
    view.dispatch({ selection: { anchor: view.state.doc.line(at).to } });
    view.focus();
  }, EDITOR, line);
  const cdp = await page.createCDPSession();
  try {
    await cdp.send("Input.insertText", { text });
  } finally {
    await cdp.detach();
  }
}

/// Run Save file from the command launcher with Enter. Answers whether the
/// launcher listed it; a launcher without it is closed and nothing runs.
async function launcherSave(page) {
  await page.bringToFront();
  try {
    await selectLauncherCommand(page, "Save file");
  } catch (error) {
    await page.keyboard.press("Escape").catch(() => {});
    return { listed: false, error: maskTokens(error.message) };
  }
  await page.keyboard.press("Enter");
  await page.waitForSelector('[role="dialog"][aria-label="Command launcher"]', { hidden: true, timeout: 10_000 });
  return { listed: true };
}

/// Open `path` from the Files tab and wait for its editor to hold `text`
/// (or one of `text`, given a list). Answers the text it holds.
async function openDoc(page, path, text, label) {
  const wanted = Array.isArray(text) ? text : [text];
  await page.waitForSelector(".pane .editor-wrap", { timeout: 30_000 });
  // The Files tab's path entry can miss its first click on a page still
  // laying out; one more try from the start, never more.
  try {
    await showFiles(page);
    await openFileTab(page, path);
  } catch (error) {
    console.log(`[smoke] ${label}: opening ${path} from Files failed once (${maskTokens(error.message)}); trying again`);
    await sleep(500);
    await showFiles(page);
    await openFileTab(page, path);
  }
  return waitFor(`${label}: the document in the editor`, 30_000, async () => {
    const doc = (await readTab(page)).doc;
    return wanted.includes(doc) ? { doc } : null;
  }).then(({ doc }) => doc)
    .catch(async (error) => { throw new Error(`${error.message}; it reads ${JSON.stringify(await readTab(page))}`); });
}

/// Wait until the active tab's hub reads saved with nothing queued and no
/// question, and the editor holds `text`.
async function waitSettled(page, text, label, timeoutMs = 30_000) {
  return waitFor(`${label}: the tab settled and saved`, timeoutMs, async () => {
    const tab = await readTab(page);
    const hubs = await readHubs(page);
    const hub = hubs?.find((h) => h.text === text) ?? null;
    if (tab.doc !== text || tab.unsaved) return null;
    if (hubs !== null && (hub === null || hub.queue.length !== 0 || hub.reading?.status !== "saved" || hub.question !== null)) return null;
    return { tab, hub };
  }).catch(async (error) => {
    throw new Error(`${error.message}; the tab reads ${JSON.stringify(await readTab(page))}, hubs ${JSON.stringify(await readHubs(page))}`);
  });
}

/// The banner's text and its button labels.
function readBanner(page) {
  return page.evaluate(() => [...document.querySelectorAll(".recovery-banner[role=alert]")].map((el) => ({
    text: el.querySelector(".recovery-banner-text")?.textContent?.trim() ?? "",
    buttons: [...el.querySelectorAll("button")].map((b) => b.textContent?.trim() ?? ""),
  })));
}

async function clickBanner(page, label) {
  const clicked = await page.evaluate((wanted) => {
    const button = [...document.querySelectorAll(".recovery-banner[role=alert] button")].find((b) => b.textContent?.trim() === wanted);
    if (!button || button.disabled) return false;
    button.click();
    return true;
  }, label);
  if (!clicked) throw new Error(`no enabled banner button "${label}"; banners ${JSON.stringify(await readBanner(page))}`);
}

/// The open confirm question, or null.
function readQuestion(page) {
  return page.evaluate(() => {
    const title = document.querySelector("#confirm-title");
    if (!title) return null;
    const modal = title.closest(".modal") ?? title.parentElement;
    return {
      title: title.textContent?.trim() ?? "",
      buttons: [...(modal?.querySelectorAll("button") ?? [])].map((b) => b.textContent?.trim() ?? ""),
    };
  });
}

/// Whether a file tab titled `path` is in the strip.
function tabOpen(page, path) {
  return page.evaluate((wanted) => [...document.querySelectorAll(".pane .tab")].some((el) => el.getAttribute("title") === wanted), path);
}

/// Every word the page heard that confirms the update `entry` ({clientID,
/// seq}) pushed at `entry.at`: an echo of it on any socket or in any sync
/// answer, or a push reply on any socket after it.
function confirmationsOf(traffic, entry) {
  const echoes = entriesOf(traffic.received).filter((e) => e.clientID === entry.clientID && e.seq === entry.seq)
    .map((e) => ({ via: `socket ${e.socket}`, type: e.type, at: e.at }));
  const replies = traffic.received.filter((f) => PUSH_REPLIES.has(f.type) && f.at >= entry.at)
    .map((f) => ({ via: `socket ${f.socket}`, type: f.type, at: f.at }));
  const answers = traffic.requests.filter((r) => r.route === "sync" && Array.isArray(r.answer?.frames))
    .flatMap((r) => entriesOf(r.answer.frames.map((body) => ({ socket: null, type: body?.type ?? null, at: r.doneAt, body })))
      .filter((e) => e.clientID === entry.clientID && e.seq === entry.seq).map((e) => ({ via: "sync", type: e.type, at: e.at })));
  return [...echoes, ...replies, ...answers];
}

/// What the page heard of M1 and of the file's removal up to Save here,
/// where the first socket withheld M1's confirmations (`withheld`, the types
/// the relay dropped there) and the removal reached the page there; `hub` is
/// the tab's hub as read then. Answers that reading and the rules it breaks.
export function uncertainSaveHere(traffic, m1, hub, withheld) {
  const syncs = traffic.requests.filter((r) => r.route === "sync");
  const removals = [
    ...traffic.received.filter((f) => f.type === "removed").map((f) => ({ via: `socket ${f.socket}`, socket: f.socket, at: f.at })),
    ...syncs.filter((r) => Array.isArray(r.answer?.frames) && r.answer.frames.some((body) => body?.type === "removed"))
      .map((r) => ({ via: "sync", socket: null, at: r.doneAt })),
  ].sort((a, b) => a.at - b.at);
  const first = removals[0] ?? null;
  const acted = removals.at(-1) ?? null;
  const errors = [
    ...traffic.received.filter((f) => f.socket > 1 && f.type === "error")
      .map((f) => ({ via: `socket ${f.socket}`, at: f.at, reason: f.body?.reason })),
    ...syncs.filter((r) => Array.isArray(r.answer?.frames)).flatMap((r) =>
      r.answer.frames.filter((body) => body?.type === "error")
        .map((body) => ({ via: "sync", at: r.doneAt, reason: body.reason }))),
  ];
  const pushed = [
    ...entriesOf(pushesOf(traffic)),
    ...entriesOf(syncs.filter((r) => r.body?.push).map((r) => ({ socket: null, type: "sync push", at: r.at, body: r.body.push }))),
  ].filter((e) => e.clientID === m1.clientID && e.seq === m1.seq);
  const seen = {
    m1: { clientID: m1.clientID, seq: m1.seq }, sockets: traffic.sockets.length,
    early: traffic.sockets.filter((s) => s.n > 1 && (first === null || s.at < first.at)).map((s) => s.n),
    removals: removals.map(({ via, at }) => ({ via, at })),
    refusals: errors.filter((e) => e.reason === "attach-failed").map(({ via, at }) => ({ via, at })).sort((a, b) => a.at - b.at),
    queue: hub?.queue ?? null, queued: (hub?.queue ?? []).some((e) => e.client === m1.clientID && e.seq === m1.seq),
    missing: hub?.reading?.missing ?? null, confirmations: confirmationsOf(traffic, m1), m1Pushes: pushed.length,
    checkPushes: pushesOf(traffic).filter((f) => f.socket > 1).length,
    syncs: syncs.map((r) => ({ read: r.body !== null, push: !!r.body?.push, flush: r.body?.flush === true })),
    withheld,
  };
  const failures = [];
  if (seen.sockets < 2) failures.push("the absence check dialed no socket after the first");
  if (seen.early.length) failures.push(`sockets ${seen.early.join(", ")} opened before the removal reached the first`);
  if (first?.socket !== 1) failures.push("the removal did not reach the first socket first");
  const refused = first !== null && seen.refusals.some((r) => r.at >= first.at);
  if (refused && removals.every((r) => r.socket === 1) && seen.confirmations.length === 0) {
    if (errors.some((e) => e.reason !== "attach-failed")) failures.push("the check also heard an error that did not prove absence");
    if (!seen.queued) failures.push("the refused attach lost the unconfirmed M1 from the queue");
  } else {
    if (acted === null || acted.socket === 1) failures.push("the removal the tab read as missing did not come on the check's connection");
    if (seen.confirmations.length !== 1 || seen.confirmations[0].via === "socket 1") {
      failures.push(`M1 was confirmed ${seen.confirmations.length} time(s), not once on the check's connection`);
    }
    if (seen.queued) failures.push("M1 is still queued after its confirmation");
  }
  if (seen.m1Pushes !== 1) failures.push(`M1 was pushed ${seen.m1Pushes} times`);
  if (seen.checkPushes) failures.push(`the check's sockets carried ${seen.checkPushes} push(es)`);
  const carrying = seen.syncs.filter((s) => !s.read || s.push || s.flush).length;
  if (carrying) failures.push(`${carrying} sync request(s) carried a push or a flush, or went unread`);
  if (seen.missing !== true) failures.push("the tab does not read missing");
  if (!withheld.includes("updates") || !withheld.some((type) => PUSH_REPLIES.has(type))) {
    failures.push("the first socket did not withhold M1's echo and push reply");
  }
  return { seen, failures };
}

/// The relay's record of request `pick` among those opened after `offset`,
/// once it has an outcome.
function relayRecord(proxy, offset, label, pick) {
  return waitFor(`${label}: the relay's record`, 15_000, () => {
    const rec = proxy.httpRecords().slice(offset).find(pick) ?? null;
    return rec && rec.outcome !== "pending" ? rec : null;
  });
}

/// A fresh page through a fresh relay on a fresh file; `body` runs the leg.
async function runLeg(ctx, legs, name, body, { seed = SEED } = {}) {
  const leg = { name, status: "running" };
  legs.push(leg);
  const doc = `latesave-paths-${RUN}/${name}.md`;
  const file = join(ctx.workspaceDir, doc);
  let proxy = null;
  let page = null;
  const extraPages = [];
  try {
    writeFileSync(file, seed);
    proxy = await startDocHoldProxy({ targetUrl: upstreamOf(ctx.serverUrl), deadlineMs: 90_000 });
    proxy.forbid({ id: "no-put", method: "PUT", route: "fs", path: doc });
    ({ page } = await openReplicaPage(ctx.browser, pageUrl(ctx.serverUrl, `latesave-378-${name}-${RUN}`, new URL(proxy.url).port)));
    const traffic = await recordTraffic(page);
    const env = { ctx, proxy, page, traffic, doc, file, seed, leg, extraPages };
    leg.details = await body(env);
    const puts = traffic.requests.filter((r) => isPut(r) && r.path === doc).length;
    leg.puts = { relay: proxy.putCount(doc), page: puts };
    if (proxy.putCount(doc) || puts) throw new Error(`${name}: the page sent PUT /api/fs of the file: ${JSON.stringify(leg.puts)}`);
    leg.arms = proxy.verifyArms();
    proxy.assertClean();
    leg.status = "pass";
  } catch (error) {
    leg.status = "fail";
    leg.error = error.message.slice(0, 2_000);
    if (proxy) leg.trace = proxy.dumpTrace().slice(-20_000);
    if (page) {
      leg.tab = await readTab(page).catch(() => null);
      leg.hubs = await readHubs(page).catch(() => null);
      await ctx.shot(`378-${name}-failure`, page).catch(() => {});
    }
  } finally {
    for (const p of [page, ...extraPages]) {
      if (p && !p.isClosed()) await p.close().catch(() => {});
    }
    if (proxy) await proxy.close().catch(() => {});
  }
  return leg;
}

/// Open the leg's file and wait for it to be attached and settled.
async function openSettled(env) {
  await openDoc(env.page, env.doc, env.seed, env.leg.name);
  return waitSettled(env.page, env.seed, `${env.leg.name}: first attach`);
}

/// Hold the leg in a phase; answers what the phase typed and what proves it
/// still holds.
async function enterPhase(env, phase) {
  const { proxy, page, traffic, doc } = env;
  if (phase === "before-attach") {
    // Every frame the server sends, the first socket's and any redial's, is dropped until the path runs.
    const hold = proxy.armFrame({ id: "unattached", path: doc, direction: S2C, action: "drop", count: Infinity });
    await openDoc(page, doc, env.seed, env.leg.name);
    await hold.waitForHit(1, 30_000);
    return { phase, typed: [], hold, syncsAtEntry: 0 };
  }
  await openSettled(env);
  if (phase === "uncertain-push") {
    const pushes = pushesOf(traffic).length;
    const armedAt = Date.now();
    proxy.armFrame({ id: "first-socket-silent", path: doc, direction: S2C, connection: 1, action: "drop", count: Infinity });
    await insertAtLineEnd(page, " M1", 1);
    const push = await waitFor(`${env.leg.name}: M1's push on the wire`, 10_000, () => pushesOf(traffic)[pushes] ?? null);
    const m1 = entriesOf([push], " M1").find((e) => e.carries) ?? null;
    if (!m1) throw new Error(`${env.leg.name}: the first push after M1 does not carry it: ${JSON.stringify(entriesOf([push]))}`);
    return { phase, typed: ["M1"], m1, armedAt, syncsAtEntry: traffic.requests.filter((r) => r.route === "sync").length };
  }
  if (phase === "after-reconnect") {
    const cut = proxy.armFrame({ id: "first-push-cut", path: doc, direction: C2S, type: "push", action: "disconnect", when: "after", ordinal: 1, count: 1 });
    await insertAtLineEnd(page, " M1", 1);
    await cut.waitForHit(1, 15_000);
    const want = SEED.replace("first line", "first line M1");
    await waitSettled(page, want, `${env.leg.name}: settled after the reconnect`);
    if (traffic.sockets.length < 2) throw new Error(`${env.leg.name}: the tab did not reconnect`);
    return { phase, typed: ["M1"] };
  }
  throw new Error(`unknown phase ${phase}`);
}

/// Throw unless the phase still holds now; answers what was read.
async function assertPhaseHolds(env, state, moment) {
  const { page, traffic } = env;
  const label = `${env.leg.name}: ${moment}`;
  const hub = await hubNow(page);
  const syncs = traffic.requests.filter((r) => r.route === "sync").length;
  if (state.phase === "before-attach") {
    const seen = {
      framesHeard: traffic.received.length, pushesSent: pushesOf(traffic).length, syncs,
      sockets: traffic.sockets.length, droppedFrames: state.hold.hits, reading: hub?.reading?.status ?? null,
    };
    if (seen.framesHeard || seen.pushesSent || seen.syncs || seen.reading !== "offline") {
      throw new Error(`${label}: the tab is not unattached: ${JSON.stringify(seen)}`);
    }
    return seen;
  }
  if (state.phase === "uncertain-push") {
    const { m1 } = state;
    const seen = {
      sockets: traffic.sockets.length, m1: { clientID: m1.clientID, seq: m1.seq },
      queued: (hub?.queue ?? []).some((e) => e.client === m1.clientID && e.seq === m1.seq),
      confirmations: confirmationsOf(traffic, m1), syncsSincePhase: syncs - state.syncsAtEntry,
      heardSinceArm: traffic.received.filter((f) => f.socket === 1 && f.at > state.armedAt).length,
      reading: hub?.reading?.status ?? null,
    };
    if (seen.sockets !== 1 || !seen.queued || seen.confirmations.length || seen.syncsSincePhase || seen.heardSinceArm) {
      throw new Error(`${label}: M1's push is no longer uncertain: ${JSON.stringify(seen)}`);
    }
    return seen;
  }
  return null;
}

/// The phase held up to `at`, by the recorded times: nothing was heard
/// before attach, or no redial and no confirmation of M1 came first.
function phaseHeldUntil(env, state, at, moment) {
  const { traffic } = env;
  if (state.phase === "before-attach") {
    const heard = traffic.received.filter((f) => f.at < at).map((f) => ({ socket: f.socket, type: f.type }));
    if (heard.length) throw new Error(`${env.leg.name}: the page heard ${JSON.stringify(heard)} before ${moment}`);
  }
  if (state.phase === "uncertain-push") {
    const redials = traffic.sockets.filter((s) => s.n > 1 && s.at < at).map((s) => s.n);
    const confirmed = confirmationsOf(traffic, state.m1).filter((c) => c.at < at);
    if (redials.length || confirmed.length) {
      throw new Error(`${env.leg.name}: before ${moment} the tab redialed ${JSON.stringify(redials)} or heard M1 confirmed ${JSON.stringify(confirmed)}`);
    }
  }
}

/// The save-path matrix: one leg per phase and path.
async function savePathLeg(env, phase, path) {
  const { proxy, page, traffic, doc, file } = env;
  const state = await enterPhase(env, phase);
  const out = { phase, path, typed: [...state.typed, "M2"] };
  await insertAtLineEnd(page, " M2", 3);
  let want = SEED.replace("last line", "last line M2");
  if (state.typed.includes("M1")) want = want.replace("first line", "first line M1");
  await waitFor(`${env.leg.name}: M2 in the editor`, 10_000, async () => (await readTab(page)).doc === want || null);
  const client = traffic.sockets[0]?.query?.client ?? null;
  if (!client) throw new Error(`${env.leg.name}: the first document socket names no client: ${JSON.stringify(masked(traffic.sockets[0]?.query ?? null))}`);
  let reqOffset = null;
  if (path === "save") {
    out.phaseAtSave = await assertPhaseHolds(env, state, "before Save");
    // The offset is taken here, just before the Save runs.
    reqOffset = traffic.requests.length;
    const relayOffset = proxy.httpRecords().length;
    const save = await launcherSave(page);
    if (!save.listed) throw new Error(`${env.leg.name}: the launcher does not list Save file: ${save.error}`);
    const sync = await waitFor(`${env.leg.name}: the Save's flush request`, 15_000, () =>
      traffic.requests.slice(reqOffset).find((r) => r.route === "sync" && r.body?.flush === true) ?? null);
    state.hold?.disable();
    phaseHeldUntil(env, state, sync.at, "the Save's request");
    const first = traffic.requests.slice(reqOffset).find((r) => r.route === "sync");
    if (first !== sync) throw new Error(`${env.leg.name}: a sync request without flush went before the Save's: ${JSON.stringify(first.body && { ...first.body, push: !!first.body.push })}`);
    await waitFor(`${env.leg.name}: the Save's answer`, 15_000, () => sync.failed || (sync.status !== null && sync.answer !== undefined) || null);
    const frames = Array.isArray(sync.answer?.frames) ? sync.answer.frames : null;
    const final = frames?.at(-1) ?? null;
    const rec = await relayRecord(proxy, relayOffset, `${env.leg.name}: the Save`, (r) => r.route === "sync" && r.path === doc);
    const pushed = sync.body.push ? entriesOf([{ socket: null, type: "push", at: sync.at, body: sync.body.push }], " M2") : null;
    out.saveSync = {
      client: sync.body.client === client ? "the tab's" : masked(sync.body.client ?? null), push: !!sync.body.push, pushed,
      status: sync.status, failed: sync.failed ?? null, frames: frames?.map((f) => f.type) ?? null,
      final: final && { type: final.type, dirty: final.dirty, error: final.error ?? null },
      relay: { seq: rec.seq, status: rec.status, outcome: rec.outcome },
    };
    const failures = [];
    if (typeof sync.body.client !== "string" || !sync.body.client) failures.push("the Save names no client");
    else if (sync.body.client !== client) failures.push("the Save names another client than the tab's socket");
    if (phase !== "after-reconnect" && sync.body.push) failures.push("the Save sent a push on the sync route while the tab's attachment was unproved");
    if (pushed && !(pushed.length && pushed.every((e) => e.clientID === client) && pushed.some((e) => e.carries))) {
      failures.push(`the Save's push is not the tab's M2: ${JSON.stringify(pushed)}`);
    }
    if (sync.failed || sync.status !== 200) failures.push(`the Save's exchange ended ${sync.failed ?? sync.status}`);
    if (final?.type !== "flush" || final.error !== undefined) failures.push(`the Save's answer ends ${JSON.stringify(final)}`);
    if (rec.status !== 200 || rec.outcome !== "forwarded") failures.push(`the relay's record reads ${rec.status} ${rec.outcome}`);
    if (failures.length) throw new Error(`${env.leg.name}: ${failures.join("; ")}; ${JSON.stringify(out.saveSync)}`);
    // Back on the socket: one dialed after the Save hears the server's hello.
    const hello = await waitFor(`${env.leg.name}: a socket after the Save hearing hello`, 15_000, () =>
      traffic.received.find((f) => f.type === "hello" && traffic.sockets[f.socket - 1]?.at > sync.at) ?? null);
    out.saveSync.backOnSocket = hello.socket;
  }
  if (path === "close") {
    out.phaseAtClose = await assertPhaseHolds(env, state, "before the close");
    const closeAt = Date.now();
    await dispatchCommand(page, "app.tab.close");
    state.hold?.disable();
    phaseHeldUntil(env, state, closeAt, "the close");
    const outcome = await waitFor(`${env.leg.name}: the close's end`, 15_000, async () => {
      const question = await readQuestion(page);
      if (question) return { question };
      return (await tabOpen(page, doc)) ? null : { closed: true };
    });
    out.close = outcome;
    if (outcome.question) {
      // Keep editing, let the tab settle, then close it clean.
      await page.click(".modal button.cancel");
      await waitSettled(page, want, `${env.leg.name}: settled after Keep editing`, 40_000);
      await dispatchCommand(page, "app.tab.close");
      await waitFor(`${env.leg.name}: the clean close`, 15_000, async () => !(await tabOpen(page, doc)) || null);
      out.closedAfterSettle = true;
    }
  } else {
    if (path === "autosave") {
      out.phaseAtAutosave = await assertPhaseHolds(env, state, "with M2 typed");
      state.hold?.disable();
    }
    await waitSettled(page, want, `${env.leg.name}: settled`, 40_000);
  }
  await waitFor(`${env.leg.name}: the file holding every marker`, 20_000, () => readFileSync(file, "utf8") === want || null)
    .catch((error) => { throw new Error(`${error.message}; it reads ${JSON.stringify(readFileSync(file, "utf8"))}`); });
  await sleep(1_500);
  const disk = readFileSync(file, "utf8");
  out.once = out.typed.map((m) => count(disk, m));
  if (disk !== want || out.once.some((n) => n !== 1)) throw new Error(`${env.leg.name}: the file reads ${JSON.stringify(disk)}`);
  if (reqOffset !== null) {
    const flushes = traffic.requests.slice(reqOffset).filter((r) => r.route === "sync" && r.body?.flush === true).length;
    out.saveSync.flushRequests = flushes;
    if (flushes !== 1) throw new Error(`${env.leg.name}: the Save sent ${flushes} flush requests`);
  }
  const creates = traffic.requests.filter(isCreate);
  if (creates.length || proxy.createCount(doc)) {
    throw new Error(`${env.leg.name}: the page created files: ${JSON.stringify(creates.map((r) => r.body?.path))}, relay ${proxy.createCount(doc)}`);
  }
  const prompts = ((await readPrompts(page))?.prompts ?? []).filter((p) => !(path === "close" && p.kind === "confirm"));
  out.prompts = prompts;
  if (prompts.length) throw new Error(`${env.leg.name}: the page asked ${JSON.stringify(prompts)}`);
  return out;
}

/// A Save after a reconnect that carries M2's push: a first Save's answer is
/// held while M2 is typed and a second Save waits, then released.
async function pushingSaveLeg(env) {
  const { proxy, page, traffic, doc, file } = env;
  await enterPhase(env, "after-reconnect");
  const want = SEED.replace("first line", "first line M1").replace("last line", "last line M2");
  const client = traffic.sockets[0]?.query?.client ?? null;
  if (!client) throw new Error(`${env.leg.name}: the first document socket names no client`);
  const out = { typed: ["M1", "M2"] };
  // The first Save: its answer is held, so its exchange stays open.
  const held = proxy.armHttp({ id: "first-save-held", route: "sync", path: doc, action: "holdResponse", count: 1 });
  const firstOffset = traffic.requests.length;
  const firstRelay = proxy.httpRecords().length;
  const firstSave = await launcherSave(page);
  if (!firstSave.listed) throw new Error(`${env.leg.name}: the launcher does not list Save file: ${firstSave.error}`);
  const first = await waitFor(`${env.leg.name}: the first Save's flush request`, 15_000, () =>
    traffic.requests.slice(firstOffset).find((r) => r.route === "sync" && r.body?.flush === true) ?? null);
  await held.waitForHeld(1, 7_000);
  // M2 while that exchange is open: queued, not pushed.
  const pushes = pushesOf(traffic).length;
  await insertAtLineEnd(page, " M2", 3);
  await waitFor(`${env.leg.name}: M2 in the editor`, 5_000, async () => (await readTab(page)).doc === want || null);
  const queued = await waitFor(`${env.leg.name}: M2 queued`, 5_000, async () => {
    const hub = await hubNow(page);
    return hub?.queue?.length === 1 ? hub.queue[0] : null;
  }).catch(async (error) => { throw new Error(`${error.message}; hub ${JSON.stringify(await hubNow(page))}`); });
  // The second Save waits for the first exchange to end.
  const offset = traffic.requests.length;
  const relayOffset = proxy.httpRecords().length;
  const secondSave = await launcherSave(page);
  if (!secondSave.listed) throw new Error(`${env.leg.name}: the launcher does not list Save file: ${secondSave.error}`);
  await sleep(300);
  out.whileHeld = {
    firstPush: !!first.body?.push, m2: queued, pushesSent: pushesOf(traffic).length - pushes,
    syncsAfterSecondSave: traffic.requests.slice(offset).filter((r) => r.route === "sync").length,
    firstAnswered: first.status !== null, heldMs: Date.now() - first.at,
  };
  if (out.whileHeld.firstPush || queued.client !== client || out.whileHeld.pushesSent || out.whileHeld.syncsAfterSecondSave || out.whileHeld.firstAnswered ||
      out.whileHeld.heldMs >= SYNC_TIMEOUT_MS - 1_000) {
    throw new Error(`${env.leg.name}: the first Save's exchange did not hold M2 back: ${JSON.stringify(out.whileHeld)}`);
  }
  held.release();
  const sync = await waitFor(`${env.leg.name}: the second Save's flush request`, 15_000, () =>
    traffic.requests.slice(offset).find((r) => r.route === "sync" && r.body?.flush === true) ?? null);
  const before = traffic.requests.slice(offset).find((r) => r.route === "sync");
  if (before !== sync) throw new Error(`${env.leg.name}: a sync request without flush went before the second Save's`);
  await waitFor(`${env.leg.name}: both Saves' answers`, 15_000, () =>
    ((sync.failed || (sync.status !== null && sync.answer !== undefined)) && (first.failed || (first.status !== null && first.answer !== undefined))) || null);
  const firstRec = await relayRecord(proxy, firstRelay, `${env.leg.name}: the first Save`, (r) => r.route === "sync" && r.path === doc);
  const rec = await relayRecord(proxy, relayOffset, `${env.leg.name}: the second Save`, (r) => r.route === "sync" && r.path === doc);
  const frames = Array.isArray(sync.answer?.frames) ? sync.answer.frames : null;
  const final = frames?.at(-1) ?? null;
  const pushed = sync.body.push ? entriesOf([{ socket: null, type: "push", at: sync.at, body: sync.body.push }], " M2") : null;
  out.first = { status: first.status, failed: first.failed ?? null, relay: { seq: firstRec.seq, status: firstRec.status, outcome: firstRec.outcome } };
  out.saveSync = {
    client: sync.body.client === client ? "the tab's" : masked(sync.body.client ?? null), push: !!sync.body.push, pushed,
    status: sync.status, failed: sync.failed ?? null, frames: frames?.map((f) => f.type) ?? null,
    final: final && { type: final.type, dirty: final.dirty, error: final.error ?? null },
    relay: { seq: rec.seq, status: rec.status, outcome: rec.outcome },
  };
  const failures = [];
  if (sync.body.client !== client) failures.push("the Save names another client than the tab's socket");
  if (!sync.body.push) failures.push("the Save carried no push");
  else if (!pushed.some((e) => e.clientID === queued.client && e.seq === queued.seq && e.carries) || !pushed.every((e) => e.clientID === client)) {
    failures.push(`the Save's push does not carry M2's queued ${JSON.stringify(queued)}`);
  }
  if (sync.failed || sync.status !== 200) failures.push(`the Save's exchange ended ${sync.failed ?? sync.status}`);
  if (final?.type !== "flush" || final.dirty !== false || final.error !== undefined) failures.push(`the Save's answer ends ${JSON.stringify(final)}`);
  if (rec.status !== 200 || rec.outcome !== "forwarded") failures.push(`the relay's record reads ${rec.status} ${rec.outcome}`);
  if (first.failed || first.status !== 200 || firstRec.status !== 200 || firstRec.outcome !== "released") failures.push(`the first Save ended ${JSON.stringify(out.first)}`);
  if (failures.length) throw new Error(`${env.leg.name}: ${failures.join("; ")}; ${JSON.stringify(out.saveSync)}`);
  const hello = await waitFor(`${env.leg.name}: a socket after the Save hearing hello`, 15_000, () =>
    traffic.received.find((f) => f.type === "hello" && traffic.sockets[f.socket - 1]?.at > sync.at) ?? null);
  out.saveSync.backOnSocket = hello.socket;
  await waitSettled(page, want, `${env.leg.name}: settled`, 40_000);
  await waitFor(`${env.leg.name}: the file holding every marker`, 20_000, () => readFileSync(file, "utf8") === want || null)
    .catch((error) => { throw new Error(`${error.message}; it reads ${JSON.stringify(readFileSync(file, "utf8"))}`); });
  await sleep(1_500);
  const disk = readFileSync(file, "utf8");
  out.once = out.typed.map((m) => count(disk, m));
  if (disk !== want || out.once.some((n) => n !== 1)) throw new Error(`${env.leg.name}: the file reads ${JSON.stringify(disk)}`);
  out.saveSync.flushRequests = traffic.requests.slice(offset).filter((r) => r.route === "sync" && r.body?.flush === true).length;
  if (out.saveSync.flushRequests !== 1) throw new Error(`${env.leg.name}: the second Save sent ${out.saveSync.flushRequests} flush requests`);
  const creates = traffic.requests.filter(isCreate);
  if (creates.length || proxy.createCount(doc)) throw new Error(`${env.leg.name}: the page created files`);
  out.prompts = (await readPrompts(page))?.prompts ?? [];
  if (out.prompts.length) throw new Error(`${env.leg.name}: the page asked ${JSON.stringify(out.prompts)}`);
  return out;
}

/// Delete the file under the tab and press Save here.
async function saveHereLeg(env, phase) {
  const { proxy, page, traffic, doc, file } = env;
  let want = SEED.replace("first line", "first line M1");
  let m1 = null;
  let quiet = null;
  if (phase === "after-reconnect") {
    await enterPhase(env, "after-reconnect");
    m1 = entriesOf(pushesOf(traffic), " M1").find((e) => e.carries) ?? null;
    if (!m1) throw new Error(`${env.leg.name}: no push carried M1: ${JSON.stringify(entriesOf(pushesOf(traffic)))}`);
  } else {
    await openSettled(env);
    if (phase === "uncertain-push") {
      // Only what confirms the push is withheld; flushes and the removal still reach the page on this socket.
      quiet = proxy.armFrame({ id: "m1-unconfirmed", path: doc, direction: S2C, connection: 1, action: "drop", count: Infinity, match: (frame) => CONFIRMING.has(frame?.type) });
    }
    const pushes = pushesOf(traffic).length;
    await insertAtLineEnd(page, " M1", 1);
    const push = await waitFor(`${env.leg.name}: M1's push on the wire`, 10_000, () => pushesOf(traffic)[pushes] ?? null);
    m1 = entriesOf([push], " M1").find((e) => e.carries) ?? null;
    if (!m1) throw new Error(`${env.leg.name}: the first push after M1 does not carry it: ${JSON.stringify(entriesOf([push]))}`);
  }
  // The server writes M1 before the file goes, so the deletion is a removal, not a conflict.
  await waitFor(`${env.leg.name}: M1 in the file`, 15_000, () => readFileSync(file, "utf8") === want || null);
  if (phase === "uncertain-push") {
    // Any frame the server sends restarts the tab's silence clock; the file goes at once after its clean flush, well inside it.
    await waitFor(`${env.leg.name}: the clean flush after M1`, 10_000, () =>
      traffic.received.find((f) => f.socket === 1 && f.type === "flush" && f.body?.dirty === false && f.at > m1.at) ?? null);
    await quiet.waitForHit(2, 10_000);
  } else {
    await waitSettled(page, want, `${env.leg.name}: settled`);
    await sleep(1_200);
  }
  const removedAt = Date.now();
  rmSync(file);
  const banner = await waitFor(`${env.leg.name}: the missing-file banner`, 30_000, async () =>
    (await readBanner(page)).find((b) => b.text.startsWith("This file is no longer on the server.")) ?? null);
  const removed = traffic.received.find((f) => f.type === "removed") ?? null;
  // An edit made while the file is gone is part of T.
  await insertAtLineEnd(page, " M2", 3);
  want = want.replace("last line", "last line M2");
  await waitFor(`${env.leg.name}: M2 in the editor`, 10_000, async () => (await readTab(page)).doc === want || null);
  const out = { phase, banner: banner.buttons, removed: removed && { socket: removed.socket, msAfterDelete: removed.at - removedAt } };
  if (phase === "uncertain-push") {
    // M1 is still unconfirmed at Save here only against a server that refuses the check's attach without resuming it; against a server that resumes it, the resume confirms M1 first.
    const dropped = proxy.trace().filter((e) => e.event === "drop" && e.rule === "m1-unconfirmed").map((e) => e.type);
    const { seen, failures } = uncertainSaveHere(traffic, m1, await hubNow(page), dropped);
    out.m1AtSaveHere = seen;
    if (failures.length) {
      throw new Error(`${env.leg.name}: at Save here ${failures.join("; ")}: ${JSON.stringify({ ...seen, removed: out.removed })}`);
    }
  }
  const relayOffset = proxy.httpRecords().length;
  const clickAt = Date.now();
  quiet?.disable();
  await clickBanner(page, "Save here");
  const create = await waitFor(`${env.leg.name}: the create`, 15_000, () => traffic.requests.find(isCreate) ?? null);
  await waitFor(`${env.leg.name}: the create's answer`, 15_000, () => create.status ?? null);
  const settled = await waitSettled(page, want, `${env.leg.name}: settled after Save here`, 40_000);
  await waitFor(`${env.leg.name}: the file back with T`, 20_000, () => (existsSync(file) && readFileSync(file, "utf8") === want) || null);
  await sleep(1_500);
  const creates = traffic.requests.filter(isCreate);
  const body = creates[0].body ?? {};
  const rec = await relayRecord(proxy, relayOffset, `${env.leg.name}: the create`, (r) => r.route === "create" && r.path === doc);
  Object.assign(out, {
    creates: creates.length, status: create.status,
    body: { path: body.path, is_dir: body.is_dir, overwrite: body.overwrite ?? null, contentIsT: body.content === want, keys: Object.keys(body).sort() },
    relay: {
      count: proxy.createCount(doc), isDir: rec.isDir, contentBytes: rec.contentBytes, sameContent: rec.contentSha256 === sha256(want),
      status: rec.status, outcome: rec.outcome,
    },
    disk: readFileSync(file, "utf8"),
  });
  if (creates.length !== 1) throw new Error(`${env.leg.name}: ${creates.length} creates`);
  if (body.path !== doc || body.is_dir !== false || body.content !== want || body.overwrite === true) {
    throw new Error(`${env.leg.name}: the create is not exclusive with T: ${JSON.stringify(out.body)}`);
  }
  if (create.status !== 201) throw new Error(`${env.leg.name}: the create answered ${create.status}`);
  if (out.relay.count !== 1 || rec.isDir !== false || !out.relay.sameContent || rec.status !== 201 || rec.outcome !== "forwarded") {
    throw new Error(`${env.leg.name}: the relay's create record reads ${JSON.stringify(out.relay)}`);
  }
  if (out.disk !== want) throw new Error(`${env.leg.name}: the file reads ${JSON.stringify(out.disk)}`);
  if (m1 !== null) {
    // M1's run is retired: nothing carries its number again, and the tab goes on under another name.
    const resent = [
      ...entriesOf(traffic.sent.filter((f) => f.at > clickAt)),
      ...entriesOf(traffic.requests.filter((r) => r.route === "sync" && r.at > clickAt && r.body?.push)
        .map((r) => ({ socket: null, type: "sync push", at: r.at, body: r.body.push }))),
    ].filter((e) => e.clientID === m1.clientID && e.seq === m1.seq);
    const after = traffic.sockets.filter((s) => s.at > clickAt);
    out.retired = {
      resent: resent.length, queue: settled.hub?.queue ?? null, socketsAfter: after.length,
      freshClient: after.length > 0 && after.every((s) => s.query.client && s.query.client !== m1.clientID),
    };
    if (resent.length || (settled.hub && settled.hub.queue.length) || !out.retired.freshClient) {
      throw new Error(`${env.leg.name}: M1's run is not retired after Save here: ${JSON.stringify(out.retired)}`);
    }
  }
  return out;
}

/// A disk conflict: a push, then the file written (or deleted) from outside
/// inside the server's flush debounce. Answers the reading's disk side and
/// the outside text written.
async function makeConflict(env, outside, { open = true } = {}) {
  const { page, traffic, file } = env;
  if (open) await openSettled(env);
  const misses = [];
  for (let attempt = 1; attempt <= 3; attempt++) {
    const pushes = pushesOf(traffic).length;
    await insertAtLineEnd(page, ` C${attempt}`, 1);
    await waitFor(`${env.leg.name}: the push`, 10_000, () => pushesOf(traffic).length > pushes || null);
    const outsideText = outside === "delete" ? null : `outside edit ${attempt}\n\nlast line\n`;
    if (outside === "delete") rmSync(file, { force: true });
    else writeFileSync(file, outsideText);
    try {
      const conflictDisk = await waitFor(`${env.leg.name}: the conflict`, 8_000, async () => {
        const hub = await hubNow(page);
        return hub?.reading?.conflict ? hub.reading.conflictDisk ?? { mtimeNs: undefined, side: undefined } : null;
      });
      return { attempt, misses, conflictDisk, outsideText };
    } catch (error) {
      misses.push(error.message);
    }
    // The server took the outside text first; try again over the new disk text.
    if (outside === "delete") writeFileSync(file, SEED);
    await sleep(1_500);
  }
  throw new Error(`${env.leg.name}: no disk conflict in 3 tries (${misses.join("; ")}); reading ${JSON.stringify((await hubNow(page))?.reading)}`);
}

/// Press the conflict's `action` button on the leg's page, confirm it, and
/// check the resolve request and its answer. `unattached` requires that the
/// page heard no frame before the request went out.
async function resolveConflict(env, made, action, { unattached = false } = {}) {
  const { proxy, page, traffic, file } = env;
  const label = action === "overwrite" ? OVERWRITE : USE_DISK;
  await waitFor(`${env.leg.name}: the ${label} button`, 15_000, async () =>
    (await readBanner(page)).some((b) => b.buttons.includes(label)) || null);
  const textBefore = (await readTab(page)).doc;
  const out = { action, attempt: made.attempt, misses: made.misses, conflictDisk: made.conflictDisk };
  if (action === "reload") {
    // The outside bytes, as written, before the press: on disk now, and not the tab's text.
    const onDisk = existsSync(file) ? readFileSync(file, "utf8") : null;
    out.outsideBytes = { sha256: sha256(made.outsideText), bytes: Buffer.byteLength(made.outsideText, "utf8"), onDisk: onDisk === made.outsideText, differsFromTab: made.outsideText !== textBefore };
    if (!out.outsideBytes.onDisk || !out.outsideBytes.differsFromTab) {
      throw new Error(`${env.leg.name}: the outside bytes before Use disk text: ${JSON.stringify(out.outsideBytes)}; disk ${JSON.stringify(onDisk)}, tab ${JSON.stringify(textBefore)}`);
    }
  }
  const relayOffset = proxy.httpRecords().length;
  await clickBanner(page, label);
  // The tab asks first, with the same words on its confirm button.
  const question = await waitFor(`${env.leg.name}: the confirm question`, 10_000, () => readQuestion(page));
  out.question = question.title;
  if (!question.buttons.includes(label)) throw new Error(`${env.leg.name}: the question offers ${JSON.stringify(question.buttons)}`);
  if (traffic.requests.some((r) => r.route === "resolve")) throw new Error(`${env.leg.name}: the resolution went before the answer`);
  await page.evaluate((wanted) => {
    [...document.querySelectorAll(".modal button")].find((b) => b.textContent?.trim() === wanted)?.click();
  }, label);
  const request = await waitFor(`${env.leg.name}: the resolve request`, 15_000, () =>
    traffic.requests.find((r) => r.route === "resolve") ?? null);
  if (unattached) {
    const heard = traffic.received.filter((f) => f.at <= request.at).map((f) => ({ socket: f.socket, type: f.type }));
    out.framesHeardBeforeResolve = heard.length;
    if (heard.length) throw new Error(`${env.leg.name}: the page heard ${JSON.stringify(heard)} before its resolution`);
  }
  await waitFor(`${env.leg.name}: the resolve answer`, 15_000, () => request.failed || (request.status !== null && request.doneAt !== null) || null);
  const rec = await relayRecord(proxy, relayOffset, `${env.leg.name}: the resolve`, (r) => r.route === "resolve" && r.path === env.doc);
  const body = request.body ?? {};
  Object.assign(out, {
    status: request.status, failed: request.failed ?? null,
    body: { ...body, text: undefined, content: undefined }, keys: Object.keys(body).sort(),
    relayRecord: { seq: rec.seq, status: rec.status, outcome: rec.outcome, fields: rec.fields },
  });
  const failures = [];
  if (request.failed || request.status !== 200) failures.push(`the resolution ended ${request.failed ?? request.status}`);
  if (rec.status !== 200 || rec.outcome !== "forwarded") failures.push(`the relay's record reads ${rec.status} ${rec.outcome}`);
  if (body.action !== action) failures.push(`action ${JSON.stringify(body.action)}`);
  if ("text" in body || "content" in body || Object.values(body).some((v) => v === textBefore)) failures.push("the body carries text");
  if (action === "overwrite") {
    if (body.disk_side !== made.conflictDisk.side || typeof body.disk_side !== "string") failures.push(`disk_side ${JSON.stringify(body.disk_side)} not the conflict's ${JSON.stringify(made.conflictDisk.side)}`);
    if (!("disk_mtime_ns" in body)) failures.push("no disk_mtime_ns");
    const mtime = made.conflictDisk.mtimeNs ?? null;
    if (body.disk_mtime_ns !== mtime) failures.push(`disk_mtime_ns ${JSON.stringify(body.disk_mtime_ns)} not ${JSON.stringify(mtime)}`);
    if (made.outsideText === null && body.disk_mtime_ns !== null) failures.push("a deletion's time is not null");
    if (made.outsideText !== null && typeof body.disk_mtime_ns !== "string") failures.push("a written side's time is not a string");
  } else if ("disk_side" in body || "disk_mtime_ns" in body) {
    failures.push("Use disk text names a disk side");
  }
  const fields = rec.fields ?? {};
  if (fields.action !== action) failures.push(`the relay recorded ${JSON.stringify(fields.action)}, not ${action}`);
  else if (Object.values(fields).some((v) => v?.hasText)) failures.push("the relay saw text in the resolve");
  else if (action === "overwrite" && (fields.disk_side !== body.disk_side || fields.disk_mtime_ns !== body.disk_mtime_ns)) {
    failures.push(`the relay's record names another disk side: ${JSON.stringify(fields)}`);
  } else if (action === "reload" && ("disk_side" in fields || "disk_mtime_ns" in fields)) {
    failures.push("the relay's reload record names a disk side");
  }
  if (failures.length) throw new Error(`${env.leg.name}: ${failures.join("; ")}; body keys ${JSON.stringify(out.keys)}`);
  return { out, textBefore };
}

/// The resolution legs on one page: a conflict on a settled tab, or on one
/// that reattached after a cut.
async function resolveLeg(env, outside, action, phase = "settled") {
  const { page, file } = env;
  let made;
  if (phase === "after-reconnect") {
    await enterPhase(env, "after-reconnect");
    made = await makeConflict(env, outside, { open: false });
  } else {
    made = await makeConflict(env, outside);
  }
  const { out, textBefore } = await resolveConflict(env, made, action);
  Object.assign(out, { outside, phase });
  const end = action === "overwrite" ? textBefore : made.outsideText;
  await waitSettled(page, end, `${env.leg.name}: settled after the resolution`, 40_000);
  await waitFor(`${env.leg.name}: the file after the resolution`, 20_000, () => (existsSync(file) && readFileSync(file, "utf8") === end) || null)
    .catch((error) => { throw new Error(`${error.message}; it reads ${JSON.stringify(existsSync(file) ? readFileSync(file, "utf8") : null)}`); });
  const editor = (await readTab(page)).doc;
  out.end = { disk: readFileSync(file, "utf8"), editorMatches: editor === end };
  if (action === "reload") {
    out.end.outsideBytesKept = out.end.disk === made.outsideText && editor === made.outsideText;
    if (!out.end.outsideBytesKept) throw new Error(`${env.leg.name}: after Use disk text the file reads ${JSON.stringify(out.end.disk)} and the editor ${JSON.stringify(editor)}, not the outside bytes`);
  }
  return out;
}

/// Overwrite disk before the first attach: a second page on the server's
/// own origin holds the session and its conflict; the leg's page opens the
/// file with every frame its first socket would hear dropped.
async function overwriteBeforeAttachLeg(env) {
  const { ctx, proxy, page, traffic, doc, file } = env;
  const { page: peer } = await openReplicaPage(ctx.browser, pageUrl(ctx.serverUrl, `latesave-378-${env.leg.name}-peer-${RUN}`));
  env.extraPages.push(peer);
  const peerTraffic = await recordTraffic(peer);
  const made = await makeConflict({ ...env, page: peer, traffic: peerTraffic }, "write");
  const live = (await readTab(peer)).doc;
  const peerSide = made.conflictDisk;
  // The page closes this socket as its resolution goes out and dials the next once it is answered; that one is left alone.
  const hold = proxy.armFrame({ id: "unattached", path: doc, direction: S2C, connection: 1, action: "drop", count: Infinity });
  const opened = await openDoc(page, doc, [live, made.outsideText], `${env.leg.name}: page`);
  await hold.waitForHit(1, 30_000);
  const hub = await waitFor(`${env.leg.name}: the conflict the page's load named`, 10_000, async () => {
    const h = await hubNow(page);
    return h?.reading?.conflict ? h : null;
  }).catch(async (error) => { throw new Error(`${error.message}; hub ${JSON.stringify(await hubNow(page))}`); });
  const atLoad = {
    opened: opened === live ? "live text" : "outside text", reading: hub.reading.status, conflictDisk: hub.reading.conflictDisk,
    sameSideAsPeer: hub.reading.conflictDisk?.side === peerSide.side && (hub.reading.conflictDisk?.mtimeNs ?? null) === (peerSide.mtimeNs ?? null),
    framesHeard: traffic.received.length, sockets: traffic.sockets.length, droppedFrames: hold.hits,
  };
  if (atLoad.framesHeard || !atLoad.sameSideAsPeer) throw new Error(`${env.leg.name}: the page's load-time conflict: ${JSON.stringify(atLoad)}; the peer's ${JSON.stringify(peerSide)}`);
  const { out } = await resolveConflict(env, { ...made, conflictDisk: hub.reading.conflictDisk }, "overwrite", { unattached: true });
  hold.disable();
  Object.assign(out, { outside: "write", phase: "before-attach", atLoad });
  // The live text wins: the page, the peer and the file all end with it.
  await waitSettled(page, live, `${env.leg.name}: the page settled after the resolution`, 40_000);
  await waitSettled(peer, live, `${env.leg.name}: the peer settled after the resolution`, 40_000);
  await waitFor(`${env.leg.name}: the file after the resolution`, 20_000, () => (existsSync(file) && readFileSync(file, "utf8") === live) || null)
    .catch((error) => { throw new Error(`${error.message}; it reads ${JSON.stringify(existsSync(file) ? readFileSync(file, "utf8") : null)}`); });
  const peerPuts = peerTraffic.requests.filter((r) => isPut(r) && r.path === doc).length;
  out.end = { disk: readFileSync(file, "utf8"), peerPuts, attachedAfter: traffic.received.some((f) => f.type === "hello") };
  if (peerPuts) throw new Error(`${env.leg.name}: the peer sent ${peerPuts} PUT of the file`);
  return out;
}

/// The readings legs, on one page and file each.
async function readingLeg(env, which) {
  const { proxy, page, traffic, doc } = env;
  const strip = () => page.evaluate(() => !!document.querySelector(".tabs .tab.active .dirty.unsaved"));
  if (which === "saved") {
    const settled = await openSettled(env);
    return { reading: settled.hub.reading.status, unsaved: await strip(), saveLine: settled.tab.saveLine };
  }
  if (which === "offline") {
    const arm = proxy.armFrame({ id: "first-hello", path: doc, direction: S2C, type: "hello", action: "drop", ordinal: 1, count: 1 });
    await openDoc(page, doc, env.seed, env.leg.name);
    await arm.waitForHit(1, 30_000);
    await insertAtLineEnd(page, " M1", 1);
    const seen = await waitFor(`${env.leg.name}: the offline reading`, 3_000, async () => {
      const hub = await hubNow(page);
      const tab = await readTab(page);
      return hub?.reading?.status === "offline" && tab.unsaved ? { reading: hub.reading.status, unsaved: tab.unsaved, saveLine: tab.saveLine } : null;
    });
    if (!/no connection to the server/.test(seen.saveLine ?? "")) throw new Error(`${env.leg.name}: the save line reads ${JSON.stringify(seen.saveLine)}`);
    await waitSettled(page, SEED.replace("first line", "first line M1"), `${env.leg.name}: healed`, 40_000);
    return seen;
  }
  if (which === "unsaved" || which === "copy-warning") {
    await openSettled(env);
    let filled = null;
    if (which === "copy-warning") {
      // Fill with ever smaller values until not one character more fits.
      filled = await page.evaluate(() => {
        let n = 0;
        for (const size of [256 * 1024, 16 * 1024, 1024, 64, 1]) {
          const chunk = "x".repeat(size);
          for (let i = 0; i < 2_000; i++) {
            try {
              localStorage.setItem(`smoke-fill-${n}`, chunk);
              n++;
            } catch {
              break;
            }
          }
        }
        try {
          localStorage.setItem("smoke-fill-probe", "x");
          localStorage.removeItem("smoke-fill-probe");
          return -1;
        } catch {
          return n;
        }
      });
      if (filled < 0) throw new Error(`${env.leg.name}: localStorage never filled`);
    }
    proxy.armFrame({ id: "first-socket-silent", path: doc, direction: S2C, connection: 1, action: "drop", count: Infinity });
    const pushes = pushesOf(traffic).length;
    await insertAtLineEnd(page, " M1", 1);
    if (which === "unsaved") {
      await waitFor(`${env.leg.name}: the push`, 10_000, () => pushesOf(traffic).length > pushes || null);
    }
    const seen = await waitFor(`${env.leg.name}: the reading`, 6_000, async () => {
      const hub = await hubNow(page);
      const tab = await readTab(page);
      const ok = which === "unsaved"
        ? hub?.reading?.status === "unsaved" && tab.unsaved
        : tab.copyWarning.length > 0 && hub?.reading?.status !== "saved";
      return ok ? { reading: hub.reading.status, unsaved: tab.unsaved, copyWarning: tab.copyWarning } : null;
    }).catch(async (error) => { throw new Error(`${error.message}; tab ${JSON.stringify(await readTab(page))}, hub ${JSON.stringify(await hubNow(page))}`); });
    if (filled !== null) {
      seen.filledChunks = filled;
      await page.evaluate(() => {
        for (const key of Object.keys(localStorage)) if (key.startsWith("smoke-fill-")) localStorage.removeItem(key);
      });
    }
    await waitSettled(page, SEED.replace("first line", "first line M1"), `${env.leg.name}: healed`, 40_000);
    return seen;
  }
  if (which === "flush-error") {
    await openSettled(env);
    const first = await launcherSave(page);
    if (!first.listed) throw new Error(`${env.leg.name}: no Save file`);
    const real = await waitFor(`${env.leg.name}: the first Save's answer`, 15_000, () =>
      traffic.requests.find((r) => r.route === "sync" && Array.isArray(r.answer?.frames)) ?? null);
    const frames = real.answer.frames;
    if (frames.at(-1)?.type !== "flush") throw new Error(`${env.leg.name}: the Save's answer ends ${JSON.stringify(frames.at(-1))}`);
    await waitSettled(page, env.seed, `${env.leg.name}: settled after the first Save`);
    // A server whose forced flush fails restates the retained error after the
    // resume's own disk state, then answers the Save with it: the first error
    // flush is read as the restatement, the second as the Save's final flush.
    const errorFlush = { type: "flush", dirty: true, error: FLUSH_ERROR };
    const failing = [...frames.slice(0, -1), errorFlush, errorFlush];
    // The socket the Save dials next attaches, but its clean flush is dropped, so nothing clears the error while it is read.
    const nextSocket = traffic.sockets.length + 1;
    proxy.armHttp({ id: "sync-flush-error", route: "sync", path: doc, action: "respond", status: 200, json: { frames: failing }, count: 1 });
    proxy.armFrame({ id: "next-flush", path: doc, direction: S2C, type: "flush", connection: nextSocket, action: "drop", count: 1 });
    const second = await launcherSave(page);
    if (!second.listed) throw new Error(`${env.leg.name}: no Save file`);
    const synthetic = { real: frames.map((f) => f.type), sent: failing.map((f) => f.type) };
    const seen = await waitFor(`${env.leg.name}: the flush error reading`, 10_000, async () => {
      const hub = await hubNow(page);
      const banners = await readBanner(page);
      const tab = await readTab(page);
      return hub?.reading?.flushError === FLUSH_ERROR && banners.length
        ? { reading: hub.reading.status, flushError: hub.reading.flushError, banners, unsaved: tab.unsaved, saveLine: tab.saveLine }
        : null;
    }).catch(async (error) => { throw new Error(`${error.message}; hub ${JSON.stringify(await hubNow(page))}, banners ${JSON.stringify(await readBanner(page))}`); });
    const failures = [];
    if (seen.reading !== "unsaved") failures.push(`reading ${seen.reading}`);
    if (!seen.unsaved) failures.push("the strip does not read unsaved");
    if (!seen.banners.some((b) => b.text === `The server could not write the file: ${FLUSH_ERROR}.`)) failures.push(`banner ${JSON.stringify(seen.banners)}`);
    if (seen.banners.some((b) => b.buttons.includes("Save a copy"))) failures.push("Save a copy is offered on a flush error");
    if (/outcome is unknown/.test(seen.saveLine ?? "")) failures.push(`the Save's line reads ${JSON.stringify(seen.saveLine)}`);
    if (failures.length) throw new Error(`${env.leg.name}: ${failures.join("; ")}`);
    // A real Save clears it.
    await launcherSave(page);
    await waitSettled(page, env.seed, `${env.leg.name}: saved again`, 40_000);
    return { ...seen, synthetic };
  }
  throw new Error(`unknown reading ${which}`);
}

export default {
  name: "latesave-save-paths",
  async run(ctx) {
    const plan = [];
    for (const phase of ["before-attach", "uncertain-push", "after-reconnect"]) {
      for (const path of ["autosave", "save", "close"]) {
        plan.push([`${path}-${phase}`, (env) => savePathLeg(env, phase, path)]);
      }
    }
    plan.push(["save-after-reconnect-with-push", (env) => pushingSaveLeg(env)]);
    plan.push(["save-here-settled", (env) => saveHereLeg(env, "settled")]);
    plan.push(["save-here-uncertain-push", (env) => saveHereLeg(env, "uncertain-push")]);
    plan.push(["save-here-after-reconnect", (env) => saveHereLeg(env, "after-reconnect")]);
    plan.push(["overwrite-before-attach", (env) => overwriteBeforeAttachLeg(env)]);
    plan.push(["overwrite-written", (env) => resolveLeg(env, "write", "overwrite")]);
    plan.push(["overwrite-deleted", (env) => resolveLeg(env, "delete", "overwrite")]);
    plan.push(["overwrite-after-reconnect", (env) => resolveLeg(env, "write", "overwrite", "after-reconnect")]);
    plan.push(["use-disk-text", (env) => resolveLeg(env, "write", "reload")]);
    for (const which of ["saved", "unsaved", "offline", "copy-warning", "flush-error"]) {
      plan.push([`reading-${which}`, (env) => readingLeg(env, which)]);
    }
    const selected = selectLegs("SMOKE_378_LEGS", plan.map(([name]) => name));
    const dir = join(ctx.workspaceDir, `latesave-paths-${RUN}`);
    const legs = [];
    try {
      mkdirSync(dir, { recursive: true });
      for (const [name, body] of plan) {
        if (selected.includes(name)) await runLeg(ctx, legs, name, body);
      }
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
    // The cells of the save-path matrix (autosave, Save, close, Save here and
    // Overwrite disk, each before attach, during an uncertain push and after
    // a reconnect) no leg drives.
    const gaps = [
      "Save here before attach: not driven",
      "Overwrite disk during an uncertain push: not driven",
    ];
    const summary = legs.map((l) => `${l.name}:${l.status}`);
    const failed = legs.filter((l) => l.status !== "pass");
    const details = masked({ summary, gaps, legs });
    if (failed.length) {
      const error = new Error(`${failed.length} of ${legs.length} legs failed: ${failed.map((l) => `${l.name}: ${l.error}`).join(" | ").slice(0, 4_000)}`);
      error.smokeDetails = details;
      throw error;
    }
    return details;
  },
};
