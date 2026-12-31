// Check 374's reading of the push A's redial carries in the stale-copy leg:
// the frame the relay holds on the second socket, read through the relay
// while the page's own record of sent frames may still end at the first
// socket's cut push, and judged as the allocator's run 1 to 3.

import assert from "node:assert/strict";
import { once } from "node:events";
import http from "node:http";
import test from "node:test";
import WebSocket, { WebSocketServer } from "ws";
import { startDocHoldProxy } from "./doc-hold-proxy.mjs";
import { holdPush, redialRunFailure } from "../checks/374-replica-reset-choice.mjs";

const DOC = "replica-374/stale.md";
const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

const push = (client, ...seqs) => ({ type: "push", epoch: "e", version: 0, updates: seqs.map((seq) => ({ clientID: client, seq, changes: [] })) });

/// A stand-in server whose document sockets keep every frame they hear.
async function upstream() {
  const heard = [];
  const server = http.createServer((_req, res) => res.end());
  const wss = new WebSocketServer({ server, perMessageDeflate: false });
  wss.on("connection", (socket) => {
    socket.on("error", () => {});
    socket.on("message", (data) => heard.push(JSON.parse(data.toString())));
  });
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  return {
    url: `http://127.0.0.1:${server.address().port}/`, heard,
    async close() {
      for (const client of wss.clients) client.terminate();
      await Promise.all([new Promise((r) => wss.close(r)), new Promise((r) => server.close(r))]);
    },
  };
}

async function dial(proxy) {
  const socket = new WebSocket(`${proxy.url.replace("http:", "ws:")}/api/doc/ws?path=${encodeURIComponent(DOC)}&w=win-a`);
  socket.on("error", () => {});
  await once(socket, "open");
  return socket;
}

async function relay(t) {
  const up = await upstream();
  const proxy = await startDocHoldProxy({ targetUrl: up.url, deadlineMs: 3000 });
  const sockets = [];
  t.after(async () => {
    for (const s of sockets) s.terminate();
    await proxy.close();
    await up.close();
  });
  const { arm, taken } = holdPush(proxy, { id: "hold-landing-push", path: DOC, connection: 2, deadlineMs: 3000 });
  return { up, proxy, sockets, arm, taken };
}

test("a disconnect before forwarding leaves only the redial's three entries at the relay", async (t) => {
  const { up, proxy, sockets, arm, taken } = await relay(t);
  const cut = proxy.armFrame({ path: DOC, direction: "client->server", type: "push", connection: 1, action: "disconnect" });
  const first = await dial(proxy);
  sockets.push(first);
  const closed = once(first, "close");
  first.send(JSON.stringify(push("c1", 1)));
  await cut.waitForHit(1, 2000);
  await closed;
  assert.equal(taken(), null);
  const redial = await dial(proxy);
  sockets.push(redial);
  const run = push("c1", 1, 2, 3);
  redial.send(JSON.stringify(run));
  await arm.waitForHeld(1, 2000);
  assert.deepEqual(up.heard, []);
  assert.deepEqual(taken(), { connection: 2, frame: run });
  assert.equal(redialRunFailure(taken(), "c1"), null);
  assert.equal(arm.release(), 1);
  for (const until = Date.now() + 2000; !up.heard.length && Date.now() < until;) await sleep(10);
  assert.deepEqual(up.heard, [run]);
  proxy.verifyArms();
});

test("the push read is the redial's as the relay holds it, while the page's record still ends at the cut push", async (t) => {
  const { up, proxy, sockets, arm, taken } = await relay(t);
  // The page's record of what it sent: X's push on the first socket is in it, the redial's push not yet.
  const pageSent = [];
  const first = await dial(proxy);
  sockets.push(first);
  first.send(JSON.stringify(push("c1", 1)));
  pageSent.push(push("c1", 1));
  await proxy.waitFor((e) => e.event === "forward" && e.type === "push", 2000);
  const redial = await dial(proxy);
  sockets.push(redial);
  redial.send(JSON.stringify(push("c1", 1, 2, 3)));
  await arm.waitForHeld(1, 2000);
  // A later push on the same socket queues behind the held one and does not replace it.
  redial.send(JSON.stringify(push("c1", 4)));
  await proxy.waitFor((e) => e.event === "frame" && e.connection === 2 && e.frame === 2, 2000);

  assert.equal(redialRunFailure(taken(), "c1"), null);
  assert.equal(taken()?.connection, 2);
  assert.deepEqual(taken()?.frame?.updates?.map((u) => u.seq), [1, 2, 3]);
  // The old reading, the page's last recorded push, is the cut one and fails.
  assert.match(redialRunFailure({ connection: 2, frame: pageSent.at(-1) }, "c1"), /\[\{"client":"c1","seq":1\}\]/);

  assert.equal(arm.release(), 1);
  for (const until = Date.now() + 2000; up.heard.length < 3 && Date.now() < until;) await sleep(10);
  assert.deepEqual(up.heard.map((f) => f.updates.map((u) => u.seq)), [[1], [1, 2, 3], [4]]);
  proxy.verifyArms();
});

test("a push that is not the run 1 to 3 of the allocator, or not the redial's, fails", () => {
  const cases = [
    [null, /held no push/],
    [{ connection: 1, frame: push("c1", 1, 2, 3) }, /came on socket 1/],
    [{ connection: 2, frame: push("c1", 1) }, /^\[\{"client":"c1","seq":1\}\]$/],
    [{ connection: 2, frame: push("c1", 2, 3) }, /seq":2/],
    [{ connection: 2, frame: push("c1", 1, 2) }, /seq":2\}\]$/],
    [{ connection: 2, frame: push("c1", 1, 2, 3, 4) }, /seq":4/],
    [{ connection: 2, frame: push("c9", 1, 2, 3) }, /"other"/],
    [{ connection: 2, frame: { type: "push" } }, /^\[\]$/],
  ];
  for (const [taken, expected] of cases) {
    assert.match(redialRunFailure(taken, "c1") ?? "passed", expected, JSON.stringify(taken));
  }
  assert.equal(redialRunFailure({ connection: 2, frame: push("c1", 1, 2, 3) }, "c1"), null);
});
