// Check 378's reading just before Save here, in the leg whose push is
// uncertain when the file goes, over page records shaped as its recorder
// keeps them: the removal on the first socket starts the tab's absence
// check. A refusal leaves M1 queued and unconfirmed. A resume confirms M1
// once and reports the removal. Neither may push or ask for a flush.

import assert from "node:assert/strict";
import test from "node:test";
import { uncertainSaveHere } from "../checks/378-latesave-save-paths.mjs";

const M1 = { clientID: "c1", seq: 1, at: 200 };
const WITHHELD = ["updates", "push-ok"];
const MISSING = { queue: [{ client: "c1", seq: 2 }], reading: { missing: true } };
const QUEUED = { ...MISSING, queue: [{ client: "c1", seq: 1 }, ...MISSING.queue] };
const REFUSAL = { type: "error", reason: "attach-failed" };

const update = (clientID, seq) => ({ clientID, seq, changes: [[0, " M1"]] });

/// A page record: `sockets` opened at the given times, then each frame as
/// [socket, direction, at, body] and each sync request.
function record(opened, frames, requests = []) {
  const traffic = { sockets: opened.map((at, i) => ({ n: i + 1, at, query: { client: "c1" } })), sent: [], received: [], requests };
  for (const [socket, direction, at, body] of frames) {
    (direction === "sent" ? traffic.sent : traffic.received).push({ socket, path: "doc.md", at, type: body.type, body });
  }
  return traffic;
}

/// A sync request as the recorder keeps it.
function sync(at, body, frames) {
  return { route: "sync", method: "POST", path: "doc.md", at, body, status: 200, doneAt: at + 20, answer: { frames } };
}

/// What a server that resumes the check's attach sends: M1 goes out on the
/// first socket, whose echo and reply the relay drops, and the removal comes
/// there. The check's first attach resumes with M1's echo and a `removed`
/// that no longer proves (the echo moved the base); its next one resumes
/// with nothing new and its `removed` proves the file gone.
function resumed() {
  return record([100, 400, 2_400], [
    [1, "sent", 200, { type: "push", updates: [update("c1", 1)] }],
    [1, "received", 210, { type: "flush", dirty: false }],
    [1, "received", 300, { type: "removed" }],
    [2, "received", 410, { type: "hello" }],
    [2, "received", 411, { type: "updates", updates: [update("c1", 1)] }],
    [2, "received", 412, { type: "removed" }],
    [3, "received", 2_410, { type: "hello" }],
    [3, "received", 2_411, { type: "updates", updates: [] }],
    [3, "received", 2_412, { type: "removed" }],
  ]);
}

function checking() {
  return record([100, 400], [
    [1, "sent", 200, { type: "push", updates: [update("c1", 1)] }],
    [1, "received", 300, { type: "removed" }],
    [2, "received", 410, { type: "hello" }],
  ]);
}

function refused() {
  const traffic = checking();
  traffic.received.push({ socket: 2, at: 411, type: "error", body: REFUSAL });
  return traffic;
}

test("a refused check socket leaves M1 queued without a confirmation", () => {
  const { seen, failures } = uncertainSaveHere(refused(), M1, QUEUED, WITHHELD);
  assert.deepEqual(failures, []);
  assert.deepEqual(seen.refusals, [{ via: "socket 2", at: 411 }]);
  assert.deepEqual(seen.confirmations, []);
  assert.equal(seen.queued, true);
});

test("a refused check socket that also reports removal cannot leave M1 unconfirmed", () => {
  const traffic = refused();
  traffic.received.push({ socket: 2, at: 412, type: "removed", body: { type: "removed" } });
  const { seen, failures } = uncertainSaveHere(traffic, M1, QUEUED, WITHHELD);
  assert.deepEqual(seen.confirmations, []);
  assert.deepEqual(failures, [
    "M1 was confirmed 0 time(s), not once on the check's connection",
    "M1 is still queued after its confirmation",
  ]);
});

test("an attach-only sync refusal proves absence with M1 still queued", () => {
  const traffic = checking();
  traffic.requests.push(sync(500, { path: "doc.md", client: "c1" }, [{ type: "hello" }, REFUSAL]));
  const { seen, failures } = uncertainSaveHere(traffic, M1, QUEUED, WITHHELD);
  assert.deepEqual(failures, []);
  assert.deepEqual(seen.refusals, [{ via: "sync", at: 520 }]);
  assert.deepEqual(seen.confirmations, []);
  assert.equal(seen.queued, true);
});

test("a refused attach cannot retire an unconfirmed M1", () => {
  const { failures } = uncertainSaveHere(refused(), M1, MISSING, WITHHELD);
  assert.deepEqual(failures, ["the refused attach lost the unconfirmed M1 from the queue"]);
});

test("refusals use answer time across transports and still require an attach-only check", () => {
  const traffic = refused();
  traffic.requests.push(sync(380, { path: "doc.md", client: "c1", flush: true }, [REFUSAL]));
  const { seen, failures } = uncertainSaveHere(traffic, M1, QUEUED, WITHHELD);
  assert.deepEqual(seen.refusals, [{ via: "sync", at: 400 }, { via: "socket 2", at: 411 }]);
  assert.deepEqual(failures, ["1 sync request(s) carried a push or a flush, or went unread"]);
});

test("a busy check alongside a refusal leaves absence unproved", () => {
  const traffic = refused();
  traffic.requests.push(sync(500, { path: "doc.md", client: "c1" }, [{ type: "error", reason: "path-busy" }]));
  const { failures } = uncertainSaveHere(traffic, M1, QUEUED, WITHHELD);
  assert.deepEqual(failures, ["the check also heard an error that did not prove absence"]);
});

test("a busy path, a refusal on the first socket or one before removal cannot prove absence", () => {
  for (const frame of [
    { socket: 2, at: 411, body: { type: "error", reason: "path-busy" } },
    { socket: 1, at: 411, body: REFUSAL },
  ]) {
    const traffic = checking();
    traffic.received.push({ ...frame, type: "error" });
    const { seen, failures } = uncertainSaveHere(traffic, M1, QUEUED, WITHHELD);
    assert.deepEqual(seen.refusals, []);
    assert.ok(failures.includes("the removal the tab read as missing did not come on the check's connection"));
  }
  const early = checking();
  early.requests.push(sync(250, { path: "doc.md", client: "c1" }, [REFUSAL]));
  const { seen, failures } = uncertainSaveHere(early, M1, QUEUED, WITHHELD);
  assert.deepEqual(seen.refusals, [{ via: "sync", at: 270 }]);
  assert.ok(failures.includes("the removal the tab read as missing did not come on the check's connection"));
});

test("a refusal cannot excuse M1 confirmed on the first socket", () => {
  const traffic = refused();
  traffic.received.push({ socket: 1, at: 250, type: "push-ok", body: { type: "push-ok" } });
  for (const hub of [MISSING, QUEUED]) {
    const { failures } = uncertainSaveHere(traffic, M1, hub, WITHHELD);
    assert.ok(failures.includes("M1 was confirmed 1 time(s), not once on the check's connection"));
  }
});

test("a refusal alongside a resumed check cannot excuse a queued or duplicate confirmation", () => {
  const traffic = resumed();
  traffic.requests.push(sync(2_500, { path: "doc.md", client: "c1" }, [REFUSAL]));
  assert.deepEqual(uncertainSaveHere(traffic, M1, MISSING, WITHHELD).failures, []);
  assert.deepEqual(uncertainSaveHere(traffic, M1, QUEUED, WITHHELD).failures, ["M1 is still queued after its confirmation"]);
  traffic.received.push({ socket: 3, at: 2_415, type: "updates", body: { type: "updates", updates: [update("c1", 1)] } });
  assert.deepEqual(uncertainSaveHere(traffic, M1, MISSING, WITHHELD).failures, ["M1 was confirmed 2 time(s), not once on the check's connection"]);
});

test("a check that dials again, hears M1 confirmed once and the removal there, and sends nothing passes", () => {
  const { seen, failures } = uncertainSaveHere(resumed(), M1, MISSING, WITHHELD);
  assert.deepEqual(failures, []);
  assert.equal(seen.sockets, 3);
  assert.deepEqual(seen.confirmations.map((c) => c.via), ["socket 2"]);
  assert.deepEqual(seen.removals.map((r) => r.via), ["socket 1", "socket 2", "socket 3"]);
  assert.deepEqual(seen.syncs, []);
});

test("a tab still on its first socket with M1 queued and unconfirmed fails", () => {
  const traffic = record([100], [
    [1, "sent", 200, { type: "push", updates: [update("c1", 1)] }],
    [1, "received", 300, { type: "removed" }],
  ]);
  const hub = { queue: [{ client: "c1", seq: 1 }, { client: "c1", seq: 2 }], reading: { missing: true } };
  const { failures } = uncertainSaveHere(traffic, M1, hub, WITHHELD);
  assert.ok(failures.includes("the absence check dialed no socket after the first"), failures.join("; "));
  assert.ok(failures.includes("the removal the tab read as missing did not come on the check's connection"), failures.join("; "));
  assert.ok(failures.includes("M1 was confirmed 0 time(s), not once on the check's connection"), failures.join("; "));
  assert.ok(failures.includes("M1 is still queued after its confirmation"), failures.join("; "));
});

test("M1 pushed again on the check's socket fails", () => {
  const traffic = resumed();
  traffic.sent.push({ socket: 2, path: "doc.md", at: 415, type: "push", body: { type: "push", updates: [update("c1", 1)] } });
  const { failures } = uncertainSaveHere(traffic, M1, MISSING, WITHHELD);
  assert.ok(failures.includes("M1 was pushed 2 times"), failures.join("; "));
  assert.ok(failures.includes("the check's sockets carried 1 push(es)"), failures.join("; "));
});

test("M1 pushed again in a sync request fails", () => {
  const traffic = resumed();
  traffic.requests.push(sync(1_500, { path: "doc.md", client: "c1", push: { type: "push", updates: [update("c1", 1)] } }, [{ type: "hello" }]));
  const { failures } = uncertainSaveHere(traffic, M1, MISSING, WITHHELD);
  assert.ok(failures.includes("M1 was pushed 2 times"), failures.join("; "));
  assert.ok(failures.includes("1 sync request(s) carried a push or a flush, or went unread"), failures.join("; "));
});

test("a sync request carrying a flush or one whose body went unread fails", () => {
  for (const body of [{ path: "doc.md", client: "c1", flush: true }, null]) {
    const traffic = resumed();
    traffic.requests.push(sync(1_500, body, [{ type: "hello" }, { type: "flush", dirty: false }]));
    const { failures } = uncertainSaveHere(traffic, M1, MISSING, WITHHELD);
    assert.deepEqual(failures, ["1 sync request(s) carried a push or a flush, or went unread"], JSON.stringify(body));
  }
});

test("an attach-only sync request whose answer proves the removal passes", () => {
  // The proving attach's `removed` came later than the check waits, so the check asked over the sync route.
  const traffic = resumed();
  traffic.received.splice(traffic.received.findIndex((f) => f.socket === 3 && f.type === "removed"), 1);
  traffic.requests.push(sync(3_410, { path: "doc.md", client: "c1", version: 1 }, [{ type: "hello" }, { type: "updates", updates: [] }, { type: "removed" }]));
  const { seen, failures } = uncertainSaveHere(traffic, M1, MISSING, WITHHELD);
  assert.deepEqual(failures, []);
  assert.equal(seen.removals.at(-1).via, "sync");
  assert.deepEqual(seen.syncs, [{ read: true, push: false, flush: false }]);
});

test("M1 confirmed twice, or on the first socket, fails", () => {
  const twice = resumed();
  twice.received.push({ socket: 3, path: "doc.md", at: 2_413, type: "updates", body: { type: "updates", updates: [update("c1", 1)] } });
  assert.ok(uncertainSaveHere(twice, M1, MISSING, WITHHELD).failures.includes("M1 was confirmed 2 time(s), not once on the check's connection"));
  const first = resumed();
  first.received.splice(first.received.findIndex((f) => f.socket === 2 && f.type === "updates"), 1);
  first.received.push({ socket: 1, path: "doc.md", at: 250, type: "updates", body: { type: "updates", updates: [update("c1", 1)] } });
  assert.ok(uncertainSaveHere(first, M1, MISSING, WITHHELD).failures.includes("M1 was confirmed 1 time(s), not once on the check's connection"));
});

test("a removal first heard elsewhere, a tab not reading missing, or nothing withheld on the first socket fails", () => {
  const elsewhere = resumed();
  elsewhere.received.splice(elsewhere.received.findIndex((f) => f.socket === 1 && f.type === "removed"), 1);
  assert.ok(uncertainSaveHere(elsewhere, M1, MISSING, WITHHELD).failures.includes("the removal did not reach the first socket first"));
  assert.deepEqual(uncertainSaveHere(resumed(), M1, { ...MISSING, reading: { missing: false } }, WITHHELD).failures, ["the tab does not read missing"]);
  for (const withheld of [["push-ok"], ["updates"]]) {
    assert.deepEqual(uncertainSaveHere(resumed(), M1, MISSING, withheld).failures, ["the first socket did not withhold M1's echo and push reply"]);
  }
});

test("a socket opened before the removal reached the first fails", () => {
  const traffic = resumed();
  traffic.sockets[1].at = 250;
  assert.ok(uncertainSaveHere(traffic, M1, MISSING, WITHHELD).failures.includes("sockets 2 opened before the removal reached the first"));
});
