// A page that opted out of live sync (`chan.docsync` = "0") loads its tabs
// classic, and a classic tab stays classic for the life of its load: turning
// the flag back on, remounting the tab, or the page reconnecting to the
// server promotes nothing. Only a new load reads the flag again, and that
// load is a replica.
//
// A peer page, a replica by default, moves the file past the classic tab's
// base. Before the flag flips, a classic save of a local edit meets the
// classic refusal prompt and the peer's text stays on disk. Then, with the
// flag on, the tab remounted (sent to the other side) and the page's event
// socket cut and reconnected, the classic page must dial no document socket,
// install no replica hub, show no first-attach prompt or banner (the
// first-attach choice is retired) and keep its text. A tab with unsaved
// text may meet the classic refusal again there, from the classic save a
// reconnect retries by PUT; Decide later answers it. A later change written
// to the file from outside chan, which the peer replica takes live, must
// reach the classic tab as the changed-on-disk banner, not as text. (The
// peer replica's own changes reach disk as the server's writes, whose watch
// frames the server keeps from every window, so they raise no banner on a
// classic tab in either state. The server keeps a write's watch frames for
// its self-write window after its own write of the path, so the outside
// write waits that window out after the peer's last write.) The arms:
//
// - clean: the banner's Reload loads the file's text with no question;
// - reload: a tab with unsaved text is asked the classic Reload from disk
//   question, and its yes loads the file's text;
// - overwrite: a further edit still saves by PUT, meets the classic refusal
//   again, and its Overwrite writes the tab's text over the file's, which
//   the peer replica then shows.
//
// In the clean and reload arms the Reload is a new load, and it must be a
// replica: a document socket opens and its attach is answered (`hello`, then
// a `snapshot` or `updates`), the replica probe lists one hub for the tab
// with a pump, no question, an empty queue and a saved reading, and nothing
// is pushed (no socket `push`, no `POST /api/doc/sync` carrying one) or PUT.
//
// A page that promotes on remount or reconnect fails at the first document
// socket; one that brings back the first-attach choice fails at its prompt.

import { readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { armFlip, paneFlip } from "../lib/flip.mjs";

const STAMP = Date.now();
const POLL_MS = 100;
// SELF_WRITE_WINDOW in crates/chan-server/src/self_writes.rs is 1500 ms: a
// watch event for a path inside it after the server's own write of that path
// is taken as that write's echo and reaches no window. The outside write
// waits this long after the peer's last write was seen on disk.
const SELF_WRITE_QUIET_MS = 2_500;
const EDITOR = ".editor-tab.active .cm-content";
const LAUNCHER = '[role="dialog"][aria-label="Command launcher"]';
const LAUNCHER_INPUT = `${LAUNCHER} input[role="combobox"]`;
const SELECTED_TITLE = `${LAUNCHER} [role="option"][aria-selected="true"] .deck-result-title`;
const CONFLICT = '[role="dialog"][aria-labelledby="conflict-title"]';

// Copy from components/ConflictModal.svelte; components/ConflictModal.test.ts
// pins the same strings. The prompt's paragraphs are the path, then these.
const CLASSIC_REFUSAL = {
  title: "The file changed before your save",
  body: ["The server refused this save because the file changed. Reload replaces this tab with the file text the server returns. Overwrite retries this tab's text and replaces other people's changes if the file has not changed again. Decide later closes this dialog without changing either text."],
  buttons: ["Decide later", "Overwrite file (revert others' edits)", "Reload file (discard this tab's edits)"],
};
// Copy from the changed-on-disk banner in components/FileEditorTab.svelte.
const CHANGED_BANNER = "This file changed. Your text is still in this tab.";
const DISMISS_CHANGED = "Dismiss changed-on-disk notice";
// Copy from forceReloadFromDisk in state/tabs.svelte.ts: a classic tab with
// unsaved text, no recovery copy of a pump and no live session.
const RELOAD_QUESTION = {
  title: "Reload from disk?",
  message: "Unsaved changes in this tab will be replaced by the file on disk.",
  buttons: ["Cancel", "Reload"],
};
const DECIDE_LATER = "Decide later";
const OVERWRITE_FILE = "Overwrite file (revert others' edits)";

const pause = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

async function until(label, check, timeoutMs = 20_000) {
  const deadline = Date.now() + timeoutMs;
  let last = null;
  while (Date.now() < deadline) {
    last = await check();
    if (last) return last;
    await pause(POLL_MS);
  }
  throw new Error(`${label} did not settle in ${timeoutMs}ms; last=${JSON.stringify(last)}`);
}

async function editorText(page) {
  // CodeMirror's DOM includes random measurement text, even in .cm-line
  // children. Read the EditorView document bound to this content node.
  return page.evaluate((selector) => {
    const content = document.querySelector(selector);
    if (!content) return null;
    const view = content.cmTile?.root?.view;
    if (!view) throw new Error("visible CodeMirror content has no bound EditorView");
    return view.state.doc.toString();
  }, EDITOR);
}

async function waitEditor(page, marker) {
  await page.bringToFront();
  await until(`editor marker ${marker}`, async () => (await editorText(page))?.includes(marker));
}

async function replaceFirstLine(page, marker) {
  await page.bringToFront();
  await page.click(EDITOR);
  await page.keyboard.down("Control");
  await page.keyboard.press("Home");
  await page.keyboard.up("Control");
  await page.keyboard.down("Shift");
  await page.keyboard.press("End");
  await page.keyboard.up("Shift");
  const cdp = await page.createCDPSession();
  try {
    await cdp.send("Input.insertText", { text: marker });
  } finally {
    await cdp.detach();
  }
  await waitEditor(page, marker);
}

function diskText(ctx, file) {
  return readFileSync(join(ctx.workspaceDir, file), "utf8");
}

async function waitDisk(ctx, file, marker) {
  await until(`disk marker ${marker}`, () => diskText(ctx, file).includes(marker));
}

function windowId(page) {
  const id = new URL(page.url()).searchParams.get("w");
  if (!id) throw new Error("browser page has no window id");
  return id;
}

async function openFile(ctx, page, file, marker) {
  await page.bringToFront();
  const id = windowId(page);
  await ctx.waitWindowLive(id);
  // A foreground leg: every arm reads the opened file in the active editor,
  // and a command-opened tab stays in the background unless asked to focus.
  await ctx.exec(ctx.chanBin, ["shell", "open", "--focus", file], {
    cwd: ctx.workspaceDir,
    env: {
      ...process.env,
      CHAN_CONTROL_SOCKET: ctx.controlSocket,
      CHAN_WINDOW_ID: id,
    },
    timeout: 30_000,
  });
  await waitEditor(page, marker);
}

async function setDocSync(page, enabled) {
  await page.evaluate((on) => localStorage.setItem("chan.docsync", on ? "1" : "0"), enabled);
}

async function moveTabToOtherSide(page) {
  await page.bringToFront();
  const { paneId, side } = await page.evaluate((selector) => {
    const pane = document.querySelector(selector)?.closest(".pane[data-pane-id]");
    return {
      paneId: pane?.getAttribute("data-pane-id") ?? null,
      side: pane?.querySelector(".side-toggle")?.textContent?.trim() ?? null,
    };
  }, EDITOR);
  if (!paneId || (side !== "A" && side !== "B")) {
    throw new Error(`classic tab has no visible side: ${JSON.stringify({ paneId, side })}`);
  }
  const title = `Send tab to side ${side === "A" ? "B" : "A"}`;
  await page.evaluate(() => window.dispatchEvent(new CustomEvent("chan:command", {
    detail: { name: "app.launcher.toggle" },
  })));
  await page.waitForSelector(LAUNCHER_INPUT, { timeout: 10_000 });
  await page.$eval(LAUNCHER_INPUT, (input) => {
    input.value = "";
    input.dispatchEvent(new Event("input", { bubbles: true }));
  });
  await page.type(LAUNCHER_INPUT, title);
  await page.waitForFunction((selector, expected) =>
    document.querySelector(selector)?.textContent?.trim() === expected,
  { timeout: 10_000 }, SELECTED_TITLE, title);
  const flip = await armFlip(page, paneFlip(paneId));
  await page.keyboard.press("Enter");
  await flip.settled("first attach tab move");
  await flip.assertSettled("first attach tab move");
}

async function readConflict(page) {
  return page.evaluate((selector) => {
    const dialogs = [...document.querySelectorAll(selector)];
    if (dialogs.length !== 1) return dialogs.length === 0 ? null : { count: dialogs.length };
    const [dialog] = dialogs;
    return {
      title: dialog.querySelector("#conflict-title")?.textContent?.trim() ?? null,
      path: dialog.querySelector(".body p code")?.textContent ?? null,
      paragraphs: [...dialog.querySelectorAll(".body p")].map((p) => p.textContent?.trim() ?? ""),
      buttons: [...dialog.querySelectorAll(".actions button")].map((b) => b.textContent?.trim() ?? ""),
    };
  }, CONFLICT);
}

function promptMatches(seen, prompt, file) {
  if (!seen || seen.title !== prompt.title || seen.path !== file) return false;
  return JSON.stringify(seen.paragraphs) === JSON.stringify([file, ...prompt.body]) &&
    JSON.stringify(seen.buttons) === JSON.stringify(prompt.buttons);
}

async function waitPrompt(page, prompt, file) {
  let seen = null;
  try {
    await until(`prompt "${prompt.title}"`, async () => {
      seen = await readConflict(page);
      return promptMatches(seen, prompt, file);
    });
  } catch (error) {
    error.message += `; seen=${JSON.stringify(seen)}`;
    throw error;
  }
  return seen;
}

async function clickPrompt(page, label) {
  const clicked = await page.evaluate((selector, text) => {
    const dialog = document.querySelector(selector);
    const button = [...(dialog?.querySelectorAll(".actions button") ?? [])].find(
      (candidate) => candidate.textContent?.trim() === text,
    );
    button?.click();
    return Boolean(button);
  }, CONFLICT, label);
  if (!clicked) throw new Error(`prompt button ${label} is missing`);
}

/// The active editor's banners, by their text and their buttons.
function readBanners(page) {
  return page.evaluate(() => [...document.querySelectorAll('.editor-tab.active .recovery-banner[role="alert"]')]
    .map((banner) => ({
      text: banner.querySelector(".recovery-banner-text")?.textContent?.replace(/\s+/g, " ").trim() ?? "",
      buttons: [...banner.querySelectorAll("button")].map((b) => b.getAttribute("aria-label") ?? b.textContent?.trim() ?? ""),
    })));
}

async function waitChangedBanner(page, label) {
  let seen = null;
  await until(`changed-on-disk banner ${label}`, async () => {
    seen = await readBanners(page);
    return seen.some((b) => b.text === CHANGED_BANNER && b.buttons.includes("Reload") && b.buttons.includes(DISMISS_CHANGED));
  }).catch((error) => {
    error.message += `; banners=${JSON.stringify(seen)}`;
    throw error;
  });
}

async function clickBanner(page, label) {
  const clicked = await page.evaluate((want, text) => {
    const banner = [...document.querySelectorAll('.editor-tab.active .recovery-banner[role="alert"]')]
      .find((b) => b.querySelector(".recovery-banner-text")?.textContent?.replace(/\s+/g, " ").trim() === want);
    const button = [...(banner?.querySelectorAll("button") ?? [])]
      .find((b) => (b.getAttribute("aria-label") ?? b.textContent?.trim()) === text);
    button?.click();
    return Boolean(button);
  }, CHANGED_BANNER, label);
  if (!clicked) throw new Error(`changed-on-disk banner button ${label} is missing`);
}

/// The open confirmation question, or null.
function readQuestion(page) {
  return page.evaluate(() => {
    const title = document.querySelector("#confirm-title");
    if (!title) return null;
    const modal = title.closest(".modal") ?? title.parentElement?.parentElement ?? title.parentElement;
    return {
      title: title.textContent?.trim() ?? "",
      message: modal?.querySelector(".message")?.textContent?.trim() ?? "",
      buttons: [...(modal?.querySelectorAll(".actions button") ?? [])].map((b) => b.textContent?.trim() ?? ""),
    };
  });
}

/// What the replica probe lists, or null where the page installed none.
function readHubs(page) {
  return page.evaluate(() => {
    const probe = window.__chanReplicaProbe;
    if (!probe) return null;
    return probe.hubs().map((hub) => ({
      tabId: hub.tabId, text: hub.text, queue: hub.queue.length,
      pump: hub.pump ? { load: hub.pump.load, status: hub.pump.reading?.status ?? null } : null,
      question: hub.question ?? null,
    }));
  });
}

async function observeSocket(page) {
  const cdp = await page.createCDPSession();
  const sockets = new Map();
  const pushes = [];
  const writes = [];
  const syncs = [];
  // Watch frames on the page's event socket that name a file of this check.
  const events = new Set();
  const watched = [];
  cdp.on("Network.webSocketCreated", ({ requestId, url }) => {
    const path = new URL(url).pathname;
    if (path.endsWith("/ws") && !path.includes("/api/")) events.add(requestId);
  });
  cdp.on("Network.webSocketFrameReceived", ({ requestId, response }) => {
    if (!events.has(requestId) || !response.payloadData.includes("first-attach-")) return;
    try {
      const frame = JSON.parse(response.payloadData);
      watched.push({ at: Date.now(), type: frame.type, kind: frame.event?.kind ?? null,
        path: frame.event?.path ?? frame.path ?? null, source_w: frame.source_w ?? null });
    } catch {
      watched.push({ at: Date.now(), type: "unparsed" });
    }
  });
  cdp.on("Network.requestWillBeSent", ({ request }) => {
    if (request.method === "PUT" && request.url.includes("/api/fs/")) writes.push("PUT");
    if (request.method === "POST" && new URL(request.url).pathname.endsWith("/api/doc/sync")) {
      // A body too large for the event arrives without `postData`: counted
      // as carrying a push, so it cannot pass for an attach.
      let push = true;
      try {
        push = JSON.parse(request.postData ?? "").push != null;
      } catch { /* Unread: counted as a push. */ }
      syncs.push({ push });
    }
  });
  cdp.on("Network.webSocketCreated", ({ requestId, url }) => {
    if (url.includes("/api/doc/ws")) sockets.set(requestId, { handshake: false, closed: false, frames: 0, types: [], at: Date.now() });
  });
  cdp.on("Network.webSocketHandshakeResponseReceived", ({ requestId }) => {
    const socket = sockets.get(requestId);
    if (socket) socket.handshake = true;
  });
  cdp.on("Network.webSocketFrameReceived", ({ requestId, response }) => {
    const socket = sockets.get(requestId);
    if (!socket) return;
    socket.frames++;
    if (socket.types.length < 20) {
      try {
        socket.types.push(JSON.parse(response.payloadData)?.type ?? null);
      } catch {
        socket.types.push(null);
      }
    }
  });
  cdp.on("Network.webSocketClosed", ({ requestId }) => {
    const socket = sockets.get(requestId);
    if (socket) socket.closed = true;
  });
  cdp.on("Network.webSocketFrameSent", ({ requestId, response }) => {
    if (!sockets.has(requestId)) return;
    try {
      const frame = JSON.parse(response.payloadData);
      if (frame.type === "push") pushes.push({ requestId, version: frame.version });
    } catch {
      // Presence and other non-JSON frames are outside this assertion.
    }
  });
  await cdp.send("Network.enable");
  return { cdp, sockets, pushes, writes, syncs, watched };
}

const socketList = (socket) => [...socket.sockets].map(([id, observed]) => ({ id, ...observed }));

async function makeClassicPage(ctx, arm) {
  // The peer's flag must never change the classic tab's context. A tab move
  // below remounts the SAME tab after its own flag turns on, preserving its
  // in-memory content and saved base without a reload. The page's sockets
  // are recorded from its first document, so the event socket can be cut,
  // and the document sockets are observed from before the first load.
  const context = await ctx.page.browser().createBrowserContext();
  try {
    const page = await context.newPage();
    const socket = await observeSocket(page);
    await page.evaluateOnNewDocument(() => localStorage.setItem("chan.docsync", "0"));
    await page.evaluateOnNewDocument(() => {
      const NativeWebSocket = window.WebSocket;
      window.__smokeSockets = [];
      window.WebSocket = class extends NativeWebSocket {
        constructor(url, protocols) {
          if (protocols === undefined) super(url);
          else super(url, protocols);
          window.__smokeSockets.push({ path: new URL(String(url), location.href).pathname, socket: this });
        }
      };
    });
    const url = new URL(ctx.serverUrl);
    url.searchParams.set("w", `smoke-doc-first-${arm}-${STAMP}`);
    await page.goto(url.toString(), { waitUntil: "domcontentloaded", timeout: 60_000 });
    await page.waitForSelector(".pane", { timeout: 30_000 });
    await ctx.waitWindowLive(windowId(page));
    return { page, context, socket };
  } catch (error) {
    await context.close().catch(() => {});
    throw error;
  }
}

/// Cut the page's event socket and wait for the page to dial and open a new
/// one, and for the server to list the window live again.
async function reconnect(ctx, page) {
  const cut = await page.evaluate(() => {
    const isEvent = (path) => path.endsWith("/ws") && !path.includes("/api/");
    const live = window.__smokeSockets.filter((s) => isEvent(s.path) && s.socket.readyState === WebSocket.OPEN);
    if (live.length !== 1) return { error: `event sockets open: ${live.length}` };
    live[0].socket.close(4000, "smoke reconnect");
    return { index: window.__smokeSockets.indexOf(live[0]) };
  });
  if (cut.error) throw new Error(`cannot cut the event socket: ${cut.error}`);
  await until("a new event socket open after the cut", () => page.evaluate((index) =>
    window.__smokeSockets.some((s, i) => i > index && s.path.endsWith("/ws") && !s.path.includes("/api/") &&
      s.socket.readyState === WebSocket.OPEN), cut.index), 30_000);
  await ctx.waitWindowLive(windowId(page));
}

async function prepare(ctx, arm) {
  const file = `first-attach-${arm}-${STAMP}.md`;
  const base = `BASE-${arm}-${STAMP}`;
  const theirs = `PEER-${arm}-${STAMP}`;
  const later = `PEER2-${arm}-${STAMP}`;
  const mine = `LOCAL-${arm}-${STAMP}`;
  const more = `MORE-${arm}-${STAMP}`;
  writeFileSync(join(ctx.workspaceDir, file), `${base}\n`);
  const { page, context, socket } = await makeClassicPage(ctx, arm);
  try {
    await openFile(ctx, page, file, base);
    await setDocSync(ctx.page, true);
    await openFile(ctx, ctx.page, file, base);
    await replaceFirstLine(ctx.page, theirs);
    await waitDisk(ctx, file, theirs);
    const peerWroteAt = Date.now();
    const classicText = await editorText(page);
    if (!classicText?.includes(base) || classicText.includes(theirs)) {
      throw new Error(`classic tab changed under the peer: ${JSON.stringify(classicText)}`);
    }
    return { page, context, socket, file, base, theirs, later, mine, more, peerWroteAt };
  } catch (error) {
    error.smokeDetails = { arm, stage: "prepare", file,
      editor: await editorText(page).catch(() => null),
      peer: await editorText(ctx.page).catch(() => null), disk: diskText(ctx, file) };
    await ctx.shot(`${arm}-prepare-failure`, page).catch(() => {});
    await socket.cdp.detach().catch(() => {});
    await context.close().catch(() => {});
    throw error;
  }
}

async function makeDirty(ctx, arm) {
  const state = await prepare(ctx, arm);
  try {
    await replaceFirstLine(state.page, state.mine);
    await waitPrompt(state.page, CLASSIC_REFUSAL, state.file);
    if (!diskText(ctx, state.file).includes(state.theirs)) {
      throw new Error("classic save replaced the peer version before first attach");
    }
    await clickPrompt(state.page, DECIDE_LATER);
    await until("classic refusal prompt closed", async () => (await readConflict(state.page)) === null);
    return state;
  } catch (error) {
    error.smokeDetails = { arm, stage: "classic-conflict", file: state.file,
      editor: await editorText(state.page).catch(() => null), disk: diskText(ctx, state.file) };
    await ctx.shot(`${arm}-classic-failure`, state.page).catch(() => {});
    await state.socket.cdp.detach().catch(() => {});
    await state.context.close().catch(() => {});
    throw error;
  }
}

/// The classic page after `step`: no document socket, no hub, no first-attach
/// prompt or banner, no question, the editor holding `shown`, the peer's text
/// on disk, and nothing pushed. A tab with unsaved text may meet the classic
/// refusal again, from a classic save the step retried by PUT: that is the
/// classic writer at work, and Decide later answers it.
async function assertClassic(ctx, state, step, shown, disk) {
  let refused = null;
  if (shown === state.mine) {
    const prompt = await readConflict(state.page);
    if (promptMatches(prompt, CLASSIC_REFUSAL, state.file)) {
      refused = { prompt, writes: state.socket.writes.length };
      await clickPrompt(state.page, DECIDE_LATER);
      await until("classic refusal prompt closed", async () => (await readConflict(state.page)) === null);
    }
  }
  const seen = {
    refused,
    step,
    sockets: socketList(state.socket),
    hubs: await readHubs(state.page),
    conflict: await readConflict(state.page),
    question: await readQuestion(state.page),
    banners: await readBanners(state.page),
    editor: await editorText(state.page),
    disk: diskText(ctx, state.file),
    pushes: state.socket.pushes.length,
    syncs: state.socket.syncs.length,
    writes: state.socket.writes.length,
  };
  const failures = [];
  if (seen.sockets.length !== 0) failures.push(`the classic page dialed ${seen.sockets.length} document socket(s)`);
  if (seen.hubs !== null && seen.hubs.length !== 0) failures.push(`the replica probe lists ${seen.hubs.length} hub(s)`);
  if (seen.conflict !== null) failures.push(`a conflict prompt is open: ${JSON.stringify(seen.conflict)}`);
  if (seen.question !== null) failures.push(`a question is open: ${JSON.stringify(seen.question)}`);
  if (seen.banners.some((b) => b.text !== CHANGED_BANNER)) failures.push(`a banner other than changed-on-disk is shown: ${JSON.stringify(seen.banners)}`);
  if (!seen.editor?.includes(shown)) failures.push(`the editor does not hold ${shown}`);
  if (!seen.disk.includes(disk)) failures.push(`the file does not hold ${disk}`);
  if (seen.pushes !== 0 || seen.syncs !== 0) failures.push(`the page pushed ${seen.pushes} frame(s) and sent ${seen.syncs} sync request(s)`);
  if (failures.length) {
    const error = new Error(`after ${step} the classic tab was promoted or changed: ${failures.join("; ")}`);
    error.smokeDetails = seen;
    throw error;
  }
  return seen;
}

/// Whether a document socket's frames hold an attach answer: its `hello`,
/// then the server's text for it as a `snapshot` or `updates`.
function attachAnswered(socket) {
  const hello = socket.types.indexOf("hello");
  return socket.handshake && hello >= 0 && socket.types.slice(hello + 1).some((type) => type === "snapshot" || type === "updates");
}

/// The tab after a Reload: a new load that is a replica whose attach was
/// answered, its hub drained and saved, with the peer's text, no prompt,
/// nothing pushed (by socket or sync request) or PUT past `writesBefore`.
async function assertReplica(ctx, state, theirs, writesBefore) {
  await until("the reloaded tab's replica hub with a pump", async () => {
    const list = await readHubs(state.page);
    return list?.length === 1 && list[0].pump !== null && list[0].text.includes(theirs) ? list : null;
  }, 30_000);
  // Each wait is asserted below with the rest, so one reading names every
  // way the Reload fell short.
  const answered = await until("the reloaded tab's attach answered", () =>
    socketList(state.socket).find(attachAnswered) ?? null, 30_000).catch(() => null);
  const hubs = await until("the reloaded tab's hub drained and saved", async () => {
    const list = await readHubs(state.page);
    return list?.length === 1 && list[0].queue === 0 && list[0].pump?.status === "saved" ? list : null;
  }, 20_000).catch(async () => readHubs(state.page));
  await waitEditor(state.page, theirs);
  const seen = {
    hubs,
    answered: answered && { id: answered.id, types: answered.types },
    sockets: socketList(state.socket),
    conflict: await readConflict(state.page),
    question: await readQuestion(state.page),
    banners: await readBanners(state.page),
    editor: await editorText(state.page),
    disk: diskText(ctx, state.file),
    pushes: state.socket.pushes.length,
    syncs: state.socket.syncs.length,
    writes: state.socket.writes.length,
  };
  const failures = [];
  if (!seen.answered) failures.push(`no document socket had its attach answered: ${JSON.stringify(seen.sockets)}`);
  if (seen.hubs?.length !== 1 || seen.hubs[0].queue !== 0 || seen.hubs[0].pump?.status !== "saved") {
    failures.push(`the hub is not drained and saved: ${JSON.stringify(seen.hubs)}`);
  }
  if (seen.hubs?.[0]?.question != null) failures.push(`the hub holds a question: ${JSON.stringify(seen.hubs[0].question)}`);
  if (seen.conflict !== null) failures.push(`a conflict prompt is open: ${JSON.stringify(seen.conflict)}`);
  if (seen.question !== null) failures.push(`a question is open: ${JSON.stringify(seen.question)}`);
  if (seen.banners.length !== 0) failures.push(`a banner is shown: ${JSON.stringify(seen.banners)}`);
  if (seen.editor.includes(state.mine)) failures.push("the tab kept its local text over the reload");
  if (!seen.disk.includes(theirs)) failures.push(`the file does not hold ${theirs}`);
  if (seen.pushes !== 0) failures.push(`the reload pushed ${seen.pushes} frame(s)`);
  const pushingSyncs = state.socket.syncs.filter((sync) => sync.push).length;
  if (pushingSyncs !== 0) failures.push(`the reload sent ${pushingSyncs} sync request(s) carrying a push`);
  if (seen.writes !== writesBefore) failures.push(`the reload sent ${seen.writes - writesBefore} PUT(s)`);
  if (failures.length) {
    const error = new Error(`the Reload did not start a clean replica: ${failures.join("; ")}`);
    error.smokeDetails = seen;
    throw error;
  }
  return seen;
}

export default {
  name: "document-first-attach-choice",
  async run(ctx) {
    if (!ctx.controlSocket) ctx.skip("control socket not found for the server pid");
    const results = [];
    const arms = ["clean", "reload", "overwrite"];
    for (const arm of arms) {
      const state = arm === "clean" ? await prepare(ctx, arm) : await makeDirty(ctx, arm);
      const shown = arm === "clean" ? state.base : state.mine;
      const steps = [];
      let stage = "flag-flip-remount";
      try {
        steps.push(await assertClassic(ctx, state, "the classic load", shown, state.theirs));
        await setDocSync(state.page, true);
        await moveTabToOtherSide(state.page);
        steps.push(await assertClassic(ctx, state, "the flag flip and remount", shown, state.theirs));
        stage = "reconnect";
        await reconnect(ctx, state.page);
        steps.push(await assertClassic(ctx, state, "the event socket reconnect", shown, state.theirs));
        stage = "outside-change";
        const quiet = state.peerWroteAt + SELF_WRITE_QUIET_MS - Date.now();
        if (quiet > 0) await pause(quiet);
        writeFileSync(join(ctx.workspaceDir, state.file), `${state.later}\n`);
        await waitEditor(ctx.page, state.later);
        await waitChangedBanner(state.page, "after the outside change").catch((error) => {
          const heard = state.socket.watched.filter((frame) => frame.type === "watch" && frame.path === state.file);
          error.message += `; watch frames naming the file on the classic page's event socket: ${JSON.stringify(heard)}`;
          throw error;
        });
        steps.push(await assertClassic(ctx, state, "the outside change", shown, state.later));
        await ctx.shot(`${arm}-classic`, state.page);
        let resolved;
        if (arm === "overwrite") {
          stage = "classic-overwrite";
          // A further edit still saves by PUT, and the server refuses it as
          // the classic save it is.
          const writesBefore = state.socket.writes.length;
          await replaceFirstLine(state.page, state.more);
          await waitPrompt(state.page, CLASSIC_REFUSAL, state.file);
          if (state.socket.writes.length <= writesBefore) throw new Error("the edit after the flag flip reached no PUT");
          if (!diskText(ctx, state.file).includes(state.later)) throw new Error("the refused PUT replaced the peer's text");
          await clickPrompt(state.page, OVERWRITE_FILE);
          await until("classic refusal prompt closed", async () => (await readConflict(state.page)) === null);
          await waitDisk(ctx, state.file, state.more);
          await waitEditor(ctx.page, state.more);
          const disk = diskText(ctx, state.file);
          resolved = { editor: await editorText(state.page), peer: await editorText(ctx.page), disk,
            sockets: socketList(state.socket), hubs: await readHubs(state.page),
            pushes: state.socket.pushes.length, syncs: state.socket.syncs.length, writes: state.socket.writes.length };
          if (resolved.sockets.length !== 0 || (resolved.hubs !== null && resolved.hubs.length !== 0) ||
              resolved.pushes !== 0 || resolved.syncs !== 0 || disk.split(state.more).length - 1 !== 1 ||
              disk.includes(state.later)) {
            throw new Error(`the classic Overwrite did not land as a classic write: ${JSON.stringify(resolved)}`);
          }
        } else {
          stage = "reload";
          const writesBefore = state.socket.writes.length;
          await clickBanner(state.page, "Reload");
          if (arm === "reload") {
            let seen = null;
            await until("the classic Reload from disk question", async () => {
              seen = await readQuestion(state.page);
              return seen?.title === RELOAD_QUESTION.title && seen.message === RELOAD_QUESTION.message &&
                JSON.stringify(seen.buttons) === JSON.stringify(RELOAD_QUESTION.buttons);
            }).catch((error) => {
              error.message += `; seen=${JSON.stringify(seen)}`;
              throw error;
            });
            if (socketList(state.socket).length !== 0) throw new Error("a document socket opened before the Reload was answered");
            await state.page.click(".modal .actions button.ok");
            await until("the Reload question closed", async () => (await readQuestion(state.page)) === null);
          }
          resolved = await assertReplica(ctx, state, state.later, writesBefore);
        }
        stage = "accepted";
        await state.page.bringToFront();
        await ctx.shot(`${arm}-resolved`, state.page);
        results.push({ arm, stage, file: state.file, steps, resolved, watched: state.socket.watched });
      } catch (error) {
        error.smokeDetails = { arm, stage, file: state.file, failed: error.smokeDetails ?? null,
          editor: await editorText(state.page).catch(() => null),
          peer: await editorText(ctx.page).catch(() => null), disk: diskText(ctx, state.file),
          sockets: socketList(state.socket), pushes: state.socket.pushes, writes: state.socket.writes,
          watched: state.socket.watched, steps, results };
        await ctx.shot(`${arm}-failure`, state.page).catch(() => {});
        throw error;
      } finally {
        await state.socket.cdp.detach().catch(() => {});
        await state.context.close().catch(() => {});
      }
    }
    return { results };
  },
};
