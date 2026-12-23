// A recovery copy one window holds for a file is not another window's to
// clear or to offer while the window that wrote it is open.
//
// Engine: headless Chrome through puppeteer-core; the result names the
// browser's version. It says nothing about WebKit.
//
// Two pages of one origin, in one browser context so they share localStorage
// and Web Locks, open the same document with the page's `chan.docsync` flag
// off, so each saves by autosave PUTs. The writer page types a marker and its
// autosave PUT is held in the browser (a devtools Fetch interception), so it
// stays unsaved and its recovery copy stays in storage, under its protected
// key (`chan:recovery:<root>:f:<path>:<id>`, `lock: true`) while the page
// holds the copy id's Web Lock (`chan:copy:<id>`). The reader page is clean.
// With the writer open, the reader opens the file, takes a write to the file
// from outside through its changed-on-disk Reload, and closes and reopens its
// tab: it must show no recovery offer, and the writer's copy must still be
// stored, at the same key, generation and text, after each. The writer page
// is then closed through the browser (not waited out): the reader, without a
// reload, must offer the copy as left by an earlier page load, and Restore
// must put the writer's text in its editor.
//
// A copy is read from the stored values, never from a substring of the key
// (the key's root and path are percent-encoded). Only a current copy counts,
// as only a current copy is offered: one that no other copy names in `preds`
// at its generation and that no later generation of its history replaced.
//
// The looked-first leg opens both pages clean before anything is written, so
// the reader's decision finds no copy. The writer then types (its autosave
// held as above) and its page is closed: the reader, told of the copy only
// by the `storage` event, must offer it without a reload.
//
// The insecure leg launches a second Chrome that maps a hostname to the
// loopback address (`--host-resolver-rules`), so the same server is reached
// at an http origin that is not a secure context and has no Web Locks. The
// writer's copy there is written under an unprotected key of its generation
// (`...:<id>~<gen>`, `lock: false`); the reader must offer it in the words
// that say this page cannot tell whether the writer is still open, keep it
// through a Reload, and still say so after the writer closes. A browser that
// cannot be launched a second time leaves the leg unread, and the check skips
// after the secure legs pass.
//
// The legs above are the classic control: `chan.docsync=0` opts each load out
// of live sync, so its tabs keep a whole-text copy and save by PUT. The
// replica leg runs the same story on default pages, where each eligible tab
// is a replica that sends its edits as numbered pushes on its document
// socket. Both pages load through a relay (`lib/doc-hold-proxy.mjs`), one
// origin for both. The relay holds the `push` the writer sends and drops
// every `updates` or `snapshot` the server sends the writer, so the writer's
// edit stays unsent and an outside write never rebases its text. The held
// push is dropped once the copy has been read: the writer redials its quiet
// socket after four seconds, the server ends the old socket when the same
// client attaches again, and a frame still held there could be neither
// released nor dropped. The writer's resume answers on the later sockets are
// dropped for the same reason, so it never goes live again and never sends
// the edit. The writer's copy must be a protected full replica copy (`kind:
// "replica"`, its key its id alone, `copy.clientId` that id, the queue over
// `synced` giving the writer's text). The reader is a replica too: an outside
// write reaches it live, with no changed-on-disk banner and no Reload. Its
// open, that write, and its tab's close and reopen must offer nothing and
// leave the writer's copy as it was: key, id, history, generation, lock, text
// and queue. A load that could not take a copy's lock may still resume it if
// the lock frees within ten seconds of that load (the late grant); the writer
// is closed after that window, measured from the reader's reopened socket, so
// the reader offers the copy instead. Every offer the reader shows is
// recorded from its first load on (a `MutationObserver` in the page, so a
// brief one counts too), through the late-grant window and the writer's
// close: none may come before the close. Restore must land as one built edit
// sent by one push: with the reader's answers held, its stored copies queue
// exactly one built entry, exactly one push is on the wire, and that push
// carries the built entry's client and number; the file ends holding the
// writer's text. The outside write must reach the writer as text the relay
// drops, counted from before the write. No PUT of the file is ever sent.
//
// A reader's own save is not a leg: a tab writes and removes only the copies
// of its own copy id, so the reader's edits and saves never reach the
// writer's key. The unit suites cover that.
//
// Mutation: with a protected copy offered without first claiming its lock,
// the reader shows the banner at its first open and the "no offer while the
// writer is open" assertion fails; with a reader's clean transition removing
// every copy of its path, the kept assertion fails after the reader's Reload:
// the writer's key is gone, or the writer has written it again at another
// generation. A page whose default tab is not a replica (one from before
// replicas were the default) fails the replica leg where the writer's copy
// is not a full replica copy.

import { readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import puppeteer from "puppeteer-core";
import { openFileTab, showFiles } from "../lib/files.mjs";
import { waitFor } from "../lib/drafts.mjs";
import { startDocHoldProxy } from "../lib/doc-hold-proxy.mjs";
import { entriesOf, recordDocWire } from "../lib/replica-e2e.mjs";
import { maskTokens } from "../lib/token-mask.mjs";

const RUN = Date.now().toString(36);
const EDITOR = ".editor-tab.active";
const DOCSYNC_FLAG = "chan.docsync";
const RESTORE = "Restore copy (may overwrite others' edits)";
const EARLIER_LOAD = "A recovery copy from an earlier page load";
const UNKNOWN = "this page cannot tell whether the window that wrote it is still open";
const INSECURE_HOST = "chan-recovery-insecure.test";
const RECOVERY_PREFIX = "chan:recovery:";
/// What a kept copy must still hold, each compared with the writer's copy.
const KEPT_FIELDS = ["key", "id", "history", "gen", "lock", "text"];

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

function readEditor(page) {
  return page.evaluate((selector) => {
    const view = document.querySelector(`${selector} .cm-content`)?.cmTile?.root?.view;
    return view ? view.state.doc.toString() : null;
  }, EDITOR);
}

async function typeAtEndOfFirstLine(page, text) {
  await page.bringToFront();
  await page.evaluate((selector) => {
    const view = document.querySelector(`${selector} .cm-content`)?.cmTile?.root?.view;
    if (!view) throw new Error("editor view unavailable");
    view.dispatch({ selection: { anchor: view.state.doc.line(1).to } });
    view.focus();
  }, EDITOR);
  await sleep(150);
  await page.keyboard.type(text);
}

/// The key the app stores `copy` under: root and path part percent-encoded,
/// a protected copy under its id alone, an unprotected one under its id and
/// generation.
function copyKeyOf(copy) {
  const tail = copy.lock ? copy.id : `${copy.id}~${copy.gen}`;
  return `${RECOVERY_PREFIX}${encodeURIComponent(copy.root)}:${copy.draft ? "d" : "f"}:${encodeURIComponent(copy.part)}:${tail}`;
}

/// The one current recovery copy of the file `path` among `stored` (the
/// `[key, value]` pairs of one origin's localStorage), its value with its
/// `key`; null when there is none. A copy another copy names in `preds` at
/// its generation, or below the highest generation of its history, is
/// superseded and never offered, so it is not the copy. One writer leaves
/// one current copy; more than one throws.
export function theCopy(stored, path) {
  const copies = [];
  for (const [key, raw] of stored) {
    if (!key.startsWith(RECOVERY_PREFIX)) continue;
    let value;
    try {
      value = JSON.parse(raw ?? "null");
    } catch {
      continue;
    }
    if (value?.format !== 2 || typeof value.history !== "string" || !Number.isSafeInteger(value.gen)) continue;
    copies.push({ ...value, key });
  }
  const named = new Set();
  const top = new Map();
  for (const c of copies) {
    for (const p of Array.isArray(c.preds) ? c.preds : []) named.add(`${p?.key}#${p?.gen}`);
    top.set(c.history, Math.max(top.get(c.history) ?? -1, c.gen));
  }
  const current = copies.filter(
    (c) => c.draft === false && c.part === path && !named.has(`${c.key}#${c.gen}`) && c.gen === top.get(c.history),
  );
  if (current.length > 1) throw new Error(`${current.length} current copies of ${path}: ${JSON.stringify(current.map((c) => c.key))}`);
  return current[0] ?? null;
}

/// The current recovery copy of `doc` in the page's origin, or null.
async function readCopy(page, doc) {
  const stored = await page.evaluate((prefix) => {
    const pairs = [];
    for (let i = 0; i < localStorage.length; i++) {
      const key = localStorage.key(i);
      if (key?.startsWith(prefix)) pairs.push([key, localStorage.getItem(key)]);
    }
    return pairs;
  }, RECOVERY_PREFIX);
  return theCopy(stored, doc);
}

/// Why `copy` is not a whole format-2 text copy, or null. Every field a
/// check compares must be present: two copies that both lack one would
/// otherwise compare equal.
function textCopyProblem(copy) {
  if (!copy) return "no copy";
  if (copy.format !== 2 || copy.kind !== "text") return `not a format-2 text copy (format ${copy.format}, kind ${copy.kind})`;
  for (const field of ["key", "id", "history", "text", "root", "part"]) {
    if (typeof copy[field] !== "string") return `its ${field} is not a string`;
  }
  if (!Number.isSafeInteger(copy.gen) || typeof copy.lock !== "boolean") return "its gen or lock is missing";
  return null;
}

/// Throws unless `copy` is a text copy in the key form `form`: "protected"
/// (written while the page held the id's lock, `lock: true`, the key its id
/// alone) or "unprotected" (`lock: false`, the key its id and generation).
export function assertForm(copy, form, label) {
  let problem = textCopyProblem(copy);
  if (!problem && copy.lock !== (form === "protected")) problem = `lock is ${copy.lock}`;
  if (!problem && copy.key !== copyKeyOf(copy)) problem = `stored under ${copy.key}, not ${copyKeyOf(copy)}`;
  if (problem) throw new Error(`${label} is not ${form}: ${problem}: ${JSON.stringify(copy)}`);
}

/// The active editor tab's recovery offer: its text, or null when there is
/// none. The changed-on-disk banner shares the banner's class; the offer is
/// the banner with the Restore copy button.
function readOffer(page) {
  return page.evaluate((selector, restore) => {
    const banner = [...document.querySelectorAll(`${selector} .recovery-banner`)].find((b) =>
      [...b.querySelectorAll("button")].some((button) => button.textContent?.trim() === restore),
    );
    return banner ? banner.querySelector(".recovery-banner-text")?.textContent?.replace(/\s+/g, " ").trim() ?? "" : null;
  }, EDITOR, RESTORE);
}

async function clickBannerButton(page, label) {
  const clicked = await page.evaluate((selector, text) => {
    const button = [...document.querySelectorAll(`${selector} .recovery-banner button`)].find(
      (b) => b.textContent?.trim() === text,
    );
    button?.click();
    return Boolean(button);
  }, EDITOR, label);
  if (!clicked) throw new Error(`no banner button ${label}`);
}

/// A page on its own window id with docsync off, its autosave PUTs to `doc`
/// held while `hold.on` is set.
async function openPage(newPage, serverUrl, windowId, doc) {
  const page = await newPage();
  await page.setViewport({ width: 1280, height: 800 });
  await page.evaluateOnNewDocument((key) => localStorage.setItem(key, "0"), DOCSYNC_FLAG);
  const hold = { on: false, held: [] };
  const cdp = await page.createCDPSession();
  cdp.on("Fetch.requestPaused", ({ requestId, request }) => {
    if (hold.on && request.method === "PUT") hold.held.push(requestId);
    else cdp.send("Fetch.continueRequest", { requestId }).catch(() => {});
  });
  await cdp.send("Fetch.enable", { patterns: [{ urlPattern: `*/api/fs/${doc}*`, requestStage: "Request" }] });
  const url = new URL(serverUrl);
  url.searchParams.set("w", windowId);
  await page.goto(url.href, { waitUntil: "domcontentloaded", timeout: 60_000 });
  await page.waitForSelector(".pane .editor-wrap", { timeout: 30_000 });
  await showFiles(page);
  await openFileTab(page, doc);
  return { page, hold, cdp };
}

/// The writer: type `marker` into the open document, hold its autosave, and
/// wait for its current copy to hold the marker. A page with Web Locks may
/// write an unprotected key before its lock is granted, so with `locks` the
/// wait is for the copy written under the lock.
async function makeWriterDirty(writer, doc, marker, locks) {
  writer.hold.on = true;
  await typeAtEndOfFirstLine(writer.page, ` ${marker}`);
  await waitFor("the writer's autosave, held", 15_000, () => writer.hold.held.length > 0 || null);
  let last = null;
  try {
    return await waitFor("the writer's recovery copy", 15_000, async () => {
      last = await readCopy(writer.page, doc);
      return last?.text?.includes(marker) && (!locks || last.lock === true) ? last : null;
    });
  } catch (error) {
    throw new Error(`${error.message}; last read ${JSON.stringify(last)}`);
  }
}

/// Write the file from outside and take it into the clean reader through its
/// changed-on-disk banner.
async function peerUpdate(ctx, reader, file, text) {
  writeFileSync(file, text);
  await waitFor("the reader's changed-on-disk banner", 15_000, () =>
    reader.page.evaluate((selector) => [...document.querySelectorAll(`${selector} .recovery-banner button`)]
      .some((b) => b.textContent?.trim() === "Reload"), EDITOR) || null,
  );
  await clickBannerButton(reader.page, "Reload");
  await waitFor("the reader holding the outside write", 15_000, async () => (await readEditor(reader.page)) === text || null);
}

/// Bounded "nothing offered": the positive path, the offer that the same
/// page shows once the writer goes, is read later in the same leg.
async function assertNoOffer(page, label) {
  await sleep(1_500);
  const offer = await readOffer(page);
  if (offer !== null) throw new Error(`${label}: the reader offers the live writer's text: ${JSON.stringify(offer)}`);
}

/// Throws unless `copy`, read after a reader's step, is the writer's copy as
/// it was written: the same key, id, history, generation, key form and text.
export function assertKept(copy, writerCopy, label) {
  const writerProblem = textCopyProblem(writerCopy);
  if (writerProblem) throw new Error(`${label}: the writer's copy to compare is unreadable: ${writerProblem}`);
  const problem = textCopyProblem(copy) ?? (KEPT_FIELDS.filter((f) => copy[f] !== writerCopy[f]).join(", ") || null);
  if (problem) {
    throw new Error(`${label}: the writer's copy did not survive (${problem}): ${JSON.stringify({ copy, writer: writerCopy })}`);
  }
}

async function secureLegs(ctx, result) {
  const doc = `recovery-live-${RUN}.md`;
  const file = join(ctx.workspaceDir, doc);
  const seed = `recovery live ${RUN}\n\nsecond line\n`;
  writeFileSync(file, seed);
  const newPage = () => ctx.browser.newPage();
  const writer = await openPage(newPage, ctx.serverUrl, `recovery-writer-${RUN}`, doc);
  const reader = { page: null };
  try {
    await waitFor("the writer's document", 30_000, async () => (await readEditor(writer.page)) === seed || null);
    result.secure = await writer.page.evaluate(() => ({ isSecureContext, locks: "locks" in navigator }));
    if (!result.secure.locks) throw new Error(`the loopback origin has no Web Locks: ${JSON.stringify(result.secure)}`);
    const marker = `W${RUN}`;
    const writerCopy = await makeWriterDirty(writer, doc, marker, true);
    assertForm(writerCopy, "protected", "the writer's copy");
    result.writerCopy = { lock: writerCopy.lock, gen: writerCopy.gen, chars: writerCopy.text.length };

    Object.assign(reader, await openPage(newPage, ctx.serverUrl, `recovery-reader-${RUN}`, doc));
    await waitFor("the reader's document", 30_000, async () => (await readEditor(reader.page)) === seed || null);
    await assertNoOffer(reader.page, "open");
    assertKept(await readCopy(reader.page, doc), writerCopy, "open");

    const peerText = `recovery peer ${RUN}\n\nsecond line\n`;
    await peerUpdate(ctx, reader, file, peerText);
    await assertNoOffer(reader.page, "peer update");
    assertKept(await readCopy(reader.page, doc), writerCopy, "peer update");

    await reader.page.evaluate(() => window.dispatchEvent(new CustomEvent("chan:command", { detail: { name: "app.tab.close" } })));
    await waitFor("the reader's tab closed", 15_000, async () => (await readEditor(reader.page)) === null || null);
    assertKept(await readCopy(reader.page, doc), writerCopy, "tab close");
    await openFileTab(reader.page, doc);
    await waitFor("the reader's reopened document", 30_000, async () => (await readEditor(reader.page)) === peerText || null);
    await assertNoOffer(reader.page, "reopen");
    assertKept(await readCopy(reader.page, doc), writerCopy, "reopen");
    await ctx.shot("360-reader-while-writer-open", reader.page);

    await writer.cdp.detach().catch(() => {});
    await writer.page.close({ runBeforeUnload: false });
    const offer = await waitFor("the reader's offer once the writer closed", 15_000, () => readOffer(reader.page));
    await ctx.shot("360-reader-after-writer-closed", reader.page);
    if (!offer.includes(EARLIER_LOAD)) throw new Error(`the offer does not name an earlier page load: ${JSON.stringify(offer)}`);
    await clickBannerButton(reader.page, RESTORE);
    const restored = await waitFor("the restored text", 15_000, async () => {
      const text = await readEditor(reader.page);
      return text?.includes(marker) ? text : null;
    });
    result.secureLegs = { offer, restoredChars: restored.length };
  } finally {
    await writer.page.close({ runBeforeUnload: false }).catch(() => {});
    await reader.page?.close({ runBeforeUnload: false }).catch(() => {});
  }
}

async function lookedFirstLeg(ctx, result) {
  const doc = `recovery-first-${RUN}.md`;
  const file = join(ctx.workspaceDir, doc);
  const seed = `recovery looked first ${RUN}\n\nsecond line\n`;
  writeFileSync(file, seed);
  const newPage = () => ctx.browser.newPage();
  const writer = await openPage(newPage, ctx.serverUrl, `recovery-first-writer-${RUN}`, doc);
  let reader = null;
  try {
    await waitFor("the looked-first writer's document", 30_000, async () => (await readEditor(writer.page)) === seed || null);
    reader = await openPage(newPage, ctx.serverUrl, `recovery-first-reader-${RUN}`, doc);
    await waitFor("the looked-first reader's document", 30_000, async () => (await readEditor(reader.page)) === seed || null);
    const before = await readCopy(reader.page, doc);
    if (before !== null) throw new Error(`a copy existed before the writer typed: ${JSON.stringify(before)}`);
    const marker = `F${RUN}`;
    const writerCopy = await makeWriterDirty(writer, doc, marker, true);
    assertForm(writerCopy, "protected", "the looked-first writer's copy");
    await assertNoOffer(reader.page, "looked first, writer open");
    await writer.cdp.detach().catch(() => {});
    await writer.page.close({ runBeforeUnload: false });
    const offer = await waitFor("the looked-first reader's offer once the writer closed", 15_000, () => readOffer(reader.page));
    await ctx.shot("360-looked-first-after-writer-closed", reader.page);
    if (!offer.includes(EARLIER_LOAD)) throw new Error(`the looked-first offer does not name an earlier page load: ${JSON.stringify(offer)}`);
    await clickBannerButton(reader.page, RESTORE);
    await waitFor("the looked-first restored text", 15_000, async () => (await readEditor(reader.page))?.includes(marker) || null);
    result.lookedFirst = { offer };
  } finally {
    await writer.page.close({ runBeforeUnload: false }).catch(() => {});
    await reader?.page.close({ runBeforeUnload: false }).catch(() => {});
  }
}

const C2S = "client->server";
const S2C = "server->client";
/// How long after a load that could not take a copy's lock a grant of that
/// lock still resumes the copy there (`LATE_GRANT_MS` in
/// `state/recoveryOffers.svelte.ts`). The replica leg closes the writer past
/// it, with a margin, so the reader offers the copy.
const LATE_GRANT_MS = 10_000;
const LATE_GRANT_MARGIN_MS = 1_500;

/// `text` with one CodeMirror change set (`ChangeSet.toJSON`) applied: a
/// number keeps that many units, `[n, ...lines]` replaces `n` units with the
/// lines joined by newlines. Throws on a set that does not cover `text`.
export function applyChangeJson(text, json) {
  if (!Array.isArray(json)) throw new Error(`a change set that is not an array: ${JSON.stringify(json)}`);
  let pos = 0;
  let out = "";
  for (const part of json) {
    if (Number.isSafeInteger(part) && part >= 0) {
      out += text.slice(pos, pos + part);
      pos += part;
    } else if (Array.isArray(part) && Number.isSafeInteger(part[0]) && part.slice(1).every((line) => typeof line === "string")) {
      out += part.slice(1).join("\n");
      pos += part[0];
    } else {
      throw new Error(`a change set section the check cannot read: ${JSON.stringify(part)}`);
    }
  }
  if (pos !== text.length) throw new Error(`a change set over ${pos} units applied to a text of ${text.length}`);
  return out;
}

/// The text a stored copy holds: a text copy's `text`; a replica copy's
/// queue applied in order over its synced text, or its own `text` where it
/// stores no synced text.
export function copyText(copy) {
  if (copy?.kind === "text") return copy.text;
  const r = copy?.copy;
  if (copy?.kind !== "replica" || !r) throw new Error(`not a text or replica copy: ${JSON.stringify(copy)}`);
  if (typeof r.synced !== "string") {
    if (typeof r.text !== "string") throw new Error("a replica copy with neither synced text nor text");
    return r.text;
  }
  let text = r.synced;
  for (const entry of r.queue ?? []) text = applyChangeJson(text, entry.changes);
  return text;
}

/// Why `copy` is not a whole format-2 replica copy, or null. A replica copy
/// is stored by the page that holds its allocator: `copy.clientId` is the
/// key's id, and its queue numbers its unconfirmed edits over the synced
/// text it was based on.
function replicaCopyProblem(copy) {
  if (!copy) return "no copy";
  if (copy.format !== 2 || copy.kind !== "replica") return `not a format-2 replica copy (format ${copy.format}, kind ${copy.kind})`;
  for (const field of ["key", "id", "history", "root", "part"]) {
    if (typeof copy[field] !== "string") return `its ${field} is not a string`;
  }
  if (!Number.isSafeInteger(copy.gen) || typeof copy.lock !== "boolean") return "its gen or lock is missing";
  const r = copy.copy;
  if (r?.format !== 2) return `its replica is not format 2: ${JSON.stringify(r?.format)}`;
  if (r.clientId !== copy.id) return `its replica's client ${JSON.stringify(r.clientId)} is not the key's id ${JSON.stringify(copy.id)}`;
  if (!Array.isArray(r.queue)) return "its replica has no queue";
  try {
    copyText(copy);
  } catch (error) {
    return error.message;
  }
  return null;
}

/// Throws unless `copy` is a protected full replica copy: `lock: true`, kept
/// under its id alone, its queue naming at least one edit.
export function assertReplicaForm(copy, label) {
  let problem = replicaCopyProblem(copy);
  if (!problem && copy.lock !== true) problem = `lock is ${copy.lock}`;
  if (!problem && copy.key !== copyKeyOf(copy)) problem = `stored under ${copy.key}, not ${copyKeyOf(copy)}`;
  if (!problem && copy.copy.queue.length === 0) problem = "its queue is empty";
  if (problem) throw new Error(`${label} is not a protected replica copy: ${problem}: ${JSON.stringify(copy)}`);
}

/// What a kept replica copy must still hold, each compared with the
/// writer's copy: its envelope fields, its text, and its queue by
/// `{client, seq}`.
function replicaKeptView(copy) {
  return {
    ...Object.fromEntries(KEPT_FIELDS.filter((f) => f !== "text").map((f) => [f, copy[f]])),
    text: copyText(copy),
    queue: copy.copy.queue.map(({ client, seq }) => ({ client, seq })),
  };
}

/// Throws unless `copy`, read after a reader's step, is the writer's
/// replica copy as it was written.
export function assertReplicaKept(copy, writerCopy, label) {
  const problem = replicaCopyProblem(copy);
  if (problem) throw new Error(`${label}: the writer's replica copy did not survive (${problem}): ${JSON.stringify(copy)}`);
  const now = replicaKeptView(copy);
  const then = replicaKeptView(writerCopy);
  const moved = Object.keys(then).filter((f) => JSON.stringify(now[f]) !== JSON.stringify(then[f]));
  if (moved.length) {
    throw new Error(`${label}: the writer's replica copy changed (${moved.join(", ")}): ${JSON.stringify({ now, then })}`);
  }
}

/// Every recovery copy of `doc` in the page's origin, current or not, as
/// stored values with their keys.
async function readAllCopies(page, doc) {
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
    try {
      const value = JSON.parse(raw ?? "null");
      if (value?.format === 2 && value.draft === false && value.part === doc) copies.push({ ...value, key });
    } catch { /* Not a copy. */ }
  }
  return copies;
}

/// The hub probe's snapshot, or null when the page shows none.
function readHubs(page) {
  return page.evaluate(() => globalThis.__chanReplicaProbe?.hubs() ?? null);
}

/// The text of every banner the active editor shows.
function readBanners(page) {
  return page.evaluate((selector) => [...document.querySelectorAll(`${selector} .recovery-banner`)]
    .map((b) => b.textContent?.replace(/\s+/g, " ").trim() ?? ""), EDITOR);
}

/// Insert `text` at the end of the editor's first line as one edit, so it
/// travels as one push.
async function insertAtEndOfFirstLine(page, text) {
  await page.bringToFront();
  await page.evaluate((selector) => {
    const view = document.querySelector(`${selector} .cm-content`)?.cmTile?.root?.view;
    if (!view) throw new Error("editor view unavailable");
    view.dispatch({ selection: { anchor: view.state.doc.line(1).to } });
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

/// The window a relay trace's request URL names (`w`), or null.
function windowOfUrl(url) {
  try {
    return new URL(url, "http://relay.invalid").searchParams.get("w");
  } catch {
    return null;
  }
}

/// Runs in the page before its scripts: records each time a recovery offer
/// (a banner with the Restore copy button, in any editor) appears, with its
/// wall-clock time and text. A `MutationObserver` sees every appearance,
/// however brief.
function offerWatcher(restore) {
  const log = [];
  window.__smoke360Offers = log;
  let shown = false;
  const scan = () => {
    const banner = [...document.querySelectorAll(".editor-tab .recovery-banner")].find((b) =>
      [...b.querySelectorAll("button")].some((button) => button.textContent?.trim() === restore));
    if (banner && !shown) log.push({ at: Date.now(), text: banner.textContent?.replace(/\s+/g, " ").trim() ?? "" });
    shown = Boolean(banner);
  };
  new MutationObserver(scan).observe(document, { childList: true, subtree: true, characterData: true, attributes: true });
}

const readOfferLog = (page) => page.evaluate(() => window.__smoke360Offers ?? null);

/// A default page (no opt-out) on its own window id, loaded through the
/// relay at `url`, with `doc` open. `prepare(page)` runs before the load.
async function openReplicaPage(newPage, url, windowId, doc, prepare = null) {
  const page = await newPage();
  await page.setViewport({ width: 1280, height: 800 });
  await prepare?.(page);
  const at = new URL(url);
  at.searchParams.set("w", windowId);
  await page.goto(at.href, { waitUntil: "domcontentloaded", timeout: 60_000 });
  await page.waitForSelector(".pane .editor-wrap", { timeout: 30_000 });
  await showFiles(page);
  await openFileTab(page, doc);
  return page;
}

async function replicaLeg(ctx, result) {
  const doc = `recovery-replica-${RUN}.md`;
  const file = join(ctx.workspaceDir, doc);
  const seed = `recovery replica ${RUN}\n\nsecond line\n`;
  const marker = `R${RUN}`;
  const writerText = `recovery replica ${RUN} ${marker}\n\nsecond line\n`;
  const peerText = `recovery replica peer ${RUN}\n\nsecond line\n`;
  writeFileSync(file, seed);
  const writerId = `recovery-replica-writer-${RUN}`;
  const readerId = `recovery-replica-reader-${RUN}`;
  const out = (result.replica = { doc });
  const proxy = await startDocHoldProxy({ targetUrl: `${new URL(ctx.serverUrl).origin}/`, deadlineMs: 120_000 });
  const relayUrl = new URL(ctx.serverUrl);
  relayUrl.port = new URL(proxy.url).port;
  // A socket's window, from the URL the relay recorded when it connected.
  const windows = new Map();
  const windowOf = (connection) => {
    if (!windows.has(connection)) {
      const entry = proxy.trace().find((e) => e.event === "connection" && e.connection === connection);
      if (!entry) return null;
      windows.set(connection, windowOfUrl(entry.url));
    }
    return windows.get(connection);
  };
  const socketsOf = (w) => proxy.trace().filter((e) => e.event === "connection" && e.path === doc && windowOfUrl(e.url) === w);
  const framesOf = (w, direction, types, after = 0) => proxy.trace().filter((e) => e.event === "frame" && e.seq > after &&
    e.path === doc && e.direction === direction && types.includes(e.type) && windowOf(e.connection) === w);
  const lastSeq = () => proxy.trace().at(-1)?.seq ?? 0;
  proxy.forbid({ id: "no-put", method: "PUT", route: "fs", path: doc });
  const newPage = () => ctx.browser.newPage();
  let writer = null;
  let reader = null;
  let readerWire = null;
  let writerPush = null;
  let failed = true;
  try {
    writer = await openReplicaPage(newPage, relayUrl.href, writerId, doc);
    await waitFor("the replica writer's document", 30_000, async () => (await readEditor(writer)) === seed || null);
    await waitFor("the replica writer's attach answered", 15_000, () => framesOf(writerId, S2C, ["snapshot", "updates"]).length || null);
    out.writerHubs = await readHubs(writer);

    // From here the writer's edits stay on the page: its push is held, and
    // every text the server sends it is dropped.
    writerPush = proxy.armFrame({
      id: "writer-push-held", path: doc, direction: C2S, type: "push", count: Infinity,
      match: (_, meta) => windowOf(meta.connection) === writerId,
    });
    const writerDeaf = proxy.armFrame({
      id: "writer-text-dropped", path: doc, direction: S2C, action: "drop", count: Infinity,
      match: (frame, meta) => windowOf(meta.connection) === writerId && (frame?.type === "updates" || frame?.type === "snapshot"),
    });
    await insertAtEndOfFirstLine(writer, ` ${marker}`);
    await waitFor("the writer's marker in its editor", 10_000, async () => (await readEditor(writer)) === writerText || null);
    await writerPush.waitForHeld(1, 15_000).catch((error) => {
      throw new Error(`the writer's push was not held: ${error.message}`);
    });
    let last = null;
    const writerCopy = await waitFor("the writer's protected copy of its text", 15_000, async () => {
      last = (await readAllCopies(writer, doc)).filter((c) => c.lock === true);
      return last.find((c) => {
        try {
          return copyText(c) === writerText;
        } catch {
          return false;
        }
      }) ?? null;
    }).catch((error) => {
      throw new Error(`${error.message}; last read ${JSON.stringify(last)}`);
    });
    // The contract's copy form for a replica: on a page whose tab is no
    // replica this is a whole-text copy, and the leg fails here.
    assertReplicaForm(writerCopy, "the writer's copy");
    out.writerCopy = {
      kind: writerCopy.kind, gen: writerCopy.gen, lock: writerCopy.lock, base: writerCopy.copy.base,
      queue: writerCopy.copy.queue.map(({ client, seq, built }) => ({ client, seq, built: built ?? false })),
    };
    // The copy was taken with the push held. It is dropped now, before the
    // writer's first redial can end the socket that holds it.
    out.writerPushesDropped = writerPush.dropHeld();
    if (out.writerPushesDropped !== 1) throw new Error(`the relay held ${out.writerPushesDropped} of the writer's pushes, not one`);

    reader = await openReplicaPage(newPage, relayUrl.href, readerId, doc, async (page) => {
      readerWire = await recordDocWire(page);
      await page.evaluateOnNewDocument(offerWatcher, RESTORE);
    });
    await waitFor("the replica reader's document", 30_000, async () => (await readEditor(reader)) === seed || null);
    await assertNoOffer(reader, "replica open");
    assertReplicaKept(await readCopy(reader, doc), writerCopy, "replica open");

    // An outside write reaches the reader live: no changed-on-disk banner.
    const beforeWrite = lastSeq();
    const droppedBeforeWrite = writerDeaf.hits;
    writeFileSync(file, peerText);
    const banners = [];
    await waitFor("the outside write live in the reader", 15_000, async () => {
      const shown = await readBanners(reader);
      if (shown.length) banners.push(...shown);
      return (await readEditor(reader)) === peerText || null;
    });
    await sleep(1_500);
    banners.push(...(await readBanners(reader)));
    if (banners.length) throw new Error(`the replica reader showed a banner for the outside write: ${JSON.stringify(banners)}`);
    const readerUpdates = framesOf(readerId, S2C, ["updates"], beforeWrite).length;
    if (readerUpdates < 1) throw new Error("the outside write did not reach the reader as an update on its socket");
    const writerNow = await readEditor(writer);
    if (writerNow !== writerText) throw new Error(`the writer's text moved under the outside write: ${JSON.stringify(writerNow)}`);
    const writerDropped = writerDeaf.hits - droppedBeforeWrite;
    out.outsideWrite = { readerUpdates, writerDropped, droppedBeforeWrite };
    if (writerDropped < 1) throw new Error(`the server sent the writer no text to drop after the outside write: ${JSON.stringify(out.outsideWrite)}`);
    await assertNoOffer(reader, "replica outside write");
    assertReplicaKept(await readCopy(reader, doc), writerCopy, "replica outside write");

    await reader.evaluate(() => window.dispatchEvent(new CustomEvent("chan:command", { detail: { name: "app.tab.close" } })));
    await waitFor("the replica reader's tab closed", 15_000, async () => (await readEditor(reader)) === null || null);
    assertReplicaKept(await readCopy(reader, doc), writerCopy, "replica tab close");
    const socketsBefore = socketsOf(readerId).length;
    await openFileTab(reader, doc);
    await waitFor("the replica reader's reopened document", 30_000, async () => (await readEditor(reader)) === peerText || null);
    await waitFor("the reopened reader's socket", 15_000, () => socketsOf(readerId).length > socketsBefore || null);
    const reopenedAt = Date.now();
    await assertNoOffer(reader, "replica reopen");
    assertReplicaKept(await readCopy(reader, doc), writerCopy, "replica reopen");
    await ctx.shot("360-replica-reader-while-writer-open", reader);

    // The late-grant window is timed from the reopened load's sweep, which
    // ends before its socket dials.
    const due = reopenedAt + LATE_GRANT_MS + LATE_GRANT_MARGIN_MS;
    if (Date.now() < due) await sleep(due - Date.now());
    out.writerClosedAfterReopenMs = Date.now() - reopenedAt;
    out.writerSockets = socketsOf(writerId).length;
    out.writerPushes = framesOf(writerId, C2S, ["push"]).length;
    out.syncRequests = proxy.syncCount(doc);
    // The writer never went live again, so it never sent its edit again.
    if (out.writerPushes !== 1) throw new Error(`the writer sent ${out.writerPushes} pushes, not one`);
    assertReplicaKept(await readCopy(reader, doc), writerCopy, "replica before the writer closed");
    const closedAt = Date.now();
    await writer.close({ runBeforeUnload: false });

    const offer = await waitFor("the replica reader's offer once the writer closed", 15_000, () => readOffer(reader));
    await ctx.shot("360-replica-reader-after-writer-closed", reader);
    if (!offer.includes(EARLIER_LOAD)) throw new Error(`the replica offer does not name an earlier page load: ${JSON.stringify(offer)}`);
    out.offer = offer;
    // Every offer the reader showed since its load, the late-grant window
    // included: the first must come after the writer's close began.
    const offers = await readOfferLog(reader);
    out.offers = offers && { count: offers.length, afterCloseMs: offers.map((o) => o.at - closedAt) };
    if (offers === null) throw new Error("the reader has no offer watcher");
    const early = offers.filter((o) => o.at < closedAt);
    if (early.length) throw new Error(`the reader offered the copy while the writer was open: ${JSON.stringify(out.offers)}`);
    if (offers.length === 0) throw new Error("the reader's offer watcher saw no offer");

    // The reader's answers are held from here, so the restored edit stays
    // queued while its copy is read.
    const readerAnswer = proxy.armFrame({
      id: "reader-answer-held", path: doc, direction: S2C, count: 1,
      match: (frame, meta) => windowOf(meta.connection) === readerId && (frame?.type === "updates" || frame?.type === "push-ok"),
    });
    const beforeRestore = lastSeq();
    const restoreAt = Date.now();
    await clickBannerButton(reader, RESTORE);
    await waitFor("the restored text in the reader", 15_000, async () => (await readEditor(reader)) === writerText || null);
    await waitFor("the reader's push of the restored text", 10_000, () => framesOf(readerId, C2S, ["push"], beforeRestore).length || null);
    await readerAnswer.waitForHeld(1, 3_000).catch((error) => {
      throw new Error(`the server did not answer the reader's push: ${error.message}`);
    });
    let readerCopies = null;
    const built = await waitFor("the reader's copy queueing the restore as a built edit", 2_500, async () => {
      readerCopies = await readAllCopies(reader, doc);
      return readerCopies.find((c) => c.kind === "replica" && c.history !== writerCopy.history &&
        c.copy?.queue?.some((entry) => entry.built === true)) ?? null;
    }).catch((error) => {
      throw new Error(`${error.message}; the reader's copies ${JSON.stringify(readerCopies)}`);
    }).finally(() => readerAnswer.release());
    // With the answer held nothing else can go out: one built entry in the
    // reader's copies, one push on the wire, and that push is the entry.
    const builtEntries = readerCopies.filter((c) => c.history !== writerCopy.history)
      .flatMap((c) => (c.copy?.queue ?? []).filter((entry) => entry.built === true).map(({ client, seq }) => ({ client, seq })));
    const wirePushes = readerWire.sent(doc, "push").filter((f) => f.at >= restoreAt).map((f) => entriesOf(f.frame));
    out.restore = {
      pushes: framesOf(readerId, C2S, ["push"], beforeRestore).length,
      builtQueue: built.copy.queue.map(({ client, seq, built: b }) => ({ client, seq, built: b ?? false })),
      builtEntries,
      wirePushes,
    };
    if (builtEntries.length !== 1) throw new Error(`the reader's copies queue ${builtEntries.length} built entries, not one: ${JSON.stringify(out.restore)}`);
    if (out.restore.pushes !== 1 || wirePushes.length !== 1) throw new Error(`the restore went out as ${out.restore.pushes} relayed and ${wirePushes.length} sent pushes, not one: ${JSON.stringify(out.restore)}`);
    const [entry] = builtEntries;
    if (!wirePushes[0].some((e) => e.client === entry.client && e.seq === entry.seq)) {
      throw new Error(`the restore's push does not carry its built entry: ${JSON.stringify(out.restore)}`);
    }
    await waitFor("the restored text in the file", 20_000, () => readFileSync(file, "utf8") === writerText || null)
      .catch((error) => { throw new Error(`${error.message}; the file reads ${JSON.stringify(readFileSync(file, "utf8"))}`); });
    const settled = await waitFor("the reader's hub saved", 20_000, async () => {
      const hubs = await readHubs(reader);
      const hub = hubs?.find((h) => h.text === writerText);
      return hub && hub.queue.length === 0 && hub.pump?.reading?.status === "saved" ? hub : null;
    });
    out.readerHub = { queue: settled.queue, status: settled.pump.reading.status };
    out.restore.pushesAtEnd = framesOf(readerId, C2S, ["push"], beforeRestore).length;
    if (out.restore.pushesAtEnd !== 1) throw new Error(`the reader pushed ${out.restore.pushesAtEnd} times after the restore, not once`);
    out.puts = proxy.putCount(doc);
    if (out.puts !== 0) throw new Error(`the replica pages sent ${out.puts} PUT of the file`);
    out.arms = proxy.verifyArms();
    proxy.assertClean();
    failed = false;
  } finally {
    if (failed) {
      const trace = maskTokens(proxy.dumpTrace());
      out.traceTail = JSON.parse(trace).slice(-80);
      try {
        out.traceFile = `360-replica-trace-${RUN}.json`;
        writeFileSync(join(ctx.outDir, out.traceFile), trace);
      } catch { /* The details hold its tail. */ }
    }
    writerPush?.dropHeld();
    await readerWire?.detach();
    await writer?.close({ runBeforeUnload: false }).catch(() => {});
    await reader?.close({ runBeforeUnload: false }).catch(() => {});
    await proxy.close().catch(() => {});
  }
}

async function insecureLeg(ctx, result) {
  const executablePath = ctx.browser.browser().process()?.spawnfile ?? process.env.CHROME_BIN;
  if (!executablePath) return "no Chrome executable to launch a second browser";
  const port = new URL(ctx.serverUrl).port;
  if (!port) return "the server URL names no port to map";
  let browser;
  try {
    browser = await puppeteer.launch({
      executablePath,
      headless: true,
      args: ["--no-sandbox", "--disable-dev-shm-usage", `--host-resolver-rules=MAP ${INSECURE_HOST} 127.0.0.1`],
    });
  } catch (error) {
    return `a second Chrome would not start: ${error.message}`;
  }
  try {
    const insecureUrl = new URL(ctx.serverUrl);
    insecureUrl.hostname = INSECURE_HOST;
    const doc = `recovery-insecure-${RUN}.md`;
    const file = join(ctx.workspaceDir, doc);
    const seed = `recovery insecure ${RUN}\n\nsecond line\n`;
    writeFileSync(file, seed);
    const context = browser.defaultBrowserContext();
    const newPage = () => context.newPage();
    const writer = await openPage(newPage, insecureUrl.href, `recovery-insecure-writer-${RUN}`, doc);
    await waitFor("the insecure writer's document", 30_000, async () => (await readEditor(writer.page)) === seed || null);
    result.insecure = await writer.page.evaluate(() => ({ origin: location.origin, isSecureContext, locks: "locks" in navigator }));
    if (result.insecure.isSecureContext || result.insecure.locks) {
      throw new Error(`the mapped origin is a secure context or has Web Locks: ${JSON.stringify(result.insecure)}`);
    }
    const marker = `I${RUN}`;
    const writerCopy = await makeWriterDirty(writer, doc, marker, false);
    assertForm(writerCopy, "unprotected", "the copy written without Web Locks");

    const reader = await openPage(newPage, insecureUrl.href, `recovery-insecure-reader-${RUN}`, doc);
    await waitFor("the insecure reader's document", 30_000, async () => (await readEditor(reader.page)) === seed || null);
    const offer = await waitFor("the insecure reader's offer", 15_000, () => readOffer(reader.page));
    if (!offer.includes(UNKNOWN) || offer.includes(EARLIER_LOAD)) {
      throw new Error(`the insecure offer does not say liveness is unknown: ${JSON.stringify(offer)}`);
    }
    const peerText = `recovery insecure peer ${RUN}\n\nsecond line\n`;
    await peerUpdate(ctx, reader, file, peerText);
    assertKept(await readCopy(reader.page, doc), writerCopy, "insecure peer update");
    await writer.cdp.detach().catch(() => {});
    await writer.page.close({ runBeforeUnload: false });
    await sleep(1_500);
    const afterClose = await readOffer(reader.page);
    await ctx.shot("360-insecure-reader-after-writer-closed", reader.page);
    if (!afterClose?.includes(UNKNOWN)) throw new Error(`after the writer closed the insecure offer reads ${JSON.stringify(afterClose)}`);
    await clickBannerButton(reader.page, RESTORE);
    await waitFor("the insecure restored text", 15_000, async () => (await readEditor(reader.page))?.includes(marker) || null);
    result.insecureLeg = { offer, afterClose };
    return null;
  } finally {
    await browser.close().catch(() => {});
  }
}

export default {
  name: "recovery-copy-liveness",
  async run(ctx) {
    const result = { browser: await ctx.browser.browser().version() };
    try {
      await secureLegs(ctx, result);
      await lookedFirstLeg(ctx, result);
      await replicaLeg(ctx, result);
      const unavailable = await insecureLeg(ctx, result);
      if (unavailable) {
        result.insecureLeg = { unavailable };
        console.log(`[smoke]   insecure leg unread: ${unavailable}`);
        ctx.skip(`secure legs passed; the insecure-origin leg is unread: ${unavailable}`);
      }
      return result;
    } catch (error) {
      error.smokeDetails ??= result;
      throw error;
    }
  },
};
