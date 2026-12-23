// A live (replica) tab that hears nothing from its server dials again on its
// own, falls back to the sync route when its sockets stay quiet, settles an
// unknown sync answer by an attach that carries no push, and dials at once
// when the page wakes from a freeze. Each leg runs over its own fault proxy
// (`lib/doc-hold-proxy.mjs`) and file, and times the page from the proxy's
// own trace.
//
// Engine: headless Chrome through puppeteer-core. It says nothing about
// WebKit.
//
// Silence: once the tab has attached, every frame the server sends on that
// socket is dropped. A marker typed with no Save starts the 4 s silence
// clock, and its push reaches the server. The page must retire that socket
// itself and dial a new one, under the same client id, 4 s after the push
// left: the new socket's dial must come 3,900 to 5,500 ms after the push
// reached the proxy (the clock starts at the edit, a few ms before the push
// arrives; the upper bound allows timer and dial latency in a loaded guest).
// The exact 3,999/4,000 ms boundary belongs to the pump's fake-clock tests.
// The new attach settles the marker by its echo: once in the editor and on
// disk.
//
// Sync fallback: the tab's socket is cut on its own caret frame, so no push
// is in doubt, and every socket it dials from then until its first sync
// request hears nothing. A marker typed meanwhile is owed. The page must
// dial again after each quiet 4 s, and only after two such silent redials in
// a row went quiet too send `POST /api/doc/sync`. Its requests carry the
// socket's client id; the first attaches only (no attachment is proven), and
// exactly one carries the marker's push, without a flush. A socket dialed
// after that is heard: its hello must come, and the next marker must go out
// as a socket push, with no sync request after that hello. Across the leg,
// no push (socket frame or sync body) starts while another is unanswered,
// read from the proxy trace in order.
//
// Unknown sync answer: the socket is cut on its caret frame and every socket
// dialed after is cut before its hello, so each failed open goes straight to
// the sync route. The first sync request that carries a push gets a 503 from
// the proxy, which the server never sees. The next sync request must attach
// only (no push), under the same client, and a later push must carry the same
// client and numbers as the refused one (resent, not renumbered). The marker
// lands once. Frames released late from an old socket cannot be shown here:
// the page closes an old socket before it attaches anew, and Chrome hands a
// page no message for a socket it closed nor an answer for a fetch it
// aborted, so the proxy has no way to deliver one. That leg is a named skip;
// the pump's generation guards are unit-tested.
//
// Wake: an idle attached tab is frozen with CDP `Page.setWebLifecycleState`
// for 3 s, then 5 s, then 8 s, and set active after each. A thaw is a
// suspended connection, so the page must attach again at once however short
// the freeze (`resume` in docSyncReplica.svelte.ts wakes every pump as
// suspended). Only that rule explains the dial after the 3 s freeze: the
// page's own frozen spell is under the 4 s silence clock, and with the 2 s
// probe tick no two wall-clock samples can be more than the 6 s wake gap
// apart (`web-shared/src/wake-gap.ts`), so neither timer can account for it.
// The 5 s freeze must read under 6 s in the page and the 8 s freeze over it,
// so the wall-clock path is covered too. Each freeze must show in the page as exactly one `freeze` and
// then one `resume` event, freeze inside the frozen spell and resume after
// the thaw was sent. After each, the page must retire its socket and dial a
// new one under the same client between 0 and 1,000 ms after the thaw (the
// socket retry's first backoff, so the dial cannot be one waiting out a
// backoff), after its own `resume`; and no socket may be dialed while frozen.
// The thaw is timed on the proxy's clock: the leg reads that clock's origin
// off the trace entry of its first rule. A marker then lands once over the
// new socket.
//
// Every leg forbids a PUT of its file, ends with `verifyArms()` and
// `assertClean()`, and reads, over the page's whole history, no prompt and
// no banner.
//
// `SMOKE_373_LEGS=<name,...>` (silence, fallback, unknown, wake) runs only
// the named legs; an empty selection or an unknown name fails the check.

import { mkdirSync, rmSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { performance } from "node:perf_hooks";
import { startDocHoldProxy } from "../lib/doc-hold-proxy.mjs";
import { openFileTab, showFiles } from "../lib/files.mjs";
import { check, readFileTab, until } from "../lib/hybrid-nav-files.mjs";
import {
  assertNoPrompt, countIn, diskText, entriesOf, focusAt, hubOf, insertAt, openReplicaPage, proxiedUrl, readEditor, readHubs, selectLegs,
} from "../lib/replica-e2e.mjs";
import { maskTokens } from "../lib/token-mask.mjs";

const RUN = Date.now().toString(36);
const C2S = "client->server";
const S2C = "server->client";
// From state/replica/pump.ts.
const SILENCE_MS = 4000;
const WS_RETRY_MIN_MS = 1000;
// From web-shared/src/wake-gap.ts: a wall-clock gap over this is a wake.
const WAKE_GAP_MS = 6000;
// Under the silence clock, between it and the wake gap, and past the gap.
const FREEZES_MS = [3_000, 5_000, 8_000];
const SILENCE_BAND = [SILENCE_MS - 100, SILENCE_MS + 1500];
const PUSH_ANSWERS = new Set(["push-ok", "push-stale", "push-failed"]);
const SOCKET_ENDS = new Set(["close", "disconnect", "retire", "refused"]);
const ARM_DEADLINE = 180_000;

const skip = (label, reason) => ({ skipped: label, reason });

/// Every `POST /api/doc/sync` the page sent for `path`, in order, read from
/// its JSON body: client, the push's `{client, seq}` entries or null, flush.
function recordSyncs(page, path) {
  const syncs = [];
  page.on("request", (request) => {
    if (request.method() !== "POST") return;
    let url;
    try { url = new URL(request.url()); } catch { return; }
    if (!url.pathname.endsWith("/api/doc/sync")) return;
    let body = null;
    try { body = JSON.parse(request.postData() ?? ""); } catch { /* recorded as unreadable */ }
    if (body?.path !== path) return;
    syncs.push({
      at: Date.now(), client: body?.client ?? null, push: body?.push ? entriesOf(body.push) : null,
      flush: body?.flush === true, snapshot: body?.snapshot === 1, version: body?.version ?? null,
    });
  });
  return syncs;
}

/// The proxy's record of each socket of `path`, in dial order.
function socketsOf(trace, path) {
  return trace.filter((e) => e.event === "connection" && e.path === path)
    .map((e) => ({ connection: e.connection, pathConnection: e.pathConnection, t: e.t, seq: e.seq }));
}

/// Pushes as the proxy saw them, socket frames and sync bodies alike, each
/// from its arrival to its answer or the end of what carried it. Sync
/// requests are paired with the page's bodies in order.
function pushIntervals(trace, path, syncs) {
  const out = [];
  const requests = trace.filter((e) => e.event === "http" && e.route === "sync" && e.path === path);
  requests.forEach((h, i) => {
    if (!syncs[i]?.push?.length) return;
    const done = trace.find((e) => e.event === "http-done" && e.request === h.request);
    out.push({ via: "sync", request: h.request, start: h.seq, end: done?.seq ?? Infinity, entries: syncs[i].push });
  });
  for (const f of trace.filter((e) => e.event === "frame" && e.path === path && e.direction === C2S && e.type === "push")) {
    const end = trace.find((e) => e.seq > f.seq && e.connection === f.connection &&
      ((e.event === "forward" && e.direction === S2C && PUSH_ANSWERS.has(e.type)) || SOCKET_ENDS.has(e.event)));
    out.push({ via: "ws", connection: f.connection, start: f.seq, end: end?.seq ?? Infinity });
  }
  out.sort((a, b) => a.start - b.start);
  const overlaps = [];
  for (let i = 1; i < out.length; i += 1) if (out[i].start < out[i - 1].end) overlaps.push([out[i - 1], out[i]]);
  return { pushes: out, overlaps };
}

/// The tab's editor, strip and hub (when the page has one) after a marker:
/// settled means the editor and disk hold `want`, the strip shows no unsaved
/// dot, and a hub, which a replica page must have, holds `want` with an empty
/// queue and reads saved.
async function settle(leg, want, label) {
  const read = async () => {
    const tab = await readFileTab(leg.page, leg.doc);
    const hub = hubOf(await readHubs(leg.page), leg.tabId);
    return { doc: tab.doc ?? null, dirty: tab.dirty ?? null, disk: diskText(leg.file), hub: hub && { text: hub.text, queue: hub.queue, status: hub.pump?.reading?.status ?? null } };
  };
  return until(label, 40_000, async () => {
    const r = await read();
    return r.doc === want && r.disk === want && r.dirty === false && r.hub?.text === want && r.hub.queue.length === 0 && r.hub.status === "saved" ? r : null;
  }, async () => ({ want, ...(await read()) }));
}

async function startLeg(ctx, legs, name, dir) {
  const proxy = await startDocHoldProxy({ targetUrl: new URL(ctx.serverUrl).origin + "/" });
  const leg = { name, proxy, record: {} };
  legs.push(leg);
  leg.doc = `${dir}/${name}-${RUN}.md`;
  leg.file = join(ctx.workspaceDir, leg.doc);
  leg.seed = `${name} head ${RUN}\nsecond line ${RUN}\n\ntail ${RUN}\n`;
  writeFileSync(leg.file, leg.seed);
  // The forbid rule's trace entry is written inside this call: its `t` fixes
  // the proxy clock's origin on this process's clock, so `now()` reads the
  // proxy's clock to within the call's duration.
  const before = performance.now();
  proxy.forbid({ id: "no-put", method: "PUT", route: "fs", path: leg.doc });
  const after = performance.now();
  const mark = proxy.trace().find((e) => e.event === "forbid" && e.rule === "no-put");
  const origin = (before + after) / 2 - mark.t;
  leg.now = () => performance.now() - origin;
  leg.record.proxyClockErrorMs = Number(((after - before) / 2 + 0.0005).toFixed(4));
  const { page, wire } = await openReplicaPage(ctx.browser, proxiedUrl(ctx.serverUrl, proxy.url, `replica-373-${name}-${RUN}`));
  Object.assign(leg, { page, wire, syncs: recordSyncs(page, leg.doc) });
  await showFiles(page);
  await openFileTab(page, leg.doc);
  await until(`${leg.doc} in its editor`, 30_000, async () => (await readEditor(page, leg.doc)) === leg.seed, () => readFileTab(page, leg.doc));
  await proxy.waitFor((e) => e.event === "forward" && e.path === leg.doc && e.direction === S2C && e.type === "hello", 15_000)
    .catch(() => { throw new Error(`${name}: the tab attached no document socket through the proxy`); });
  // No hub is a classic page: recorded here, asserted where the leg settles.
  const hub = ((await readHubs(page)) ?? []).find((h) => h.text === leg.seed) ?? null;
  leg.tabId = hub?.tabId ?? null;
  leg.client = wire.socketsFor(leg.doc)[0]?.query.client ?? null;
  leg.record.client = leg.client ? "present" : null;
  leg.record.replica = hub !== null;
  // The first answer settles the tab before anything is armed.
  await until(`${name}: the tab saved after its load`, 20_000, async () => {
    const tab = await readFileTab(page, leg.doc);
    return tab.dirty === false && (await readEditor(page, leg.doc)) === leg.seed;
  });
  return leg;
}

/// Cut the tab's first socket on its next caret frame: nothing is pushed, so
/// nothing is in doubt when the page next attaches.
async function cutOnCaret(leg) {
  const id = `${leg.name}-cut-on-caret`;
  leg.proxy.armFrame({ id, path: leg.doc, direction: C2S, type: "cursor", connection: 1, action: "disconnect", deadlineMs: ARM_DEADLINE });
  await focusAt(leg.page, leg.doc, 2);
  const cut = await leg.proxy.waitFor((e) => e.event === "disconnect" && e.rule === id, 10_000)
    .catch(() => { throw new Error(`${leg.name}: the tab sent no caret frame to cut its socket on`); });
  leg.record.cutAt = cut.t;
}

function editAfter(seed, marker) {
  const [head, ...rest] = seed.split("\n");
  return [head + marker, ...rest].join("\n");
}

/// No prompt and no banner of any kind over the page's whole history: no leg
/// here has anything to ask or report.
async function assertQuiet(page, label) {
  const seen = await assertNoPrompt(page, label);
  check(seen.banners.length === 0, `${label}: the page showed a banner: ${JSON.stringify(seen.banners)}`);
  return seen;
}

async function finishLeg(leg) {
  leg.record.putCount = leg.proxy.putCount(leg.doc);
  leg.record.arms = leg.proxy.verifyArms();
  leg.proxy.assertClean();
  leg.record.prompts = await assertQuiet(leg.page, leg.name);
  check(leg.record.putCount === 0, `${leg.name}: ${leg.record.putCount} PUT of the replica file`);
  // A passed leg leaves nothing open behind it for the next.
  await leg.page.close().catch(() => {});
  await leg.proxy.close();
}

// ---- legs ----

async function silenceLeg(ctx, legs, dir) {
  const leg = await startLeg(ctx, legs, "silence", dir);
  const { proxy, doc, record } = leg;
  proxy.armFrame({ id: "mute-first-socket", path: doc, direction: S2C, connection: 1, action: "drop", count: Infinity, deadlineMs: ARM_DEADLINE });
  const marker = ` S${RUN}s`;
  const want = editAfter(leg.seed, marker);
  await insertAt(leg.page, doc, 1, marker);
  const push = await proxy.waitFor((e) => e.event === "frame" && e.path === doc && e.direction === C2S && e.type === "push", 10_000)
    .catch(() => { throw new Error("silence: the marker's push never reached the proxy"); });
  const dial = await proxy.waitFor((e) => e.event === "connection" && e.path === doc && e.pathConnection === 2, SILENCE_BAND[1] + 5_000)
    .catch(() => { throw new Error(`silence: no second socket within ${SILENCE_BAND[1] + 5_000} ms of the push`); });
  // The proxy hears the close handshake end a moment after the page sent it.
  const close = await proxy.waitFor((e) => e.event === "close" && e.connection === push.connection, 2_000).catch(() => null);
  const trace = proxy.trace();
  const delivered = trace.filter((e) => e.event === "forward" && e.connection === push.connection && e.direction === S2C && e.seq > push.seq);
  record.window = { pushAt: push.t, dialAt: dial.t, ms: Number((dial.t - push.t).toFixed(1)), band: SILENCE_BAND, closedBy: close?.side ?? null, closeAt: close?.t ?? null };
  check(delivered.length === 0, `silence: the muted socket delivered ${delivered.length} frame(s) to the page`);
  check(record.window.ms >= SILENCE_BAND[0] && record.window.ms <= SILENCE_BAND[1],
    `silence: the redial came ${record.window.ms} ms after the push, outside ${SILENCE_BAND.join("..")} ms`);
  check(close?.side === "client" && Math.abs(close.t - dial.t) <= 1000, `silence: the page did not retire the quiet socket as it dialed again: ${JSON.stringify(close ?? null)}`);
  const sockets = await until("silence: the page's record of its second socket", 5_000, () => leg.wire.socketsFor(doc).length >= 2 && leg.wire.socketsFor(doc));
  check(sockets[1].query.client === leg.client, `silence: the redial named another client: ${JSON.stringify(sockets.map((s) => s.query.client === leg.client))}`);
  check(leg.syncs.length === 0, `silence: the page sent ${leg.syncs.length} sync request(s) before its socket answered`);
  record.settled = await settle(leg, want, "silence: the marker settled after the redial");
  check(leg.tabId !== null, "silence: the file did not load as a replica (no hub)");
  record.once = { editor: countIn(record.settled.doc, marker.trim()), disk: countIn(diskText(leg.file), marker.trim()) };
  check(record.once.editor === 1 && record.once.disk === 1, `silence: the marker is in the editor ${record.once.editor} and on disk ${record.once.disk} times`);
  await finishLeg(leg);
}

async function fallbackLeg(ctx, legs, dir) {
  const leg = await startLeg(ctx, legs, "fallback", dir);
  const { proxy, doc, record } = leg;
  // Every socket dialed after the cut and before the first sync request hears nothing.
  const muted = new Map();
  proxy.armFrame({
    id: "mute-redials", path: doc, direction: S2C, action: "drop", count: Infinity, deadlineMs: ARM_DEADLINE,
    match: (_frame, meta) => {
      if (meta.pathConnection < 2) return false;
      if (!muted.has(meta.connection)) {
        const trace = proxy.trace();
        const dialed = trace.find((e) => e.event === "connection" && e.connection === meta.connection);
        const sync = trace.find((e) => e.event === "http" && e.route === "sync" && e.path === doc);
        muted.set(meta.connection, !sync || dialed.seq < sync.seq);
      }
      return muted.get(meta.connection);
    },
  });
  await cutOnCaret(leg);
  const first = ` F${RUN}f`;
  const withFirst = editAfter(leg.seed, first);
  await insertAt(leg.page, doc, 1, first);
  // Cut, a backoff dial and three quiet 4 s spells, then two sync exchanges.
  const deadline = 3 * SILENCE_BAND[1] + 15_000;
  await until("fallback: two sync requests answered", deadline,
    () => proxy.trace().filter((e) => e.event === "http-done" && e.route === "sync" && e.path === doc).length >= 2,
    () => ({ syncs: leg.syncs, sockets: socketsOf(proxy.trace(), doc) }));
  const back = await until("fallback: a socket heard again after the sync route", 30_000, () => {
    const trace = proxy.trace();
    const sync = trace.find((e) => e.event === "http" && e.route === "sync" && e.path === doc);
    const later = socketsOf(trace, doc).find((s) => s.seq > sync.seq);
    return later && trace.find((e) => e.event === "forward" && e.connection === later.connection && e.direction === S2C && e.type === "hello");
  });
  record.settledFirst = await settle(leg, withFirst, "fallback: the first marker settled through the sync route");
  check(leg.tabId !== null, "fallback: the file did not load as a replica (no hub)");

  const trace = proxy.trace();
  const firstSync = trace.find((e) => e.event === "http" && e.route === "sync" && e.path === doc);
  const sockets = socketsOf(trace, doc);
  const quiet = sockets.filter((s) => s.pathConnection >= 2 && s.seq < firstSync.seq);
  // A silent redial: the page closed the socket before it and dialed this one at once.
  const silentRedials = quiet.slice(1).map((s, i) => {
    const prev = quiet[i];
    const close = trace.find((e) => e.event === "close" && e.connection === prev.connection && e.side === "client");
    return { pathConnection: s.pathConnection, afterPrevMs: Number((s.t - prev.t).toFixed(1)), closedByPage: !!close && Math.abs(s.t - close.t) <= 1000 };
  });
  const lastQuiet = quiet[quiet.length - 1];
  record.quiet = { sockets: quiet.length, silentRedials, syncAfterLastQuietMs: lastQuiet ? Number((firstSync.t - lastQuiet.t).toFixed(1)) : null };
  record.syncs = leg.syncs.map(({ client, push, flush, snapshot }) => ({ sameClient: client === leg.client, push, flush, snapshot }));
  check(silentRedials.length >= 2, `fallback: the sync route came after ${silentRedials.length} silent redial(s), not two: ${JSON.stringify(record.quiet)}`);
  for (const r of silentRedials.slice(-2)) {
    check(r.closedByPage, `fallback: socket ${r.pathConnection} was not a redial after the page retired a quiet socket: ${JSON.stringify(record.quiet)}`);
  }
  // The first quiet socket is the cut's backoff dial, which the silence clock
  // (started by the typing) does not wait for; the spells after it are whole.
  const lastRedial = silentRedials[silentRedials.length - 1];
  check(lastRedial.afterPrevMs >= SILENCE_BAND[0] && lastRedial.afterPrevMs <= SILENCE_BAND[1],
    `fallback: socket ${lastRedial.pathConnection} came ${lastRedial.afterPrevMs} ms after the last, outside ${SILENCE_BAND.join("..")}`);
  check(record.quiet.syncAfterLastQuietMs >= SILENCE_BAND[0] && record.quiet.syncAfterLastQuietMs <= SILENCE_BAND[1],
    `fallback: the first sync came ${record.quiet.syncAfterLastQuietMs} ms after the last quiet socket, outside ${SILENCE_BAND.join("..")}`);
  check(leg.syncs.length >= 2 && leg.syncs.every((s) => s.client === leg.client), `fallback: a sync request named another client: ${JSON.stringify(record.syncs)}`);
  check(leg.syncs[0].push === null, `fallback: the first sync request carried a push with no proven attachment: ${JSON.stringify(record.syncs[0])}`);
  const carrying = leg.syncs.filter((s) => s.push !== null);
  check(carrying.length === 1, `fallback: ${carrying.length} sync requests carried a push: ${JSON.stringify(record.syncs)}`);
  check(carrying[0].flush === false, "fallback: the sync push asked for a flush with no Save");
  check(carrying[0].push.every((e) => e.client === leg.client), "fallback: the sync push carried another client's entries");

  // Back on the socket: the next marker goes out as a socket push.
  const syncsBefore = leg.syncs.length;
  const helloSeq = back.seq;
  const second = ` G${RUN}g`;
  const withBoth = editAfter(withFirst, second);
  await insertAt(leg.page, doc, 1, second);
  record.settledSecond = await settle(leg, withBoth, "fallback: the second marker settled on the socket");
  const after = proxy.trace();
  const wsPush = after.find((e) => e.event === "frame" && e.direction === C2S && e.type === "push" && e.connection === back.connection && e.seq > helloSeq);
  const syncsAfter = after.filter((e) => e.event === "http" && e.route === "sync" && e.path === doc && e.seq > helloSeq).length;
  record.back = { pushedOnSocket: !!wsPush, syncsAfterHello: syncsAfter, syncsTotal: leg.syncs.length };
  check(wsPush, "fallback: the marker typed after the socket came back was not pushed on that socket");
  check(syncsAfter === 0 && leg.syncs.length === syncsBefore, `fallback: ${syncsAfter} sync request(s) after the socket's hello`);
  const { pushes, overlaps } = pushIntervals(after, doc, leg.syncs);
  record.pushes = pushes.map(({ via, start, end }) => ({ via, start, end: Number.isFinite(end) ? end : null }));
  check(overlaps.length === 0, `fallback: two pushes were outstanding at once: ${JSON.stringify(overlaps)}`);
  const disk = diskText(leg.file);
  record.once = [countIn(disk, first.trim()), countIn(disk, second.trim())];
  check(record.once.join() === "1,1", `fallback: the markers are on disk ${record.once.join()} times`);
  await finishLeg(leg);
}

async function unknownAnswerLeg(ctx, legs, dir) {
  const leg = await startLeg(ctx, legs, "unknown", dir);
  const { proxy, doc, record } = leg;
  let socketsBack = false;
  proxy.armFrame({
    id: "fail-opens", path: doc, direction: S2C, type: "hello", action: "disconnect", count: Infinity, deadlineMs: ARM_DEADLINE,
    match: (_frame, meta) => meta.pathConnection >= 2 && !socketsBack,
  });
  const refused = proxy.armHttp({
    id: "sync-503", path: doc, route: "sync", action: "respond", status: 503, json: { error: "unavailable" }, count: 1, deadlineMs: ARM_DEADLINE,
    match: (body) => body?.push != null,
  });
  await cutOnCaret(leg);
  const marker = ` U${RUN}u`;
  const want = editAfter(leg.seed, marker);
  await insertAt(leg.page, doc, 1, marker);
  await refused.waitForHit(1, 30_000).catch(() => { throw new Error(`unknown: no sync request carried the push: ${JSON.stringify(leg.syncs)}`); });
  // A later push carrying the same numbers was answered: the socket may come back.
  await until("unknown: the refused push resent and answered", 40_000, () => {
    const sync = proxy.httpRecords().filter((r) => r.route === "sync" && r.path === doc);
    return sync.some((r, i) => r.status === 200 && r.outcome === "forwarded" && leg.syncs[i]?.push);
  }, () => ({ syncs: leg.syncs, http: proxy.httpRecords() }));
  socketsBack = true;
  record.settled = await settle(leg, want, "unknown: the marker settled after the 503");
  check(leg.tabId !== null, "unknown: the file did not load as a replica (no hub)");
  const http = proxy.httpRecords().filter((r) => r.route === "sync" && r.path === doc);
  check(http.length === leg.syncs.length, `unknown: the proxy saw ${http.length} sync requests and the page sent ${leg.syncs.length}`);
  record.syncs = http.map((r, i) => ({ status: r.status, outcome: r.outcome, push: leg.syncs[i].push, flush: leg.syncs[i].flush, sameClient: leg.syncs[i].client === leg.client }));
  const at = http.findIndex((r) => r.rule === "sync-503");
  check(at >= 0 && http[at].status === 503, `unknown: no sync request was answered 503: ${JSON.stringify(record.syncs)}`);
  const refusedPush = leg.syncs[at].push;
  const next = leg.syncs[at + 1];
  check(next !== undefined, "unknown: no sync request followed the 503");
  check(next.push === null, `unknown: the sync request after the 503 carried a push: ${JSON.stringify(next)}`);
  check(next.client === leg.client, "unknown: the sync request after the 503 named another client");
  const wsPushes = leg.wire.sent(doc, "push").map((f) => entriesOf(f.frame));
  const resent = [...leg.syncs.slice(at + 1).filter((s) => s.push).map((s) => s.push), ...wsPushes]
    .find((entries) => JSON.stringify(entries) === JSON.stringify(refusedPush));
  record.refusedPush = refusedPush;
  check(resent, `unknown: no later push carried the refused entries unchanged: ${JSON.stringify({ refusedPush, syncs: record.syncs, wsPushes })}`);
  const { pushes, overlaps } = pushIntervals(proxy.trace(), doc, leg.syncs);
  record.pushes = pushes.map(({ via, start, end }) => ({ via, start, end: Number.isFinite(end) ? end : null }));
  check(overlaps.length === 0, `unknown: two pushes were outstanding at once: ${JSON.stringify(overlaps)}`);
  record.once = { editor: countIn(record.settled.doc, marker.trim()), disk: countIn(diskText(leg.file), marker.trim()) };
  check(record.once.editor === 1 && record.once.disk === 1, `unknown: the marker is in the editor ${record.once.editor} and on disk ${record.once.disk} times`);
  record.lateFrames = skip("late-frames-from-an-old-socket",
    "Chrome dispatches no message on a socket the page closed and no answer to a fetch it aborted, and the page closes the old socket before it attaches anew, so no proxy release can reach it; the generation guards are pump unit tests");
  await finishLeg(leg);
}

async function wakeLeg(ctx, legs, dir) {
  const leg = await startLeg(ctx, legs, "wake", dir);
  const { proxy, doc, record } = leg;
  const cdp = await leg.page.createCDPSession();
  // The page's own account of each freeze: its lifecycle events, by wall clock.
  await leg.page.evaluate(() => {
    const seen = [];
    window.__smoke373Life = seen;
    for (const name of ["freeze", "resume"]) document.addEventListener(name, () => seen.push({ name, at: Date.now() }));
  });
  const spells = [];
  record.freezes = [];
  try {
    for (const frozenMs of FREEZES_MS) {
      await leg.page.bringToFront();
      const before = socketsOf(proxy.trace(), doc);
      const live = before[before.length - 1];
      const frozenWall = Date.now();
      const frozenAt = leg.now();
      await cdp.send("Page.setWebLifecycleState", { state: "frozen" });
      await new Promise((resolve) => setTimeout(resolve, frozenMs));
      const thawWall = Date.now();
      const thawAt = leg.now();
      await cdp.send("Page.setWebLifecycleState", { state: "active" });
      const dial = await proxy.waitFor((e) => e.event === "connection" && e.path === doc && e.connection > live.connection, 10_000).catch(() => null);
      // The socket this freeze retired: one closed earlier cannot count.
      const close = await proxy.waitFor((e) => e.event === "close" && e.connection === live.connection && e.side === "client" && e.t > frozenAt, 2_000).catch(() => null);
      const trace = proxy.trace();
      const sockets = dial ? await until("wake: the page's record of its new socket", 5_000,
        () => leg.wire.socketsFor(doc).length > before.length && leg.wire.socketsFor(doc)) : [];
      spells.push({ frozenMs, frozenWall, thawWall, dialWall: sockets.length ? sockets[sockets.length - 1].at : null });
      record.freezes.push({
        frozenMs,
        thawToDialMs: dial ? Number((dial.t - thawAt).toFixed(1)) : null,
        thawToCloseMs: close ? Number((close.t - thawAt).toFixed(1)) : null,
        closeCode: close?.code ?? null,
        dialsWhileFrozen: socketsOf(trace, doc).filter((s) => s.t > frozenAt && s.t < thawAt).length,
        sameClient: sockets.length ? sockets[sockets.length - 1].query.client === leg.client : null,
      });
      if (dial) await proxy.waitFor((e) => e.event === "forward" && e.connection === dial.connection && e.direction === S2C && e.type === "hello", 10_000);
    }
  } finally {
    await cdp.send("Page.setWebLifecycleState", { state: "active" }).catch(() => {});
    await cdp.detach().catch(() => {});
  }
  const life = await leg.page.evaluate(() => window.__smoke373Life);
  record.lifecycle = life.map((e) => e.name);
  // Each freeze's own events: those from its freeze call up to the next one.
  spells.forEach((spell, i) => {
    const events = life.filter((e) => e.at >= spell.frozenWall && (i + 1 === spells.length || e.at < spells[i + 1].frozenWall));
    const freeze = events[0]?.name === "freeze" ? events[0] : null;
    const resume = events[1]?.name === "resume" ? events[1] : null;
    Object.assign(record.freezes[i], {
      events: events.map((e) => e.name),
      freezeAfterCallMs: freeze ? freeze.at - spell.frozenWall : null,
      freezeBeforeThawMs: freeze ? spell.thawWall - freeze.at : null,
      resumeAfterThawMs: resume ? resume.at - spell.thawWall : null,
      pageFrozenMs: freeze && resume ? resume.at - freeze.at : null,
      resumeToDialMs: resume && spell.dialWall !== null ? spell.dialWall - resume.at : null,
    });
  });
  check(record.lifecycle.length === 2 * FREEZES_MS.length,
    `wake: the page heard ${JSON.stringify(record.lifecycle)}, not one freeze and one resume per freeze`);
  for (const f of record.freezes) {
    const at = `after a ${f.frozenMs} ms freeze`;
    check(f.events.join() === "freeze,resume", `wake: the page heard ${JSON.stringify(f.events)} for the ${f.frozenMs} ms freeze`);
    check(f.freezeAfterCallMs >= 0 && f.freezeBeforeThawMs >= 0 && f.resumeAfterThawMs >= 0,
      `wake: the ${f.frozenMs} ms freeze's events fall outside its spell: ${JSON.stringify(f)}`);
    check(f.thawToDialMs !== null, `wake: no socket dialed within 10 s ${at}`);
    check(f.dialsWhileFrozen === 0, `wake: ${f.dialsWhileFrozen} socket(s) dialed while frozen`);
    check(f.thawToCloseMs !== null, `wake: the old socket was not closed ${at}`);
    check(f.sameClient === true, `wake: the redial ${at} named another client`);
  }
  // What each spell covers, as the page itself timed it.
  const [short, middle, long] = record.freezes;
  check(short.pageFrozenMs < SILENCE_MS, `wake: the page read the ${short.frozenMs} ms freeze as ${short.pageFrozenMs} ms, not under ${SILENCE_MS} ms`);
  check(middle.pageFrozenMs < WAKE_GAP_MS, `wake: the page read the ${middle.frozenMs} ms freeze as ${middle.pageFrozenMs} ms, not under ${WAKE_GAP_MS} ms`);
  check(long.pageFrozenMs > WAKE_GAP_MS, `wake: the page read the ${long.frozenMs} ms freeze as ${long.pageFrozenMs} ms, not over ${WAKE_GAP_MS} ms`);
  for (const f of record.freezes) {
    check(f.thawToDialMs >= 0 && f.resumeToDialMs >= 0,
      `wake: the redial after the ${f.frozenMs} ms freeze came before its thaw or the page's resume: ${JSON.stringify(f)}`);
    check(f.thawToDialMs < WS_RETRY_MIN_MS,
      `wake: the redial came ${f.thawToDialMs} ms after a ${f.frozenMs} ms freeze ended, not before the first backoff (${WS_RETRY_MIN_MS} ms): ${JSON.stringify(record.freezes)}`);
  }
  const marker = ` W${RUN}w`;
  const want = editAfter(leg.seed, marker);
  await insertAt(leg.page, doc, 1, marker);
  record.settled = await settle(leg, want, "wake: the marker settled after the wakes");
  check(leg.tabId !== null, "wake: the file did not load as a replica (no hub)");
  record.once = { editor: countIn(record.settled.doc, marker.trim()), disk: countIn(diskText(leg.file), marker.trim()) };
  check(record.once.editor === 1 && record.once.disk === 1, `wake: the marker is in the editor ${record.once.editor} and on disk ${record.once.disk} times`);
  await finishLeg(leg);
}

const LEGS = { silence: silenceLeg, fallback: fallbackLeg, unknown: unknownAnswerLeg, wake: wakeLeg };

export default {
  name: "replica-redial",
  async run(ctx) {
    const selected = selectLegs("SMOKE_373_LEGS", Object.keys(LEGS));
    const dir = `replica-373-${RUN}`;
    mkdirSync(join(ctx.workspaceDir, dir));
    const legs = [];
    const record = { legs: {}, gaps: [skip("exact-silence-boundary", "the 3,999/4,000 ms boundary needs a fake clock: pump.silence unit tests")] };
    try {
      for (const [name, run] of Object.entries(LEGS)) {
        if (!selected.includes(name)) continue;
        try {
          await run(ctx, legs, dir);
        } finally {
          const leg = legs.find((l) => l.name === name);
          if (leg) record.legs[name] = leg.record;
        }
      }
      if (record.legs.unknown?.lateFrames) record.gaps.push(record.legs.unknown.lateFrames);
      return JSON.parse(maskTokens(JSON.stringify(record)));
    } catch (error) {
      const failed = legs[legs.length - 1];
      if (failed) {
        record.failedLeg = failed.name;
        record.trace = JSON.parse(failed.proxy.dumpTrace()).slice(-300);
        record.syncs = failed.syncs;
        record.wire = failed.wire?.frames.slice(-80).map(({ socket, direction, type, at }) => ({ socket, direction, type, at }));
        if (failed.page && !failed.page.isClosed()) await ctx.shot(`373-${failed.name}-failure`, failed.page).catch(() => {});
      }
      error.smokeDetails = JSON.parse(maskTokens(JSON.stringify(record)));
      throw error;
    } finally {
      for (const leg of legs) {
        if (leg.page && !leg.page.isClosed()) await leg.page.close().catch(() => {});
        await leg.proxy.close().catch(() => {});
      }
      rmSync(join(ctx.workspaceDir, dir), { recursive: true, force: true });
    }
  },
};
