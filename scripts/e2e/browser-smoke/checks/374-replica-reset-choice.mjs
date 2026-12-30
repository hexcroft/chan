// A live (replica) tab whose edit the server never took, while the file moved
// on under it, asks which text to keep: the question shows, the tab's text
// stays editable and nothing is pushed while it asks, and each answer does
// exactly what it names, keeping the text it drops on this device.
//
// Engine: headless Chrome through puppeteer-core. It says nothing about
// WebKit.
//
// Page A opens the file through a fault proxy (`lib/doc-hold-proxy.mjs`);
// the check's own page, on the server's origin, is peer page B (its storage
// is its own). A resume rebases typed edits over a peer's without asking, so
// a question needs a reset: the server answers A's reattach with a snapshot
// only once its log no longer reaches A's base, which an update over the
// log's byte cap (256 KiB) forces. So, with every frame the server sends A's
// socket dropped:
//
// - same line: B, in one edit, appends its marker to the first line and
//   about 300 KB of new lines at the end;
// - mostly replaced: the file (4,000 short rows) is rewritten on disk with
//   its last three quarters replaced by about 330 KB of new rows, which the
//   server takes in as one update.
//
// Once B holds the new text, A types its marker on the first line; the
// proxy drops that push. A's quiet socket is retired after 4 s and the
// reattach is answered by a snapshot. A must then ask: the hub probe's
// `question` names `conflict` (same line) or `mostly-replaced`, the tab
// shows the question banner with Keep my edits and Use the current text and
// the other side's text exactly as B holds it, and the tab text is A's. A
// second marker typed while asking must land in the tab text, the queue
// must stay empty, and no push may leave A while it asks: no socket `push`
// frame and no `POST /api/doc/sync` carrying one (the page's own record of
// each sync body, checked against the proxy's count of sync requests). That
// window opens when the proxy drops A's marker push, before the silence
// redial whose reset opens the question, so a push sent as the question
// opens, before the check first sees it, still counts.
//
// Keep my edits (same line): the tab's text T, both markers and nothing of
// B's, is published once: B and the disk end with exactly T, and the text
// B's edit held (the other side) is kept in A's storage as a `not-chosen`
// format-2 copy under a `chan:recovery:` key of its own. The answer's push
// then crosses the proxy and the socket is cut before its reply
// (`keep-mine-takes-tab-text-doubling-history`'s lost answer, with every
// edit landed), and A's redial is held until B appends a marker to that
// same first line. Released, A resumes: the answer's push is not sent again,
// no question returns, and every editor and the disk end with each marker
// once.
//
// Use the current text (mostly replaced): A adopts the disk text with no
// push on the socket or in a sync request, the disk keeps it, and A's text
// with both markers is the `not-chosen` copy.
//
// Keep my edits over an edit that already landed (stale copy): the history
// `keep-mine-takes-tab-text-doubling-history` names, where Keep is asked
// with an unknown outcome while the server already holds the tab's own
// edit. A crash makes the stale copy. A recovery copy is written 500 ms
// after the tab's last change (`WRITE_DEBOUNCE_MS`) and nothing writes it
// sooner when a push goes out, so a renderer that dies inside that window
// leaves the copy from before its last edits, while the server may already
// hold those edits. Here: A opens the file (base version 0) and types X; the
// proxy cuts A's socket on that push before forwarding it, and holds the
// redial's `hello`. A stores its replica copy: X alone, queued as (c1, 1)
// under its allocator c1, under the protected key and lock `chan:copy:c1`.
// A then makes two more edits, P and Q, in one task, and the redial is let
// through at once. The proxy holds the push it carries, (c1, 1..3), and the
// moment it does A's renderer is paused through the debugger
// (`Debugger.pause`, which fires no page event), still inside the copy's
// debounce: from then on no timer and no socket handler runs in A, so its
// copy stays as it was however long the server takes to land the push. The
// push is released, the server lands it, and Chrome's renderer is crashed
// (`Page.crash`) while still paused, so A never hears the push confirmed.
// The pause is the one step that must beat the debounce, and it waits on
// nothing but the check's own process and the browser; if the copy was
// still written again with P and Q first, the setup is made again over a
// fresh file and fresh pages, at most three times in all, each attempt's
// latencies and outcome in the result, and the leg fails when none leaves
// the stale copy. Before any page reads the copy again the check proves:
// peer B and the disk hold X, P and Q; the one current copy of the file (read from a page of the proxy's
// origin that runs no app script) is A's replica copy with the queue (c1, 1)
// and X only, and nothing holds or waits for `chan:copy:c1`. A new window of
// the same origin then opens the file, resumes the copy (T is the seed with
// X) and attaches as c1 at version 0; the server's catch-up names c1's
// numbers past 1, which the page never minted, so it must not trust its
// account, attach again with `snapshot=1` and ask: the hub's `question` is
// `unknown-outcome` with `unknownOutcome: true`, the banner says some edits
// may already be on the server, the tab holds T and the banner's other text
// is the server's (X, P and Q), and nothing is pushed while it asks. Keep my
// edits must publish exactly T under a fresh id: the new window, B and the
// disk end with T, X once, and P and Q gone, and the server's text is the
// `not-chosen` copy. A Keep that merged the tab's run into the server's text
// would hold X twice.
//
// The tab then offers that copy with the seven-day wording. The seven-day
// expiry itself is a sweep at app load, which a browser run cannot reach
// without a clock: a named gap. Every leg forbids a
// PUT of its file and ends with `verifyArms()` and `assertClean()`.

import { createHash } from "node:crypto";
import { mkdirSync, rmSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { startDocHoldProxy } from "../lib/doc-hold-proxy.mjs";
import { openFileTab, showFiles } from "../lib/files.mjs";
import { check, readFileTab, until } from "../lib/hybrid-nav-files.mjs";
import {
  countIn, diskText, entriesOf, hubOf, insertAt, openReplicaPage, peerInsert, proxiedUrl, readEditor, readHubs, readPrompts,
} from "../lib/replica-e2e.mjs";
import { maskTokens } from "../lib/token-mask.mjs";

const RUN = Date.now().toString(36);
const C2S = "client->server";
const S2C = "server->client";
const QUESTION = ".editor-tab .recovery-banner.recovery-banner-question";
const RECOVERY_PREFIX = "chan:recovery:";
// From FileEditorTab.svelte: the offer of a text an answer did not choose.
const NOT_CHOSEN_OFFER = "This is the text you did not choose when a tab of this file asked which text to keep. It stays on this device for seven days.";
// From FileEditorTab.svelte: the question's reason when the server could
// not confirm which edits it took, and the sentence beside any reason where
// some of the tab's edits may have landed.
const QUESTION_UNKNOWN = "The server could not confirm which of this tab's edits it received, and the file now holds other text.";
const UNKNOWN_OUTCOME = "Some of your edits may already be on the server.";
const ARM_DEADLINE = 180_000;

function withFirstLine(text, marker) {
  const at = text.indexOf("\n");
  return text.slice(0, at) + marker + text.slice(at);
}

function withSecondLine(text, marker) {
  const first = text.indexOf("\n");
  const at = text.indexOf("\n", first + 1);
  return text.slice(0, at) + marker + text.slice(at);
}

/// Open `doc` in `page` and wait for its editor to hold `want`. Answers the
/// hub's tab id, or null on a page with no hub for it.
async function openTab(page, doc, want) {
  await page.bringToFront();
  try {
    await showFiles(page);
    await openFileTab(page, doc);
  } catch (error) {
    // The Files path field can miss a click while the listing redraws: one
    // fresh load and a second try, before anything is armed.
    console.log(`[374] ${doc}: Files open retried after: ${maskTokens(String(error.message).split("\n")[0])}`);
    await page.reload({ waitUntil: "domcontentloaded", timeout: 60_000 });
    await page.waitForSelector(".pane", { timeout: 30_000 });
    await showFiles(page);
    await openFileTab(page, doc);
  }
  await until(`${doc} in its editor`, 30_000, async () => (await readEditor(page, doc)) === want, () => readFileTab(page, doc));
  return ((await readHubs(page)) ?? []).find((h) => h.text === want)?.tabId ?? null;
}

/// The editor holds `want` and the strip shows no unsaved dot; where the page
/// has a hub for the tab, its queue is empty and it reads saved.
async function settled(page, doc, tabId, want, label, timeoutMs = 40_000) {
  const read = async () => {
    const tab = await readFileTab(page, doc);
    const hub = tabId ? hubOf(await readHubs(page), tabId) : null;
    return { doc: tab.doc ?? null, dirty: tab.dirty ?? null, hub: hub && { text: hub.text, queue: hub.queue, status: hub.pump?.reading?.status ?? null, question: hub.question ?? null } };
  };
  return until(label, timeoutMs, async () => {
    const r = await read();
    const hubOk = tabId === null || (r.hub?.text === want && r.hub.queue.length === 0 && r.hub.status === "saved");
    return r.doc === want && r.dirty === false && hubOk ? r : null;
  }, async () => {
    const r = await read();
    return { wantLength: want.length, docLength: r.doc?.length ?? null, same: r.doc === want, dirty: r.dirty, hub: r.hub && { ...r.hub, text: r.hub.text === want } };
  });
}

/// The question banner in the tab of `doc`, read where a person sees it.
function readBanner(page, doc) {
  return page.evaluate((wanted, selector) => {
    const strip = [...document.querySelectorAll(".pane .tab")].find((el) => el.getAttribute("title") === wanted);
    const banner = strip?.closest(".pane")?.querySelector(selector);
    if (!banner) return null;
    return {
      text: (banner.querySelector(".recovery-banner-text")?.textContent ?? "").replace(/\s+/g, " ").trim(),
      buttons: [...banner.querySelectorAll("button")].map((b) => b.textContent.trim()),
      other: banner.querySelector("textarea.question-other")?.value ?? null,
    };
  }, doc, QUESTION);
}

async function clickAnswer(page, doc, label) {
  const clicked = await page.evaluate((wanted, selector, name) => {
    const strip = [...document.querySelectorAll(".pane .tab")].find((el) => el.getAttribute("title") === wanted);
    const button = [...(strip?.closest(".pane")?.querySelectorAll(`${selector} button`) ?? [])].find((b) => b.textContent.trim() === name);
    if (!button) return false;
    button.click();
    return true;
  }, doc, QUESTION, label);
  check(clicked, `no ${label} button on the question`);
}

/// The not-chosen copies in the page's storage, with their texts.
function readAlternatives(page) {
  return page.evaluate((prefix) => Object.keys(localStorage).filter((k) => k.startsWith(prefix)).flatMap((key) => {
    let value = null;
    try { value = JSON.parse(localStorage.getItem(key)); } catch { return []; }
    return value?.kind === "not-chosen"
      ? [{ key, format: value.format, gen: value.gen, lock: value.lock, writtenAt: value.writtenAt, text: value.text }]
      : [];
  }), RECOVERY_PREFIX);
}

/// Hold `probe` true for `ms` straight, within `timeoutMs`.
async function steady(label, ms, timeoutMs, probe, describe) {
  let since = null;
  return until(label, timeoutMs, async () => {
    const ok = await probe();
    if (!ok) { since = null; return false; }
    since ??= Date.now();
    return Date.now() - since >= ms ? ok : false;
  }, describe);
}

/// Every `POST /api/doc/sync` the page sends, read from the browser's own
/// network events before the proxy: the body's path, client, whether it
/// carries a push (and its entries) and whether it asks for a flush. A body
/// the event leaves out is fetched; `read` says whether it was.
async function watchSyncs(page) {
  const rows = [];
  const cdp = await page.createCDPSession();
  cdp.on("Network.requestWillBeSent", ({ requestId, request }) => {
    let url;
    try { url = new URL(request.url); } catch { return; }
    if (request.method !== "POST" || !url.pathname.endsWith("/api/doc/sync")) return;
    const row = { at: Date.now(), path: null, client: null, carried: null, push: [], flush: null, read: "pending" };
    rows.push(row);
    const take = (raw) => {
      let body = null;
      try { body = JSON.parse(raw); } catch {}
      if (body === null || typeof body !== "object") { row.read = "unparsed"; return; }
      Object.assign(row, { path: body.path ?? null, client: body.client ?? null, carried: body.push != null, push: entriesOf(body.push), flush: body.flush === true, read: "read" });
    };
    const entries = request.postDataEntries;
    if (typeof request.postData === "string") take(request.postData);
    else if (Array.isArray(entries) && entries.length) take(entries.map((e) => Buffer.from(e.bytes ?? "", "base64").toString("utf8")).join(""));
    else if (request.hasPostData) cdp.send("Network.getRequestPostData", { requestId }).then((r) => take(r.postData), () => { row.read = "unread"; });
    else row.read = "empty";
  });
  await cdp.send("Network.enable");
  return { rows, detach: () => cdp.detach().catch(() => {}) };
}

/// Where a window of sync requests starts: the proxy's sync records of `doc`
/// and the page's own rows so far.
function syncMark(proxy, syncs, doc) {
  return { proxy: proxy.httpRecords().filter((r) => r.route === "sync" && r.path === doc).length, page: syncs.rows.length };
}

/// The sync requests of `doc` since `mark`: how many the proxy saw, how many
/// the page sent, and of those how many carried a push or could not be read.
/// Throws when one carried a push, could not be read, or the proxy saw one
/// the page's record lacks.
async function assertNoSyncPush(proxy, syncs, doc, mark, label) {
  const mine = () => syncs.rows.slice(mark.page).filter((r) => r.path === doc || r.read !== "read");
  await until(`${label}: every sync body read`, 5_000, () => mine().every((r) => r.read !== "pending"), () => mine());
  const rows = mine();
  const seen = proxy.httpRecords().filter((r) => r.route === "sync" && r.path === doc).slice(mark.proxy);
  const out = {
    proxy: seen.length, page: rows.length,
    pushing: rows.filter((r) => r.carried).map((r) => ({ client: r.client, push: r.push, flush: r.flush })),
    unread: rows.filter((r) => r.read !== "read").length,
  };
  check(out.unread === 0, `${label}: ${out.unread} sync request bodies could not be read: ${JSON.stringify(rows)}`);
  check(out.page >= out.proxy, `${label}: the proxy saw ${out.proxy} sync requests, the page's record ${out.page}`);
  check(out.pushing.length === 0, `${label}: ${out.pushing.length} sync request(s) carried a push: ${JSON.stringify(out.pushing)}`);
  return out;
}

/// Where a quiet window starts: the last entry of the proxy's trace, its
/// sync records of `doc` and the page's own sync rows, as they stand now.
export function quietMark(proxy, syncs, doc) {
  return { seq: proxy.trace().at(-1)?.seq ?? 0, ...syncMark(proxy, syncs, doc) };
}

/// Nothing of `doc` was pushed since `mark`: no socket `push` frame in the
/// proxy's trace and no sync request carrying one (`assertNoSyncPush`).
export async function assertNothingSent(proxy, syncs, doc, mark, label) {
  const pushes = proxy.trace().filter((e) => e.seq > mark.seq && e.event === "frame" && e.direction === C2S && e.type === "push" && e.path === doc).length;
  check(pushes === 0, `${label}: ${pushes} socket push(es)`);
  return { pushes, syncs: await assertNoSyncPush(proxy, syncs, doc, mark, label) };
}

/// A reset question's window: once `dropped` answers (the proxy dropped the
/// tab's own push, the last thing it may send), the window is marked, and
/// only then is the question awaited (`ask`). The silence redial whose reset
/// opens the question comes after the mark, so whatever the tab sends as the
/// question opens, before the first poll sees it, falls inside the window.
export async function awaitQuestion({ proxy, syncs, doc, dropped, ask }) {
  await dropped();
  const mark = quietMark(proxy, syncs, doc);
  const asked = await ask();
  return { asked, mark };
}

/// The current recovery copies of `path` in the page's storage (format 2):
/// those no stored copy names in `preds` at their generation and no later
/// generation of their history replaced.
async function readCopies(page, path) {
  const stored = await page.evaluate((prefix) => {
    const pairs = [];
    for (let i = 0; i < localStorage.length; i++) {
      const key = localStorage.key(i);
      if (key?.startsWith(prefix)) pairs.push([key, localStorage.getItem(key)]);
    }
    return pairs;
  }, RECOVERY_PREFIX);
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

/// A copy as a result may hold it: no text, its queue by id and number, and
/// which of `markers` its body holds.
function copySummary(c, markers) {
  const body = c.kind === "replica" ? c.copy : null;
  const raw = JSON.stringify(body ?? c.text ?? null);
  return {
    kind: c.kind, id: c.id, gen: c.gen, lock: c.lock,
    queue: body?.queue?.map((u) => ({ client: u.client, seq: u.seq })) ?? null,
    held: body ? Object.fromEntries(Object.entries(body.held ?? {}).map(([id, h]) => [id === c.id ? "own" : "other", { minted: h?.minted ?? null }])) : null,
    base: body?.base ? { version: body.base.version } : null,
    markers: Object.fromEntries(markers.map((m) => [m.trim(), countIn(raw, m.trim())])),
    lineage: Array.isArray(c.lineage) ? c.lineage.map((e) => ({ own: e?.id === c.id, upTo: e?.upTo ?? null })) : c.lineage ?? null,
  };
}

/// Crash the page's renderer and wait until puppeteer hears of it.
async function crash(page) {
  const crashed = new Promise((resolve) => page.once("error", resolve));
  const cdp = await page.createCDPSession();
  cdp.send("Page.crash").catch(() => {});
  let timer;
  const late = new Promise((_, reject) => { timer = setTimeout(() => reject(new Error("the renderer did not report its crash within 10 s")), 10_000); });
  try {
    await Promise.race([crashed, late]);
  } finally {
    clearTimeout(timer);
  }
  await page.close({ runBeforeUnload: false }).catch(() => {});
}

const bulk = (tag, n, width) => Array.from({ length: n }, (_, i) => `${tag} ${i} ${RUN} ${"x".repeat(width)}`).join("\n") + "\n";

const SETUPS = {
  // B appends its marker to the first line and a block over the log's cap.
  sameLine: {
    why: "conflict",
    seed: () => `reset head ${RUN}\nsecond line ${RUN}\nthird line\n\ntail ${RUN}\n`,
    async change({ bPage, doc, bTab, seed }) {
      const bMark = ` B${RUN}b`;
      const block = bulk("bulk", 3000, 90);
      const theirs = withFirstLine(seed, bMark) + block;
      const done = await bPage.evaluate((wanted, mark, insert) => {
        const tab = [...document.querySelectorAll(".pane .tab")].find((el) => el.getAttribute("title") === wanted);
        const view = tab?.closest(".pane")?.querySelector(".editor-wrap .editor-tab .cm-content")?.cmTile?.root?.view;
        if (!view) return false;
        const end = view.state.doc.length;
        view.dispatch({ changes: [{ from: view.state.doc.line(1).to, insert: mark }, { from: end, insert }], userEvent: "input.paste" });
        return true;
      }, doc, bMark, block);
      check(done, "B holds no editor of the file");
      await settled(bPage, doc, bTab, theirs, "B saved its edit", 60_000);
      return { theirs, gone: [bMark.trim(), `bulk 1 ${RUN}`] };
    },
  },
  // The file on disk keeps its first quarter; the rest is new.
  mostlyReplaced: {
    why: "mostly-replaced",
    // Short rows, so the file opens quickly; the new rows are long enough
    // that the update replacing them is over the log's cap.
    seed: () => `reset head ${RUN}\nsecond line ${RUN}\n` + bulk("row", 4000, 4),
    async change({ bPage, doc, file, bTab, seed }) {
      const lines = seed.split("\n");
      const kept = lines.slice(0, 1000).join("\n") + "\n";
      const theirs = kept + bulk("new", 3002, 100);
      writeFileSync(file, theirs);
      await settled(bPage, doc, bTab, theirs, "B holding the rewritten file", 60_000);
      return { theirs, gone: [`row 3000 ${RUN}`] };
    },
  },
};

async function askLeg(ctx, legs, dir, name, setupName, answer) {
  const setup = SETUPS[setupName];
  const proxy = await startDocHoldProxy({ targetUrl: new URL(ctx.serverUrl).origin + "/" });
  const record = {};
  const leg = { name, proxy, record };
  legs.push(leg);
  const doc = `${dir}/${name}-${RUN}.md`;
  const file = join(ctx.workspaceDir, doc);
  const seed = setup.seed();
  writeFileSync(file, seed);
  proxy.forbid({ id: "no-put", method: "PUT", route: "fs", path: doc });

  // B: a page of its own on the server's origin, so each leg's file is its only tab.
  const direct = new URL(ctx.serverUrl);
  direct.searchParams.set("w", `replica-374-${name}-peer-${RUN}`);
  const { page: bPage } = await openReplicaPage(ctx.browser, direct.href);
  leg.bPage = bPage;
  const bTab = await openTab(bPage, doc, seed);
  const { page, wire } = await openReplicaPage(ctx.browser, proxiedUrl(ctx.serverUrl, proxy.url, `replica-374-${name}-${RUN}`));
  Object.assign(leg, { page, wire });
  leg.syncs = await watchSyncs(page);
  const aTab = await openTab(page, doc, seed);
  await settled(page, doc, aTab, seed, "A saved after its load");
  record.replica = { a: aTab !== null, b: bTab !== null };

  // A hears nothing more on its socket, and its next push never arrives.
  proxy.armFrame({ id: "mute-a", path: doc, direction: S2C, connection: 1, action: "drop", count: Infinity, deadlineMs: ARM_DEADLINE });
  const dropPush = proxy.armFrame({ id: "drop-a-push", path: doc, direction: C2S, type: "push", connection: 1, action: "drop", deadlineMs: ARM_DEADLINE });
  const { theirs, gone } = await setup.change({ bPage, doc, file, bTab, seed });
  const markA = ` A${RUN}a`;
  const mine = withFirstLine(seed, markA);
  await insertAt(page, doc, 1, markA);

  // The quiet socket goes after 4 s; the reattach is answered by a snapshot.
  // The asking window starts at the drop of A's push, before that reset.
  const { asked, mark: quiet } = await awaitQuestion({
    proxy, syncs: leg.syncs, doc,
    dropped: () => dropPush.waitForHit(1, 10_000).catch(() => { throw new Error("A sent no push for its marker"); }),
    ask: () => until("A asks which text to keep", 30_000, async () => {
      const hub = aTab ? hubOf(await readHubs(page), aTab) : null;
      const banner = await readBanner(page, doc);
      return hub?.question && banner ? { question: hub.question, banner } : null;
    }, async () => ({ hub: aTab ? hubOf(await readHubs(page), aTab)?.question ?? null : "no hub", banner: await readBanner(page, doc), received: wire.received(doc).map((f) => f.type) })),
  });
  const snapshot = wire.received(doc, "snapshot").at(-1)?.frame ?? null;
  record.question = {
    ...asked.question, buttons: asked.banner.buttons, otherIsTheirs: asked.banner.other === theirs,
    reset: snapshot?.reset ?? null, redials: wire.socketsFor(doc).length - 1,
  };
  check(asked.question.why === setup.why, `the question asks for ${asked.question.why}, not ${setup.why}`);
  check(asked.banner.buttons.includes("Keep my edits") && asked.banner.buttons.includes("Use the current text"),
    `the question offers ${JSON.stringify(asked.banner.buttons)}`);
  check(asked.banner.other === theirs, "the question's other side is not the text B holds");
  check((await readEditor(page, doc)) === mine, "the tab does not hold A's text while it asks");

  // Still editable, and nothing goes out while it asks.
  const markE = ` E${RUN}e`;
  const mineE = withSecondLine(mine, markE);
  await insertAt(page, doc, 2, markE);
  await steady("A's edit kept, queued nothing, while asking", 1_000, 15_000, async () => {
    const hub = hubOf(await readHubs(page), aTab);
    return hub?.question && hub.text === mineE && hub.queue.length === 0 && (await readEditor(page, doc)) === mineE;
  }, async () => ({ hub: hubOf(await readHubs(page), aTab), editorIsMine: (await readEditor(page, doc)) === mineE }));
  const whileAsking = await assertNothingSent(proxy, leg.syncs, doc, quiet, "while asking");
  record.pushesWhileAsking = whileAsking.pushes;
  record.syncsWhileAsking = whileAsking.syncs;

  const answeredAt = Date.now();
  if (answer === "mine") await keepMine({ leg, doc, file, aTab, bTab, theirs, gone, mineE, markA, markE, answeredAt });
  else await useTheirs({ leg, doc, file, aTab, theirs, mineE, answeredAt });

  record.prompts = await readPrompts(page);
  record.putCount = proxy.putCount(doc);
  record.arms = proxy.verifyArms();
  proxy.assertClean();
  check(record.putCount === 0, `${record.putCount} PUT of the replica file`);
  // A passed leg leaves nothing open behind it for the next.
  for (const p of [page, leg.bPage]) await p.close().catch(() => {});
  await proxy.close();
}

/// The not-chosen copy holds exactly `text`, stored since `since`.
async function assertAlternative(page, text, since, record) {
  const copies = await readAlternatives(page);
  const found = copies.filter((c) => c.text === text);
  record.alternative = {
    copies: copies.length,
    key: found[0] ? found[0].key.replace(/[^:~]+~/, "<id>~") : null,
    shape: found[0] && { format: found[0].format, gen: found[0].gen, lock: found[0].lock, ageMs: Date.now() - found[0].writtenAt },
  };
  check(found.length === 1, `${found.length} not-chosen copies hold the dropped text (of ${copies.length})`);
  const [copy] = found;
  check(copy.format === 2 && copy.gen === 1 && copy.lock === false, `the not-chosen copy reads ${JSON.stringify(record.alternative.shape)}`);
  check(copy.writtenAt >= since - 1_000 && copy.writtenAt <= Date.now(), "the not-chosen copy was not written by the answer");
  check(/^chan:recovery:[^:]*:f:[^:]+:[A-Za-z0-9_-]{1,64}~1$/.test(copy.key), `the not-chosen copy's key is ${record.alternative.key}`);
  // The tab offers it as the seven-day copy.
  await until("the tab offering the not-chosen copy", 10_000,
    async () => (await readPrompts(page))?.banners.some((b) => b.text.startsWith(NOT_CHOSEN_OFFER)),
    async () => (await readPrompts(page))?.banners);
  record.alternative.offered = true;
}

async function keepMine({ leg, doc, file, aTab, bTab, theirs, gone, mineE, markA, markE, answeredAt }) {
  const { proxy, page, wire, record, bPage } = leg;
  // The answer's push lands and its reply is lost; A's redial waits for B.
  const cut = proxy.armFrame({ id: "keep-push-lost-reply", path: doc, direction: C2S, type: "push", connection: 2, action: "disconnect", when: "after", deadlineMs: ARM_DEADLINE });
  const hello = proxy.armFrame({ id: "hold-redial", path: doc, direction: S2C, type: "hello", connection: 3, action: "hold", deadlineMs: ARM_DEADLINE });
  const pushesBefore = wire.sent(doc, "push").length;
  await clickAnswer(page, doc, "Keep my edits");
  await cut.waitForHit(1, 10_000).catch(() => { throw new Error("Keep my edits sent no push"); });
  const keepPush = await until("the page's record of the Keep push", 5_000, () => wire.sent(doc, "push").length > pushesBefore && wire.sent(doc, "push").slice(pushesBefore));
  const entries = keepPush.flatMap((f) => entriesOf(f.frame));
  record.keep = { pushes: keepPush.length, entries: entries.length };
  check(entries.length > 0 && entries.every((e) => e.client === entries[0].client), `the Keep push carried ${JSON.stringify(entries)}`);
  // Exactly T reaches the server: B holds the tab's text and nothing else.
  await settled(bPage, doc, bTab, mineE, "B holding exactly A's text after Keep my edits");
  const onDisk = await until("the disk holding exactly A's text", 30_000, () => diskText(file) === mineE);
  record.keep.disk = !!onDisk;
  await assertAlternative(page, theirs, answeredAt, record);

  // A peer edit on the line the answer rewrote, while A's redial is held.
  const markB2 = ` C${RUN}c`;
  const final = withFirstLine(mineE, markB2);
  await peerInsert(bPage, doc, 1, markB2);
  await settled(bPage, doc, bTab, final, "B saved its edit on the rewritten line");
  await hello.waitForHeld(1, 15_000).catch(() => { throw new Error("A dialed no socket after the lost reply"); });
  hello.release();
  const end = await settled(page, doc, aTab, final, "A settled with B's edit after the lost reply");
  await until("the disk holding the final text", 30_000, () => diskText(file) === final);
  const sentAgain = wire.sent(doc, "push").slice(pushesBefore + keepPush.length).flatMap((f) => entriesOf(f.frame))
    .filter((e) => entries.some((k) => k.client === e.client && k.seq === e.seq));
  const resumed = wire.received(doc).filter((f) => f.type === "snapshot" || f.type === "updates").at(-1)?.type ?? null;
  const disk = diskText(file);
  record.doubling = {
    sentAgain: sentAgain.length, resumedBy: resumed, question: end.hub?.question ?? null,
    once: { a: countIn(disk, markA.trim()), e: countIn(disk, markE.trim()), c: countIn(disk, markB2.trim()), editor: countIn(end.doc, markA.trim()) },
    gone: gone.map((g) => countIn(disk, g)),
  };
  check(sentAgain.length === 0, `A sent the Keep push's entries again: ${JSON.stringify(sentAgain)}`);
  check(end.hub?.question === null, `A asked again after Keep: ${JSON.stringify(end.hub?.question)}`);
  const o = record.doubling.once;
  check(o.a === 1 && o.e === 1 && o.c === 1 && o.editor === 1, `markers on disk and in A: ${JSON.stringify(o)}`);
  check(record.doubling.gone.every((n) => n === 0), `the disk still holds text Keep my edits dropped: ${JSON.stringify(record.doubling.gone)}`);
  check((await readEditor(bPage, doc)) === final && end.doc === final && disk === final, "A, B and the disk disagree at the end");
}

async function useTheirs({ leg, doc, file, aTab, theirs, mineE, answeredAt }) {
  const { proxy, page, record, bPage } = leg;
  const before = proxy.trace().at(-1).seq;
  const beforeSyncs = syncMark(proxy, leg.syncs, doc);
  await clickAnswer(page, doc, "Use the current text");
  const end = await settled(page, doc, aTab, theirs, "A holding the current text after Use the current text");
  await assertAlternative(page, mineE, answeredAt, record);
  const pushes = proxy.trace().filter((e) => e.seq > before && e.event === "frame" && e.direction === C2S && e.type === "push").length;
  record.use = { pushes, question: end.hub?.question ?? null, disk: diskText(file) === theirs, b: (await readEditor(bPage, doc)) === theirs };
  check(pushes === 0, `Use the current text sent ${pushes} push(es)`);
  record.use.syncs = await assertNoSyncPush(proxy, leg.syncs, doc, beforeSyncs, "after Use the current text");
  check(end.hub?.question === null, "A still asks after Use the current text");
  check(record.use.disk && record.use.b, `the disk or B moved off the current text: ${JSON.stringify(record.use)}`);
}

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
const sha = (text) => createHash("sha256").update(text, "utf8").digest("hex").slice(0, 16);

/// Hold the first push of `path` on its `connection`th socket, and keep that
/// frame as the relay took it, with the socket it came on. The page's own
/// record of a sent frame comes through devtools and can trail the hold, the
/// more so once the page is paused.
export function holdPush(proxy, { id, path, connection, deadlineMs }) {
  let taken = null;
  const arm = proxy.armFrame({
    id, path, direction: C2S, type: "push", connection, action: "hold", deadlineMs,
    // Asked of every push on that socket; the first one accepted is the one held.
    match: (frame, meta) => {
      taken ??= { connection: meta.pathConnection, frame };
      return true;
    },
  });
  return { arm, taken: () => taken };
}

/// Why `taken` is not A's push on its redial (its second socket) carrying
/// exactly its allocator `id`'s numbers 1, 2 and 3, which it gave X, P and
/// Q. Null when it is.
export function redialRunFailure(taken, id) {
  if (taken === null) return "the relay held no push";
  const run = entriesOf(taken.frame).map((e) => ({ client: e.client === id ? "c1" : "other", seq: e.seq }));
  if (taken.connection !== 2) return `it came on socket ${taken.connection}: ${JSON.stringify(run)}`;
  if (JSON.stringify(run) !== JSON.stringify([1, 2, 3].map((seq) => ({ client: "c1", seq })))) return JSON.stringify(run);
  return null;
}

/// Attempts at making the stale copy, each over a file and pages of its own;
/// another is made only when the copy was written again before A's renderer
/// was paused.
const STALE_ATTEMPTS = 3;

/// One attempt at the stale copy (see the header): A types X (cut), P and Q
/// (held with the push that carries them), is paused, the push lands, and A
/// is crashed. Answers `{ stale: true, ... }` with the file, its texts, peer
/// B and the copy's id once the precondition holds; `{ stale: false }` only
/// when the one current copy is A's, written again with P and Q. Anything
/// else throws.
async function makeStaleCopy(ctx, leg, dir, attempt) {
  const { proxy, name } = leg;
  const facts = { attempt };
  const doc = `${dir}/${name}-${RUN}-${attempt}.md`;
  const file = join(ctx.workspaceDir, doc);
  const seed = `stale head ${RUN} ${attempt}\n\nstale tail ${RUN} ${attempt}\n`;
  writeFileSync(file, seed);
  proxy.forbid({ id: `no-put-${attempt}`, method: "PUT", route: "fs", path: doc });
  const markX = ` X${RUN}x`;
  const markP = ` P${RUN}p`;
  const markQ = ` Q${RUN}q`;
  const marks = [markX, markP, markQ];
  const counts = (text) => Object.fromEntries(marks.map((m) => [m.trim(), countIn(text, m.trim())]));
  // T, the stale copy's text: the seed with X. Theirs: X, then P on the
  // last line and Q on the empty one, as the server lands them.
  const mine = withFirstLine(seed, markX);
  const lines = mine.split("\n");
  lines[2] += markP;
  lines[1] += markQ;
  const theirs = lines.join("\n");
  facts.texts = { mine: { length: mine.length, sha256: sha(mine) }, theirs: { length: theirs.length, sha256: sha(theirs) } };

  const direct = new URL(ctx.serverUrl);
  direct.searchParams.set("w", `replica-374-${name}-peer-${RUN}-${attempt}`);
  const { page: bPage } = await openReplicaPage(ctx.browser, direct.href);
  leg.more.push(bPage);
  leg.bPage = bPage;
  const bTab = await openTab(bPage, doc, seed);
  const { page: aPage, wire: aWire } = await openReplicaPage(ctx.browser, proxiedUrl(ctx.serverUrl, proxy.url, `replica-374-${name}-${RUN}-${attempt}`));
  leg.more.push(aPage);
  Object.assign(leg, { page: aPage, wire: aWire });
  const aTab = await openTab(aPage, doc, seed);
  facts.replica = { a: aTab !== null, b: bTab !== null };
  check(aTab !== null && bTab !== null, `a page holds the file without a replica hub: ${JSON.stringify(facts.replica)}`);
  await settled(aPage, doc, aTab, seed, "A saved after its load");

  // X's push is cut before the server sees it; the redial's hello waits, and
  // so does the push that redial carries.
  const cut = proxy.armFrame({ id: `cut-x-push-${attempt}`, path: doc, direction: C2S, type: "push", connection: 1, action: "disconnect", deadlineMs: ARM_DEADLINE });
  const redial = proxy.armFrame({ id: `hold-redial-${attempt}`, path: doc, direction: S2C, type: "hello", connection: 2, action: "hold", deadlineMs: ARM_DEADLINE });
  const { arm: landing, taken: landed } = holdPush(proxy, { id: `hold-landing-push-${attempt}`, path: doc, connection: 2, deadlineMs: ARM_DEADLINE });
  await insertAt(aPage, doc, 1, markX);
  await cut.waitForHit(1, 10_000).catch(() => { throw new Error("A sent no push for X"); });
  const copy = await until("A's replica copy holding X alone as its allocator's first number", 15_000, async () => {
    const current = (await readCopies(aPage, doc)).filter((c) => c.kind === "replica" && c.lock === true);
    if (current.length !== 1) return null;
    const [c] = current;
    const q = c.copy?.queue ?? [];
    return q.length === 1 && q[0].client === c.id && q[0].seq === 1 && countIn(JSON.stringify(c.copy), markX.trim()) === 1 ? c : null;
  }, async () => (await readCopies(aPage, doc)).map((c) => copySummary(c, marks)));
  const copyId = copy.id;
  facts.copyBefore = copySummary(copy, marks);
  await redial.waitForHeld(1, 15_000).catch(() => { throw new Error("A dialed no socket after X's push was cut"); });
  check(diskText(file) === seed && (await readEditor(bPage, doc)) === seed, "X reached the server before A's redial");

  // The debugger session that pauses A, made before the edits so the pause
  // is one command once the push is held.
  const debug = await aPage.createCDPSession();
  const paused = [];
  debug.on("Debugger.paused", ({ reason }) => paused.push({ reason, at: Date.now() }));
  await debug.send("Debugger.enable");

  // P and Q in one task, then the redial goes through at once. The push it
  // carries is held, and A's renderer is paused the moment it is, inside the
  // copy's debounce: from then on no timer and no socket handler runs in A.
  const typed = await aPage.evaluate((wanted, p, q) => {
    const tab = [...document.querySelectorAll(".pane .tab")].find((el) => el.getAttribute("title") === wanted);
    const view = tab?.closest(".pane")?.querySelector(".editor-wrap .editor-tab .cm-content")?.cmTile?.root?.view;
    if (!view) return null;
    view.dispatch({ changes: { from: view.state.doc.line(3).to, insert: p }, userEvent: "input.type" });
    view.dispatch({ changes: { from: view.state.doc.line(2).to, insert: q }, userEvent: "input.type" });
    return { at: Date.now(), doc: view.state.doc.toString() };
  }, doc, markP, markQ);
  check(typed?.doc === theirs, `A's editor does not hold X, P and Q: ${JSON.stringify(typed && counts(typed.doc))}`);
  redial.release();
  await landing.waitForHeld(1, 15_000).catch(() => { throw new Error("A pushed nothing on its redial"); });
  const heldAt = Date.now();
  await debug.send("Debugger.pause");
  const pausedAt = Date.now();
  // The push the relay holds, not the page's record of it, which may still end at X's cut push.
  const landedPush = landed();
  facts.crash = {
    typedToHeldMs: heldAt - typed.at, typedToPauseMs: pausedAt - typed.at, landedOn: landedPush?.connection ?? null,
    landedPush: entriesOf(landedPush?.frame).map((e) => ({ client: e.client === copyId ? "c1" : "other", seq: e.seq })),
  };
  const wrongRun = redialRunFailure(landedPush, copyId);
  check(wrongRun === null, `A's push on its redial was not its allocator's run 1 to 3: ${wrongRun}`);

  // The push lands while A is paused: the server holds X, P and Q before A
  // is crashed and before any page reads the copy again.
  landing.release();
  await settled(bPage, doc, bTab, theirs, "B holding X, P and Q from A's landed push");
  await until("the disk holding X, P and Q", 30_000, () => diskText(file) === theirs, () => ({ disk: counts(diskText(file)) }));
  facts.serverBefore = { disk: counts(diskText(file)), b: counts(await readEditor(bPage, doc)), diskIsTheirs: diskText(file) === theirs };
  check(facts.serverBefore.disk[markX.trim()] === 1, `the server does not hold X before the copy is read: ${JSON.stringify(facts.serverBefore)}`);
  facts.crash.typedToCrashMs = Date.now() - typed.at;
  await crash(aPage);
  facts.crash.pausedEvents = paused.map((p) => ({ reason: p.reason, afterPauseMs: p.at - pausedAt }));

  // The copy the crash left, read from a page of the proxy's origin that
  // runs no app script: X alone at (c1, 1), and its lock free.
  const origin = new URL(proxiedUrl(ctx.serverUrl, proxy.url, "peek")).origin;
  const peek = await ctx.browser.newPage();
  leg.more.push(peek);
  await peek.goto(`${origin}/api/smoke-374-peek-${RUN}`, { waitUntil: "domcontentloaded", timeout: 30_000 });
  const app = await peek.evaluate(() => ({ scripts: document.scripts.length, probe: typeof globalThis.__chanReplicaProbe }));
  check(app.scripts === 0 && app.probe === "undefined", `the storage page runs scripts: ${JSON.stringify(app)}`);
  const lockName = `chan:copy:${copyId}`;
  const lock = await until(`nothing holding or waiting for ${lockName}`, 15_000, async () => {
    const s = await peek.evaluate(async (wanted) => {
      const q = await navigator.locks.query();
      return { held: q.held.filter((l) => l.name === wanted).length, pending: q.pending.filter((l) => l.name === wanted).length };
    }, lockName);
    return s.held === 0 && s.pending === 0 ? s : null;
  });
  const left = await readCopies(peek, doc);
  facts.copyAfterCrash = { copies: left.map((c) => copySummary(c, marks)), lock };
  await peek.close().catch(() => {});
  const one = left.length === 1 && left[0].kind === "replica" && left[0].id === copyId && left[0].lock === true ? left[0] : null;
  const oneQueue = one?.copy?.queue ?? [];
  const ownRun = oneQueue.length > 0 && oneQueue.every((u, i) => u.client === copyId && u.seq === i + 1);
  // Written again with P and Q before the pause took: another attempt.
  if (one && ownRun && oneQueue.length > 1) {
    facts.outcome = "rewritten";
    await bPage.close().catch(() => {});
    return { stale: false, facts };
  }
  check(one && ownRun && oneQueue.length === 1,
    `the crash did not leave A's copy from before P and Q: ${JSON.stringify(facts.copyAfterCrash)}`);
  const staleMarks = counts(JSON.stringify(one.copy));
  check(staleMarks[markX.trim()] === 1 && staleMarks[markP.trim()] === 0 && staleMarks[markQ.trim()] === 0, `the stale copy holds ${JSON.stringify(staleMarks)}`);
  check(one.copy.held?.[copyId]?.minted === 1, `the stale copy's allocator minted ${one.copy.held?.[copyId]?.minted}, not 1`);
  facts.outcome = "stale";
  return { stale: true, facts, doc, file, mine, theirs, marks, counts, bPage, bTab, copyId };
}

/// Keep my edits asked with an unknown outcome over a stale copy whose edit
/// the server already holds (see the header).
async function staleCopyLeg(ctx, legs, dir) {
  const name = "keep-stale-doubling-history";
  const proxy = await startDocHoldProxy({ targetUrl: new URL(ctx.serverUrl).origin + "/" });
  const record = { attempts: [] };
  const leg = { name, proxy, record, more: [] };
  legs.push(leg);
  let made = null;
  for (let attempt = 1; attempt <= STALE_ATTEMPTS && made === null; attempt++) {
    const tried = await makeStaleCopy(ctx, leg, dir, attempt);
    record.attempts.push(tried.facts);
    if (tried.stale) made = tried;
  }
  check(made !== null, `no attempt of ${STALE_ATTEMPTS} left the copy from before P and Q; each was written again before A's renderer was paused: ${JSON.stringify(record.attempts.map((a) => ({ attempt: a.attempt, crash: a.crash, copies: a.copyAfterCrash?.copies })))}`);
  const { doc, file, mine, theirs, marks, counts, bPage, bTab, copyId } = made;
  const [markX, markP, markQ] = marks;
  const { texts, copyBefore, crash: crashed, serverBefore, copyAfterCrash } = made.facts;
  Object.assign(record, { staleAttempt: made.facts.attempt, texts, copyBefore, crash: crashed, serverBefore, copyAfterCrash });

  // A new window of the origin opens the file and resumes the copy.
  const { page, wire } = await openReplicaPage(ctx.browser, proxiedUrl(ctx.serverUrl, proxy.url, `replica-374-${name}-after-${RUN}`));
  Object.assign(leg, { page, wire });
  leg.syncs = await watchSyncs(page);
  const opened = quietMark(proxy, leg.syncs, doc);
  const sTab = await openTab(page, doc, mine);
  check(sTab !== null, "the new window holds the copy's text without a hub");
  const asked = await until("the new window asking which text to keep", 30_000, async () => {
    const hub = hubOf(await readHubs(page), sTab);
    const banner = await readBanner(page, doc);
    return hub?.question && banner ? { hub, banner } : null;
  }, async () => ({ hub: hubOf(await readHubs(page), sTab), banner: await readBanner(page, doc), received: wire.received(doc).map((f) => f.type) }));
  const attaches = wire.socketsFor(doc).map((s) => ({ client: s.query.client === copyId ? "c1" : "other", version: s.query.version ?? null, base: "base_sha256" in s.query, snapshot: s.query.snapshot ?? null }));
  const catchUp = wire.received(doc, "updates").flatMap((f) => entriesOf(f.frame)).filter((e) => e.client === copyId).map((e) => e.seq);
  const snap = wire.received(doc, "snapshot").at(-1)?.frame ?? null;
  const editorText = await readEditor(page, doc);
  record.question = {
    ...asked.hub.question, buttons: asked.banner.buttons,
    unknownSentence: asked.banner.text.includes(UNKNOWN_OUTCOME), why: asked.hub.question.why,
    mine: { length: editorText?.length ?? null, sha256: editorText === null ? null : sha(editorText), isT: editorText === mine && asked.hub.text === mine, markers: counts(editorText) },
    theirs: { length: asked.banner.other?.length ?? null, sha256: asked.banner.other === null ? null : sha(asked.banner.other), isServerText: asked.banner.other === theirs, markers: counts(asked.banner.other) },
    attaches, catchUpSeqsOfC1: catchUp, snapshot: snap && { version: snap.version, reset: snap.reset ?? null },
  };
  check(asked.hub.question.unknownOutcome === true, `the question's unknownOutcome is ${asked.hub.question.unknownOutcome}`);
  check(asked.hub.question.why === "unknown-outcome", `the question asks for ${asked.hub.question.why}, not unknown-outcome`);
  check(asked.banner.text.includes(QUESTION_UNKNOWN) && asked.banner.text.includes(UNKNOWN_OUTCOME), `the banner reads ${JSON.stringify(asked.banner.text)}`);
  check(asked.banner.buttons.includes("Keep my edits") && asked.banner.buttons.includes("Use the current text"), `the question offers ${JSON.stringify(asked.banner.buttons)}`);
  check(record.question.mine.isT, `the tab does not hold the copy's text T while it asks: ${JSON.stringify(record.question.mine)}`);
  check(record.question.theirs.isServerText, `the question's other text is not the server's: ${JSON.stringify(record.question.theirs)}`);
  check(attaches[0]?.client === "c1" && attaches[0].version === "0" && attaches[0].base && attaches[0].snapshot === null,
    `the new window's first attach is not c1 at its stale base: ${JSON.stringify(attaches)}`);
  check(catchUp.some((seq) => seq > 1), `the server's catch-up named no number of c1 past 1: ${JSON.stringify(catchUp)}`);
  check(attaches.slice(1).some((a) => a.snapshot === "1") && snap !== null, `no attach with snapshot=1 answered by a snapshot: ${JSON.stringify(attaches)}`);
  check(diskText(file) === theirs, "the disk moved before the answer");

  // Nothing goes out while it asks.
  await sleep(1_000);
  const asking = await assertNothingSent(proxy, leg.syncs, doc, opened, "the new window before the answer");
  record.pushesWhileAsking = asking.pushes;
  record.syncsWhileAsking = asking.syncs;

  // Keep my edits: exactly T, under a fresh id.
  const answeredAt = Date.now();
  const pushesBefore = wire.sent(doc, "push").length;
  await clickAnswer(page, doc, "Keep my edits");
  const end = await settled(page, doc, sTab, mine, "the new window holding exactly T after Keep my edits");
  await settled(bPage, doc, bTab, mine, "B holding exactly T after Keep my edits");
  await until("the disk holding exactly T", 30_000, () => diskText(file) === mine, () => ({ disk: counts(diskText(file)) }));
  const keep = wire.sent(doc, "push").slice(pushesBefore).flatMap((f) => entriesOf(f.frame));
  const disk = diskText(file);
  const bText = await readEditor(bPage, doc);
  record.keep = {
    entries: keep.map((e) => ({ client: e.client === copyId ? "c1" : "fresh", seq: e.seq })),
    question: end.hub?.question ?? null,
    markers: { window: counts(end.doc), b: counts(bText), disk: counts(disk) },
    exact: { window: end.doc === mine, b: bText === mine, disk: disk === mine },
  };
  check(keep.length > 0 && keep.every((e) => e.client !== copyId) && keep[0].seq === 1, `Keep my edits did not go out under a fresh id from 1: ${JSON.stringify(record.keep.entries)}`);
  check(end.hub?.question === null, `the new window still asks after Keep my edits: ${JSON.stringify(end.hub?.question)}`);
  for (const [where, m] of Object.entries(record.keep.markers)) {
    check(m[markX.trim()] === 1 && m[markP.trim()] === 0 && m[markQ.trim()] === 0, `${where} after Keep my edits holds ${JSON.stringify(m)}`);
  }
  check(Object.values(record.keep.exact).every(Boolean), `the new window, B and the disk do not all hold exactly T: ${JSON.stringify(record.keep.exact)}`);
  await assertAlternative(page, theirs, answeredAt, record);

  record.prompts = await readPrompts(page);
  record.putCount = proxy.putCount(doc);
  record.arms = proxy.verifyArms();
  proxy.assertClean();
  check(record.putCount === 0, `${record.putCount} PUT of the replica file`);
  for (const p of [page, bPage]) await p.close().catch(() => {});
  await proxy.close();
}

export default {
  name: "replica-reset-choice",
  async run(ctx) {
    const dir = `replica-374-${RUN}`;
    mkdirSync(join(ctx.workspaceDir, dir));
    const legs = [];
    const record = {
      legs: {},
      gaps: [{ skipped: "seven-day-expiry", reason: "the not-chosen copy's 7-day sweep runs at app load against COPY_TTL_MS; a browser run cannot move the clock (unit tests)" }],
    };
    try {
      const runs = [
        ["same-line-keep", () => askLeg(ctx, legs, dir, "same-line-keep", "sameLine", "mine")],
        ["mostly-replaced-use", () => askLeg(ctx, legs, dir, "mostly-replaced-use", "mostlyReplaced", "theirs")],
        ["keep-stale-doubling-history", () => staleCopyLeg(ctx, legs, dir)],
      ];
      for (const [name, runLeg] of runs) {
        try {
          await runLeg();
        } finally {
          const leg = legs.find((l) => l.name === name);
          if (leg) record.legs[name] = leg.record;
        }
      }
      return JSON.parse(maskTokens(JSON.stringify(record)));
    } catch (error) {
      const failed = legs[legs.length - 1];
      if (failed) {
        record.failedLeg = failed.name;
        record.trace = JSON.parse(failed.proxy.dumpTrace()).slice(-300);
        record.wire = failed.wire?.frames.slice(-80).map(({ socket, direction, type, at, frame }) => ({ socket, direction, type, at, reset: frame?.reset }));
        if (failed.page && !failed.page.isClosed()) await ctx.shot(`374-${failed.name}-failure`, failed.page).catch(() => {});
      }
      if (failed?.bPage && !failed.bPage.isClosed()) await ctx.shot(`374-${failed.name}-peer-failure`, failed.bPage).catch(() => {});
      error.smokeDetails = JSON.parse(maskTokens(JSON.stringify(record)));
      throw error;
    } finally {
      for (const leg of legs) {
        for (const page of [leg.page, leg.bPage, ...(leg.more ?? [])]) if (page && !page.isClosed()) await page.close().catch(() => {});
        await leg.proxy.close().catch(() => {});
      }
      rmSync(join(ctx.workspaceDir, dir), { recursive: true, force: true });
    }
  },
};
