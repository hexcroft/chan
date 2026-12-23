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
// - before attach: the relay drops the server's first `hello`;
// - during an uncertain push: the relay drops everything the server sends
//   on the first socket once the tab is attached, and a first marker is
//   typed, so its push is forwarded and never answered;
// - after a reconnect: the relay cuts the socket right after a first
//   marker's push, and the tab reattaches and settles before the path runs.
//
// Each must end with every marker once in the file and the tab saved, no
// PUT and no create. A Save in the first two phases must ask for its flush
// on the sync route with no push (attach-only). A close may ask first, as
// the drain is bounded; Keep editing then lets the tab settle and close.
//
// Save here: the file is deleted under a settled tab, and under one whose
// push is uncertain. Save here must send exactly one exclusive create,
// `POST /api/fs {path, is_dir: false, content: T}` with T the tab's text and
// no overwrite, and the file must end holding T.
//
// Overwrite disk and Use disk text: a disk conflict is made by writing (or
// deleting) the file from outside within the server's flush debounce after
// a push. Overwrite must resolve with `action: "overwrite"`, `disk_side` the
// conflict's side, and `disk_mtime_ns` its time (null for a deletion), and
// no text; Use disk text with `action: "reload"` and neither disk field.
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
// `SMOKE_378_LEGS` (comma-separated leg names) runs only those legs; an empty
// selection or an unknown name fails the check.

import { readFileSync, writeFileSync, mkdirSync, rmSync, existsSync } from "node:fs";
import { join } from "node:path";
import { createHash } from "node:crypto";
import { waitFor } from "../lib/drafts.mjs";
import { dispatchCommand } from "../lib/pane-strip.mjs";
import { startDocHoldProxy } from "../lib/doc-hold-proxy.mjs";
import { openReplicaPage, readPrompts, selectLegs } from "../lib/replica-e2e.mjs";
import {
  C2S, S2C, count, insertAtLineEnd, launcherSave, masked, openDoc, pageUrl, readHubs, readTab, recordTraffic, sleep,
  upstreamOf, waitSettled,
} from "./377-latesave-named-attach.mjs";

const RUN = Date.now().toString(36);
const SEED = "first line\n\nlast line\n";
const FLUSH_ERROR = "No space left on device (os error 28)";
const OVERWRITE = "Overwrite disk (revert external edits)";
const USE_DISK = "Use disk text (replace everyone's live edits)";

/// The one hub of the page, or null.
async function hubNow(page) {
  const hubs = (await readHubs(page)) ?? [];
  return hubs.length === 1 ? hubs[0] : null;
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

const sha256 = (text) => createHash("sha256").update(text, "utf8").digest("hex");
const isCreate = (r) => r.route === "fs" && r.method === "POST";
const isPut = (r) => r.route === "fs" && r.method === "PUT";

function relayCreates(proxy, path) {
  return { count: proxy.createCount(path), records: proxy.httpRecords().filter((r) => r.route === "create") };
}

function relayResolves(proxy) {
  return proxy.resolveRecords();
}

/// A fresh page through a fresh relay on a fresh file; `body` runs the leg.
async function runLeg(ctx, legs, name, body, { seed = SEED } = {}) {
  const leg = { name, status: "running" };
  legs.push(leg);
  const doc = `latesave-paths-${RUN}/${name}.md`;
  const file = join(ctx.workspaceDir, doc);
  writeFileSync(file, seed);
  const proxy = await startDocHoldProxy({ targetUrl: upstreamOf(ctx.serverUrl), deadlineMs: 90_000 });
  let page = null;
  try {
    proxy.forbid({ id: "no-put", method: "PUT", route: "fs", path: doc });
    ({ page } = await openReplicaPage(ctx.browser, pageUrl(ctx.serverUrl, `latesave-378-${name}-${RUN}`, new URL(proxy.url).port)));
    const traffic = await recordTraffic(page);
    const env = { ctx, proxy, page, traffic, doc, file, seed, leg };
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
    leg.trace = proxy.dumpTrace().slice(-20_000);
    if (page) {
      leg.tab = await readTab(page).catch(() => null);
      leg.hubs = await readHubs(page).catch(() => null);
      await ctx.shot(`378-${name}-failure`, page).catch(() => {});
    }
  } finally {
    if (page && !page.isClosed()) await page.close().catch(() => {});
    await proxy.close().catch(() => {});
  }
  return leg;
}

/// Open the leg's file and wait for it to be attached and settled.
async function openSettled(env) {
  await openDoc(env.page, env.doc, env.seed, env.leg.name);
  return waitSettled(env.page, env.seed, `${env.leg.name}: first attach`);
}

/// Hold the leg in a phase; answers what the phase typed.
async function enterPhase(env, phase) {
  const { proxy, page, traffic, doc } = env;
  if (phase === "before-attach") {
    const arm = proxy.armFrame({ id: "first-hello", path: doc, direction: S2C, type: "hello", action: "drop", ordinal: 1, count: 1 });
    await openDoc(page, doc, env.seed, env.leg.name);
    await arm.waitForHit(1, 30_000);
    return { typed: [] };
  }
  await openSettled(env);
  if (phase === "uncertain-push") {
    const pushes = traffic.sent.filter((f) => f.type === "push").length;
    proxy.armFrame({ id: "first-socket-silent", path: doc, direction: S2C, connection: 1, action: "drop", count: Infinity });
    await insertAtLineEnd(page, " M1", 1);
    await waitFor(`${env.leg.name}: M1's push on the wire`, 10_000, () => traffic.sent.filter((f) => f.type === "push").length > pushes || null);
    return { typed: ["M1"] };
  }
  if (phase === "after-reconnect") {
    const cut = proxy.armFrame({ id: "first-push-cut", path: doc, direction: C2S, type: "push", action: "disconnect", when: "after", ordinal: 1, count: 1 });
    await insertAtLineEnd(page, " M1", 1);
    await cut.waitForHit(1, 15_000);
    const want = SEED.replace("first line", "first line M1");
    await waitSettled(page, want, `${env.leg.name}: settled after the reconnect`);
    if (traffic.sockets.length < 2) throw new Error(`${env.leg.name}: the tab did not reconnect`);
    return { typed: ["M1"] };
  }
  throw new Error(`unknown phase ${phase}`);
}

/// The save-path matrix: one leg per phase and path.
async function savePathLeg(env, phase, path) {
  const { page, traffic, doc, file } = env;
  const { typed } = await enterPhase(env, phase);
  const out = { phase, path, typed: [...typed, "M2"] };
  const syncsBefore = traffic.requests.filter((r) => r.route === "sync").length;
  await insertAtLineEnd(page, " M2", 3);
  let want = SEED.replace("last line", "last line M2");
  if (typed.includes("M1")) want = want.replace("first line", "first line M1");
  await waitFor(`${env.leg.name}: M2 in the editor`, 10_000, async () => (await readTab(page)).doc === want || null);
  if (path === "save") {
    const save = await launcherSave(page);
    if (!save.listed) throw new Error(`${env.leg.name}: the launcher does not list Save file: ${save.error}`);
    const sync = await waitFor(`${env.leg.name}: the Save's flush request`, 15_000, () =>
      traffic.requests.slice(syncsBefore).find((r) => r.route === "sync" && r.body?.flush === true) ?? null);
    out.saveSync = { push: !!sync.body.push, status: sync.status };
    if (phase !== "after-reconnect" && sync.body.push) {
      throw new Error(`${env.leg.name}: the Save sent a push on the sync route while the tab's attachment was unproved`);
    }
  }
  if (path === "close") {
    await dispatchCommand(page, "app.tab.close");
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
    await waitSettled(page, want, `${env.leg.name}: settled`, 40_000);
  }
  await waitFor(`${env.leg.name}: the file holding every marker`, 20_000, () => readFileSync(file, "utf8") === want || null)
    .catch((error) => { throw new Error(`${error.message}; it reads ${JSON.stringify(readFileSync(file, "utf8"))}`); });
  await sleep(1_500);
  const disk = readFileSync(file, "utf8");
  out.once = out.typed.map((m) => count(disk, m));
  if (disk !== want || out.once.some((n) => n !== 1)) throw new Error(`${env.leg.name}: the file reads ${JSON.stringify(disk)}`);
  const creates = traffic.requests.filter(isCreate);
  if (creates.length || env.proxy.createCount(doc)) {
    throw new Error(`${env.leg.name}: the page created files: ${JSON.stringify(creates.map((r) => r.body?.path))}, relay ${env.proxy.createCount(doc)}`);
  }
  const prompts = ((await readPrompts(page))?.prompts ?? []).filter((p) => !(path === "close" && p.kind === "confirm"));
  out.prompts = prompts;
  if (prompts.length) throw new Error(`${env.leg.name}: the page asked ${JSON.stringify(prompts)}`);
  return out;
}

/// Delete the file under the tab and press Save here.
async function saveHereLeg(env, uncertain) {
  const { proxy, page, traffic, doc, file } = env;
  await openSettled(env);
  let want = SEED.replace("first line", "first line M1");
  if (uncertain) {
    proxy.armFrame({ id: "first-socket-silent", path: doc, direction: S2C, connection: 1, action: "drop", count: Infinity });
  }
  await insertAtLineEnd(page, " M1", 1);
  // The server writes M1 before the file goes, so the deletion is a removal, not a conflict.
  await waitFor(`${env.leg.name}: M1 in the file`, 15_000, () => readFileSync(file, "utf8") === want || null);
  if (!uncertain) await waitSettled(page, want, `${env.leg.name}: settled`);
  await sleep(1_200);
  rmSync(file);
  const banner = await waitFor(`${env.leg.name}: the missing-file banner`, 30_000, async () =>
    (await readBanner(page)).find((b) => b.text.startsWith("This file is no longer on the server.")) ?? null);
  // An edit made while the file is gone is part of T.
  await insertAtLineEnd(page, " M2", 3);
  want = want.replace("last line", "last line M2");
  await waitFor(`${env.leg.name}: M2 in the editor`, 10_000, async () => (await readTab(page)).doc === want || null);
  await clickBanner(page, "Save here");
  const create = await waitFor(`${env.leg.name}: the create`, 15_000, () => traffic.requests.find(isCreate) ?? null);
  await waitFor(`${env.leg.name}: the create's answer`, 15_000, () => create.status ?? null);
  await waitSettled(page, want, `${env.leg.name}: settled after Save here`, 40_000);
  await waitFor(`${env.leg.name}: the file back with T`, 20_000, () => (existsSync(file) && readFileSync(file, "utf8") === want) || null);
  await sleep(1_500);
  const creates = traffic.requests.filter(isCreate);
  const body = creates[0].body ?? {};
  const out = {
    uncertain, banner: banner.buttons, creates: creates.length, status: create.status,
    body: { path: body.path, is_dir: body.is_dir, overwrite: body.overwrite ?? null, contentIsT: body.content === want, keys: Object.keys(body).sort() },
    relay: relayCreates(proxy, doc), disk: readFileSync(file, "utf8"),
  };
  if (creates.length !== 1) throw new Error(`${env.leg.name}: ${creates.length} creates`);
  if (body.path !== doc || body.is_dir !== false || body.content !== want || body.overwrite === true) {
    throw new Error(`${env.leg.name}: the create is not exclusive with T: ${JSON.stringify(out.body)}`);
  }
  if (create.status !== 201) throw new Error(`${env.leg.name}: the create answered ${create.status}`);
  {
    const rec = out.relay.records.filter((r) => r.path === doc);
    out.relay.mine = rec.map((r) => ({ isDir: r.isDir, contentBytes: r.contentBytes, sameContent: r.contentSha256 === sha256(want), status: r.status }));
    if (out.relay.count !== 1 || rec.length !== 1 || rec[0].isDir !== false || rec[0].contentSha256 !== sha256(want)) {
      throw new Error(`${env.leg.name}: the relay's create records ${JSON.stringify(out.relay.mine)}`);
    }
    delete out.relay.records;
  }
  if (out.disk !== want) throw new Error(`${env.leg.name}: the file reads ${JSON.stringify(out.disk)}`);
  return out;
}

/// A disk conflict: a push, then the file written (or deleted) from outside
/// inside the server's flush debounce. Answers the reading's disk side.
async function makeConflict(env, outside) {
  const { page, traffic, file } = env;
  await openSettled(env);
  for (let attempt = 1; attempt <= 3; attempt++) {
    const pushes = traffic.sent.filter((f) => f.type === "push").length;
    await insertAtLineEnd(page, ` M${attempt}`, 1);
    await waitFor(`${env.leg.name}: the push`, 10_000, () => traffic.sent.filter((f) => f.type === "push").length > pushes || null);
    if (outside === "delete") rmSync(file, { force: true });
    else writeFileSync(file, `outside edit ${attempt}\n\nlast line\n`);
    const conflict = await waitFor(`${env.leg.name}: the conflict`, 8_000, async () => {
      const hub = await hubNow(page);
      return hub?.reading?.conflict ? hub.reading.conflictDisk ?? { mtimeNs: undefined, side: undefined } : null;
    }).catch(() => null);
    if (conflict) return { attempt, conflictDisk: conflict };
    // The server took the outside text first; try again over the new disk text.
    if (outside === "delete") writeFileSync(file, SEED);
    await sleep(1_500);
  }
  throw new Error(`${env.leg.name}: no disk conflict in 3 tries; reading ${JSON.stringify((await hubNow(page))?.reading)}`);
}

async function resolveLeg(env, outside, action) {
  const { proxy, page, traffic, file } = env;
  const made = await makeConflict(env, outside);
  const label = action === "overwrite" ? OVERWRITE : USE_DISK;
  await waitFor(`${env.leg.name}: the ${label} button`, 15_000, async () =>
    (await readBanner(page)).some((b) => b.buttons.includes(label)) || null);
  const textBefore = (await readTab(page)).doc;
  await clickBanner(page, label);
  // The tab asks first, with the same words on its confirm button.
  const question = await waitFor(`${env.leg.name}: the confirm question`, 10_000, () => readQuestion(page));
  if (!question.buttons.includes(label)) throw new Error(`${env.leg.name}: the question offers ${JSON.stringify(question.buttons)}`);
  if (traffic.requests.some((r) => r.route === "resolve")) throw new Error(`${env.leg.name}: the resolution went before the answer`);
  await page.evaluate((wanted) => {
    [...document.querySelectorAll(".modal button")].find((b) => b.textContent?.trim() === wanted)?.click();
  }, label);
  const request = await waitFor(`${env.leg.name}: the resolve request`, 15_000, () =>
    traffic.requests.find((r) => r.route === "resolve") ?? null);
  await waitFor(`${env.leg.name}: the resolve answer`, 15_000, () => request.status ?? null);
  const body = request.body ?? {};
  const out = {
    outside, action, attempt: made.attempt, question: question.title, conflictDisk: made.conflictDisk, status: request.status,
    body: { ...body, text: undefined, content: undefined }, keys: Object.keys(body).sort(), relay: relayResolves(proxy),
  };
  const failures = [];
  if (body.action !== action) failures.push(`action ${JSON.stringify(body.action)}`);
  if ("text" in body || "content" in body || Object.values(body).some((v) => v === textBefore)) failures.push("the body carries text");
  if (action === "overwrite") {
    if (body.disk_side !== made.conflictDisk.side || typeof body.disk_side !== "string") failures.push(`disk_side ${JSON.stringify(body.disk_side)} not the conflict's ${JSON.stringify(made.conflictDisk.side)}`);
    if (!("disk_mtime_ns" in body)) failures.push("no disk_mtime_ns");
    const mtime = made.conflictDisk.mtimeNs ?? null;
    if (body.disk_mtime_ns !== mtime) failures.push(`disk_mtime_ns ${JSON.stringify(body.disk_mtime_ns)} not ${JSON.stringify(mtime)}`);
    if (outside === "delete" && body.disk_mtime_ns !== null) failures.push("a deletion's time is not null");
    if (outside === "write" && typeof body.disk_mtime_ns !== "string") failures.push("a written side's time is not a string");
  } else if ("disk_side" in body || "disk_mtime_ns" in body) {
    failures.push("Use disk text names a disk side");
  }
  {
    const rec = out.relay.find((r) => r.path === env.doc && r.fields?.action === action) ?? null;
    const fields = rec?.fields ?? {};
    out.relayRecord = rec;
    if (!rec) failures.push(`the relay recorded no ${action} resolve: ${JSON.stringify(out.relay)}`);
    else if (Object.values(fields).some((v) => v?.hasText)) failures.push("the relay saw text in the resolve");
    else if (action === "overwrite" && (fields.disk_side !== body.disk_side || fields.disk_mtime_ns !== body.disk_mtime_ns)) {
      failures.push(`the relay's record names another disk side: ${JSON.stringify(fields)}`);
    } else if (action === "reload" && ("disk_side" in fields || "disk_mtime_ns" in fields)) {
      failures.push("the relay's reload record names a disk side");
    }
  }
  if (failures.length) throw new Error(`${env.leg.name}: ${failures.join("; ")}; body keys ${JSON.stringify(out.keys)}`);
  const disk = action === "overwrite" ? textBefore : readFileSync(file, "utf8");
  await waitSettled(page, disk, `${env.leg.name}: settled after the resolution`, 40_000);
  await waitFor(`${env.leg.name}: the file after the resolution`, 20_000, () => (existsSync(file) && readFileSync(file, "utf8") === disk) || null);
  out.end = readFileSync(file, "utf8");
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
    const pushes = traffic.sent.filter((f) => f.type === "push").length;
    await insertAtLineEnd(page, " M1", 1);
    if (which === "unsaved") {
      await waitFor(`${env.leg.name}: the push`, 10_000, () => traffic.sent.filter((f) => f.type === "push").length > pushes || null);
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
    plan.push(["save-here-settled", (env) => saveHereLeg(env, false)]);
    plan.push(["save-here-uncertain-push", (env) => saveHereLeg(env, true)]);
    plan.push(["overwrite-written", (env) => resolveLeg(env, "write", "overwrite")]);
    plan.push(["overwrite-deleted", (env) => resolveLeg(env, "delete", "overwrite")]);
    plan.push(["use-disk-text", (env) => resolveLeg(env, "write", "reload")]);
    for (const which of ["saved", "unsaved", "offline", "copy-warning", "flush-error"]) {
      plan.push([`reading-${which}`, (env) => readingLeg(env, which)]);
    }
    const selected = selectLegs("SMOKE_378_LEGS", plan.map(([name]) => name));
    mkdirSync(join(ctx.workspaceDir, `latesave-paths-${RUN}`), { recursive: true });
    const legs = [];
    for (const [name, body] of plan) {
      if (selected.includes(name)) await runLeg(ctx, legs, name, body);
    }
    const gaps = [
      "Overwrite disk before attach: a tab shows a disk conflict only from an attached session's word, so there is none to resolve before the first attach",
      "Overwrite disk during an uncertain push: not driven; the conflict legs run on a settled attachment",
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
