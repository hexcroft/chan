// A replica tab's edits land exactly once whatever the connection loses on
// the way: a lost answer, typing while no socket is answered, a dropped
// reply among several windows and browsers, and a real server restart over
// the same store.
//
// Engine: headless Chrome through puppeteer-core. It says nothing about
// WebKit.
//
// Every page loads through the fault proxy (`lib/doc-hold-proxy.mjs`), so
// its document sockets can be cut, held or thinned. The page's own record of
// its sockets (attach query, token left out) and frames comes from CDP. Each
// leg ends with the marker once in every editor and once on disk, every hub
// drained and saved, no PUT of the file (a forbid rule), no prompt of any
// kind and no recovery banner in any window at any time (each page's prompt
// history, kept across its reloads, from its first document on), and the
// proxy's `verifyArms()` and `assertClean()` clean. The legs run in turn and
// each is judged on its own; the check fails if any fails. How many tries
// each open from the Files tab took is in each leg's details.
//
// - lost-answer: the proxy forwards the first push and then cuts the socket,
//   so the server takes the edit and the page never hears so. The next attach
//   must name the hub's client (`client=F`, the push's own `clientID`) with
//   the confirmed epoch, version and base hash; its answer must be a resume
//   that carries the page's own entries back, followed by `flush` with
//   `dirty:false`; nothing is pushed again.
// - typing-offline: the socket is cut on the page's caret frame and the
//   redial's `hello` is held, so no socket is answered. Two markers typed
//   then wait unsent; once `hello` is released they leave as one push whose
//   numbers run on consecutively under one client.
// - two-windows-two-browsers: two windows on the proxy's origin and a page
//   in a second browser context (another machine's storage) hold one file.
//   The first `push-ok` any of them gets is dropped. Each types its own
//   marker on its own line; every editor and the disk converge.
// - restart-settled: the check runs a server of its own, types in A, stops
//   it, types again in A while it is down, starts a new one over the same
//   CHAN_HOME and workspace (so the same token and store) and points the
//   proxy at it (`proxy.retarget`). Each window's session reconnects to the
//   new server too and the page may load again with its file tab under a new
//   tab id, so each page's one hub is followed. Both pages must reach the
//   offline marker, then a marker B types after that, with no prompt.
// - restart-typing-across-reload: the same restart in the order that loses
//   text unless the reloaded page takes the old one's edits back. Until A's
//   page has loaded again the proxy lets A's old client deliver nothing: a
//   push from it on any socket cuts that socket before the push passes, and a
//   sync exchange from it is answered 503 (cuts and synthetic answers, so
//   nothing is held and abandoned), and A's page's `/api/health` reads, which
//   make it load again once they name the new server instance, are held in
//   the browser until A's old page has tried and been denied; the leg
//   requires that it tried from the old page (the order was forced). B types
//   its marker as soon as its own page has loaded again, which it must do
//   within 30 s. The order is then required in full
//   (`reloadOrderProblems`): B's page loaded again before B typed and before
//   A's page loaded again, A's page loaded again only after its health reads
//   were let through, which was after A's old page was denied, and A's
//   offline marker was not on disk when they were let through, so only A's
//   reloaded page can have landed it. Once both pages and the disk settle
//   alike, A's offline marker and B's marker must each be there once, with
//   no prompt and no banner in either page's history across the reloads.
// Proxy errors for requests that met the stopped server are expected and
// only those are excused, by trace position; the two deny rules are excused
// only as disabled and unused. A proxy without `retarget` fails the restart
// legs.
//
// `SMOKE_372_LEGS=<name,...>` runs only the named legs; an empty selection or
// an unknown name fails the check.
//
// The pre-replica client sends no named attach and has no numbered resume:
// on it lost-answer and typing-offline fail at the attach query.

import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { startDocHoldProxy } from "../lib/doc-hold-proxy.mjs";
import { check, until } from "../lib/hybrid-nav-files.mjs";
import {
  assertQuiet, consecutive, countIn, diskText, entriesOf, focusAt, insertAt, launchServerAt, openAttempts, openFileInPage,
  openFromFiles, openReplicaPage, proxiedUrl, readEditor, readPrompts, readHubs, hubOf, waitSettled, selectLegs,
} from "../lib/replica-e2e.mjs";
import { maskTokens } from "../lib/token-mask.mjs";

const RUN = Date.now().toString(36);
const C2S = "client->server";
const S2C = "server->client";
const SEED = (name) => `${name} ${RUN} one\n\nline three\n\nline five\n`;

/// `text` with `marker` at the end of `line` (1-based).
function withMarker(text, line, marker) {
  const lines = text.split("\n");
  lines[line - 1] += marker;
  return lines.join("\n");
}

const originOf = (url) => `${new URL(url).origin}/`;

/// One leg's proxy, pages and contexts, closed by `close`.
function legScope() {
  return { proxies: [], pages: [], contexts: [], wires: [] };
}

async function closeScope(scope) {
  for (const page of scope.pages) if (!page.isClosed()) await page.close().catch(() => {});
  for (const context of scope.contexts) await context.close().catch(() => {});
  for (const proxy of scope.proxies) await proxy.close().catch(() => {});
}

/// Open a replica page on the proxy's origin and `doc` in it, settled.
/// Open a replica page on the proxy's origin and `doc` in it, settled. With
/// `wireFirst`, a page with no hub probe is let through once its editor holds
/// the text and its document socket was answered (`tabId` null), so a leg can
/// judge the wire before it requires the probe.
async function openOn(scope, browserContext, serverUrl, proxy, windowId, doc, text, { wireFirst = false } = {}) {
  const { page, wire } = await openReplicaPage(browserContext, proxiedUrl(serverUrl, proxy.url, windowId));
  scope.pages.push(page);
  scope.wires.push(wire);
  if (wireFirst) {
    await openFromFiles(page, doc);
    await until(`${windowId}: ${doc} in its editor`, 30_000, async () => (await readEditor(page, doc)) === text);
    await until(`${windowId}: ${doc}'s socket answered`, 20_000, () => wire.received(doc).some((f) => f.type === "snapshot" || f.type === "updates"),
      () => wire.received(doc).map((f) => f.type));
    if ((await readHubs(page)) === null) return { page, wire, tabId: null, windowId, noProbe: true };
    const hubs = await readHubs(page);
    const hub = hubs.find((h) => h.text === text);
    check(hub, `${windowId}: no hub holds ${doc}: ${JSON.stringify(hubs)}`);
    await waitSettled(page, { tabId: hub.tabId, path: doc, want: text, label: `${windowId}: ${doc} settled after its load` });
    return { page, wire, tabId: hub.tabId, windowId };
  }
  const tabId = await openFileInPage(page, doc, text);
  await waitSettled(page, { tabId, path: doc, want: text, label: `${windowId}: ${doc} settled after its load` });
  return { page, wire, tabId, windowId };
}

function markersOnce(text, markers) {
  return markers.map((m) => countIn(text, m.trim()));
}

/// Every window settled on `want`, the disk too, each marker once, and no
/// prompt and no recovery banner in any page's history (`assertQuiet`): an
/// edit parked behind a Restore or Discard banner is not landed.
async function converged(windows, doc, file, want, markers, out) {
  out.windows = {};
  for (const w of windows) {
    const settled = await waitSettled(w.page, { tabId: w.tabId, path: doc, want, label: `${w.windowId}: converged`, timeoutMs: 60_000 });
    const prompts = await assertQuiet(w.page, w.windowId);
    out.windows[w.windowId] = { tabId: settled.tabId, once: markersOnce(settled.doc, markers), banners: prompts.banners };
  }
  await until("the converged text on disk", 30_000, () => diskText(file) === want, () => ({ disk: diskText(file), want }));
  out.disk = markersOnce(diskText(file), markers);
  check(out.disk.every((n) => n === 1), `the disk holds the markers ${out.disk.join()} times`);
}

function endProxy(proxy, doc, out) {
  out.putCount = proxy.putCount(doc);
  out.arms = proxy.verifyArms();
  proxy.assertClean();
  check(out.putCount === 0, `${out.putCount} PUT of the replica file`);
}

const sinceIndex = (list, at) => list.filter((f) => f.at >= at);

// ---- lost-answer ----

async function lostAnswer(ctx, scope, dir, out) {
  const proxy = await startDocHoldProxy({ targetUrl: originOf(ctx.serverUrl) });
  scope.proxies.push(proxy);
  const doc = `${dir}/lost-${RUN}.md`;
  const file = join(ctx.workspaceDir, doc);
  const seed = SEED("lost answer");
  writeFileSync(file, seed);
  proxy.forbid({ id: "no-put", method: "PUT", route: "fs", path: doc });
  const a = await openOn(scope, ctx.browser, ctx.serverUrl, proxy, `replica-372-lost-${RUN}`, doc, seed, { wireFirst: true });
  out.firstAttach = a.wire.socketsFor(doc)[0]?.query ?? null;
  const cut = proxy.armFrame({ id: "cut-after-push", path: doc, direction: C2S, type: "push", action: "disconnect", when: "after", deadlineMs: 60_000 });
  const marker = ` L${RUN}l`;
  const want = withMarker(seed, 1, marker);
  const typedAt = Date.now();
  await insertAt(a.page, doc, 1, marker);
  await cut.waitForHit(1, 15_000);
  await proxy.waitFor((e) => e.event === "disconnect" && e.rule === "cut-after-push", 15_000);
  await until("the server writing the marker it took", 20_000, () => diskText(file) === want, () => ({ disk: diskText(file) }));
  const cutAt = Date.now();
  await until("a reattach answered after the cut", 30_000,
    () => a.wire.socketsFor(doc).some((s) => s.at >= typedAt && a.wire.framesOf(s.id).some((f) => f.type === "flush")),
    () => a.wire.socketsFor(doc).map((s) => ({ at: s.at - cutAt, query: s.query, heard: a.wire.framesOf(s.id).map((f) => f.type) })));

  const pushes = sinceIndex(a.wire.sent(doc, "push"), typedAt);
  check(pushes.length >= 1, "no push left the page");
  const pushed = entriesOf(pushes[0].frame);
  out.pushed = pushed;
  const F = pushed[0]?.client;
  check(F && pushed.every((e) => e.client === F), `the push names no single client: ${JSON.stringify(pushed)}`);
  const cutSocket = pushes[0].socket;
  const after = a.wire.socketsFor(doc).filter((s) => s.at >= pushes[0].at && s.id !== cutSocket);
  check(after.length >= 1, "the page dialed no socket after the cut");
  const re = after[0];
  out.reattach = re.query;
  check(re.query.client === F, `the reattach names client ${JSON.stringify(re.query.client)}, not the push's ${F}`);
  for (const field of ["epoch", "version", "base_sha256"]) {
    check(typeof re.query[field] === "string" && re.query[field] !== "", `the reattach carries no ${field}: ${JSON.stringify(re.query)}`);
  }
  const heard = a.wire.framesOf(re.id).filter((f) => f.direction === "received");
  out.reattachFrames = heard.map((f) => f.type);
  check(heard[0]?.type === "hello", `the reattach's first frame is ${heard[0]?.type}`);
  const answer = heard[1];
  check(answer?.type === "updates", `the reattach was answered by ${answer?.type}, not a resume`);
  const echoed = entriesOf(answer.frame);
  out.resume = echoed;
  for (const own of pushed) {
    check(echoed.some((e) => e.client === own.client && e.seq === own.seq), `the resume does not carry the page's own entry ${JSON.stringify(own)}: ${JSON.stringify(echoed)}`);
  }
  const flushAt = heard.findIndex((f, i) => i > 1 && f.type === "flush" && f.frame?.dirty === false);
  check(flushAt > 1, `no flush with dirty:false after the resume: ${JSON.stringify(out.reattachFrames)}`);
  const resent = a.wire.sent(doc, "push").filter((f) => f.socket !== cutSocket)
    .flatMap((f) => entriesOf(f.frame)).filter((e) => pushed.some((p) => p.client === e.client && p.seq === e.seq));
  check(resent.length === 0, `the page pushed the answered entries again: ${JSON.stringify(resent)}`);
  check(!a.noProbe, "the page has no hub probe");
  await converged([a], doc, file, want, [marker], out);
  endProxy(proxy, doc, out);
}

// ---- typing-offline ----

async function typingOffline(ctx, scope, dir, out) {
  const proxy = await startDocHoldProxy({ targetUrl: originOf(ctx.serverUrl) });
  scope.proxies.push(proxy);
  const doc = `${dir}/offline-${RUN}.md`;
  const file = join(ctx.workspaceDir, doc);
  const seed = SEED("typing offline");
  writeFileSync(file, seed);
  proxy.forbid({ id: "no-put", method: "PUT", route: "fs", path: doc });
  const a = await openOn(scope, ctx.browser, ctx.serverUrl, proxy, `replica-372-offline-${RUN}`, doc, seed, { wireFirst: true });
  const connections = () => proxy.trace().filter((e) => e.event === "connection" && e.path === doc).length;
  check(connections() === 1, `the load crossed the proxy on ${connections()} sockets`);
  const hello = proxy.armFrame({ id: "hold-redial-hello", path: doc, direction: S2C, type: "hello", connection: 2, action: "hold", deadlineMs: 60_000 });
  const cut = proxy.armFrame({ id: "cut-on-caret", path: doc, direction: C2S, type: "cursor", action: "disconnect", when: "before", deadlineMs: 60_000 });
  await a.page.bringToFront();
  await focusAt(a.page, doc, 3);
  await cut.waitForHit(1, 15_000);
  await hello.waitForHeld(1, 20_000);
  const heldAt = Date.now();
  const m2 = ` M2${RUN}m`;
  const m3 = ` M3${RUN}m`;
  const want = withMarker(withMarker(seed, 1, m2), 3, m3);
  await insertAt(a.page, doc, 1, m2);
  await insertAt(a.page, doc, 3, m3);
  const queued = await until("both markers in the editor and queued unsent", 10_000, async () => {
    if ((await readEditor(a.page, doc)) !== want) return null;
    if (a.noProbe) return { queue: null };
    const hub = hubOf(await readHubs(a.page), a.tabId);
    return hub?.text === want && hub.queue.length >= 2 ? hub : null;
  }, async () => ({ editor: await readEditor(a.page, doc), hub: hubOf(await readHubs(a.page), a.tabId) }));
  out.queued = queued.queue;
  out.offline = queued.pump?.reading?.status ?? null;
  const beforeRelease = sinceIndex(a.wire.sent(doc, "push"), heldAt);
  check(beforeRelease.length === 0, `the page pushed while no socket was answered: ${beforeRelease.length}`);
  const releasedAt = Date.now();
  out.heldForMs = releasedAt - heldAt;
  hello.release();
  await until("both markers on disk", 30_000, () => diskText(file) === want, () => ({ disk: diskText(file), want }));
  const pushes = sinceIndex(a.wire.sent(doc, "push"), releasedAt);
  out.pushes = pushes.map((f) => entriesOf(f.frame));
  out.connections = connections();
  check(pushes.length === 1, `the markers left in ${pushes.length} pushes: ${JSON.stringify(out.pushes)}`);
  const entries = out.pushes[0];
  check(entries.every((e) => e.client === entries[0].client), `the push names more than one client: ${JSON.stringify(entries)}`);
  check(consecutive(entries.map((e) => e.seq)), `the push's numbers are not consecutive: ${JSON.stringify(entries)}`);
  check(!a.noProbe, "the page has no hub probe");
  check(JSON.stringify(entries) === JSON.stringify(out.queued), `the push differs from the queue held offline: ${JSON.stringify({ queued: out.queued, pushed: entries })}`);
  await converged([a], doc, file, want, [m2, m3], out);
  const later = sinceIndex(a.wire.sent(doc, "push"), releasedAt).length;
  check(later === 1, `by the end the markers had left in ${later} pushes`);
  endProxy(proxy, doc, out);
}

// ---- two-windows-two-browsers ----

async function twoWindows(ctx, scope, dir, out) {
  const proxy = await startDocHoldProxy({ targetUrl: originOf(ctx.serverUrl) });
  scope.proxies.push(proxy);
  const doc = `${dir}/many-${RUN}.md`;
  const file = join(ctx.workspaceDir, doc);
  const seed = SEED("two windows");
  writeFileSync(file, seed);
  proxy.forbid({ id: "no-put", method: "PUT", route: "fs", path: doc });
  const w1 = await openOn(scope, ctx.browser, ctx.serverUrl, proxy, `replica-372-w1-${RUN}`, doc, seed);
  const w2 = await openOn(scope, ctx.browser, ctx.serverUrl, proxy, `replica-372-w2-${RUN}`, doc, seed);
  const other = await ctx.browser.browser().createBrowserContext();
  scope.contexts.push(other);
  const m = await openOn(scope, other, ctx.serverUrl, proxy, `replica-372-machine-${RUN}`, doc, seed);
  const conns = proxy.trace().filter((e) => e.event === "connection" && e.path === doc);
  out.connectionsAtStart = conns.length;
  check(conns.length >= 3, `three pages crossed the proxy on ${conns.length} sockets`);
  // The first reply of any window is dropped: a window hidden behind another
  // for four seconds redials when it comes forward, so no socket ordinal is
  // known to stay one window's.
  const drop = proxy.armFrame({ id: "drop-first-ok", path: doc, direction: S2C, type: "push-ok", action: "drop", deadlineMs: 60_000 });
  const markers = [` A${RUN}a`, ` B${RUN}b`, ` C${RUN}c`];
  let want = seed;
  for (const [i, w] of [w1, w2, m].entries()) {
    const line = 1 + 2 * i;
    want = withMarker(want, line, markers[i]);
    await insertAt(w.page, doc, line, markers[i]);
  }
  await drop.waitForHit(1, 20_000);
  await converged([w1, w2, m], doc, file, want, markers, out);
  out.connections = proxy.trace().filter((e) => e.event === "connection" && e.path === doc).length;
  endProxy(proxy, doc, out);
}

// ---- restart ----

/// A server of the check's own over a workspace and CHAN_HOME it keeps, the
/// proxy in front of it, two windows on the file with a first marker
/// converged, then the server stopped and a second marker typed in A while it
/// is down, and a new server started over the same home (the same token and
/// store). Answers what the restart legs go on from; the proxy still points at
/// the stopped server.
async function restartSetup(ctx, scope, out) {
  const workspaceDir = mkdtempSync(join(tmpdir(), "chan-372-ws-"));
  const chanHome = mkdtempSync(join(tmpdir(), "chan-372-home-"));
  const servers = [];
  scope.cleanup = async () => {
    for (const s of servers) await s.stop().catch(() => {});
    rmSync(workspaceDir, { recursive: true, force: true });
    rmSync(chanHome, { recursive: true, force: true });
  };
  const doc = `restart-${RUN}.md`;
  const file = join(workspaceDir, doc);
  const seed = SEED("restart");
  writeFileSync(file, seed);
  const first = launchServerAt(ctx.chanBin, { workspaceDir, chanHome });
  servers.push(first);
  const firstUrl = await first.url;
  const proxy = await startDocHoldProxy({ targetUrl: originOf(firstUrl) });
  scope.proxies.push(proxy);
  check(typeof proxy.retarget === "function", "the proxy has no retarget(), so a page cannot follow the server to its new port");
  proxy.forbid({ id: "no-put", method: "PUT", route: "fs", path: doc });
  const a = await openOn(scope, ctx.browser, firstUrl, proxy, `replica-372-restart-a-${RUN}`, doc, seed);
  const b = await openOn(scope, ctx.browser, firstUrl, proxy, `replica-372-restart-b-${RUN}`, doc, seed);
  const markers = [` R1${RUN}r`, ` R2${RUN}r`, ` R3${RUN}r`];
  let want = withMarker(seed, 1, markers[0]);
  await insertAt(a.page, doc, 1, markers[0]);
  await converged([a, b], doc, file, want, [markers[0]], out.before = {});
  // A's client, which holds the offline marker below.
  const client = a.wire.socketsFor(doc)[0]?.query.client ?? null;
  check(client, "A's first attach named no client");

  const downFrom = proxy.trace().at(-1)?.seq ?? 0;
  await first.stop();
  out.stoppedCode = first.child.exitCode ?? first.child.signalCode;
  want = withMarker(want, 3, markers[1]);
  await insertAt(a.page, doc, 3, markers[1]);
  await until("the offline marker queued in A's hub", 10_000, async () => {
    const hub = hubOf(await readHubs(a.page), a.tabId);
    return hub?.text === want && hub.queue.length > 0;
  }, async () => hubOf(await readHubs(a.page), a.tabId));
  const second = launchServerAt(ctx.chanBin, { workspaceDir, chanHome });
  servers.push(second);
  const secondUrl = await second.url;
  check(new URL(secondUrl).searchParams.get("t") === new URL(firstUrl).searchParams.get("t"), "the new server serves another token over the same home");
  out.newPort = new URL(secondUrl).port !== new URL(firstUrl).port;
  return { proxy, a, b, doc, file, want, markers, client, downFrom, secondUrl };
}

/// Mark the page's current document, so a later reading tells whether the
/// page has loaded a new one (a reload) since. A same-document navigation
/// keeps the mark.
async function markDocument(page) {
  await page.evaluate(() => { window.__smoke372Life = true; });
  return async () => {
    try {
      return await page.evaluate(() => window.__smoke372Life !== true);
    } catch {
      return false;
    }
  };
}

/// Each page's one hub drained and saved, its editor holding the hub's text,
/// and both pages and the disk holding the same text. Answers that text.
async function settledAlike(pages, doc, file, label) {
  return until(label, 60_000, async () => {
    const texts = [];
    for (const w of pages) {
      const hubs = (await readHubs(w.page)) ?? [];
      const hub = hubs.length === 1 ? hubs[0] : null;
      const editor = await readEditor(w.page, doc);
      if (!hub || hub.queue.length || hub.pump?.reading?.status !== "saved" || editor !== hub.text) return null;
      texts.push(hub.text);
    }
    return texts.every((t) => t === diskText(file)) ? texts[0] : null;
  }, async () => ({
    pages: await Promise.all(pages.map(async (w) => ({ editor: await readEditor(w.page, doc), hubs: await readHubs(w.page) }))),
    disk: diskText(file),
  }));
}

/// The proxy clean but for what the outage explains: upstream failures
/// recorded between the stop and the retarget, and the named arms when
/// disabled unused.
function cleanBeyondOutage(proxy, downFrom, downTo, excusedArms, out) {
  const errors = proxy.trace().filter((e) => e.event === "error");
  const outage = (e) => (e.code === "UPSTREAM_ERROR" || e.code === "UPSTREAM_TRUNCATED") && e.seq > downFrom && e.seq <= downTo;
  out.excused = errors.filter(outage).length;
  const unexcused = errors.filter((e) => !outage(e));
  check(unexcused.length === 0, `proxy errors beyond the outage: ${JSON.stringify(unexcused)}`);
  let problems = [];
  try {
    proxy.assertClean();
  } catch (error) {
    problems = error.problems ?? [{ code: error.code }];
  }
  // assertClean lists every proxy error again; those were judged above.
  const left = problems.filter((p) => !(p.code === "UPSTREAM_ERROR" || p.code === "UPSTREAM_TRUNCATED") &&
    !(p.code === "ARM_UNUSED" && p.disabled && excusedArms.includes(p.rule)));
  check(left.length === 0, `the proxy is not clean: ${JSON.stringify(left)}`);
}

async function restartSettled(ctx, scope, _dir, out) {
  const setup = await restartSetup(ctx, scope, out);
  const { proxy, a, b, doc, file, markers, downFrom, secondUrl } = setup;
  let { want } = setup;
  proxy.retarget(originOf(secondUrl));
  const downTo = proxy.trace().at(-1)?.seq ?? 0;
  // Each window's own session reconnects to the new server too, and the page
  // may load again with its file tab under a new tab id: from here each
  // page's one hub is followed, not the id it had. Both must reach the
  // offline marker before anything else is typed.
  out.tabIds = { before: [a.tabId, b.tabId] };
  a.tabId = null;
  b.tabId = null;
  out.afterRestart = {};
  for (const w of [a, b]) {
    out.afterRestart[w.windowId] = (await waitSettled(w.page, { tabId: null, path: doc, want, label: `${w.windowId}: settled after the restart`, timeoutMs: 60_000 })).tabId;
  }
  want = withMarker(want, 5, markers[2]);
  await insertAt(b.page, doc, 5, markers[2]);
  await until("the marker typed after the restart in B's editor", 10_000, async () => (await readEditor(b.page, doc)) === want,
    async () => ({ editor: await readEditor(b.page, doc), hubs: await readHubs(b.page) }));
  await converged([a, b], doc, file, want, markers, out);
  out.putCount = proxy.putCount(doc);
  check(out.putCount === 0, `${out.putCount} PUT of the replica file`);
  out.arms = proxy.verifyArms();
  cleanBeyondOutage(proxy, downFrom, downTo, [], out);
  return "pass";
}

/// What is wrong with the order a restart-typing-across-reload run took, as
/// readable problems, none when it is right. Times are ms after the retarget:
/// `loads.a`/`loads.b` each page's DOMContentLoaded events, `typedAt` when B
/// began typing its marker, `releasedAt` when A's health reads were let
/// through. B's page must have loaded again within its bound, before B typed
/// and before A's page loaded again; A's old page must have been denied and
/// still be the old one when its health reads were let through, and A's page
/// must have loaded again only after that; and A's offline marker must have
/// been on disk nowhere then, so only A's reloaded page can have landed it.
export function reloadOrderProblems(o) {
  const problems = [];
  const b0 = o.loads?.b?.[0];
  const a0 = o.loads?.a?.[0];
  if (o.reloadB !== true) problems.push(`B's page did not load again within its bound: ${o.reloadBError ?? "no reading"}`);
  if (!(b0 >= 0)) problems.push("B's page loaded no document after the retarget");
  if (o.reloadA !== true) problems.push(`A's page did not load again within its bound: ${o.reloadAError ?? "no reading"}`);
  if (!(a0 >= 0)) problems.push("A's page loaded no document after the retarget");
  if (b0 >= 0 && !(b0 < o.typedAt)) problems.push(`B typed its marker at ${o.typedAt} ms, before its page loaded again at ${b0} ms`);
  if (!(o.deniedBeforeRelease > 0)) problems.push("A's old page was never denied before its health reads were let through");
  if (o.oldPageAtRelease !== true) problems.push("A's page had loaded again before its health reads were let through");
  if (!(o.typedAt <= o.releasedAt)) problems.push(`A's health reads were let through at ${o.releasedAt} ms, before B typed at ${o.typedAt} ms`);
  if (a0 >= 0 && !(a0 >= o.releasedAt)) problems.push(`A's page loaded again at ${a0} ms, before its health reads were let through at ${o.releasedAt} ms`);
  if (a0 >= 0 && b0 >= 0 && !(b0 < a0)) problems.push(`A's page loaded again at ${a0} ms, not after B's at ${b0} ms`);
  if (o.offlineOnDiskAtRelease !== 0) problems.push(`A's offline marker was on disk ${o.offlineOnDiskAtRelease} times before A's page loaded again`);
  return problems;
}

/// The bad order, every time: once the proxy points at the new server, A's
/// old client may deliver nothing (a push on a socket cuts the socket before
/// it passes, a sync exchange is answered 503) until A's page has loaded
/// again, so its offline marker exists only in what the old page left behind.
/// B types its marker as soon as its own page has loaded again, without
/// waiting for anything to settle.
async function restartTypingAcrossReload(ctx, scope, _dir, out) {
  const setup = await restartSetup(ctx, scope, out);
  const { proxy, a, b, doc, file, markers, client, downFrom, secondUrl } = setup;
  let aReloaded = false;
  const ws = proxy.armFrame({
    id: "deny-old-client-push", path: doc, direction: C2S, type: "push", action: "disconnect", when: "before",
    count: Infinity, deadlineMs: 600_000,
    match: (frame) => !aReloaded && Array.isArray(frame?.updates) && frame.updates.some((u) => u?.clientID === client),
  });
  const sync = proxy.armHttp({
    id: "deny-old-client-sync", path: doc, route: "sync", action: "respond", status: 503, json: { error: "unavailable" },
    count: Infinity, deadlineMs: 600_000,
    match: (body) => !aReloaded && body?.client === client,
  });
  const reloaded = { a: await markDocument(a.page), b: await markDocument(b.page) };
  // A's page loads again when `/api/health` names a new server instance.
  // Its health reads are kept from the server until A's old page has tried
  // to deliver its offline marker (and been denied), so that page always
  // tries first.
  const heldHealth = [];
  let healthGate = true;
  await a.page.setRequestInterception(true);
  a.page.on("request", (request) => {
    if (request.isInterceptResolutionHandled()) return;
    let path = "";
    try { path = new URL(request.url()).pathname; } catch {}
    if (healthGate && path.endsWith("/api/health")) { heldHealth.push(request); return; }
    request.continue().catch(() => {});
  });
  scope.releaseHealth = () => {
    healthGate = false;
    for (const request of heldHealth.splice(0)) request.continue().catch(() => {});
  };
  const loads = { a: [], b: [] };
  a.page.on("domcontentloaded", () => loads.a.push(Date.now()));
  b.page.on("domcontentloaded", () => loads.b.push(Date.now()));
  const retargetAt = Date.now();
  proxy.retarget(originOf(secondUrl));
  const downTo = proxy.trace().at(-1)?.seq ?? 0;
  const order = {};
  order.reloadB = await until("B's page loading again with the file", 30_000,
    async () => (await reloaded.b()) && countIn(await readEditor(b.page, doc), markers[0].trim()) === 1)
    .then(() => true, (error) => { order.reloadBError = error.message.slice(0, 300); return false; });
  out.reloadB = order.reloadB;
  out.reloadBAt = Date.now() - retargetAt;
  check(order.reloadB === true, `B's page did not load again with the file within 30 s, so its marker would go into the old page: ${order.reloadBError}`);
  const shown = await readEditor(b.page, doc);
  check(typeof shown === "string", "B shows no editor of the file to type into");
  order.typedAt = Date.now() - retargetAt;
  await insertAt(b.page, doc, 5, markers[2]);
  await until("the marker typed after the restart in B's editor", 10_000,
    async () => countIn(await readEditor(b.page, doc), markers[2].trim()) === 1, async () => ({ editor: await readEditor(b.page, doc) }));
  await until("A's old page trying to deliver its offline marker", 30_000, () => ws.hits + sync.hits > 0,
    () => ({ ws: ws.hits, sync: sync.hits, healthHeld: heldHealth.length }));
  out.deniedBeforeHealth = ws.hits + sync.hits;
  out.oldPageAtRelease = !(await reloaded.a());
  out.healthHeld = heldHealth.length;
  out.offlineOnDiskAtRelease = countIn(diskText(file), markers[1].trim());
  Object.assign(order, { deniedBeforeRelease: out.deniedBeforeHealth, oldPageAtRelease: out.oldPageAtRelease, offlineOnDiskAtRelease: out.offlineOnDiskAtRelease });
  order.releasedAt = Date.now() - retargetAt;
  scope.releaseHealth();
  order.reloadA = await until("A's page loading again", 30_000, () => reloaded.a())
    .then(() => true, (error) => { order.reloadAError = error.message.slice(0, 300); return false; });
  out.reloadA = order.reloadA;
  out.reloadAAt = Date.now() - retargetAt;
  check(order.reloadA === true, `A's page did not load again within 30 s of its health reads being let through: ${order.reloadAError}`);
  aReloaded = true;
  ws.disable();
  sync.disable();
  out.denied = { ws: ws.hits, sync: sync.hits };
  // What A's page sent after the retarget, socket by socket.
  const wireOf = (w) => w.wire.sockets.map((x) => ({
    at: x.at - retargetAt, closed: x.closedAt === null ? null : x.closedAt - retargetAt, client: x.query.client, version: x.query.version ?? null,
    heard: w.wire.framesOf(x.id).filter((f) => f.direction === "received" && f.type !== "cursor").map((f) => f.type),
    pushed: w.wire.framesOf(x.id).filter((f) => f.type === "push").map((f) => entriesOf(f.frame)),
  }));
  // The pages' tabs may carry new ids: each page's one hub is followed.
  a.tabId = null;
  b.tabId = null;
  const text = await settledAlike([a, b], doc, file, "both pages and the disk settled alike after the restart");
  out.end = {
    a: markersOnce(await readEditor(a.page, doc), markers),
    b: markersOnce(await readEditor(b.page, doc), markers),
    disk: markersOnce(diskText(file), markers),
  };
  out.endText = text;
  out.loads = { a: loads.a.map((t) => t - retargetAt), b: loads.b.map((t) => t - retargetAt) };
  out.wireA = wireOf(a);
  out.wireB = wireOf(b);
  out.syncs = proxy.httpRecords().filter((r) => r.route === "sync").map((r) => ({ status: r.status, outcome: r.outcome, rule: r.rule }));
  for (const w of [a, b]) out[`prompts-${w.windowId}`] = await readPrompts(w.page);
  for (const w of [a, b]) await assertQuiet(w.page, w.windowId);
  order.loads = out.loads;
  out.order = { typedAt: order.typedAt, releasedAt: order.releasedAt, problems: reloadOrderProblems(order) };
  check(out.order.problems.length === 0, `the order was not the one the leg needs: ${out.order.problems.join("; ")}`);
  const where = JSON.stringify(out.end);
  check(out.end.a[1] === 1 && out.end.b[1] === 1 && out.end.disk[1] === 1,
    `the marker A typed while the server was down is not once everywhere after the page loaded again (counts [R1,R2,R3]): ${where}`);
  check([out.end.a, out.end.b, out.end.disk].every((c) => c.every((n) => n === 1)),
    `the markers are not each once everywhere (counts [R1,R2,R3]): ${where}`);
  out.putCount = proxy.putCount(doc);
  check(out.putCount === 0, `${out.putCount} PUT of the replica file`);
  cleanBeyondOutage(proxy, downFrom, downTo, ["deny-old-client-push", "deny-old-client-sync"], out);
  return "pass";
}

const LEGS = [
  ["lost-answer", lostAnswer],
  ["typing-offline", typingOffline],
  ["two-windows-two-browsers", twoWindows],
  ["restart-settled", restartSettled],
  ["restart-typing-across-reload", restartTypingAcrossReload],
];

export default {
  name: "replica-reattach",
  async run(ctx) {
    const selected = selectLegs("SMOKE_372_LEGS", LEGS.map(([name]) => name));
    const dir = `replica-372-${RUN}`;
    mkdirSync(join(ctx.workspaceDir, dir));
    const record = { legs: {} };
    const failed = [];
    try {
      for (const [name, leg] of LEGS) {
        if (!selected.includes(name)) continue;
        const out = {};
        record.legs[name] = out;
        const scope = legScope();
        try {
          await leg(ctx, scope, dir, out);
          out.status = "pass";
        } catch (error) {
          out.status = "fail";
          out.error = maskTokens(error.message).slice(0, 4_000);
          failed.push(name);
          for (const [i, page] of scope.pages.entries()) {
            if (page.isClosed()) continue;
            await ctx.shot(`372-${name}-failure-${i}`, page).catch(() => {});
            out[`hubs${i}`] = await readHubs(page).catch(() => null);
          }
          for (const [i, wire] of scope.wires.entries()) {
            writeFileSync(join(ctx.outDir, `372-${name}-wire-${i}.json`), maskTokens(JSON.stringify({ sockets: wire.sockets, frames: wire.frames })));
          }
          for (const [i, proxy] of scope.proxies.entries()) {
            const trace = proxy.dumpTrace();
            writeFileSync(join(ctx.outDir, `372-${name}-proxy-${i}.json`), trace);
            out[`trace${i}`] = JSON.parse(trace).slice(-120);
          }
        } finally {
          out.openAttempts = scope.pages.map((page) => openAttempts(page));
          scope.releaseHealth?.();
          await closeScope(scope);
          await scope.cleanup?.().catch(() => {});
        }
      }
      const details = JSON.parse(maskTokens(JSON.stringify(record)));
      if (failed.length) {
        const error = new Error(`legs failed: ${failed.map((name) => `${name}: ${record.legs[name].error}`).join(" | ")}`);
        error.smokeDetails = details;
        throw error;
      }
      return details;
    } finally {
      rmSync(join(ctx.workspaceDir, dir), { recursive: true, force: true });
    }
  },
};
