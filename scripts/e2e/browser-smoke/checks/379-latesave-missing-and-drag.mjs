// Every way out of a live tab's missing file keeps its text, and a tab moved
// to another window keeps its unconfirmed text where it was until that text
// lands.
//
// Engine: headless Chrome through puppeteer-core. It says nothing about
// WebKit.
//
// Each leg loads a fresh page through a relay (`lib/doc-hold-proxy.mjs`) on a
// file of its own, with `PUT /api/fs` of that file forbidden; devtools reads
// the page's own requests and frames, and a watcher started before any page
// script (`lib/replica-e2e.mjs`) records every question the page shows.
//
// Unchecked, then missing. A marker is typed and settled; the relay cuts
// the tab's socket before a second marker's push reaches the server, and
// devtools takes the page offline before it redials. The file is deleted
// from outside, and the page stays offline past the server's detach grace
// (30 s), so the server drops the session and the tab hears nothing of the
// removal. Back online, its attach is refused (`attach-failed`), and the
// read of the file it then makes is answered 500 by the relay, once: the tab
// must say the server refused live editing and could not say whether the
// file is there, retrying, with T kept. The next read gets the server's real
// 404: the tab must say the file is no longer on the server, with T kept.
// Save here then puts T back.
//
// Save here over a changed file. Under a missing file, Save here's create
// is held at its answer while the file is written with other text from
// outside. Released, the tab must find the file holding other text and ask,
// with T kept in the editor, the outside text untouched on disk and one
// create sent. Keep my edits then publishes T, which must land once.
//
// Missing-file Close. A marker's push is dropped by the relay before the
// server sees it, and the file is deleted: the tab shows the missing file.
// Its Close keeps the text on this device: the file is written back with
// its old text and opened again in the same window, which must offer the
// kept copy; Restore takes it, and T must land once by push, with no PUT and
// no create.
//
// Cross-window drag. Page A (through the relay) holds a file with a marker
// T whose push the relay drops, and page B (the server's own origin) is
// another window. A's tab is dragged to B through the app's own dragstart,
// drop and dragend handlers with a replayed DataTransfer, as check 124 does.
// B must open the file without T. After the local drain bound (2000 ms) A
// must still hold the tab, T and the notice that it stays, having made no
// sync request meanwhile. A's own redial then sends T, which must land once,
// in B too. Then a clean move: T5 is typed, its push answered and written to
// disk, while the relay drops every `flush` frame A would hear from before
// T5 until A's tab is gone. B must claim the drop, A's dragend must run, and
// A's tab must close inside the drain bound having heard no flush and made no
// sync request, so a close that waited for the disk cannot pass; T5 must
// then show in B.
// No page may show a first-attach question, a changed-on-disk banner or any
// other question.
//
// `SMOKE_379_LEGS` (comma-separated leg names) runs only those legs; an empty
// selection or an unknown name fails the check.

import { readFileSync, writeFileSync, mkdirSync, rmSync, existsSync } from "node:fs";
import { join } from "node:path";
import { waitFor } from "../lib/drafts.mjs";
import { startDocHoldProxy } from "../lib/doc-hold-proxy.mjs";
import { openReplicaPage, readPrompts, selectLegs } from "../lib/replica-e2e.mjs";
import { openFileTab, showFiles } from "../lib/files.mjs";
import {
  C2S, S2C, count, entriesOf, insertAtLineEnd, masked, openDoc, pageUrl, readHubs, readTab, recordTraffic, sleep,
  upstreamOf, waitSettled,
} from "./377-latesave-named-attach.mjs";

const RUN = Date.now().toString(36);
const SEED = "first line\n\nlast line\n";
const DRAIN_MS = 2_000;
// The server drops a session with no socket this long after its last one left.
const DETACH_GRACE_MS = 30_000;
const UNCHECKED = "The server refused live editing for this file and could not say whether the file is still there. Retrying.";
const MISSING = "This file is no longer on the server.";
const CROSS_TAB_MIME = "application/x-chan-tab+json";

async function hubNow(page) {
  const hubs = (await readHubs(page)) ?? [];
  return hubs.length === 1 ? hubs[0] : null;
}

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

const statusText = (page) => page.evaluate(() => document.querySelector(".app-statusbar")?.innerText ?? "");
const tabOpen = (page, path) =>
  page.evaluate((wanted) => [...document.querySelectorAll(".pane .tab")].some((el) => el.getAttribute("title") === wanted), path);
const isCreate = (r) => r.route === "fs" && r.method === "POST";
const isPut = (r) => r.route === "fs" && r.method === "PUT";
const relayPrompts = async (page) => (await readPrompts(page))?.prompts ?? [{ kind: "no prompt watcher" }];

/// A fresh page through a fresh relay on a fresh file; `body` runs the leg.
async function runLeg(ctx, legs, name, body) {
  const leg = { name, status: "running" };
  legs.push(leg);
  const doc = `latesave-missing-${RUN}/${name}.md`;
  const file = join(ctx.workspaceDir, doc);
  const pages = [];
  let proxy = null;
  try {
    writeFileSync(file, SEED);
    proxy = await startDocHoldProxy({ targetUrl: upstreamOf(ctx.serverUrl), deadlineMs: 90_000 });
    proxy.forbid({ id: "no-put", method: "PUT", route: "fs", path: doc });
    const { page } = await openReplicaPage(ctx.browser, pageUrl(ctx.serverUrl, `latesave-379-${name}-${RUN}`, new URL(proxy.url).port));
    pages.push(page);
    const traffic = await recordTraffic(page);
    const env = { ctx, proxy, page, traffic, doc, file, leg, pages };
    leg.details = await body(env);
    const puts = traffic.requests.filter((r) => isPut(r)).length;
    leg.puts = { relay: proxy.putCount(doc), page: puts };
    if (proxy.putCount(doc) || puts) throw new Error(`${name}: the page sent PUT /api/fs: ${JSON.stringify(leg.puts)}`);
    leg.arms = proxy.verifyArms();
    proxy.assertClean();
    leg.status = "pass";
  } catch (error) {
    leg.status = "fail";
    leg.error = error.message.slice(0, 2_000);
    leg.trace = proxy ? proxy.dumpTrace().slice(-20_000) : null;
    leg.tabs = [];
    for (const page of pages) {
      if (page.isClosed()) continue;
      leg.tabs.push({ tab: await readTab(page).catch(() => null), hubs: await readHubs(page).catch(() => null) });
      await ctx.shot(`379-${name}-failure-${leg.tabs.length}`, page).catch(() => {});
    }
  } finally {
    for (const page of pages) if (!page.isClosed()) await page.close().catch(() => {});
    if (proxy) await proxy.close().catch(() => {});
  }
  return leg;
}

async function openSettled(env, page = env.page) {
  await openDoc(page, env.doc, SEED, env.leg.name);
  return waitSettled(page, SEED, `${env.leg.name}: first attach`);
}

/// A 500 on the file check after a refused attach, then the real 404.
async function uncheckedThenMissing(env) {
  const { proxy, page, traffic, doc, file } = env;
  await openSettled(env);
  let want = SEED.replace("first line", "first line T1");
  await insertAtLineEnd(page, " T1", 1);
  await waitSettled(page, want, `${env.leg.name}: T1 settled`);
  await waitFor(`${env.leg.name}: T1 in the file`, 15_000, () => readFileSync(file, "utf8") === want || null);
  // The page's socket is cut and the page goes offline, so the server's
  // session at the path loses its last socket; the file is deleted and the
  // session outlives its detach grace, so the next attach finds no session
  // and no file.
  const cdp = await page.createCDPSession();
  await cdp.send("Network.enable");
  let online = true;
  try {
    // An open socket outlives the emulation, so the relay cuts it before the
    // next push reaches the server, T2 staying unconfirmed in the tab, and the
    // page goes offline before its redial.
    const cut = proxy.armFrame({ id: "cut-offline", path: doc, direction: C2S, type: "push", action: "disconnect", when: "before", ordinal: 1, count: 1 });
    await insertAtLineEnd(page, " T2", 3);
    want = want.replace("last line", "last line T2");
    await cut.waitForHit(1, 10_000);
    await cdp.send("Network.emulateNetworkConditions", { offline: true, latency: 0, downloadThroughput: -1, uploadThroughput: -1 });
    online = false;
    await waitFor(`${env.leg.name}: the page's sockets closed offline`, 15_000, () => traffic.sockets.every((s) => s.closedAt !== null) || null);
    const offlineAt = Date.now();
    rmSync(file);
    await sleep(DETACH_GRACE_MS + 10_000);
    const getsBefore = traffic.requests.filter((r) => r.route === "fs" && r.method === "GET" && r.path === doc).length;
    const check500 = proxy.armHttp({ id: "check-500", route: "fs", method: "GET", path: doc, action: "respond", status: 500, json: { error: "smoke" }, count: 1 });
    await cdp.send("Network.emulateNetworkConditions", { offline: false, latency: 0, downloadThroughput: -1, uploadThroughput: -1 });
    online = true;
    await check500.waitForHit(1, 60_000).catch(() => {
      throw new Error(`${env.leg.name}: the tab made no file check after its refused attach; sockets ${traffic.sockets.length}, received ${JSON.stringify(traffic.received.slice(-6).map((f) => [f.socket, f.type, f.body?.reason ?? null]))}`);
    });
    const unchecked = await waitFor(`${env.leg.name}: the unchecked banner`, 10_000, async () => {
      const hub = await hubNow(page);
      const banner = (await readBanner(page)).find((b) => b.text.startsWith(UNCHECKED));
      return banner && hub?.reading?.unchecked ? { banner, reading: hub.reading.status, doc: (await readTab(page)).doc } : null;
    }).catch(async (error) => { throw new Error(`${error.message}; banners ${JSON.stringify(await readBanner(page))}, hub ${JSON.stringify(await hubNow(page))}`); });
    const missing = await waitFor(`${env.leg.name}: the missing banner after the real 404`, 60_000, async () => {
      const hub = await hubNow(page);
      const banner = (await readBanner(page)).find((b) => b.text.startsWith(MISSING));
      return banner && hub?.reading?.missing ? { banner, reading: hub.reading.status, doc: (await readTab(page)).doc } : null;
    });
    const gets = traffic.requests.filter((r) => r.route === "fs" && r.method === "GET" && r.path === doc).slice(getsBefore);
    const refusals = traffic.received.filter((f) => f.type === "error").map((f) => f.body?.reason ?? null);
    const out = { offlineMs: Date.now() - offlineAt, unchecked, missing, checks: gets.map((g) => g.status), refusals };
    if (unchecked.doc !== want || missing.doc !== want) throw new Error(`${env.leg.name}: T was not kept: ${JSON.stringify(out)}`);
    if (!gets.some((g) => g.status === 500) || !gets.some((g) => g.status === 404)) throw new Error(`${env.leg.name}: the checks answered ${JSON.stringify(out.checks)}`);
    if (!refusals.includes("attach-failed")) throw new Error(`${env.leg.name}: no attach was refused: ${JSON.stringify(refusals)}`);
    if (existsSync(file)) throw new Error(`${env.leg.name}: the file came back`);
    // Leave nothing at risk: put T back by Save here.
    await clickBanner(page, "Save here");
    await waitSettled(page, want, `${env.leg.name}: settled after Save here`, 40_000);
    return out;
  } finally {
    if (!online) {
      await cdp.send("Network.emulateNetworkConditions", { offline: false, latency: 0, downloadThroughput: -1, uploadThroughput: -1 }).catch(() => {});
    }
    await cdp.detach().catch(() => {});
  }
}

/// Save here whose created file changes before the tab reads it back.
async function saveHereOverChange(env) {
  const { proxy, page, traffic, doc, file } = env;
  await openSettled(env);
  rmSync(file);
  await waitFor(`${env.leg.name}: the missing banner`, 30_000, async () =>
    (await readBanner(page)).find((b) => b.text.startsWith(MISSING)) ?? null);
  const want = SEED.replace("last line", "last line T2");
  await insertAtLineEnd(page, " T2", 3);
  await waitFor(`${env.leg.name}: T in the editor`, 10_000, async () => (await readTab(page)).doc === want || null);
  const hold = proxy.armHttp({ id: "create-held", route: "create", path: doc, action: "holdResponse", count: 1 });
  await clickBanner(page, "Save here");
  await hold.waitForHeld(1, 15_000);
  const created = readFileSync(file, "utf8");
  const outside = "outside text\n";
  writeFileSync(file, outside);
  await sleep(500);
  hold.release();
  const asked = await waitFor(`${env.leg.name}: the tab asking`, 20_000, async () => {
    const hub = await hubNow(page);
    const status = await statusText(page);
    return hub?.question || /now hold different text/.test(status) ? { question: hub?.question ?? null, status, doc: (await readTab(page)).doc, banners: await readBanner(page) } : null;
  }).catch(async (error) => { throw new Error(`${error.message}; hub ${JSON.stringify(await hubNow(page))}, status ${JSON.stringify(await statusText(page))}`); });
  const creates = traffic.requests.filter(isCreate);
  const out = { createdWithT: created === want, asked, creates: creates.length, diskWhileAsking: readFileSync(file, "utf8"), relayCreates: proxy.createCount?.(doc) ?? null };
  const failures = [];
  if (!out.createdWithT) failures.push(`the create wrote ${JSON.stringify(created)}`);
  if (asked.doc !== want) failures.push(`the editor holds ${JSON.stringify(asked.doc)}`);
  if (out.diskWhileAsking !== outside) failures.push(`the disk reads ${JSON.stringify(out.diskWhileAsking)} while the tab asks`);
  if (creates.length !== 1 || creates[0].body?.content !== want || creates[0].body?.is_dir !== false) failures.push(`creates ${creates.length}`);
  if (failures.length) throw new Error(`${env.leg.name}: ${failures.join("; ")}`);
  await waitFor(`${env.leg.name}: Keep my edits`, 15_000, async () =>
    (await readBanner(page)).some((b) => b.buttons.includes("Keep my edits")) || null);
  await clickBanner(page, "Keep my edits");
  await waitSettled(page, want, `${env.leg.name}: settled after Keep my edits`, 40_000);
  await waitFor(`${env.leg.name}: T on disk once`, 20_000, () => readFileSync(file, "utf8") === want || null)
    .catch((error) => { throw new Error(`${error.message}; it reads ${JSON.stringify(readFileSync(file, "utf8"))}`); });
  out.end = readFileSync(file, "utf8");
  return out;
}

/// Missing-file Close keeps the copy; reopen after recreate restores T once.
async function closeKeepsCopy(env) {
  const { proxy, page, traffic, doc, file } = env;
  await openSettled(env);
  const drop = proxy.armFrame({ id: "push-never-arrives", path: doc, direction: C2S, type: "push", action: "drop", ordinal: 1, count: 1 });
  const want = SEED.replace("first line", "first line T3");
  await insertAtLineEnd(page, " T3", 1);
  await drop.waitForHit(1, 10_000);
  rmSync(file);
  const missing = await waitFor(`${env.leg.name}: the missing banner`, 30_000, async () =>
    (await readBanner(page)).find((b) => b.text.startsWith(MISSING)) ?? null);
  await clickBanner(page, "Close");
  await waitFor(`${env.leg.name}: the tab closed`, 15_000, async () => !(await tabOpen(page, doc)) || null)
    .catch(async (error) => { throw new Error(`${error.message}; status ${JSON.stringify(await statusText(page))}`); });
  const kept = await page.evaluate((path) => Object.keys(localStorage).filter((k) => k.startsWith("chan:recovery:") && decodeURIComponent(k).includes(path)).length, doc);
  writeFileSync(file, SEED);
  await sleep(500);
  await showFiles(page);
  await openFileTab(page, doc);
  // The kept copy comes back as an offer, or by resume with no offer.
  const back = await waitFor(`${env.leg.name}: the kept text offered or resumed`, 30_000, async () => {
    const tab = await readTab(page);
    if (tab.doc === want) return { how: "resumed" };
    const offer = (await readBanner(page)).find((b) => b.buttons.some((label) => label.startsWith("Restore")));
    return offer ? { how: "offered", offer } : null;
  });
  if (back.how === "offered") await clickBanner(page, back.offer.buttons.find((label) => label.startsWith("Restore")));
  await waitSettled(page, want, `${env.leg.name}: settled with T`, 40_000);
  await waitFor(`${env.leg.name}: T on disk`, 20_000, () => readFileSync(file, "utf8") === want || null)
    .catch((error) => { throw new Error(`${error.message}; it reads ${JSON.stringify(readFileSync(file, "utf8"))}`); });
  await sleep(1_500);
  const disk = readFileSync(file, "utf8");
  const out = { missing: missing.buttons, keptKeys: kept, back, disk, once: count(disk, "T3"), creates: traffic.requests.filter(isCreate).length };
  if (disk !== want || out.once !== 1) throw new Error(`${env.leg.name}: the file reads ${JSON.stringify(disk)}`);
  if (out.creates) throw new Error(`${env.leg.name}: ${out.creates} creates`);
  return out;
}

/// Fire the app's dragstart on the strip tab titled `path` and return what it stamped.
function startDrag(page, path) {
  return page.evaluate((wanted) => {
    const tab = [...document.querySelectorAll(".tabs .tab")].find((el) => el.getAttribute("title") === wanted);
    if (!tab) throw new Error(`no tab ${wanted} to drag`);
    const store = new Map();
    const dataTransfer = {
      effectAllowed: "", dropEffect: "",
      setData: (type, value) => store.set(type, String(value)),
      getData: (type) => store.get(type) ?? "",
      setDragImage: () => {},
      get types() { return [...store.keys()]; },
    };
    const event = new Event("dragstart", { bubbles: true, cancelable: true });
    Object.defineProperty(event, "dataTransfer", { value: dataTransfer });
    tab.dispatchEvent(event);
    return Object.fromEntries(store);
  }, path);
}

/// Replay the payload as a drop on the target's strip; answers whether it was claimed.
function dropOnStrip(page, payload) {
  return page.evaluate((entries) => {
    const strip = document.querySelector(".tabs");
    if (!strip) throw new Error("no tab strip in the target window");
    const store = new Map(Object.entries(entries));
    const dataTransfer = {
      effectAllowed: "move", dropEffect: "move",
      setData: (type, value) => store.set(type, String(value)),
      getData: (type) => store.get(type) ?? "",
      setDragImage: () => {},
      get types() { return [...store.keys()]; },
    };
    const fire = (type) => {
      const event = new Event(type, { bubbles: true, cancelable: true });
      Object.defineProperty(event, "dataTransfer", { value: dataTransfer });
      strip.dispatchEvent(event);
      return event;
    };
    fire("dragover");
    return fire("drop").defaultPrevented;
  }, payload);
}

/// The source's dragend after an accepted drop.
function endDrag(page, path) {
  return page.evaluate((wanted) => {
    const tab = [...document.querySelectorAll(".tabs .tab")].find((el) => el.getAttribute("title") === wanted);
    if (!tab) return false;
    const event = new Event("dragend", { bubbles: true, cancelable: true });
    Object.defineProperty(event, "dataTransfer", { value: { dropEffect: "move", types: [], getData: () => "" } });
    tab.dispatchEvent(event);
    return true;
  }, path);
}

/// Read the editor of the tab titled `path` on `page`, wherever it is.
function readDocOf(page, path) {
  return page.evaluate((wanted) => {
    const tab = [...document.querySelectorAll(".pane .tab")].find((el) => el.getAttribute("title") === wanted);
    const view = tab?.closest(".pane")?.querySelector(".editor-wrap .editor-tab.active .cm-content")?.cmTile?.root?.view;
    return view ? view.state.doc.toString() : null;
  }, path);
}

async function dragLeg(env) {
  const { ctx, proxy, page, traffic, doc, file, pages } = env;
  const { page: other } = await openReplicaPage(ctx.browser, pageUrl(ctx.serverUrl, `latesave-379-drag-b-${RUN}`));
  pages.push(other);
  await openSettled(env);
  // Unconfirmed T: its first push never reaches the server.
  const drop = proxy.armFrame({ id: "push-dropped", path: doc, direction: C2S, type: "push", action: "drop", ordinal: 1, count: 1 });
  const want = SEED.replace("first line", "first line T4");
  await insertAtLineEnd(page, " T4", 1);
  await drop.waitForHit(1, 10_000);
  const pushedAt = Date.now();
  const syncsBefore = traffic.requests.filter((r) => r.route === "sync").length;
  await page.bringToFront();
  const payload = await startDrag(page, doc);
  if (!payload[CROSS_TAB_MIME]) throw new Error(`${env.leg.name}: the drag stamped ${JSON.stringify(Object.keys(payload))}`);
  await other.bringToFront();
  const claimed = await dropOnStrip(other, payload);
  if (!claimed) throw new Error(`${env.leg.name}: window B did not claim the drop`);
  const opened = await waitFor(`${env.leg.name}: window B holding the file`, 20_000, async () => {
    const text = await readDocOf(other, doc);
    return text !== null ? { text } : null;
  });
  await page.bringToFront();
  const endedAt = Date.now();
  if (!(await endDrag(page, doc))) throw new Error(`${env.leg.name}: A had no tab to end the drag on`);
  // Past the local drain bound A must still hold the tab, T and the notice.
  await sleep(DRAIN_MS + 600);
  const stay = { open: await tabOpen(page, doc), doc: (await readTab(page)).doc, status: await statusText(page), sinceDragEnd: Date.now() - endedAt, sincePush: Date.now() - pushedAt };
  const syncsDuringDrain = traffic.requests.filter((r) => r.route === "sync").slice(syncsBefore).length;
  const out = { stale: opened.text === SEED, opened: opened.text, stay, syncsDuringDrain };
  const failures = [];
  if (opened.text !== SEED) failures.push(`window B opened ${JSON.stringify(opened.text)}, not the file without T`);
  if (!stay.open) failures.push("A closed the tab inside the drain bound");
  if (stay.doc !== want) failures.push(`A holds ${JSON.stringify(stay.doc)}`);
  if (!stay.status.includes("was not saved and stays in this window.")) failures.push(`A's status reads ${JSON.stringify(stay.status)}`);
  if (syncsDuringDrain !== 0) failures.push(`A made ${syncsDuringDrain} sync requests inside the drain bound, which the relay did not hold`);
  if (failures.length) throw new Error(`${env.leg.name}: ${failures.join("; ")}`);
  // A's redial sends T; it lands once, in B too.
  await waitSettled(page, want, `${env.leg.name}: A settled after its redial`, 40_000);
  await waitFor(`${env.leg.name}: T in window B`, 20_000, async () => (await readDocOf(other, doc)) === want || null);
  await waitFor(`${env.leg.name}: T on disk`, 20_000, () => readFileSync(file, "utf8") === want || null);
  await sleep(1_500);
  out.landed = { disk: readFileSync(file, "utf8"), once: count(readFileSync(file, "utf8"), "T4"), b: await readDocOf(other, doc) };
  if (out.landed.once !== 1 || out.landed.b !== want) throw new Error(`${env.leg.name}: after the redial ${JSON.stringify(out.landed)}`);

  // A clean move: T5 is answered and on disk, but every flush the server
  // sends A is dropped from before T5 until A's tab is gone, so a close that
  // waited for a flush (on the socket or by a Save's sync request) would
  // hear none and stay past the drain bound.
  const want2 = want.replace("last line", "last line T5");
  let suppressing = true;
  const droppedFlushes = [];
  const flushDrop = proxy.armFrame({
    id: "t5-flush-withheld", path: doc, direction: S2C, type: "flush", action: "drop", count: Infinity,
    match: (frame) => {
      if (!suppressing) return false;
      droppedFlushes.push({ dirty: frame?.dirty ?? null, at: Date.now() });
      return true;
    },
  });
  const sentBefore = traffic.sent.length;
  const requestsBefore = traffic.requests.length;
  await insertAtLineEnd(page, " T5", 3);
  await waitFor(`${env.leg.name}: T5 answered`, 10_000, async () => {
    const hub = await hubNow(page);
    return hub?.queue?.length === 0 && hub?.text === want2 && hub?.reading?.status === "saved" ? hub : null;
  });
  const pushT5 = traffic.sent.slice(sentBefore).find((f) => f.type === "push") ?? null;
  const t5 = pushT5 ? entriesOf([pushT5], " T5") : [];
  if (!t5.some((u) => u.carries)) throw new Error(`${env.leg.name}: A's push after T5 does not carry it: ${JSON.stringify(t5)}`);
  await waitFor(`${env.leg.name}: T5 on disk with its flush withheld`, 15_000, () =>
    (readFileSync(file, "utf8") === want2 && droppedFlushes.some((f) => f.dirty === false)) || null)
    .catch((error) => { throw new Error(`${error.message}; disk ${JSON.stringify(readFileSync(file, "utf8"))}, dropped ${JSON.stringify(droppedFlushes)}`); });
  const payload2 = await startDrag(page, doc);
  if (!payload2[CROSS_TAB_MIME]) throw new Error(`${env.leg.name}: the clean drag stamped ${JSON.stringify(Object.keys(payload2))}`);
  await other.bringToFront();
  const claimed2 = await dropOnStrip(other, payload2);
  if (claimed2 !== true) throw new Error(`${env.leg.name}: window B did not claim the clean drop`);
  await page.bringToFront();
  const ended2 = Date.now();
  const ended2Ok = await endDrag(page, doc);
  const closed = await waitFor(`${env.leg.name}: A's clean tab closed`, DRAIN_MS + 2_000, async () => (await tabOpen(page, doc)) ? null : Date.now())
    .finally(() => { suppressing = false; });
  flushDrop.disable();
  const flushesBeforeClose = traffic.received.filter((f) => f.type === "flush" && f.at > pushT5.at && f.at <= closed).length;
  const syncsBeforeClose = traffic.requests.slice(requestsBefore).filter((r) => r.route === "sync" && r.at <= closed).length;
  out.clean = {
    claimed: claimed2, dragEnded: ended2Ok, closeMs: closed - ended2, flushesBeforeClose, syncsBeforeClose,
    withheld: droppedFlushes.length, diskHadT5AtClose: readFileSync(file, "utf8") === want2,
  };
  const clean = [];
  if (claimed2 !== true) clean.push("window B did not claim the drop");
  if (!ended2Ok) clean.push("A had no tab to end the drag on");
  if (out.clean.closeMs >= DRAIN_MS) clean.push(`the move took ${out.clean.closeMs} ms to close A's tab`);
  if (flushesBeforeClose !== 0) clean.push(`A heard ${flushesBeforeClose} flushes before its tab closed`);
  if (syncsBeforeClose !== 0) clean.push(`A made ${syncsBeforeClose} sync requests before its tab closed`);
  if (clean.length) throw new Error(`${env.leg.name}: clean move: ${clean.join("; ")}: ${JSON.stringify(out.clean)}`);
  await waitFor(`${env.leg.name}: T5 in window B`, 20_000, async () => (await readDocOf(other, doc)) === want2 || null);
  const prompts = { a: await relayPrompts(page), b: await relayPrompts(other) };
  out.prompts = prompts;
  if (prompts.a.length || prompts.b.length) throw new Error(`${env.leg.name}: a page asked ${JSON.stringify(prompts)}`);
  const banners = [...((await readPrompts(page))?.banners ?? []), ...((await readPrompts(other))?.banners ?? [])]
    .filter((b) => /changed on disk|changed outside/i.test(b.text));
  if (banners.length) throw new Error(`${env.leg.name}: a changed-on-disk banner showed: ${JSON.stringify(banners)}`);
  return out;
}

export default {
  name: "latesave-missing-and-drag",
  async run(ctx) {
    const plan = [
      ["unchecked-then-missing", uncheckedThenMissing],
      ["save-here-over-change", saveHereOverChange],
      ["missing-close-keeps-copy", closeKeepsCopy],
      ["cross-window-drag", dragLeg],
    ];
    const selected = selectLegs("SMOKE_379_LEGS", plan.map(([name]) => name));
    const dir = join(ctx.workspaceDir, `latesave-missing-${RUN}`);
    const legs = [];
    try {
      mkdirSync(dir, { recursive: true });
      for (const [name, body] of plan) {
        if (selected.includes(name)) await runLeg(ctx, legs, name, body);
      }
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
    const gaps = [
      "cross-window drag with the sync route held: no sync request is made inside the drain bound (no Save runs and the sync fallback needs two silent redials), so only the socket is held; syncsDuringDrain records it and must be 0",
    ];
    const failed = legs.filter((l) => l.status !== "pass");
    const details = masked({ summary: legs.map((l) => `${l.name}:${l.status}`), gaps, legs });
    if (failed.length) {
      const error = new Error(`${failed.length} of ${legs.length} legs failed: ${failed.map((l) => `${l.name}: ${l.error}`).join(" | ").slice(0, 4_000)}`);
      error.smokeDetails = details;
      throw error;
    }
    return details;
  },
};
