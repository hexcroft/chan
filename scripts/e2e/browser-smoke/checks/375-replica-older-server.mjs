// A live tab whose server cannot keep live edits stops, keeps its text, and
// offers only ways out that write nothing over the file: Reload, Save a copy
// (one exclusive create of another file) and Download (the tab's own text,
// built in the page, never fetched from the server).
//
// Engine: headless Chrome through puppeteer-core. It says nothing about
// WebKit.
//
// Two servers stand for "cannot keep live edits":
//
// - The older server: a real `chan serve` binary from before the sync route
//   (`SMOKE_OLDER_CHAN_BIN`), serving this candidate's web bundle, launched
//   here on its own seeded workspace behind the document proxy
//   (`lib/doc-hold-proxy.mjs`). Its provenance is proved first and kept in
//   the result: the hello it sends on the document socket names exactly the
//   `durable-ack` capability (read by the proxy from the frame itself), and
//   `POST /api/doc/sync` answers 404 there while the candidate's own server
//   answers it with something else.
// - The candidate server, with the proxy cutting each document socket at its
//   hello, so the page takes the sync route, and the sync route answered 404
//   by the proxy.
//
// On the older server a marker is typed while the proxy holds the hello, so
// the tab has a numbered edit queued when the hello stops it. The stop keeps
// the text (its queue is retired into plain text, `stop` in
// state/replica/replica.ts) and must never push that edit.
//
// On both the tab must read the `older-server` stop, offline (never saved:
// its text has nowhere to go), with the banner text from
// `FileEditorTab.svelte` and exactly the buttons Reload, Save a copy and
// Download. A marker typed then stays in the tab and goes nowhere: no
// push frame, no further document socket and no further sync request, past
// the pump's 4 s silence window, and no PUT of the file (a forbid rule). On
// the older server the tab's recovery copy holds the typed text, and a Close
// asks before it throws the text away.
//
// Save a copy is one exclusive `POST /api/fs` create of the name given. A
// fresh name is created with the tab's text, and the tab's own file is left
// as it was. A name that already exists gets 409: the existing file keeps
// its bytes, and the tab keeps its text and its unsent queue as the probe
// reads them. Download saves a file whose bytes equal the tab's text while
// the file on the server differs, and makes no download request to the
// server: the browser reports a `blob:` source and the proxy records no new
// read of the file. Text of over 2 MiB once JSON-escaped (but under the live
// size budget raw) gets 413 from the older server, which keeps the default
// JSON body limit, and is created by the candidate. The older server's 413
// comes before it has read the body; the proxy passes that early answer on.
//
// Mutation: a stop that kept the socket or redialed fails on the connection
// count; one that wrote through the files route fails on the forbid rule; a
// Save a copy that overwrote fails the 409 target check; a Download that
// fetched the server's copy fails the byte comparison and the read count.

import { existsSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, statSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { openFileTab, showFiles } from "../lib/files.mjs";
import { waitFor } from "../lib/drafts.mjs";
import { startDocHoldProxy } from "../lib/doc-hold-proxy.mjs";
import { launchServer, seedWorkspace, teardownServer } from "../lib/server.mjs";
import { maskTokens } from "../lib/token-mask.mjs";

const RUN = Date.now().toString(36);
const EDITOR = ".editor-tab.active";
const S2C = "server->client";
const C2S = "client->server";
// The pump's silence window (`SILENCE_MS` in state/replica/pump.ts): a stopped
// tab that still dialed or pushed would have done so within it.
const SILENCE_MS = 4000;
const QUIET_MS = SILENCE_MS + 1500;
// Copy from STOP_TEXT["older-server"] and STILL_IN_TAB in FileEditorTab.svelte.
const OLDER_TEXT = "This server cannot keep live edits for this file. Your text is still in this tab.";
const STOP_BUTTONS = ["Reload", "Save a copy", "Download"];
// Copy from copyOutcome in FileEditorTab.svelte.
const EXISTS = (path) => `${path} already exists. Nothing was written.`;
const TOO_LARGE = "The copy was not saved: this text is too large for this server. Nothing was written.";
const RECOVERY_PREFIX = "chan:recovery:";
// The older server's JSON body limit (axum's default), over which the
// escaped create body must go.
const OLD_JSON_LIMIT = 2 * 1024 * 1024;

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
const masked = (value) => JSON.parse(maskTokens(JSON.stringify(value)));

function fail(message) {
  throw new Error(message);
}

/// The name a copy is offered under: `copyPathFor` in FileEditorTab.svelte.
function copyPathFor(path) {
  const dot = path.lastIndexOf(".");
  return dot > path.lastIndexOf("/") + 1 ? `${path.slice(0, dot)} copy${path.slice(dot)}` : `${path} copy`;
}

/// Text of about 1.2 MiB, every other character one that JSON escapes, so
/// its create body is over 2 MiB while the text stays under the live budget.
function escapedText() {
  const line = `${'"\\'.repeat(30)}\n`;
  return `escaped ${RUN}\n${line.repeat(Math.ceil((1.2 * 1024 * 1024) / line.length))}`;
}

/// Apply a CodeMirror ChangeSet in its JSON form to `text`.
function applyChanges(text, json) {
  let pos = 0;
  let out = "";
  for (const part of json) {
    if (typeof part === "number") {
      out += text.slice(pos, pos + part);
      pos += part;
    } else {
      const [len, ...lines] = part;
      pos += len;
      if (lines.length) out += lines.join("\n");
    }
  }
  return out + text.slice(pos);
}

/// The page's URL for `serverUrl`'s session, reached through `proxy`.
function viaProxy(serverUrl, proxy, windowId) {
  const url = new URL(serverUrl);
  url.host = new URL(proxy.url).host;
  url.searchParams.set("w", windowId);
  return url.href;
}

function originOf(serverUrl) {
  return `${new URL(serverUrl).origin}/`;
}

/// `POST /api/doc/sync` straight to the server, with the session's bearer.
async function syncStatus(serverUrl) {
  const url = new URL("/api/doc/sync", serverUrl);
  const res = await fetch(url, {
    method: "POST",
    headers: { Authorization: `Bearer ${new URL(serverUrl).searchParams.get("t")}`, "content-type": "application/json" },
    body: JSON.stringify({ path: `provenance-${RUN}.md` }),
  });
  await res.arrayBuffer();
  return res.status;
}

/// The page's one hub, as the replica probe lists it.
async function readHub(page) {
  const hubs = await page.evaluate(() => globalThis.__chanReplicaProbe?.hubs() ?? null);
  if (hubs === null) return { none: true };
  if (hubs.length !== 1) return { count: hubs.length };
  return hubs[0];
}

/// Every replica banner of the active editor: its text and its buttons.
function readBanners(page) {
  return page.evaluate((selector) =>
    [...document.querySelectorAll(`${selector} .recovery-banner`)].map((b) => ({
      text: b.querySelector(".recovery-banner-text")?.textContent?.replace(/\s+/g, " ").trim() ?? "",
      buttons: [...b.querySelectorAll(":scope > button")].map((x) => x.textContent?.trim() ?? ""),
    })), EDITOR);
}

async function clickBanner(page, label) {
  const clicked = await page.evaluate((selector, text) => {
    const button = [...document.querySelectorAll(`${selector} .recovery-banner > button`)].find(
      (b) => b.textContent?.trim() === text,
    );
    button?.click();
    return Boolean(button);
  }, EDITOR, label);
  if (!clicked) fail(`no banner button ${label}`);
}

function readStatus(page) {
  return page.evaluate(() => document.querySelector(".status-msg")?.textContent?.replace(/\s+/g, " ").trim() ?? null);
}

function readQuestion(page) {
  return page.evaluate(() => {
    const title = document.querySelector("#confirm-title");
    if (!title) return null;
    const box = title.parentElement;
    return {
      title: title.textContent?.trim() ?? "",
      message: box?.querySelector(".message")?.textContent?.trim() ?? "",
      buttons: [...(box?.querySelectorAll("button") ?? [])].map((b) => b.textContent?.trim() ?? ""),
    };
  });
}

/// Put `text` at the end of the active editor as one insertion.
async function typeAtEnd(page, text) {
  await page.bringToFront();
  await page.evaluate((selector) => {
    const view = document.querySelector(`${selector} .cm-content`)?.cmTile?.root?.view;
    if (!view) throw new Error("editor view unavailable");
    view.dispatch({ selection: { anchor: view.state.doc.length } });
    view.focus();
  }, EDITOR);
  await sleep(150);
  const cdp = await page.createCDPSession();
  try {
    await cdp.send("Input.insertText", { text });
  } finally {
    await cdp.detach();
  }
}

/// The current recovery copy of `path` in the page's origin, its text
/// rebuilt from a replica copy's synced text and queue.
async function readCopy(page, path) {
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
    try {
      value = JSON.parse(raw ?? "null");
    } catch {
      continue;
    }
    if (value?.format !== 2 || value.draft !== false || value.part !== path) continue;
    let text = null;
    if (value.kind === "text") text = value.text;
    else if (value.kind === "replica") {
      const c = value.copy;
      if (typeof c?.text === "string") text = c.text;
      else if (typeof c?.synced === "string") text = (c.queue ?? []).reduce((t, u) => applyChanges(t, u.changes), c.synced);
    }
    copies.push({ key: maskTokens(key), kind: value.kind, gen: value.gen, text });
  }
  return copies;
}

/// The page's file creates as Chrome sent them, with their answers.
function recordCreates(page) {
  const creates = [];
  page.on("request", (request) => {
    const url = new URL(request.url());
    if (request.method() !== "POST" || !url.pathname.endsWith("/api/fs")) return;
    const entry = { path: null, bytes: null, status: null };
    creates.push(entry);
    entry.request = request;
    request.fetchPostData?.().then((body) => {
      if (typeof body !== "string") return;
      entry.bytes = Buffer.byteLength(body);
      try {
        entry.path = JSON.parse(body).path ?? null;
      } catch {}
    }).catch(() => {});
  });
  page.on("response", (response) => {
    const entry = creates.find((c) => c.request === response.request());
    if (entry) entry.status = response.status();
  });
  page.on("requestfailed", (request) => {
    const entry = creates.find((c) => c.request === request);
    if (entry) entry.status = "failed";
  });
  return creates;
}
const shownCreates = (creates) => creates.map(({ path, bytes, status }) => ({ path, bytes, status }));

/// Every request the page sent for a server download.
function recordDownloads(page) {
  const gets = [];
  page.on("request", (request) => {
    const url = new URL(request.url());
    if (url.searchParams.get("download") === "1") gets.push(maskTokens(url.pathname));
  });
  return gets;
}

/// Answer the Save a copy name prompt with `name` (the offered default when
/// null); answers the default it offered.
async function saveCopyAs(page, name) {
  await clickBanner(page, "Save a copy");
  const offered = await waitFor("the Save a copy name prompt", 10_000, () => page.evaluate(() => {
    const title = document.querySelector("#prompt-title");
    if (title?.textContent?.trim() !== "Save a copy as") return null;
    return { value: title.parentElement?.querySelector("input")?.value ?? null };
  }));
  await page.evaluate((value) => {
    const box = document.querySelector("#prompt-title").parentElement;
    const input = box.querySelector("input");
    if (value !== null) {
      input.value = value;
      input.dispatchEvent(new Event("input", { bubbles: true }));
    }
    box.querySelector("button.ok").click();
  }, name);
  await waitFor("the name prompt gone", 5_000, () => page.evaluate(() => !document.querySelector("#prompt-title")));
  return offered.value;
}

/// The page's open on `path` until its tab reads the older-server stop.
async function openStopped(page, path, label) {
  await showFiles(page);
  await openFileTab(page, path);
  return waitFor(`${label}: the older-server stop`, 30_000, async () => {
    const hub = await readHub(page);
    return hub?.pump?.reading?.stop === "older-server" ? hub : null;
  }).catch(async (error) => {
    fail(`${error.message}; the hub reads ${JSON.stringify(await readHub(page))}`);
  });
}

/// The stop's banner, which must be the only one and read as the stop.
async function assertStopBanner(page, label) {
  const banners = await waitFor(`${label}: the older-server banner`, 10_000, async () => {
    const all = await readBanners(page);
    return all.some((b) => b.text === OLDER_TEXT) ? all : null;
  }).catch(async (error) => fail(`${error.message}; banners ${JSON.stringify(await readBanners(page))}`));
  if (banners.length !== 1) fail(`${label}: ${banners.length} banners: ${JSON.stringify(banners)}`);
  if (JSON.stringify(banners[0].buttons) !== JSON.stringify(STOP_BUTTONS)) {
    fail(`${label}: the stop offers ${JSON.stringify(banners[0].buttons)}, not ${JSON.stringify(STOP_BUTTONS)}`);
  }
  return banners[0];
}

async function newPage(ctx, url) {
  const page = await ctx.browser.newPage();
  try {
    await page.setViewport({ width: 1280, height: 800 });
    await page.goto(url, { waitUntil: "domcontentloaded", timeout: 60_000 });
    await page.waitForSelector(".pane", { timeout: 30_000 });
    return page;
  } catch (error) {
    await page.close().catch(() => {});
    throw error;
  }
}

/// A stopped tab's reading: the stop names `older-server` and the status is
/// offline. A stopped tab has no transport and its text is on no server, so
/// a saved reading would tell the person their text is safe when it is not.
function assertStopReading(reading, label) {
  if (reading?.stop !== "older-server") fail(`${label}: the reading left the stop: ${JSON.stringify(reading)}`);
  if (reading.status === "saved") fail(`${label}: the stopped tab reads saved: ${JSON.stringify(reading)}`);
  if (reading.status !== "offline") fail(`${label}: the stopped tab reads ${reading.status}, not offline: ${JSON.stringify(reading)}`);
}

const framesOf = (proxy, path, direction, type) =>
  proxy.trace().filter((e) => e.event === "frame" && e.path === path && e.direction === direction && (type === undefined || e.type === type));
const connectionsOf = (proxy, path) => proxy.trace().filter((e) => e.event === "connection" && e.path === path).length;
const fileReads = (proxy, path) => proxy.httpRecords().filter((r) => r.route === "fs" && r.method === "GET" && r.path === path).length;

/// The proxy's create records for `path`, or null where this proxy has no
/// create route (then the page's own record stands alone).
function proxyCreates(proxy, path) {
  if (typeof proxy.createCount !== "function") return null;
  return {
    count: proxy.createCount(path),
    statuses: proxy.httpRecords().filter((r) => r.route === "create" && r.path === path).map((r) => r.status),
    bodyWriteCauses: proxy.httpRecords().filter((r) => r.route === "create" && r.path === path).map((r) => r.bodyWriteCause ?? null),
  };
}

/// Wait for the one create of `path` the page sent to be answered; assert it
/// was one, answered `status`, and the proxy saw the same where it can.
async function assertOneCreate(record, creates, proxy, path, status, label) {
  const mine = await waitFor(`${label}: the create of ${path} answered`, 30_000, () => {
    const found = creates.filter((c) => c.path === path);
    return found.length && found.every((c) => c.status !== null) ? found : null;
  }).catch((error) => fail(`${error.message}; creates ${JSON.stringify(shownCreates(creates))}`));
  if (mine.length !== 1 || mine[0].status !== status) {
    fail(`${label}: the page sent ${JSON.stringify(shownCreates(mine))} for ${path}, not one create answered ${status}`);
  }
  const seen = proxyCreates(proxy, path);
  record.proxy = seen;
  if (seen === null) fail(`${label}: the proxy has no create route to count the create by`);
  if (seen.count !== 1 || seen.statuses.length !== 1 || seen.statuses[0] !== status) {
    fail(`${label}: the proxy recorded ${JSON.stringify(seen)} creates of ${path}, not one answered ${status}`);
  }
  return mine[0];
}

/// Click Download and read the file the browser saved into a directory of
/// its own: its bytes, the source the browser named, and the server reads.
async function downloadThrough(ctx, page, proxy, path, gets) {
  const events = { begin: [], done: [] };
  let dir = null;
  let session = null;
  try {
    dir = mkdtempSync(join(tmpdir(), "chan-smoke-375-dl-"));
    session = await ctx.browser.browser().target().createCDPSession();
    session.on("Browser.downloadWillBegin", (e) => events.begin.push({ guid: e.guid, url: e.url, name: e.suggestedFilename }));
    session.on("Browser.downloadProgress", (e) => {
      if (e.state !== "inProgress") events.done.push({ guid: e.guid, state: e.state });
    });
    await session.send("Browser.setDownloadBehavior", {
      behavior: "allow", downloadPath: dir, browserContextId: ctx.browser.id, eventsEnabled: true,
    });
    const readsBefore = fileReads(proxy, path);
    const getsBefore = gets.length;
    await clickBanner(page, "Download");
    const done = await waitFor("the download finished", 20_000, () => events.done[0] ?? null);
    if (done.state !== "completed") fail(`the download ended ${done.state}`);
    const begun = events.begin.find((b) => b.guid === done.guid);
    const files = readdirSync(dir);
    if (files.length !== 1) fail(`the download directory holds ${JSON.stringify(files)}`);
    const bytes = readFileSync(join(dir, files[0]));
    // Give a late server read the time a click's fetch would take to show.
    await sleep(500);
    return {
      bytes,
      shown: {
        file: files[0],
        size: bytes.length,
        source: begun ? (begun.url.startsWith("blob:") ? "blob:" : maskTokens(begun.url)) : null,
        serverReads: fileReads(proxy, path) - readsBefore,
        downloadGets: gets.slice(getsBefore),
      },
    };
  } finally {
    if (session) {
      await session.send("Browser.setDownloadBehavior", {
        behavior: "allow", downloadPath: ctx.downloadDir, browserContextId: ctx.browser.id,
      }).catch(() => {});
      await session.detach().catch(() => {});
    }
    if (dir) rmSync(dir, { recursive: true, force: true });
  }
}

/// Type a marker into the stopped tab and wait out the silence window:
/// the text stays in the tab, and nothing leaves for the server.
async function typeIntoStop(page, proxy, file, path, seed, before, marker, record, syncs) {
  const want = before + marker;
  const connections = connectionsOf(proxy, path);
  await typeAtEnd(page, marker);
  const typedAt = Date.now();
  await waitFor("the marker in the hub", 10_000, async () => (await readHub(page)).text === want || null)
    .catch(async (error) => fail(`${error.message}; the hub reads ${JSON.stringify(await readHub(page))}`));
  await sleep(Math.max(0, QUIET_MS - (Date.now() - typedAt)));
  const hub = await readHub(page);
  record.quiet = {
    waitedMs: Date.now() - typedAt,
    reading: hub.pump?.reading ?? null,
    queue: hub.queue,
    pushes: framesOf(proxy, path, C2S, "push").length,
    clientFrames: framesOf(proxy, path, C2S).map((f) => f.type),
    connections: connectionsOf(proxy, path),
    syncs: proxy.syncCount(path),
    puts: proxy.putCount(path),
  };
  const problems = [];
  if (hub.text !== want) problems.push(`the hub holds ${JSON.stringify(hub.text?.slice(-80))}`);
  if (hub.pump?.reading?.stop !== "older-server") problems.push(`the reading left the stop: ${JSON.stringify(hub.pump?.reading)}`);
  if (hub.pump?.reading?.status !== "offline") problems.push(`the stopped tab reads ${hub.pump?.reading?.status}, not offline`);
  if (record.quiet.pushes !== 0) problems.push(`${record.quiet.pushes} push frames went out`);
  if (record.quiet.connections !== connections) problems.push(`${record.quiet.connections - connections} more document sockets were dialed`);
  if (record.quiet.syncs !== syncs) problems.push(`${record.quiet.syncs} sync requests, not ${syncs}`);
  if (record.quiet.puts !== 0) problems.push(`${record.quiet.puts} PUTs of the file`);
  if (readFileSync(file, "utf8") !== seed) problems.push("the file on disk changed");
  if (problems.length) fail(`after typing into the stopped tab: ${problems.join("; ")}`);
  return want;
}

function dumpTrace(ctx, proxy, leg) {
  try {
    writeFileSync(join(ctx.outDir, `375-${leg}-proxy-trace.json`), proxy.dumpTrace());
  } catch {}
}

/// The older server: provenance, the stop, the copy, Download, Save a copy
/// and its collision, Close, and the escaped create's 413.
async function olderLeg(ctx, olderBin, record) {
  const leg = (record.older = {});
  const dir = `older-${RUN}`;
  const doc = `${dir}/note-${RUN}.md`;
  const big = `${dir}/escaped-${RUN}.txt`;
  const target = `${dir}/taken-${RUN}.md`;
  const seed = `older server ${RUN}\n\nsecond line\n`;
  const taken = `already here ${RUN}\n`;
  const bigText = escapedText();
  const logLines = [];
  let workspace = null;
  let server = null;
  let proxy = null;
  const pages = [];
  try {
    workspace = seedWorkspace();
    mkdirSync(join(workspace, dir));
    writeFileSync(join(workspace, doc), seed);
    writeFileSync(join(workspace, target), taken);
    writeFileSync(join(workspace, big), bigText);
    leg.escaped = { bytes: Buffer.byteLength(bigText), jsonBytes: Buffer.byteLength(JSON.stringify(bigText)) };
    if (leg.escaped.jsonBytes <= OLD_JSON_LIMIT) fail(`the escaped text is only ${leg.escaped.jsonBytes} bytes as JSON`);

    server = launchServer(olderBin, workspace, (line) => logLines.push(line));
    const serverUrl = await server.url;
    leg.provenance = {
      binary: olderBin,
      olderSync: await syncStatus(serverUrl),
      candidateSync: await syncStatus(ctx.serverUrl),
    };
    if (leg.provenance.olderSync !== 404) fail(`the older server answers POST /api/doc/sync ${leg.provenance.olderSync}, not 404`);
    if (leg.provenance.candidateSync === 404) fail("the candidate server answers POST /api/doc/sync 404 too");

    proxy = await startDocHoldProxy({ targetUrl: originOf(serverUrl) });
    const hellos = [];
    const helloArm = proxy.armFrame({
      id: "older-hello", path: doc, direction: S2C, type: "hello", deadlineMs: 60_000,
      match: (frame) => {
        hellos.push(frame?.caps ?? null);
        return true;
      },
    });
    for (const path of [doc, big]) {
      proxy.forbid({ id: `no-put-${path === doc ? "doc" : "big"}`, method: "PUT", route: "fs", path });
      proxy.forbid({ id: `no-sync-${path === doc ? "doc" : "big"}`, route: "sync", path });
    }

    const page = await newPage(ctx, viaProxy(serverUrl, proxy, `older-375-${RUN}`));
    pages.push(page);
    const creates = recordCreates(page);
    const gets = recordDownloads(page);
    await showFiles(page);
    await openFileTab(page, doc);
    await helloArm.waitForHeld(1, 30_000);
    // While the hello is held the tab takes an edit it cannot send yet, so
    // the stop has a queue to keep.
    const early = ` E${RUN}e`;
    await waitFor("the hub holding the file", 15_000, async () => (await readHub(page)).text === seed || null);
    await typeAtEnd(page, early);
    const queued = await waitFor("the held edit queued", 10_000, async () => {
      const hub = await readHub(page);
      return hub.text === seed + early && hub.queue?.length > 0 ? hub : null;
    }).catch(async (error) => fail(`${error.message}; the hub reads ${JSON.stringify(await readHub(page))}`));
    leg.held = { queue: queued.queue, pushes: framesOf(proxy, doc, C2S, "push").length };
    // The hello was read; it goes on to the page as the server sent it.
    helloArm.release();
    leg.provenance.helloCaps = hellos;
    if (JSON.stringify(hellos) !== JSON.stringify([["durable-ack"]])) {
      fail(`the older server's hellos carry ${JSON.stringify(hellos)}, not one with exactly ["durable-ack"]`);
    }
    const stopped = await waitFor("the older-server stop", 30_000, async () => {
      const hub = await readHub(page);
      return hub?.pump?.reading?.stop === "older-server" ? hub : null;
    }).catch(async (error) => fail(`${error.message}; the hub reads ${JSON.stringify(await readHub(page))}`));
    leg.stop = { reading: stopped.pump.reading, text: stopped.text === seed + early, queue: stopped.queue };
    // A stop keeps T as plain text and retires the numbers it held: the
    // queue empties, the text stays.
    if (stopped.text !== seed + early) fail("the stop lost the edit typed before it");
    assertStopReading(stopped.pump.reading, "older server");
    leg.banner = await assertStopBanner(page, "older server");
    await ctx.shot("375-older-banner", page);

    const T = await typeIntoStop(page, proxy, join(workspace, doc), doc, seed, seed + early, ` M${RUN}m`, leg, 0);

    // The stop stores the tab's text where a later page can offer it.
    leg.copy = await waitFor("the recovery copy holding the typed text", 15_000, async () => {
      const copies = await readCopy(page, doc);
      return copies.some((c) => c.text === T) ? copies : null;
    }).catch(async (error) => fail(`${error.message}; copies ${JSON.stringify(await readCopy(page, doc))}`));

    // Download: the tab's text, made in the page.
    const download = await downloadThrough(ctx, page, proxy, doc, gets);
    leg.download = download.shown;
    const onDisk = readFileSync(join(workspace, doc), "utf8");
    if (!download.bytes.equals(Buffer.from(T))) fail(`the download holds ${JSON.stringify(download.bytes.toString().slice(-80))}, not the tab's text`);
    if (onDisk === T) fail("the file on the server holds the tab's text, so the download proves nothing");
    if (download.shown.source !== "blob:") fail(`the download came from ${download.shown.source}`);
    if (download.shown.serverReads !== 0 || download.shown.downloadGets.length !== 0) {
      fail(`the download read the server: ${JSON.stringify(download.shown)}`);
    }

    // Save a copy under the offered name: one exclusive create of T.
    leg.saveCopy = {};
    const copyPath = copyPathFor(doc);
    const offered = await saveCopyAs(page, null);
    leg.saveCopy.offered = offered;
    if (offered !== copyPath) fail(`Save a copy offered ${JSON.stringify(offered)}, not ${JSON.stringify(copyPath)}`);
    await assertOneCreate(leg.saveCopy, creates, proxy, copyPath, 201, "save a copy");
    leg.saveCopy.status = await waitFor("the copy's outcome", 10_000, async () => {
      const s = await readStatus(page);
      return s?.startsWith("Saved a copy of ") && s.endsWith(` to ${copyPath}.`) ? s : null;
    }).catch(async (error) => fail(`${error.message}; the status reads ${JSON.stringify(await readStatus(page))}`));
    if (readFileSync(join(workspace, copyPath), "utf8") !== T) fail("the copy does not hold the tab's text");
    if (readFileSync(join(workspace, doc), "utf8") !== seed) fail("Save a copy wrote the tab's own file");

    // A copy onto a name that exists: 409, and nothing moves.
    const before = await readHub(page);
    await saveCopyAs(page, target);
    const collision = (leg.collision = {});
    await assertOneCreate(collision, creates, proxy, target, 409, "collision");
    collision.status = await waitFor("the collision's outcome", 10_000, async () => {
      const s = await readStatus(page);
      return s === EXISTS(target) ? s : null;
    }).catch(async (error) => fail(`${error.message}; the status reads ${JSON.stringify(await readStatus(page))}`));
    const after = await readHub(page);
    collision.queue = { before: before.queue, after: after.queue };
    if (readFileSync(join(workspace, target), "utf8") !== taken) fail("the 409 create changed the existing file");
    if (JSON.stringify(before.queue) !== JSON.stringify(after.queue)) fail(`the 409 moved the queue: ${JSON.stringify(collision.queue)}`);
    if (after.text !== T || after.key !== before.key) fail("the 409 changed the tab's text or hub");

    // Close asks before the text goes.
    await page.evaluate(() => window.dispatchEvent(new CustomEvent("chan:command", { detail: { name: "app.tab.close" } })));
    leg.close = await waitFor("the close's question", 10_000, () => readQuestion(page));
    if (leg.close.title !== "Close without saving?") fail(`the close asks ${JSON.stringify(leg.close)}`);
    await page.click(".modal button.cancel");
    await waitFor("the question gone", 5_000, async () => (await readQuestion(page)) === null || null);
    if ((await readHub(page)).text !== T) fail("Keep editing lost the tab's text");

    // Escaped text over the older server's JSON limit: 413, nothing created.
    // The server answers before it has read the whole body; the proxy
    // passes that answer on (its record may name the failed body write).
    const bigPage = await newPage(ctx, viaProxy(serverUrl, proxy, `older-375-big-${RUN}`));
    pages.push(bigPage);
    const bigCreates = recordCreates(bigPage);
    const bigHub = await openStopped(bigPage, big, "escaped text");
    if (bigHub.text !== bigText) fail("the escaped text did not load whole");
    assertStopReading(bigHub.pump.reading, "escaped text");
    await assertStopBanner(bigPage, "escaped text");
    const bigCopy = copyPathFor(big);
    await saveCopyAs(bigPage, null);
    leg.escaped.create = {};
    const sent = await assertOneCreate(leg.escaped.create, bigCreates, proxy, bigCopy, 413, "escaped create, older");
    leg.escaped.create.bodyBytes = sent.bytes;
    leg.escaped.create.status = await waitFor("the escaped copy's outcome", 10_000, async () => {
      const s = await readStatus(bigPage);
      return s === TOO_LARGE ? s : null;
    }).catch(async (error) => fail(`${error.message}; the status reads ${JSON.stringify(await readStatus(bigPage))}`));
    if (existsSync(join(workspace, bigCopy))) fail("the refused create left a file");

    leg.arms = proxy.verifyArms();
    proxy.assertClean();
  } catch (error) {
    if (proxy) dumpTrace(ctx, proxy, "older");
    for (const page of pages) await ctx.shot(`375-older-failure-${pages.indexOf(page)}`, page).catch(() => {});
    throw error;
  } finally {
    for (const page of pages) if (!page.isClosed()) await page.close().catch(() => {});
    await proxy?.close().catch(() => {});
    try {
      writeFileSync(join(ctx.outDir, "375-older-server.log"), maskTokens(logLines.join("\n")) + "\n");
    } catch {}
    // The teardown removes the workspace and the server's home with it.
    if (server) await teardownServer(olderBin, server.child, workspace, server.chanHome);
    else if (workspace) rmSync(workspace, { recursive: true, force: true });
  }
}

/// The candidate server with every hello cut and the sync route answered
/// 404: the same stop, and the escaped copy created.
async function candidateLeg(ctx, record) {
  const leg = (record.candidate = {});
  const dir = `older-404-${RUN}`;
  const doc = `${dir}/note-${RUN}.md`;
  const big = `${dir}/escaped-${RUN}.txt`;
  const seed = `candidate 404 ${RUN}\n\nsecond line\n`;
  const bigText = escapedText();
  let proxy = null;
  const pages = [];
  try {
    mkdirSync(join(ctx.workspaceDir, dir));
    writeFileSync(join(ctx.workspaceDir, doc), seed);
    writeFileSync(join(ctx.workspaceDir, big), bigText);
    proxy = await startDocHoldProxy({ targetUrl: originOf(ctx.serverUrl) });
    const arms = {};
    for (const [tag, path] of [["doc", doc], ["big", big]]) {
      arms[tag] = {
        cut: proxy.armFrame({
          id: `cut-hello-${tag}`, path, direction: S2C, type: "hello", action: "disconnect", when: "before",
          count: Infinity, deadlineMs: 60_000,
        }),
        sync: proxy.armHttp({ id: `sync-404-${tag}`, path, route: "sync", action: "respond", status: 404, deadlineMs: 60_000 }),
      };
      proxy.forbid({ id: `no-put-${tag}`, method: "PUT", route: "fs", path });
    }

    const page = await newPage(ctx, viaProxy(ctx.serverUrl, proxy, `candidate-375-${RUN}`));
    pages.push(page);
    const stopped = await openStopped(page, doc, "candidate 404");
    leg.stop = { reading: stopped.pump.reading, syncs: proxy.syncCount(doc), cuts: arms.doc.cut.hits };
    if (arms.doc.sync.hits !== 1 || leg.stop.syncs !== 1) fail(`the stop came after ${leg.stop.syncs} sync requests, not one answered 404`);
    assertStopReading(stopped.pump.reading, "candidate 404");
    leg.banner = await assertStopBanner(page, "candidate 404");
    await ctx.shot("375-candidate-banner", page);
    await typeIntoStop(page, proxy, join(ctx.workspaceDir, doc), doc, seed, seed, ` N${RUN}n`, leg, 1);
    if (arms.doc.cut.hits !== 1) fail(`${arms.doc.cut.hits} hellos were cut, not one`);

    // The escaped text, created whole by the candidate.
    const bigPage = await newPage(ctx, viaProxy(ctx.serverUrl, proxy, `candidate-375-big-${RUN}`));
    pages.push(bigPage);
    const bigCreates = recordCreates(bigPage);
    const bigHub = await openStopped(bigPage, big, "candidate escaped");
    if (bigHub.text !== bigText) fail("the escaped text did not load whole");
    assertStopReading(bigHub.pump.reading, "candidate escaped");
    const bigCopy = copyPathFor(big);
    await saveCopyAs(bigPage, null);
    leg.escaped = { bytes: Buffer.byteLength(bigText) };
    const sent = await assertOneCreate(leg.escaped, bigCreates, proxy, bigCopy, 201, "escaped create, candidate");
    leg.escaped.bodyBytes = sent.bytes;
    leg.escaped.status = await waitFor("the escaped copy's outcome", 10_000, async () => {
      const s = await readStatus(bigPage);
      return s?.startsWith("Saved a copy of ") && s.endsWith(` to ${bigCopy}.`) ? s : null;
    }).catch(async (error) => fail(`${error.message}; the status reads ${JSON.stringify(await readStatus(bigPage))}`));
    const created = join(ctx.workspaceDir, bigCopy);
    if (!existsSync(created) || statSync(created).size !== Buffer.byteLength(bigText) || readFileSync(created, "utf8") !== bigText) {
      fail("the candidate's copy does not hold the escaped text");
    }

    leg.arms = proxy.verifyArms();
    proxy.assertClean();
  } catch (error) {
    if (proxy) dumpTrace(ctx, proxy, "candidate");
    for (const page of pages) await ctx.shot(`375-candidate-failure-${pages.indexOf(page)}`, page).catch(() => {});
    throw error;
  } finally {
    for (const page of pages) if (!page.isClosed()) await page.close().catch(() => {});
    await proxy?.close().catch(() => {});
    rmSync(join(ctx.workspaceDir, dir), { recursive: true, force: true });
  }
}

export default {
  name: "replica-older-server",
  async run(ctx) {
    const olderBin = process.env.SMOKE_OLDER_CHAN_BIN;
    if (!olderBin || !existsSync(olderBin)) {
      ctx.skip(`no older server binary: SMOKE_OLDER_CHAN_BIN is ${olderBin ? `${olderBin}, which is missing` : "unset"}`);
    }
    const record = {};
    try {
      await olderLeg(ctx, olderBin, record);
      await candidateLeg(ctx, record);
      return masked(record);
    } catch (error) {
      error.smokeDetails = masked(record);
      throw error;
    }
  },
};
