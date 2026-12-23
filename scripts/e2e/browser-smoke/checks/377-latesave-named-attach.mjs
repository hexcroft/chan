// A Save a person asks for before a live tab's first attach is answered
// writes no whole text: the edit travels once, under the tab's own name, and
// a lost answer to it is settled by that name's echo, not by a second copy.
//
// Engine: headless Chrome through puppeteer-core. It says nothing about
// WebKit.
//
// The schedule is the one that doubled an edit on a page that saved whole
// text over the files route while no live session held the tab: that write,
// landing after the tab's first attach, met the tab's push of the same edit
// as another writer's update.
//
// `n.md` holds `hello`. Page B, on the server's own origin, holds it open
// and attached. Page A loads through a relay (`lib/doc-hold-proxy.mjs`) that
// drops the server's first `hello` on A's document socket, so A's first
// attach is never answered on it. A types `Y` at the end of the line and
// runs Save file (`app.file.save`) through the command launcher at once. The
// relay cuts A's socket right after it forwards A's first `push`, so the
// server records the edit and A hears no answer. A must then:
//
// - send no PUT of the file, ever (the relay forbids it, and devtools counts
//   the page's own requests too);
// - attach by name: every document socket and sync request A makes names
//   one `client` F, and the socket that carries the first push names F with
//   no other client;
// - send `Y` as its first push, `{clientID: F, seq: 1}`;
// - after the cut, attach again as F and hear its own entry in the resume
//   (an `updates` frame holding `{clientID: F, seq: 1}`), then a `flush`
//   with `dirty: false`;
// - end with `helloY` once in A's editor, B's editor and the file; B's
//   socket sees exactly one update carrying `Y`; neither page shows a
//   question, a conflict or a banner, and A's hub reads saved with an empty
//   queue and no question.
//
// Devtools (`Network` events) reads the page's own socket URLs and frames,
// since the relay's trace reduces every query value but `path` and `w`.
//
// A page that wrote the text over the files route fails at the PUT; one that
// attaches without a name fails at the named attach; one that pushed the edit
// again after the lost answer fails at B's update count or the file. A
// build without Save file fails on the command only after the PUT and
// named-attach checks, so the page from before live replicas were on by
// default (`BIN=basectl`, whose session dials with no client name) fails on
// how it attaches.

import { readFileSync, writeFileSync, mkdirSync } from "node:fs";
import { join } from "node:path";
import { openFileTab, showFiles } from "../lib/files.mjs";
import { waitFor } from "../lib/drafts.mjs";
import { selectLauncherCommand } from "../lib/pane-strip.mjs";
import { startDocHoldProxy } from "../lib/doc-hold-proxy.mjs";
import { maskTokens } from "../lib/token-mask.mjs";
import { openReplicaPage, readPrompts } from "../lib/replica-e2e.mjs";

const RUN = Date.now().toString(36);
export const EDITOR = ".editor-tab.active";
export const S2C = "server->client";
export const C2S = "client->server";

export const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
export const count = (text, needle) => (text ?? "").split(needle).length - 1;
export const masked = (value) => JSON.parse(maskTokens(JSON.stringify(value ?? null)));

/// A page URL on `origin` (a full URL whose query holds the token) for
/// window `w`, optionally with its port swapped for the relay's.
export function pageUrl(serverUrl, w, port = null) {
  const url = new URL(serverUrl);
  if (port !== null) url.port = String(port);
  url.searchParams.set("w", w);
  return url.href;
}

/// The relay's upstream: the server's bare origin.
export function upstreamOf(serverUrl) {
  return `${new URL(serverUrl).origin}/`;
}

function parseJson(text) {
  try {
    return JSON.parse(text);
  } catch {
    return null;
  }
}

/// The page's own document sockets (full URL and query), the frames each
/// sent and received (parsed), and its requests to the files, sync and
/// resolve routes (method, path, parsed body, status), each with when it
/// happened, read through devtools.
export async function recordTraffic(page) {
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
    const entry = { route, method: request.method, path, at: Date.now(), body, status: null };
    requests.set(requestId, entry);
    t.requests.push(entry);
  });
  cdp.on("Network.responseReceived", ({ requestId, response }) => {
    const entry = requests.get(requestId);
    if (entry) entry.status = response.status;
  });
  // A sync answer's frames, kept so a check can answer a later sync with
  // the frames the server gave this one.
  cdp.on("Network.loadingFinished", ({ requestId }) => {
    const entry = requests.get(requestId);
    if (!entry || entry.route !== "sync") return;
    cdp.send("Network.getResponseBody", { requestId })
      .then(({ body, base64Encoded }) => { entry.answer = parseJson(base64Encoded ? Buffer.from(body, "base64").toString("utf8") : body); })
      .catch(() => {});
  });
  cdp.on("Network.loadingFailed", ({ requestId, errorText }) => {
    const entry = requests.get(requestId);
    if (entry) entry.failed = errorText;
  });
  t.detach = () => cdp.detach().catch(() => {});
  return t;
}

/// Each update entry of `frames` (push or updates) with the frame's socket
/// and type, and whether its changes insert `needle`.
export function entriesOf(frames, needle = null) {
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
export function readTab(page) {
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
export function readHubs(page) {
  return page.evaluate(() => {
    const probe = globalThis.__chanReplicaProbe;
    if (!probe) return null;
    return probe.hubs().map((hub) => ({
      tabId: hub.tabId, key: hub.key, text: hub.text, content: hub.content, queue: hub.queue, views: hub.views,
      load: hub.pump?.load ?? null, reading: hub.pump?.reading ?? null, question: hub.question ?? null,
    }));
  });
}

/// The prompts a page shows: questions, the conflict dialog, banners, and
/// hub questions.
export async function promptsOf(page) {
  const tab = await readTab(page);
  const hubs = (await readHubs(page)) ?? [];
  const questions = hubs.filter((hub) => hub.question !== null).map((hub) => hub.question);
  return [
    ...tab.confirm.map((title) => `question ${JSON.stringify(title)}`),
    ...tab.conflict.map((text) => `conflict dialog ${JSON.stringify(text.slice(0, 120))}`),
    ...tab.banners.map((text) => `banner ${JSON.stringify(text.slice(0, 160))}`),
    ...questions.map((q) => `hub question ${JSON.stringify(q)}`),
  ];
}

/// Put the caret at the end of `line` (1-based) of the active editor and
/// insert `text` there as one edit, as typing does.
export async function insertAtLineEnd(page, text, line = 1) {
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
export async function launcherSave(page) {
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

/// Open `path` from the Files tab and wait for its editor to hold `text`.
export async function openDoc(page, path, text, label) {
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
  return waitFor(`${label}: the document in the editor`, 30_000, async () => (await readTab(page)).doc === text || null)
    .catch(async (error) => { throw new Error(`${error.message}; it reads ${JSON.stringify(await readTab(page))}`); });
}

/// Wait until the active tab's hub reads saved with nothing queued and no
/// question, and the editor holds `text`.
export async function waitSettled(page, text, label, timeoutMs = 30_000) {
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

export default {
  name: "latesave-named-attach",
  async run(ctx) {
    const proxy = await startDocHoldProxy({ targetUrl: upstreamOf(ctx.serverUrl), deadlineMs: 90_000 });
    const dir = `latesave-${RUN}`;
    const doc = `${dir}/n.md`;
    const file = join(ctx.workspaceDir, doc);
    const seed = "hello\n";
    const done = "helloY\n";
    const record = { doc };
    const pageB = ctx.page;
    let pageA = null;
    try {
      mkdirSync(join(ctx.workspaceDir, dir));
      writeFileSync(file, seed);
      proxy.forbid({ id: "no-put", method: "PUT", route: "fs", path: doc });

      // B holds the file open and attached on the server's own origin.
      const trafficB = await recordTraffic(pageB);
      await openDoc(pageB, doc, seed, "page B");
      await waitFor("page B attached", 30_000, () => trafficB.received.some((f) => f.type === "hello") || null);
      await waitFor("page B answered", 30_000, () =>
        trafficB.received.some((f) => f.type === "snapshot" || f.type === "updates") || null).catch(() => null);
      record.b = { sockets: trafficB.sockets.length };

      // A's first hello never arrives; its first push's answer is lost.
      const firstHello = proxy.armFrame({ id: "first-hello", path: doc, direction: S2C, type: "hello", action: "drop", ordinal: 1, count: 1 });
      const firstPush = proxy.armFrame({ id: "first-push-lost", path: doc, direction: C2S, type: "push", action: "disconnect", when: "after", ordinal: 1, count: 1 });
      ({ page: pageA } = await openReplicaPage(ctx.browser, pageUrl(ctx.serverUrl, `latesave-377-${RUN}`, new URL(proxy.url).port)));
      const trafficA = await recordTraffic(pageA);
      await openDoc(pageA, doc, seed, "page A");
      await firstHello.waitForHit(1, 30_000).catch(() => {
        throw new Error(`page A's first document socket got no hello to drop; sockets ${JSON.stringify(masked(trafficA.sockets))}`);
      });
      const helloDroppedAt = Date.now();

      await insertAtLineEnd(pageA, "Y");
      await waitFor("Y in page A's editor", 10_000, async () => (await readTab(pageA)).doc === done || null);
      const save = await launcherSave(pageA);
      record.save = { ...save, afterHelloDropMs: Date.now() - helloDroppedAt };

      // The edit lands, by whatever path the page took.
      await waitFor("helloY in the file", 30_000, () => readFileSync(file, "utf8").includes("Y") || null)
        .catch((error) => { throw new Error(`${error.message}; it reads ${JSON.stringify(readFileSync(file, "utf8"))}`); });

      const putsA = trafficA.requests.filter((r) => r.route === "fs" && r.method === "PUT");
      record.puts = { relay: proxy.putCount(doc), page: putsA.length };
      if (proxy.putCount(doc) > 0 || putsA.length > 0) {
        throw new Error(`page A wrote the whole text by PUT /api/fs: ${proxy.putCount(doc)} through the relay, ${putsA.length} from the page`);
      }
      const unnamed = trafficA.sockets.filter((s) => !s.query.client);
      record.unnamed = unnamed.map((s) => masked(s.query));
      if (trafficA.sockets.length === 0 || unnamed.length > 0) {
        throw new Error(`page A attached without a name: ${unnamed.length} of ${trafficA.sockets.length} document sockets name no client`);
      }
      if (!save.listed) throw new Error(`the command launcher does not list Save file: ${save.error}`);

      // The first push, its socket and its name.
      await firstPush.waitForHit(1, 30_000).catch(() => {
        throw new Error(`page A sent no push on a document socket; sent ${JSON.stringify(trafficA.sent.map((f) => f.type))}`);
      });
      const pushes = entriesOf(trafficA.sent.filter((f) => f.type === "push"), "Y");
      const syncs = trafficA.requests.filter((r) => r.route === "sync");
      const firstY = pushes.find((p) => p.carries) ?? null;
      const syncPushes = syncs.filter((s) => s.body?.push).map((s) => s.body.push);
      record.first = { pushes, syncs: syncs.map((s) => ({ client: s.body?.client, flush: s.body?.flush ?? false, push: !!s.body?.push, status: s.status })) };
      if (syncPushes.length > 0) throw new Error(`a sync request carried the push: ${JSON.stringify(record.first.syncs)}`);
      if (firstY === null) throw new Error(`no push carried Y: ${JSON.stringify(pushes)}`);
      const carrier = trafficA.sockets.find((s) => s.n === firstY.socket);
      const name = carrier?.query?.client ?? null;
      record.name = { carrier: carrier?.query ?? null };
      if (!name) throw new Error(`the socket that carried Y names no client: ${JSON.stringify(masked(carrier?.query ?? null))}`);
      if (firstY.clientID !== name || firstY.seq !== 1 || pushes[0] !== firstY) {
        throw new Error(`the first push is ${JSON.stringify(pushes[0])}, not {clientID: ${name}, seq: 1} carrying Y`);
      }
      const names = new Set([...trafficA.sockets.map((s) => s.query.client ?? null), ...syncs.map((s) => s.body?.client ?? null)]);
      record.name.all = [...names];
      if (names.size !== 1 || !names.has(name)) throw new Error(`page A attached under ${JSON.stringify([...names])}, not one name`);
      const saveSync = syncs.find((s) => s.body?.flush === true) ?? null;
      record.name.saveSync = saveSync ? { at: saveSync.at - helloDroppedAt, status: saveSync.status, attachOnly: !saveSync.body.push } : null;
      if (saveSync === null) throw new Error("the Save sent no flush request on the sync route");

      // After the cut, A attaches again as F and hears its own entry, then a clean flush.
      const resume = await waitFor("page A's resume carrying its own entry", 30_000, () => {
        const later = trafficA.received.filter((f) => f.socket > firstY.socket);
        const own = entriesOf(later.filter((f) => f.type === "updates")).find((u) => u.clientID === name && u.seq === 1);
        if (!own) return null;
        const flush = later.find((f) => f.type === "flush" && f.at >= own.at && f.body?.dirty === false && !f.body?.error);
        return flush ? { own, flush: flush.body, socket: trafficA.sockets.find((s) => s.n === own.socket)?.query ?? null } : null;
      }).catch((error) => {
        throw new Error(`${error.message}; frames after the cut ${JSON.stringify(trafficA.received.filter((f) => f.socket > firstY.socket).map((f) => [f.socket, f.type]))}`);
      });
      record.resume = { socket: resume.socket, flush: resume.flush };
      if (resume.socket?.client !== name || resume.socket?.epoch === undefined || resume.socket?.version === undefined) {
        throw new Error(`the reattach is not named: ${JSON.stringify(masked(resume.socket))}`);
      }

      // helloY once everywhere, one update carrying Y at B, no prompt.
      const settledA = await waitSettled(pageA, done, "page A");
      await waitFor("helloY in page B", 20_000, async () => (await readTab(pageB)).doc === done || null)
        .catch(async (error) => { throw new Error(`${error.message}; B reads ${JSON.stringify(await readTab(pageB))}`); });
      await waitFor("the file holding helloY", 20_000, () => readFileSync(file, "utf8") === done || null)
        .catch((error) => { throw new Error(`${error.message}; it reads ${JSON.stringify(readFileSync(file, "utf8"))}`); });
      // Past the autosave debounce and a socket redial: a late copy of the edit would land meanwhile.
      await sleep(2_000);
      const disk = readFileSync(file, "utf8");
      const tabB = await readTab(pageB);
      const tabA = await readTab(pageA);
      const updatesB = entriesOf(trafficB.received.filter((f) => f.type === "updates"), "Y").filter((u) => u.carries);
      record.end = {
        disk, a: tabA.doc, b: tabB.doc, hubA: settledA.hub, updatesB,
        promptsA: [...await promptsOf(pageA), ...((await readPrompts(pageA))?.prompts ?? [{ kind: "watcher missing" }]).map((p) => `seen ${JSON.stringify(p)}`)],
        promptsB: await promptsOf(pageB),
        puts: { relay: proxy.putCount(doc), page: trafficA.requests.filter((r) => r.route === "fs" && r.method === "PUT").length },
        socketsA: trafficA.sockets.map((s) => ({ n: s.n, client: s.query.client, epoch: s.query.epoch ?? null, version: s.query.version ?? null })),
      };
      const failures = [];
      if (disk !== done) failures.push(`the file reads ${JSON.stringify(disk)}`);
      if (tabA.doc !== done) failures.push(`page A reads ${JSON.stringify(tabA.doc)}`);
      if (tabB.doc !== done) failures.push(`page B reads ${JSON.stringify(tabB.doc)}`);
      if (updatesB.length !== 1) failures.push(`page B saw ${updatesB.length} updates carrying Y`);
      if (record.end.promptsA.length) failures.push(`page A shows ${record.end.promptsA.join("; ")}`);
      if (record.end.promptsB.length) failures.push(`page B shows ${record.end.promptsB.join("; ")}`);
      if (record.end.puts.relay || record.end.puts.page) failures.push(`page A sent a PUT: ${JSON.stringify(record.end.puts)}`);
      if (failures.length) throw new Error(`at the end: ${failures.join("; ")}`);
      record.arms = proxy.verifyArms();
      proxy.assertClean();
      await ctx.shot("377-end", pageA);
      return masked(record);
    } catch (error) {
      record.trace = proxy.dumpTrace().slice(-60_000);
      record.failTabA = pageA ? await readTab(pageA).catch(() => null) : null;
      record.failTabB = await readTab(pageB).catch(() => null);
      record.failHubsA = pageA ? await readHubs(pageA).catch(() => null) : null;
      error.smokeDetails = masked(record);
      if (pageA) await ctx.shot("377-failure-a", pageA).catch(() => {});
      throw error;
    } finally {
      if (pageA && !pageA.isClosed()) await pageA.close().catch(() => {});
      await proxy.close().catch(() => {});
    }
  },
};
