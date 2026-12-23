import assert from "node:assert/strict";
import test from "node:test";
import { attachQuery, consecutive, entriesOf, proxiedUrl, queueIdentity } from "./replica-e2e.mjs";
import { reloadOrderProblems } from "../checks/372-replica-reattach.mjs";

test("an attach query keeps the named fields and never the token", () => {
  const url = "ws://127.0.0.1:4000/api/doc/ws?path=a%2Fb.md&w=win&client=F1&epoch=e9&version=3&base_sha256=ab&t=SECRET";
  const query = attachQuery(url);
  assert.deepEqual(query, { path: "a/b.md", w: "win", client: "F1", epoch: "e9", version: "3", base_sha256: "ab" });
  assert.equal(JSON.stringify(query).includes("SECRET"), false);
});

test("an attach query with no position names only what it carries", () => {
  assert.deepEqual(attachQuery("ws://127.0.0.1:1/api/doc/ws?path=n.md&w=w&client=F&snapshot=1"),
    { path: "n.md", w: "w", client: "F", snapshot: "1" });
  assert.deepEqual(attachQuery("ws://127.0.0.1:1/api/doc/ws?path=n.md"), { path: "n.md", w: null, client: null });
});

test("a frame's entries are its updates' client and seq, in order", () => {
  const frame = { type: "push", updates: [{ clientID: "F", seq: 4, changes: [] }, { clientID: "F", seq: 5, changes: [] }] };
  assert.deepEqual(entriesOf(frame), [{ client: "F", seq: 4 }, { client: "F", seq: 5 }]);
  assert.deepEqual(entriesOf({ type: "updates", updates: [{ clientID: "$disk", changes: [] }] }), [{ client: "$disk", seq: null }]);
  assert.deepEqual(entriesOf({ type: "flush" }), []);
  assert.deepEqual(entriesOf(null), []);
});

test("only a nonempty run of integers each one more than the last is consecutive", () => {
  assert.equal(consecutive([7]), true);
  assert.equal(consecutive([1, 2, 3]), true);
  assert.equal(consecutive([]), false);
  assert.equal(consecutive([1, 3]), false);
  assert.equal(consecutive([2, 1]), false);
  assert.equal(consecutive([1, 1]), false);
  assert.equal(consecutive([1, null]), false);
  assert.equal(consecutive([1.5, 2.5]), false);
});

test("queue identity ignores text and order but not keys or queues", () => {
  const a = { tabId: "tab-2", key: "hub-1", text: "x", queue: [{ client: "F", seq: 1 }] };
  const b = { tabId: "tab-10", key: "hub-2", text: "y", queue: [] };
  assert.equal(queueIdentity([a, b]), queueIdentity([b, { ...a, text: "changed" }]));
  assert.notEqual(queueIdentity([a, b]), queueIdentity([{ ...a, key: "hub-3" }, b]));
  assert.notEqual(queueIdentity([a, b]), queueIdentity([{ ...a, queue: [{ client: "F", seq: 2 }] }, b]));
  assert.notEqual(queueIdentity([a, b]), queueIdentity([a]));
  assert.equal(queueIdentity(null), "[]");
});

test("a proxied URL keeps the token and path, takes the proxy's port and sets the window", () => {
  const url = new URL(proxiedUrl("http://127.0.0.1:4000/?t=tok", "http://127.0.0.1:5000", "win-1"));
  assert.equal(url.port, "5000");
  assert.equal(url.searchParams.get("t"), "tok");
  assert.equal(url.searchParams.get("w"), "win-1");
});

// A restart-typing-across-reload run in the order the leg needs, as check 372
// records it (ms after the retarget).
const GOOD_ORDER = {
  reloadB: true, reloadA: true, loads: { a: [10_962], b: [357] }, typedAt: 540, releasedAt: 10_900,
  deniedBeforeRelease: 1, oldPageAtRelease: true, offlineOnDiskAtRelease: 0,
};

test("the order the restart leg needs has no problem", () => {
  assert.deepEqual(reloadOrderProblems(GOOD_ORDER), []);
});

test("a B reload whose 30 s wait timed out fails the order", () => {
  const timedOut = { ...GOOD_ORDER, reloadB: false, reloadBError: "B's page loading again with the file: timed out after 30000 ms", loads: { a: [10_962], b: [] } };
  const problems = reloadOrderProblems(timedOut);
  assert.match(problems.join("; "), /B's page did not load again within its bound: B's page loading again with the file: timed out/);
  assert.match(problems.join("; "), /B's page loaded no document after the retarget/);
  assert.notDeepEqual(reloadOrderProblems({ ...GOOD_ORDER, reloadB: false }), []);
});

test("B typing before its page loaded again fails the order", () => {
  assert.match(reloadOrderProblems({ ...GOOD_ORDER, typedAt: 300 }).join(), /B typed its marker at 300 ms, before its page loaded again at 357 ms/);
});

test("A loading again first, or before its health reads were let through, fails the order", () => {
  assert.match(reloadOrderProblems({ ...GOOD_ORDER, loads: { a: [200], b: [357] } }).join("; "), /before its health reads were let through.*not after B's at 357 ms/);
  assert.match(reloadOrderProblems({ ...GOOD_ORDER, oldPageAtRelease: false }).join(), /had loaded again before its health reads/);
  assert.match(reloadOrderProblems({ ...GOOD_ORDER, reloadA: false, loads: { a: [], b: [357] } }).join(), /A's page did not load again/);
});

test("an order that was not forced, or whose offline marker landed early, fails", () => {
  assert.match(reloadOrderProblems({ ...GOOD_ORDER, deniedBeforeRelease: 0 }).join(), /never denied/);
  assert.match(reloadOrderProblems({ ...GOOD_ORDER, offlineOnDiskAtRelease: 1 }).join(), /offline marker was on disk 1 times before A's page loaded again/);
  assert.match(reloadOrderProblems({ ...GOOD_ORDER, releasedAt: 400 }).join(), /let through at 400 ms, before B typed at 540 ms/);
});
