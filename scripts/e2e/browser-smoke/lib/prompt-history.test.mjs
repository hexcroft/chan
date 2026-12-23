// The prompt history of `lib/replica-e2e.mjs` against a fake page: each
// document the fake page loads runs the page's init scripts in a fresh VM
// context with a minimal DOM, the page binding delivers to Node at once (as
// CDP delivers a binding call before the document that made it is gone), and
// the test fires the DOM's mutation observers and 50 ms timers by hand. Only
// `openReplicaPage`, `readPrompts` and `assertNoPrompt` are used for the
// departing-document case, so it runs against any version of the lib.

import assert from "node:assert/strict";
import test from "node:test";
import vm from "node:vm";
import * as lib from "./replica-e2e.mjs";

const { assertNoPrompt, openReplicaPage, readPrompts } = lib;
const assertQuiet = (...args) => lib.assertQuiet(...args);

class El {
  constructor(tag, { cls = [], id = null, attrs = {}, text = "" } = {}, children = []) {
    Object.assign(this, { tag, cls, id, attrs, text, children: [], parent: null, nodeType: 1 });
    for (const child of children) this.append(child);
  }
  append(child) {
    child.parent = this;
    this.children.push(child);
    return child;
  }
  remove() {
    if (this.parent) this.parent.children = this.parent.children.filter((c) => c !== this);
    this.parent = null;
  }
  get isConnected() {
    let node = this;
    while (node.parent) node = node.parent;
    return node.root === true;
  }
  get classList() {
    return { contains: (c) => this.cls.includes(c) };
  }
  get textContent() {
    return [this.text, ...this.children.map((c) => c.textContent)].join(" ");
  }
  matches(sel) {
    if (sel.startsWith(".")) return this.cls.includes(sel.slice(1));
    if (sel.startsWith("#")) return this.id === sel.slice(1);
    const attr = sel.match(/^\[([\w-]+)="([^"]*)"\]$/);
    if (attr) return this.attrs[attr[1]] === attr[2];
    return this.tag === sel;
  }
  querySelectorAll(sel) {
    const out = [];
    const walk = (node) => {
      for (const child of node.children) {
        if (child.matches(sel)) out.push(child);
        walk(child);
      }
    };
    walk(this);
    return out;
  }
  querySelector(sel) {
    return this.querySelectorAll(sel)[0] ?? null;
  }
  closest(sel) {
    for (let node = this; node; node = node.parent) if (node.matches(sel)) return node;
    return null;
  }
}

const banner = (text, buttons, question = false) =>
  new El("div", { cls: question ? ["recovery-banner", "recovery-banner-question"] : ["recovery-banner"] }, [
    new El("span", { cls: ["recovery-banner-text"], text }),
    ...buttons.map((label) => new El("button", { text: label })),
  ]);

/// A browser context whose pages load fake documents. `page.doc` is the
/// current document: `body`, `show(el)`, `hide(el)`, `mutate(added)`, `tick()`
/// and `probe` (the hubs `__chanReplicaProbe` answers, null for none).
function fakeContext() {
  return {
    async newPage() {
      const bindings = new Map();
      const scripts = [];
      let closed = false;
      const page = {
        doc: null,
        loads: 0,
        async setViewport() {},
        async exposeFunction(name, fn) {
          bindings.set(name, fn);
        },
        async evaluateOnNewDocument(fn, ...args) {
          scripts.push(`(${fn})(...${JSON.stringify(args)})`);
        },
        async createCDPSession() {
          return { on() {}, async send() {}, async detach() {} };
        },
        async goto(url, { bare = false } = {}) {
          for (const fn of page.doc?.listeners.pagehide ?? []) fn();
          page.doc = load(url, bare);
          page.loads++;
        },
        async reload() {
          await page.goto(page.doc.url);
        },
        async waitForSelector() {},
        async evaluate(fn, ...args) {
          if (closed) throw new Error("Target closed");
          const value = await vm.runInContext(`(${fn})(...${JSON.stringify(args)})`, page.doc.sandbox);
          return value === undefined ? undefined : JSON.parse(JSON.stringify(value));
        },
        isClosed: () => closed,
        async close() {
          closed = true;
        },
      };
      function load(url, bare) {
        const root = new El("html");
        root.root = true;
        const body = root.append(new El("body"));
        const observers = [];
        const intervals = [];
        const listeners = {};
        const doc = { url, body, listeners, probe: null };
        const document = {
          nodeType: 9,
          documentElement: root,
          body,
          querySelector: (sel) => root.querySelector(sel),
          querySelectorAll: (sel) => root.querySelectorAll(sel),
          addEventListener: (type, fn) => (listeners[type] ??= []).push(fn),
        };
        const sandbox = {
          document,
          location: { href: url },
          setInterval: (fn) => intervals.push(fn),
          clearInterval() {},
          addEventListener: (type, fn) => (listeners[type] ??= []).push(fn),
          MutationObserver: class {
            constructor(cb) {
              this.cb = cb;
            }
            observe() {
              observers.push(this);
            }
          },
        };
        sandbox.window = sandbox;
        sandbox.top = sandbox;
        Object.defineProperty(sandbox, "__chanReplicaProbe", {
          get: () => (doc.probe === null ? undefined : { hubs: () => doc.probe }),
        });
        vm.createContext(sandbox);
        if (!bare) {
          for (const [name, fn] of bindings) {
            sandbox[name] = (...args) => {
              if (page.failBinding) return Promise.reject(new Error("the binding is gone"));
              fn(...JSON.parse(JSON.stringify(args)));
              return Promise.resolve();
            };
          }
          for (const script of scripts) vm.runInContext(script, sandbox);
        }
        Object.assign(doc, {
          sandbox,
          show: (el) => body.append(el),
          hide: (el) => el.remove(),
          mutate: (added = []) => {
            for (const o of observers) o.cb([{ addedNodes: added }]);
          },
          tick: () => {
            for (const fn of intervals) fn();
          },
        });
        return doc;
      }
      return page;
    },
  };
}

test("a banner and a question shown just before a reload stay in the history and fail the quiet assertions", async () => {
  const { page } = await openReplicaPage(fakeContext(), "http://127.0.0.1:1/?t=SECRET&w=one");
  const plain = banner("Departing banner.", ["Restore", "Discard"]);
  const question = banner("Which text do you keep?", ["Keep my edits", "Use the current text"], true);
  page.doc.show(plain);
  page.doc.show(question);
  page.doc.mutate();
  page.doc.hide(plain);
  page.doc.hide(question);
  await page.reload();
  await assert.rejects(assertNoPrompt(page, "after the reload"), /after the reload: the page asked: .*Which text do you keep/);
  const seen = await readPrompts(page);
  assert.deepEqual(seen.banners.map(({ kind, text, buttons }) => ({ kind, text, buttons })),
    [{ kind: "banner", text: "Departing banner.", buttons: ["Restore", "Discard"] }]);
  assert.deepEqual(seen.prompts.map(({ kind, text, buttons }) => ({ kind, text, buttons })),
    [{ kind: "question-banner", text: "Which text do you keep?", buttons: ["Keep my edits", "Use the current text"] }]);
  assert.equal(seen.documents, 2);
  assert.equal(seen.banners[0].load, 1);
  assert.equal(seen.banners[0].url.includes("SECRET"), false);
  await assert.rejects(assertQuiet(page, "quiet"), /quiet: the page asked/);
});

test("a plain banner removed before any timer ran fails the quiet assertion after the next load", async () => {
  const { page } = await openReplicaPage(fakeContext(), "http://127.0.0.1:1/?w=two");
  const plain = banner("Gone in a blink.", ["Restore"]);
  page.doc.show(plain);
  page.doc.hide(plain);
  page.doc.mutate([plain]);
  await page.reload();
  const seen = await assertNoPrompt(page, "no prompt");
  assert.deepEqual(seen.banners.map((b) => b.text), ["Gone in a blink."]);
  await assert.rejects(assertQuiet(page, "quiet"), /quiet: the page showed a banner: .*Gone in a blink/);
  assert.equal((await assertQuiet(page, "allowed", { allowBanner: (b) => b.text === "Gone in a blink." })).banners.length, 1);
});

test("a banner shown before any observer ran is seen by the read at call time, once", async () => {
  const { page } = await openReplicaPage(fakeContext(), "http://127.0.0.1:1/?w=three");
  page.doc.show(banner("Just appeared.", ["Find"]));
  assert.deepEqual((await readPrompts(page)).banners.map((b) => [b.text, b.source]), [["Just appeared.", "read"]]);
  page.doc.mutate();
  page.doc.tick();
  assert.equal((await readPrompts(page)).banners.length, 1);
});

test("a re-render in one document is one entry; the same banner after a reload is another", async () => {
  const { page } = await openReplicaPage(fakeContext(), "http://127.0.0.1:1/?w=four");
  for (let i = 0; i < 3; i++) {
    const el = banner("Same words.", ["Save here"]);
    page.doc.show(el);
    page.doc.mutate();
    page.doc.hide(el);
    page.doc.mutate();
  }
  const changed = banner("Same words.", ["Save here", "Save a copy"]);
  page.doc.show(changed);
  page.doc.mutate();
  await page.reload();
  page.doc.show(banner("Same words.", ["Save here"]));
  page.doc.mutate();
  const seen = await readPrompts(page);
  assert.deepEqual(seen.banners.map((b) => [b.load, b.buttons.join("+")]), [[1, "Save here"], [1, "Save here+Save a copy"], [2, "Save here"]]);
});

test("a probe question is read on the 50 ms timer with its whole text", async () => {
  const { page } = await openReplicaPage(fakeContext(), "http://127.0.0.1:1/?w=five");
  const asked = { why: "unknown", mine: "x".repeat(400) };
  page.doc.probe = [{ tabId: "tab-1", question: asked }, { tabId: "tab-2", question: null }];
  page.doc.tick();
  page.doc.probe = [];
  await page.reload();
  const seen = await readPrompts(page);
  assert.deepEqual(seen.prompts.map((p) => [p.kind, p.text, p.source]), [["probe-question", `tab-1 ${JSON.stringify(asked)}`, "interval"]]);
});

test("past the history's limit the overflow is a prompt, never silent", async () => {
  const { page } = await openReplicaPage(fakeContext(), "http://127.0.0.1:1/?w=six");
  for (let n = 0; n < 2; n++) {
    for (let i = 0; i < 300; i++) page.doc.show(banner(`banner ${n}-${i}`, []));
    page.doc.mutate();
    await page.reload();
  }
  const seen = await readPrompts(page);
  assert.equal(seen.banners.length, 500);
  assert.equal(seen.overflow, true);
  assert.deepEqual(seen.prompts.map((p) => p.kind), ["overflow"]);
  assert.match(seen.prompts[0].text, /keeps 500 entries; 100 more were dropped/);
  await assert.rejects(assertNoPrompt(page, "full"), /full: the page asked: .*overflow/);
});

test("one document past the limit reports its own overflow", async () => {
  const { page } = await openReplicaPage(fakeContext(), "http://127.0.0.1:1/?w=seven");
  for (let i = 0; i < 501; i++) page.doc.show(banner(`one ${i}`, []));
  page.doc.mutate();
  const seen = await readPrompts(page);
  assert.equal(seen.banners.length, 500);
  assert.equal(seen.overflow, true);
});

test("a closed page still answers its history; a document with no watcher fails", async () => {
  const { page } = await openReplicaPage(fakeContext(), "http://127.0.0.1:1/?w=eight");
  page.doc.show(banner("Kept after close.", []));
  page.doc.mutate();
  await page.goto("http://127.0.0.1:1/error", { bare: true });
  await assert.rejects(assertNoPrompt(page, "bare"), /bare: the page's document has no prompt watcher/);
  await page.close();
  const seen = await readPrompts(page);
  assert.equal(seen.live, "closed");
  assert.deepEqual(seen.banners.map((b) => b.text), ["Kept after close."]);
  assert.equal(await readPrompts({ isClosed: () => false }), null);
});

test("a page that fails to load is closed and the error thrown", async () => {
  const context = fakeContext();
  let opened = null;
  const failing = {
    async newPage() {
      opened = await context.newPage();
      opened.goto = async () => { throw new Error("net::ERR_CONNECTION_REFUSED"); };
      return opened;
    },
  };
  await assert.rejects(openReplicaPage(failing, "http://127.0.0.1:1/"), /ERR_CONNECTION_REFUSED/);
  assert.equal(opened.isClosed(), true);
});

test("a current document that cannot be read fails the quiet assertions, even with an empty history", async () => {
  const { page } = await openReplicaPage(fakeContext(), "http://127.0.0.1:1/?w=nine");
  let reads = 0;
  page.evaluate = async () => {
    reads++;
    throw new Error("Execution context was destroyed, most likely because of a navigation.");
  };
  const seen = await readPrompts(page);
  assert.match(seen.live, /^failed: Execution context was destroyed/);
  assert.deepEqual([seen.prompts.length, seen.banners.length], [0, 0]);
  assert.ok(reads >= 2, `the read was tried ${reads} times`);
  await assert.rejects(assertNoPrompt(page, "unread"), /unread: the page's current document could not be read \(failed: Execution context was destroyed/);
  await assert.rejects(assertQuiet(page, "unread quiet"), /unread quiet: the page's current document could not be read/);
});

test("a closed page answers its history but fails the quiet assertions", async () => {
  const { page } = await openReplicaPage(fakeContext(), "http://127.0.0.1:1/?w=ten");
  await page.close();
  assert.equal((await readPrompts(page)).live, "closed");
  await assert.rejects(assertNoPrompt(page, "closed"), /closed: the page's current document could not be read \(closed\)/);
  await assert.rejects(assertQuiet(page, "closed quiet"), /closed quiet: the page's current document could not be read \(closed\)/);
});

test("a report the binding failed to deliver is taken back by the read and fails the quiet assertions", async () => {
  const { page } = await openReplicaPage(fakeContext(), "http://127.0.0.1:1/?w=eleven");
  page.failBinding = true;
  const lost = banner("Never delivered.", ["Restore"]);
  page.doc.show(lost);
  page.doc.mutate();
  page.doc.hide(lost);
  page.doc.mutate();
  await new Promise((resolve) => setImmediate(resolve));
  page.failBinding = false;
  const seen = await readPrompts(page);
  assert.deepEqual(seen.banners.map((b) => [b.text, b.source]), [["Never delivered.", "mutation"]]);
  assert.equal(seen.undelivered.length, 1);
  assert.match(seen.undelivered[0].error, /the binding is gone/);
  await assert.rejects(assertNoPrompt(page, "undelivered"), /undelivered: the prompt history missed reports: .*the binding is gone/);
  await assert.rejects(assertQuiet(page, "undelivered quiet", { allowBanner: () => true }), /missed reports/);
});
