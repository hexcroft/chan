// Check 374's asking window, against a stand-in proxy and page record: the
// window opens at the drop of the tab's own push, before the reset that
// opens the question, so a push the tab sends as the question opens, before
// the check first polls for it, fails the window, over the socket or in a
// sync request.

import assert from "node:assert/strict";
import test from "node:test";
import { assertNothingSent, awaitQuestion } from "../checks/374-replica-reset-choice.mjs";

const DOC = "replica-374/doc.md";
const C2S = "client->server";
const S2C = "server->client";

/// A proxy's trace and sync records, and the page's own sync rows, that a
/// test appends to as the page would.
function world() {
  const trace = [];
  const http = [];
  const syncs = { rows: [] };
  const proxy = { trace: () => trace.map((e) => ({ ...e })), httpRecords: () => http.map((r) => ({ ...r })) };
  const add = (entry) => trace.push({ seq: trace.length + 1, ...entry });
  return {
    proxy, syncs,
    frame: (direction, type) => add({ event: "frame", path: DOC, direction, type }),
    sync: (push) => {
      http.push({ seq: http.length + 1, method: "POST", route: "sync", path: DOC, status: null, outcome: "pending" });
      add({ event: "http", route: "sync", path: DOC });
      syncs.rows.push({ at: Date.now(), path: DOC, client: "c1", carried: push, push: push ? [{ client: "c1", seq: 2 }] : [], flush: false, read: "read" });
    },
  };
}

/// The leg's sequence: the tab's push is dropped, then the question is
/// awaited; `onOpen` is what the tab does as its reset opens the question,
/// before the first poll answers.
async function asking(w, onOpen) {
  return awaitQuestion({
    proxy: w.proxy, syncs: w.syncs, doc: DOC,
    dropped: async () => w.frame(C2S, "push"),
    ask: async () => {
      w.frame(S2C, "hello");
      w.frame(S2C, "snapshot");
      onOpen();
      return { question: { why: "conflict", unknownOutcome: false } };
    },
  });
}

test("a push-bearing sync sent as the question opens fails the asking window", async () => {
  const w = world();
  const { mark } = await asking(w, () => w.sync(true));
  await assert.rejects(assertNothingSent(w.proxy, w.syncs, DOC, mark, "while asking"), /while asking: 1 sync request\(s\) carried a push/);
});

test("a socket push sent as the question opens fails the asking window", async () => {
  const w = world();
  const { mark } = await asking(w, () => w.frame(C2S, "push"));
  await assert.rejects(assertNothingSent(w.proxy, w.syncs, DOC, mark, "while asking"), /while asking: 1 socket push\(es\)/);
});

test("the tab's own dropped push and a sync without a push leave the window clean", async () => {
  const w = world();
  const { mark } = await asking(w, () => w.sync(false));
  const out = await assertNothingSent(w.proxy, w.syncs, DOC, mark, "while asking");
  assert.equal(out.pushes, 0);
  assert.deepEqual({ proxy: out.syncs.proxy, page: out.syncs.page, pushing: out.syncs.pushing.length }, { proxy: 1, page: 1, pushing: 0 });
});

test("a sync request the page's record lacks fails the window", async () => {
  const w = world();
  const { mark } = await asking(w, () => {
    w.sync(false);
    w.syncs.rows.pop();
  });
  await assert.rejects(assertNothingSent(w.proxy, w.syncs, DOC, mark, "while asking"), /the proxy saw 1 sync requests, the page's record 0/);
});
