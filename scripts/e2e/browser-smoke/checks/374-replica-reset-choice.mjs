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
// must stay empty, and no push may leave A while it asks.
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
// push, the disk keeps it, and A's text with both markers is the
// `not-chosen` copy.
//
// The tab then offers that copy with the seven-day wording. The seven-day
// expiry itself is a sweep at app load, which a browser run cannot reach
// without a clock: a named gap. Every leg forbids a
// PUT of its file and ends with `verifyArms()` and `assertClean()`.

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
  const aTab = await openTab(page, doc, seed);
  await settled(page, doc, aTab, seed, "A saved after its load");
  record.replica = { a: aTab !== null, b: bTab !== null };

  // A hears nothing more on its socket, and its next push never arrives.
  proxy.armFrame({ id: "mute-a", path: doc, direction: S2C, connection: 1, action: "drop", count: Infinity, deadlineMs: ARM_DEADLINE });
  proxy.armFrame({ id: "drop-a-push", path: doc, direction: C2S, type: "push", connection: 1, action: "drop", deadlineMs: ARM_DEADLINE });
  const { theirs, gone } = await setup.change({ bPage, doc, file, bTab, seed });
  const markA = ` A${RUN}a`;
  const mine = withFirstLine(seed, markA);
  await insertAt(page, doc, 1, markA);

  // The quiet socket goes after 4 s; the reattach is answered by a snapshot.
  const asked = await until("A asks which text to keep", 30_000, async () => {
    const hub = aTab ? hubOf(await readHubs(page), aTab) : null;
    const banner = await readBanner(page, doc);
    return hub?.question && banner ? { question: hub.question, banner } : null;
  }, async () => ({ hub: aTab ? hubOf(await readHubs(page), aTab)?.question ?? null : "no hub", banner: await readBanner(page, doc), received: wire.received(doc).map((f) => f.type) }));
  const askedSeq = proxy.trace().at(-1).seq;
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
  const whileAsking = proxy.trace().filter((e) => e.seq > askedSeq && e.event === "frame" && e.direction === C2S && e.type === "push").length;
  record.pushesWhileAsking = whileAsking;
  check(whileAsking === 0, `A sent ${whileAsking} push(es) while asking`);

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
  await clickAnswer(page, doc, "Use the current text");
  const end = await settled(page, doc, aTab, theirs, "A holding the current text after Use the current text");
  await assertAlternative(page, mineE, answeredAt, record);
  const pushes = proxy.trace().filter((e) => e.seq > before && e.event === "frame" && e.direction === C2S && e.type === "push").length;
  record.use = { pushes, question: end.hub?.question ?? null, disk: diskText(file) === theirs, b: (await readEditor(bPage, doc)) === theirs };
  check(pushes === 0, `Use the current text sent ${pushes} push(es)`);
  check(end.hub?.question === null, "A still asks after Use the current text");
  check(record.use.disk && record.use.b, `the disk or B moved off the current text: ${JSON.stringify(record.use)}`);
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
      for (const [name, setup, answer] of [["same-line-keep", "sameLine", "mine"], ["mostly-replaced-use", "mostlyReplaced", "theirs"]]) {
        try {
          await askLeg(ctx, legs, dir, name, setup, answer);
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
        for (const page of [leg.page, leg.bPage]) if (page && !page.isClosed()) await page.close().catch(() => {});
        await leg.proxy.close().catch(() => {});
      }
      rmSync(join(ctx.workspaceDir, dir), { recursive: true, force: true });
    }
  },
};
