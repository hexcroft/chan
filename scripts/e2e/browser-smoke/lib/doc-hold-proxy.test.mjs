import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { createHash } from "node:crypto";
import { once } from "node:events";
import http from "node:http";
import net from "node:net";
import test from "node:test";
import WebSocket, { WebSocketServer } from "ws";
import { docSocketPath, httpRouteOf, reportUrl, startDocHoldProxy } from "./doc-hold-proxy.mjs";

const SECRET = "s3cr3t-DO-NOT-RECORD";
const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

/** A stand-in chan server: document sockets, the sync route, file routes, an event socket and a static page. */
async function upstreamServer() {
  const commits = [];
  const seen = [];
  const sockets = new Set();
  const server = http.createServer(async (req, res) => {
    const chunks = [];
    for await (const chunk of req) chunks.push(chunk);
    const body = Buffer.concat(chunks).toString("utf8");
    const url = new URL(req.url, "http://127.0.0.1");
    seen.push({ method: req.method, path: url.pathname, authorization: req.headers.authorization ?? null });
    if (req.method === "POST" && url.pathname.endsWith("/api/doc/sync")) {
      const parsed = JSON.parse(body);
      commits.push({ via: "sync", path: parsed.path, n: parsed.n });
      res.writeHead(200, { "content-type": "application/json" });
      res.end(JSON.stringify({ landed: parsed.n }));
      return;
    }
    if (url.pathname.startsWith("/api/fs/")) {
      const path = decodeURIComponent(url.pathname.slice(8));
      if (req.method === "PUT") commits.push({ via: "put", path, body });
      res.writeHead(req.method === "GET" ? 200 : 204, { "content-type": "text/plain" });
      res.end(req.method === "GET" ? `content of ${path}` : undefined);
      return;
    }
    res.writeHead(200, { "content-type": "text/html" });
    res.end("<p>static</p>");
  });
  server.on("connection", (socket) => { sockets.add(socket); socket.on("close", () => sockets.delete(socket)); });
  const wss = new WebSocketServer({ server, perMessageDeflate: false });
  const docs = [];
  wss.on("connection", (socket, req) => {
    const url = new URL(req.url, "http://127.0.0.1");
    socket.on("error", () => {});
    if (!url.pathname.endsWith("/api/doc/ws")) {
      socket.on("message", (data, binary) => socket.send(data, { binary }));
      return;
    }
    const path = url.searchParams.get("path");
    const doc = { path, socket, closed: false, authorization: req.headers.authorization ?? null, cookie: req.headers.cookie ?? null };
    docs.push(doc);
    socket.on("close", () => { doc.closed = true; });
    socket.send(JSON.stringify({ type: "hello", path }));
    socket.on("message", (data) => {
      const frame = JSON.parse(data.toString());
      if (frame.type !== "push") return;
      commits.push({ via: "ws", path, n: frame.n });
      socket.send(JSON.stringify({ type: "updates", path, n: frame.n }));
      socket.send(JSON.stringify({ type: "push-ok", path, n: frame.n }));
    });
  });
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  return {
    url: `http://127.0.0.1:${server.address().port}`, commits, seen, docs,
    async close() {
      for (const client of wss.clients) client.terminate();
      for (const socket of sockets) socket.destroy();
      await Promise.all([new Promise((r) => wss.close(r)), new Promise((r) => server.close(r))]);
    },
  };
}

async function rig(t, options = {}) {
  const up = await upstreamServer();
  const proxy = await startDocHoldProxy({ targetUrl: up.url, deadlineMs: 3000, ...options });
  const clients = new Set();
  t.after(async () => {
    for (const client of clients) client.terminate();
    const port = new URL(proxy.url).port;
    await proxy.close();
    await up.close();
    const probe = net.connect({ host: "127.0.0.1", port });
    await assert.rejects(once(probe, "connect"), { code: "ECONNREFUSED" });
    probe.destroy();
  });

  /** Open a socket through the proxy (or straight to the upstream) and collect its JSON frames. */
  async function dial(path, { prefix = "", direct = false, pathname = "/api/doc/ws" } = {}) {
    const base = (direct ? up.url : proxy.url).replace("http:", "ws:");
    const query = pathname.endsWith("/api/doc/ws") ? `?path=${encodeURIComponent(path)}&w=win-1&t=${SECRET}` : `?t=${SECRET}`;
    const socket = new WebSocket(`${base}${prefix}${pathname}${query}`, {
      headers: { authorization: `Bearer ${SECRET}`, cookie: `chan_session=${SECRET}` },
    });
    clients.add(socket);
    const frames = [];
    const waiters = [];
    socket.on("error", () => {});
    socket.on("message", (data) => {
      frames.push(JSON.parse(data.toString()));
      for (const waiter of [...waiters]) waiter();
    });
    const closed = new Promise((resolve) => socket.once("close", (code) => resolve(code)));
    await once(socket, "open");
    const conn = {
      socket, frames, closed,
      types: () => frames.map((frame) => frame.type),
      push: (n) => socket.send(JSON.stringify({ type: "push", n })),
      /** Wait up to `timeoutMs` for `count` frames without failing, so the caller asserts what arrived. */
      settle: (count, timeoutMs = 1000) => conn.waitFrames(count, timeoutMs).catch(() => {}),
      waitFrames(count, timeoutMs = 2000) {
        if (frames.length >= count) return Promise.resolve();
        return new Promise((resolve, reject) => {
          const timer = setTimeout(() => reject(new Error(`frames ${frames.length} < ${count}: ${conn.types()}`)), timeoutMs);
          const waiter = () => {
            if (frames.length < count) return;
            clearTimeout(timer);
            waiters.splice(waiters.indexOf(waiter), 1);
            resolve();
          };
          waiters.push(waiter);
        });
      },
    };
    if (pathname.endsWith("/api/doc/ws")) await conn.waitFrames(1);
    return conn;
  }

  /** One HTTP request through the proxy; resolves `{ status, body }` or rejects with the socket error. */
  function request(method, path, body, { direct = false } = {}) {
    const target = new URL(path, direct ? up.url : proxy.url);
    return new Promise((resolve, reject) => {
      const req = http.request(target, {
        method, agent: false,
        headers: { authorization: `Bearer ${SECRET}`, cookie: `chan_session=${SECRET}`, "content-type": "application/json" },
      }, (res) => {
        const chunks = [];
        res.on("data", (chunk) => chunks.push(chunk));
        res.on("end", () => resolve({ status: res.statusCode, body: Buffer.concat(chunks).toString("utf8") }));
        res.on("error", reject);
      });
      req.on("error", reject);
      req.end(body);
    });
  }
  const sync = (path, n) => request("POST", `/api/doc/sync?t=${SECRET}`, JSON.stringify({ path, n }));
  return { up, proxy, dial, request, sync };
}

async function settled(promise, ms = 150) {
  let state = "pending";
  promise.then(() => { state = "resolved"; }, () => { state = "rejected"; });
  await sleep(ms);
  return state;
}

test("routes: document sockets under any prefix, the sync route and file paths", () => {
  const u = (s) => new URL(s, "http://127.0.0.1");
  assert.equal(docSocketPath(u("/api/doc/ws?path=notes%2Fa%20b.md&t=x")), "notes/a b.md");
  assert.equal(docSocketPath(u("/t/tenant-1/api/doc/ws?path=a.md")), "a.md");
  assert.equal(docSocketPath(u("/ws?path=a.md")), null);
  assert.deepEqual(httpRouteOf("POST", u("/api/doc/sync")), { route: "sync", path: null });
  assert.equal(httpRouteOf("GET", u("/api/doc/sync")), null);
  assert.deepEqual(httpRouteOf("PUT", u("/t/x/api/fs/notes/a%20b.md?t=x")), { route: "fs", path: "notes/a b.md" });
  assert.equal(httpRouteOf("GET", u("/api/fs/")), null);
  assert.equal(httpRouteOf("GET", u("/index.html")), null);
  assert.deepEqual(httpRouteOf("POST", u("/t/x/api/fs/dir/api/doc/sync")), { route: "fs", path: "dir/api/doc/sync" },
    "the file route's boundary wins over a file name that ends like the sync route");
  assert.deepEqual(httpRouteOf("POST", u("/t/x/api/doc/sync")), { route: "sync", path: null });
});

test("refuses a non-loopback target and invalid arms", async (t) => {
  await assert.rejects(startDocHoldProxy({ targetUrl: "http://example.com:80" }), { code: "LOOPBACK_ORIGIN_REQUIRED" });
  await assert.rejects(startDocHoldProxy({ targetUrl: "http://127.0.0.1:1/?t=x" }), { code: "LOOPBACK_ORIGIN_REQUIRED" });
  const { proxy } = await rig(t);
  assert.throws(() => proxy.armFrame({ path: "a.md", direction: "sideways", action: "hold" }), { code: "INVALID_FRAME_ARM" });
  assert.throws(() => proxy.armFrame({ path: "a.md", direction: "client->server", action: "explode" }), { code: "INVALID_FRAME_ARM" });
  assert.throws(() => proxy.armHttp({ path: "a.md", action: "respond" }), { code: "INVALID_HTTP_ARM" });
  assert.throws(() => proxy.armHttp({ path: "a.md", action: "holdRequest", count: 0 }), { code: "INVALID_ARM" });
  proxy.verifyArms();
});

test("passes document frames, sync, file requests, event sockets and static pages through untouched", async (t) => {
  const { up, proxy, dial, request, sync } = await rig(t);
  const doc = await dial("a.md", { prefix: "/t/tenant-1" });
  doc.push(1);
  await doc.waitFrames(3);
  assert.deepEqual(doc.types(), ["hello", "updates", "push-ok"]);
  assert.equal(up.docs[0].authorization, `Bearer ${SECRET}`);
  assert.equal(up.docs[0].cookie, `chan_session=${SECRET}`);

  assert.deepEqual(await sync("a.md", 2), { status: 200, body: JSON.stringify({ landed: 2 }) });
  assert.equal((await request("PUT", "/api/fs/notes/a%20b.md", "text")).status, 204);
  assert.deepEqual(await request("GET", "/api/fs/notes/a%20b.md"), { status: 200, body: "content of notes/a b.md" });
  assert.equal((await request("DELETE", "/api/fs/old.md")).status, 204);
  assert.deepEqual(await request("GET", "/index.html"), { status: 200, body: "<p>static</p>" });
  const events = await dial(null, { pathname: "/ws" });
  events.socket.send(JSON.stringify({ type: "ping" }));
  await events.waitFrames(1);
  assert.deepEqual(events.frames, [{ type: "ping" }]);

  assert.deepEqual(up.commits, [
    { via: "ws", path: "a.md", n: 1 },
    { via: "sync", path: "a.md", n: 2 },
    { via: "put", path: "notes/a b.md", body: "text" },
  ]);
  assert.equal(proxy.syncCount("a.md"), 1);
  assert.equal(proxy.putCount("notes/a b.md"), 1);
  assert.deepEqual(proxy.httpRecords().map((r) => [r.method, r.route, r.path, r.status, r.outcome]), [
    ["POST", "sync", "a.md", 200, "forwarded"],
    ["PUT", "fs", "notes/a b.md", 204, "forwarded"],
    ["GET", "fs", "notes/a b.md", 200, "forwarded"],
    ["DELETE", "fs", "old.md", 204, "forwarded"],
  ]);
  assert.ok(up.seen.every((r) => r.authorization === `Bearer ${SECRET}`));
  proxy.assertClean();
});

test("holds one document's server frames in order and leaves another document alone", async (t) => {
  const { up, proxy, dial } = await rig(t);
  const hold = proxy.armFrame({ id: "hold-a-updates", path: "a.md", direction: "server->client", type: "updates" });
  const b = await dial("b.md");
  b.push(1);
  await b.settle(3);
  assert.deepEqual(b.types(), ["hello", "updates", "push-ok"]);
  assert.equal(hold.hits, 0);

  const a = await dial("a.md");
  a.push(2);
  await hold.waitForHeld(1);
  await proxy.waitFor((e) => e.event === "frame" && e.path === "a.md" && e.type === "push-ok");
  await sleep(100);
  assert.deepEqual(a.types(), ["hello"], "push-ok must not overtake the held updates");
  assert.deepEqual(up.commits.map((c) => c.n), [1, 2]);

  hold.release();
  await a.waitFrames(3);
  assert.deepEqual(a.types(), ["hello", "updates", "push-ok"]);
  assert.deepEqual(a.frames.slice(1).map((f) => f.n), [2, 2]);
  proxy.assertClean();
});

test("holds a client push and queues the next one behind it until released one at a time", async (t) => {
  const { up, proxy, dial } = await rig(t);
  const hold = proxy.armFrame({ path: "a.md", direction: "client->server", type: "push" });
  const a = await dial("a.md");
  a.push(1);
  a.push(2);
  await hold.waitForHeld(1);
  await proxy.waitFor((e) => e.event === "frame" && e.direction === "client->server" && e.frame === 2);
  await sleep(100);
  assert.deepEqual(up.commits, [], "nothing reaches the server while the first push is held");
  hold.releaseOne();
  await a.waitFrames(5);
  assert.deepEqual(up.commits.map((c) => c.n), [1, 2]);
  assert.deepEqual(a.frames.slice(1).map((f) => [f.type, f.n]), [["updates", 1], ["push-ok", 1], ["updates", 2], ["push-ok", 2]]);
  assert.throws(() => hold.releaseOne(), { code: "NOTHING_HELD" });
  proxy.assertClean();
});

test("counts matches by ordinal and count, on the named connection of a document", async (t) => {
  const { proxy, dial } = await rig(t);
  const drop = proxy.armFrame({ path: "a.md", direction: "server->client", type: "push-ok", ordinal: 2, count: 2, connection: 2, action: "drop" });
  const first = await dial("a.md");
  first.push(1);
  await first.waitFrames(3);
  first.socket.close();
  await first.closed;
  const second = await dial("a.md");
  for (const n of [2, 3, 4]) second.push(n);
  await proxy.waitFor((e) => e.event === "drop" && e.connection === 2 && e.frame === 7);
  await sleep(50);
  assert.deepEqual(second.frames.slice(1).map((f) => [f.type, f.n]),
    [["updates", 2], ["push-ok", 2], ["updates", 3], ["updates", 4]]);
  assert.equal(drop.hits, 2);
  proxy.assertClean();
});

test("drops a matched frame and cuts the page after the server committed its push", async (t) => {
  const { up, proxy, dial } = await rig(t);
  const drop = proxy.armFrame({ path: "a.md", direction: "server->client", type: "push-ok", action: "drop" });
  const a = await dial("a.md");
  a.push(1);
  await proxy.waitFor((e) => e.event === "drop" && e.rule === drop.id);
  a.push(2);
  await a.waitFrames(4);
  assert.deepEqual(a.frames.slice(1).map((f) => [f.type, f.n]), [["updates", 1], ["updates", 2], ["push-ok", 2]]);

  const cut = proxy.armFrame({ path: "b.md", direction: "server->client", type: "updates", action: "disconnect" });
  const b = await dial("b.md");
  b.push(7);
  const code = await b.closed;
  assert.equal(code, 1006);
  assert.deepEqual(b.types(), ["hello"], "the page lost the echo and the receipt");
  assert.deepEqual(up.commits.filter((c) => c.path === "b.md"), [{ via: "ws", path: "b.md", n: 7 }]);
  await proxy.waitFor((e) => e.event === "disconnect" && e.rule === cut.id && e.side === "both");
  for (let i = 0; i < 40 && !up.docs.find((d) => d.path === "b.md").closed; i++) await sleep(25);
  assert.ok(up.docs.find((d) => d.path === "b.md").closed, "the server sees its socket go");
  proxy.assertClean();
});

test("disconnects after forwarding when asked, and only the client side when asked", async (t) => {
  const { up, proxy, dial } = await rig(t);
  proxy.armFrame({ path: "a.md", direction: "server->client", type: "updates", action: "disconnect", when: "after", side: "client" });
  const a = await dial("a.md");
  a.push(1);
  assert.equal(await a.closed, 1006);
  assert.deepEqual(a.types(), ["hello", "updates"]);
  await sleep(100);
  assert.equal(up.docs[0].closed, false, "the server side stays open on a client-only cut");
  proxy.assertClean();
});

test("holds a sync request before the server sees it, until released", async (t) => {
  const { up, proxy, sync } = await rig(t);
  const hold = proxy.armHttp({ path: "a.md", route: "sync", action: "holdRequest" });
  const answer = sync("a.md", 1);
  await hold.waitForHeld(1);
  assert.equal(await settled(answer), "pending");
  assert.deepEqual(up.commits, []);
  assert.equal(proxy.syncCount("a.md"), 1);
  hold.release();
  assert.deepEqual(await answer, { status: 200, body: JSON.stringify({ landed: 1 }) });
  assert.deepEqual(up.commits, [{ via: "sync", path: "a.md", n: 1 }]);
  proxy.assertClean();
});

test("holds a committed file write's answer until released", async (t) => {
  const { up, proxy, request } = await rig(t);
  const hold = proxy.armHttp({ path: "a.md", method: "PUT", route: "fs", action: "holdResponse" });
  const answer = request("PUT", `/api/fs/a.md?t=${SECRET}`, "body");
  await hold.waitForHeld(1);
  assert.deepEqual(up.commits, [{ via: "put", path: "a.md", body: "body" }], "the server committed first");
  assert.equal(await settled(answer), "pending");
  hold.release();
  assert.equal((await answer).status, 204);
  assert.equal(proxy.putCount("a.md"), 1);
  proxy.assertClean();
});

test("drops a sync answer only after the server committed it", async (t) => {
  const { up, proxy, sync } = await rig(t);
  proxy.armHttp({ path: "a.md", route: "sync", action: "dropResponse" });
  const error = await sync("a.md", 5).then(() => null, (e) => e);
  assert.ok(error, "the page loses the answer");
  assert.match(error.code ?? "", /ECONNRESET|EPIPE/);
  assert.deepEqual(up.commits, [{ via: "sync", path: "a.md", n: 5 }]);
  const [entry] = proxy.httpRecords();
  assert.deepEqual([entry.status, entry.outcome], [200, "dropped-response"]);
  proxy.assertClean();
});

test("answers synthetically without reaching the server", async (t) => {
  const { up, proxy, request, sync } = await rig(t);
  proxy.armHttp({ path: "a.md", route: "sync", action: "respond", status: 503, json: { error: "exiting" } });
  proxy.armHttp({ path: "gone.md", method: "GET", action: "respond", status: 404, body: "not found" });
  assert.deepEqual(await sync("a.md", 1), { status: 503, body: JSON.stringify({ error: "exiting" }) });
  assert.deepEqual(await request("GET", "/api/fs/gone.md"), { status: 404, body: "not found" });
  assert.deepEqual(up.commits, []);
  assert.equal(up.seen.length, 0);
  proxy.assertClean();
});

test("records no token and no auth header anywhere", async (t) => {
  const { proxy, dial, request, sync } = await rig(t);
  proxy.armHttp({ path: "a.md", route: "sync", action: "respond", status: 503, json: {} });
  const a = await dial("a.md");
  a.push(1);
  await a.waitFrames(3);
  await sync("a.md", 1);
  await request("GET", `/api/fs/a.md?w=x&t=${SECRET}`);
  await request("GET", `/index.html?t=${SECRET}`);
  const everything = JSON.stringify([proxy.trace(), proxy.dumpTrace(), proxy.httpRecords(), proxy.errors()]);
  assert.ok(!everything.includes(SECRET), "a token leaked into the trace");
  assert.ok(!/authorization|cookie|bearer/i.test(everything), "a header leaked into the trace");
  assert.ok(everything.includes("t=<token>"), "the masked token is visible");
  assert.ok(proxy.trace().every((e, i, all) => i === 0 || e.t >= all[i - 1].t), "timestamps are monotonic");
  proxy.assertClean();
});

test("fails closed on an unused hold, also when disabled or bypassed", async (t) => {
  const { proxy, dial } = await rig(t);
  const unused = proxy.armFrame({ id: "unused", path: "a.md", direction: "client->server", type: "push" });
  assert.throws(() => proxy.verifyArms(), (e) => e.code === "ARMS_NOT_CLEAN" &&
    e.problems.some((p) => p.code === "ARM_UNUSED" && p.rule === "unused"));

  const disabled = proxy.armFrame({ id: "disabled", path: "b.md", direction: "client->server", type: "push" });
  disabled.disable();
  const b = await dial("b.md");
  b.push(1);
  await b.waitFrames(3);
  assert.equal(disabled.hits, 0);

  const direct = await dial("a.md", { direct: true });
  direct.push(1);
  await direct.waitFrames(3);
  assert.equal(unused.hits, 0, "a bypassed proxy sees nothing");

  const error = (() => { try { proxy.verifyArms(); } catch (e) { return e; } })();
  assert.deepEqual(error.problems.map((p) => [p.code, p.rule]), [["ARM_UNUSED", "unused"], ["ARM_UNUSED", "disabled"]]);
  assert.throws(() => proxy.assertClean(), { code: "PROXY_NOT_CLEAN" });
});

test("fails closed on a short count, an unreleased hold, an expired deadline and a forbidden write", async (t) => {
  const { proxy, dial, request } = await rig(t);
  const short = proxy.armFrame({ id: "short", path: "a.md", direction: "server->client", type: "updates", count: 2, action: "drop" });
  const held = proxy.armFrame({ id: "held", path: "a.md", direction: "server->client", type: "push-ok" });
  const late = proxy.armFrame({ id: "late", path: "c.md", direction: "client->server", type: "push", action: "drop", deadlineMs: 50 });
  proxy.forbid({ id: "no-classic-put", method: "PUT", route: "fs", path: "a.md" });
  const a = await dial("a.md");
  a.push(1);
  await held.waitForHeld(1);
  await sleep(120);
  const c = await dial("c.md");
  c.push(1);
  await late.waitForHit(1);
  assert.equal((await request("PUT", "/api/fs/a.md", "classic")).status, 204);

  const error = (() => { try { proxy.verifyArms(); } catch (e) { return e; } })();
  assert.deepEqual(error.problems.map((p) => [p.code, p.rule]),
    [["ARM_SHORT", "short"], ["HELD_UNRELEASED", "held"], ["ARM_EXPIRED", "late"]]);
  assert.equal(short.hits, 1);
  const clean = (() => { try { proxy.assertClean(); } catch (e) { return e; } })();
  assert.ok(clean.problems.some((p) => p.code === "ARM_DEADLINE" && p.detail.startsWith("late")));
  assert.ok(clean.problems.some((p) => p.code === "FORBIDDEN_REQUEST" && p.rule === "no-classic-put" && p.method === "PUT"));
  assert.equal(proxy.putCount("a.md"), 1);
  held.release();
  await a.waitFrames(2);
});

test("close tears down held requests, open sockets and the listener", async (t) => {
  const { proxy, dial, sync } = await rig(t);
  const hold = proxy.armHttp({ path: "a.md", route: "sync", action: "holdRequest" });
  const answer = sync("a.md", 1).then(() => "answered", (e) => e.code);
  await hold.waitForHeld(1);
  const a = await dial("a.md");
  await proxy.close();
  assert.equal(await a.closed, 1006);
  assert.match(await answer, /ECONNRESET|socket hang up/);
  assert.throws(() => proxy.armFrame({ path: "a.md", direction: "client->server", action: "hold" }), { code: "PROXY_CLOSED" });
});

/**
 * A bare upstream whose HTTP answers the test scripts, behind a proxy. Its
 * document sockets send nothing on their own, so every frame is the test's.
 */
async function scriptedRig(t, onHttp = (_req, res) => res.end("ok"), options = {}) {
  const server = http.createServer((req, res) => onHttp(req, res));
  const sockets = new Set();
  server.on("connection", (socket) => {
    sockets.add(socket);
    socket.on("error", () => {});
    socket.once("close", () => sockets.delete(socket));
  });
  const wss = new WebSocketServer({ server, perMessageDeflate: false });
  wss.on("connection", (socket) => socket.on("error", () => {}));
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  const targetUrl = `http://127.0.0.1:${server.address().port}`;
  const proxy = await startDocHoldProxy({ targetUrl, deadlineMs: 3000, ...options });
  const clients = new Set();
  t.after(async () => {
    for (const client of clients) client.terminate();
    await proxy.close();
    for (const socket of wss.clients) socket.terminate();
    for (const socket of sockets) socket.destroy();
    await Promise.all([new Promise((r) => wss.close(r)), new Promise((r) => server.close(r))]);
  });

  /** A document socket through the proxy and its upstream peer, with what each received. */
  async function dial(query = "") {
    const accepted = once(wss, "connection");
    const client = new WebSocket(`${proxy.url.replace("http:", "ws:")}/t/x/api/doc/ws?path=a.md${query}`);
    clients.add(client);
    const received = [];
    const input = [];
    client.on("error", () => {});
    client.on("message", (data, binary) => received.push({ data, binary }));
    const closed = new Promise((resolve) => client.once("close", (code) => resolve(code)));
    await once(client, "open");
    const [peer] = await accepted;
    peer.on("message", (data, binary) => input.push({ data, binary }));
    return { client, peer, received, input, closed };
  }

  /** One request; resolves `{ status, body }` or `{ error }` and never rejects. */
  function request(path, method = "GET", body = undefined, { base = proxy.url, agent = false } = {}) {
    return new Promise((resolve) => {
      const req = http.request(new URL(path, base), { method, agent }, (res) => {
        const chunks = [];
        res.on("data", (chunk) => chunks.push(chunk));
        res.on("error", (e) => resolve({ error: e.code }));
        res.on("end", () => resolve({ status: res.statusCode, body: Buffer.concat(chunks) }));
      });
      req.on("error", (e) => resolve({ error: e.code }));
      req.end(body);
    });
  }
  return { server, targetUrl, proxy, dial, request };
}

/** The problem codes `verifyArms` and `assertClean` throw, empty when one passes. */
function verdicts(proxy) {
  return ["verifyArms", "assertClean"].map((method) => {
    try {
      proxy[method]();
      return [];
    } catch (error) {
      return error.problems.map((p) => p.code);
    }
  });
}

for (const direction of ["server->client", "client->server"]) {
  test(`a disconnect after forwarding waits for the write: a 12 MiB frame reaches a slow reader whole (${direction})`, async (t) => {
    const { proxy, dial } = await scriptedRig(t);
    const down = direction === "server->client";
    const type = down ? "updates" : "push";
    const rule = proxy.armFrame({ path: "a.md", direction, type, action: "disconnect", when: "after", side: down ? "client" : "upstream" });
    const { client, peer, received, input } = await dial();
    const [from, to, got] = down ? [peer, client, received] : [client, peer, input];
    to.pause();
    const gone = once(to, "close");
    const data = Buffer.from(JSON.stringify({ type, payload: "x".repeat(12 * 1024 * 1024) }));
    setTimeout(() => to.resume(), 160);
    from.send(data, { binary: false });
    await gone;
    assert.equal(got.length, 1, "the frame arrived before the cut");
    assert.equal(Buffer.compare(got[0].data, data), 0);
    const trace = proxy.trace();
    const forward = trace.find((e) => e.event === "forward" && e.rule === rule.id);
    const cut = trace.find((e) => e.event === "disconnect" && e.rule === rule.id);
    assert.ok(forward && cut && forward.seq < cut.seq, "forward is recorded once written, then the cut");
    proxy.assertClean();
  });
}

test("a disconnect after forwarding fails when its destination is already gone", async (t) => {
  const { proxy, dial } = await scriptedRig(t);
  proxy.armFrame({ id: "first-cut", path: "a.md", direction: "server->client", type: "updates", action: "disconnect", side: "client" });
  const late = proxy.armFrame({ id: "late-cut", path: "a.md", direction: "server->client", type: "push-ok",
    action: "disconnect", when: "after", side: "client" });
  const { peer, closed } = await dial();
  peer.send(JSON.stringify({ type: "updates" }));
  await closed;
  peer.send(JSON.stringify({ type: "push-ok" }));
  await proxy.waitFor((e) => e.event === "discard" && e.type === "push-ok");
  assert.equal(late.hits, 1);
  assert.ok(!proxy.trace().some((e) => e.event === "forward" && e.type === "push-ok"));
  const [arms, clean] = verdicts(proxy);
  assert.deepEqual(arms, ["ARM_FAILED"]);
  assert.deepEqual(clean, ["ARM_FAILED"]);
  const error = (() => { try { proxy.verifyArms(); } catch (e) { return e; } })();
  assert.deepEqual(error.problems[0].reasons, ["DESTINATION_GONE"]);
});

for (const action of ["holdResponse", "dropResponse"]) {
  test(`${action} stays pending until the server answers and keeps a deadline it missed`, async (t) => {
    const gate = Promise.withResolvers();
    const { proxy, request } = await scriptedRig(t, (_req, res) => gate.resolve(res));
    const rule = proxy.armHttp({ id: "late", path: "a.md", method: "PUT", action, deadlineMs: 150 });
    const answer = request("/t/x/api/fs/a.md", "PUT", "document");
    const res = await gate.promise;
    await rule.waitForHit(1);
    await sleep(220);
    assert.equal(proxy.httpRecords()[0].outcome, "pending");
    const [arms, clean] = verdicts(proxy);
    assert.deepEqual(arms, ["ARM_PENDING", "ARM_EXPIRED"], "the fault has not happened yet");
    assert.ok(clean.includes("ARM_DEADLINE"));
    res.end("committed");
    if (action === "holdResponse") {
      await rule.waitForHeld(1);
      rule.release();
      assert.equal((await answer).status, 200);
    } else {
      assert.ok((await answer).error, "the page lost the answer");
    }
    assert.deepEqual(verdicts(proxy)[0], ["ARM_EXPIRED"], "a late answer does not erase the expiry");
  });
}

test("a response hold fails its action when the server's answer breaks off", async (t) => {
  const { proxy, request } = await scriptedRig(t, (_req, res) => {
    res.writeHead(200, { "content-length": "20" });
    res.write("incomplete");
    setTimeout(() => res.destroy(), 30);
  });
  const rule = proxy.armHttp({ path: "a.md", action: "holdResponse" });
  const result = await request("/api/fs/a.md");
  assert.equal(result.status, 502);
  assert.equal(rule.heldCount, 0);
  assert.deepEqual(verdicts(proxy)[0], ["ARM_FAILED"]);
  assert.deepEqual(proxy.errors().map((e) => [e.code, e.cause]), [["UPSTREAM_ERROR", "UPSTREAM_TRUNCATED"]]);
});

test("a response that breaks off fails closed on file, sync and static routes", async (t) => {
  const { proxy, request } = await scriptedRig(t, (req, res) => {
    if (req.url.startsWith("/reset")) { res.destroy(); return; }
    res.writeHead(200, { "content-length": "20" });
    res.write("incomplete");
    setTimeout(() => res.destroy(), 30);
  });
  assert.ok((await request("/t/x/api/fs/a.md")).error);
  assert.ok((await request("/t/x/api/doc/sync", "POST", JSON.stringify({ path: "b.md" }))).error);
  assert.ok((await request("/static/app.css")).error);
  assert.equal((await request("/reset/api/fs/c.md")).status, 502, "a reset before any header is a 502");
  assert.deepEqual(proxy.httpRecords().map((r) => [r.path, r.outcome]),
    [["a.md", "upstream-truncated"], ["b.md", "upstream-truncated"], ["c.md", "upstream-error"]]);
  assert.deepEqual(proxy.errors().map((e) => e.code),
    ["UPSTREAM_TRUNCATED", "UPSTREAM_TRUNCATED", "UPSTREAM_TRUNCATED", "UPSTREAM_ERROR"]);
  assert.equal(proxy.errors()[3].cause, "ECONNRESET", "the cause is the error's code, never its message");
  assert.ok(!JSON.stringify([proxy.errors(), proxy.trace()]).includes("hang up"));
  assert.throws(() => proxy.assertClean(), { code: "PROXY_NOT_CLEAN" });
});

test("a page that cancels its request and a proxy that closes are not upstream failures", async (t) => {
  const answers = [];
  const { proxy } = await scriptedRig(t, (_req, res) => {
    res.writeHead(200, { "content-length": "20" });
    res.write("slow");
    answers.push(res);
  });
  for (const path of ["/api/fs/a.md", "/static/app.css"]) {
    const req = http.get(`${proxy.url}${path}`, { agent: false }, (res) => { res.once("data", () => req.destroy()); });
    req.on("error", () => {});
    await new Promise((resolve) => req.once("close", resolve));
  }
  await proxy.waitFor((e) => e.event === "http-done" && e.outcome === "client-cancelled");
  await sleep(50);
  assert.deepEqual(proxy.errors(), []);
  const open = new Promise((resolve) => {
    http.get(`${proxy.url}/api/fs/b.md`, { agent: false }, (res) => { res.once("data", resolve); res.on("error", () => {}); })
      .on("error", () => {});
  });
  await open;
  await proxy.close();
  await sleep(50);
  assert.deepEqual(proxy.errors(), []);
  assert.deepEqual(proxy.httpRecords().map((r) => r.outcome), ["client-cancelled", "proxy-closed"]);
  for (const res of answers) res.destroy();
});

test("reports keep only the path and window values of a URL, whatever the token parameter's spelling", async (t) => {
  assert.equal(reportUrl("/t/x/api/doc/ws?path=notes%2Fa%20b.md&w=win-1&t=a&%74=b&T=c&token=d"),
    "/t/x/api/doc/ws?path=notes%2Fa%20b.md&w=win-1&t=<token>&t=<token>&<redacted>&<redacted>");
  const { proxy, dial, request } = await scriptedRig(t);
  await dial(`&t=first&%74=${SECRET}-ws&k=${SECRET}-other`);
  await request(`/t/x/api/fs/a.md?t=first&%74=${SECRET}-http&t=${SECRET}-again`);
  await request(`/static/app.css?%74=${SECRET}-static`);
  const everything = JSON.stringify([proxy.trace(), proxy.dumpTrace(), proxy.httpRecords(), proxy.errors()]);
  assert.ok(!everything.includes(SECRET), "a query value leaked into a report");
  assert.equal(proxy.httpRecords()[0].url, "/t/x/api/fs/a.md?t=<token>&t=<token>&t=<token>");
  proxy.assertClean();
});

test("a matcher that throws is reported by rule, never by its message", async (t) => {
  const { proxy, request } = await scriptedRig(t);
  proxy.armHttp({ id: "fragile", path: "a.md", action: "holdRequest",
    match() { throw new Error(`Authorization: Bearer ${SECRET}`); } });
  assert.equal((await request("/api/fs/a.md")).status, 200, "the request passes when no rule accepts it");
  assert.deepEqual(proxy.errors(), [{ code: "MATCH_THREW", rule: "fragile", detail: "fragile" }]);
  const thrown = (() => { try { proxy.assertClean(); } catch (e) { return e; } })();
  const surfaces = JSON.stringify([proxy.trace(), proxy.dumpTrace(), proxy.httpRecords(), proxy.errors(),
    thrown.message, thrown.problems]);
  assert.ok(!surfaces.includes(SECRET), "a matcher's message leaked into a report");
});

for (const path of ["/api/fs/a.md", "/static/app.css"]) {
  test(`closing the proxy leaves a direct request to the same server alone (${path})`, async (t) => {
    const direct = Promise.withResolvers();
    let proxied = null;
    const { proxy, targetUrl, request } = await scriptedRig(t, (req, res) => {
      if (req.url === path) { proxied = req.socket; res.end("ok"); return; }
      direct.resolve({ res, shared: req.socket === proxied });
    });
    // A keep-alive page request: an upstream socket pooled where others can
    // take it would be handed to the direct request below.
    const keepAlive = new http.Agent({ keepAlive: true });
    t.after(() => keepAlive.destroy());
    assert.equal((await request(path, "GET", undefined, { agent: keepAlive })).status, 200);
    const answer = request("/control", "GET", undefined, { base: targetUrl, agent: http.globalAgent });
    const { res, shared } = await direct.promise;
    assert.equal(shared, false, "the proxy's upstream socket is its own");
    await proxy.close();
    res.end("ok");
    assert.equal((await answer).status, 200);
  });
}

test("the held-HTTP message bound holds on its own, and close lets go of what is held", async (t) => {
  const { proxy, request } = await scriptedRig(t, undefined, { maxQueueMessages: 1 });
  const hold = proxy.armHttp({ id: "hold", path: "a.md", method: "PUT", action: "holdRequest", count: Infinity });
  const first = request("/api/fs/a.md", "PUT", "1");
  await hold.waitForHeld(1);
  const second = request("/api/fs/a.md", "PUT", "2");
  assert.equal(await settled(second, 300), "resolved", "a second held body is refused, not retained");
  assert.ok((await second).error);
  assert.equal(hold.heldCount, 1);
  assert.deepEqual(proxy.errors().map((e) => [e.code, e.rule]), [["QUEUE_LIMIT", "hold"]]);
  await proxy.close();
  assert.ok((await first).error);
  assert.equal(hold.heldCount, 0, "close lets go of the held body");
  const problems = (() => { try { proxy.verifyArms(); } catch (e) { return e.problems; } })();
  assert.deepEqual(problems.map((p) => [p.code, p.rule, p.held ?? p.reasons]),
    [["ARM_FAILED", "hold", ["QUEUE_LIMIT"]], ["HELD_UNRELEASED", "hold", 1]]);
});

test("the held-HTTP byte bound holds on its own, and bytes let go are given back", async (t) => {
  const { proxy, request } = await scriptedRig(t, (req, res) => res.end(req.url.endsWith("b.md") ? "12345" : "ok"),
    { maxQueueBytes: 4 });
  const hold = proxy.armHttp({ id: "hold", path: "a.md", method: "PUT", action: "holdRequest", count: Infinity });
  const put = (body) => request("/api/fs/a.md", "PUT", body);
  const first = put("123");
  await hold.waitForHeld(1);
  const second = put("456");
  assert.equal(await settled(second, 300), "resolved", "six held bytes do not fit a four-byte bound");
  assert.ok((await second).error);
  hold.release();
  assert.equal((await first).status, 200);
  const third = put("789");
  assert.equal(await settled(third, 300), "pending", "a released body gave its bytes back");
  hold.release();
  assert.equal((await third).status, 200);
  const fourth = put("abc");
  assert.equal(await settled(fourth, 300), "pending");
  hold.dropHeld();
  assert.ok((await fourth).error);
  const fifth = put("def");
  assert.equal(await settled(fifth, 300), "pending", "a dropped body gave its bytes back");
  hold.release();
  assert.equal((await fifth).status, 200);
  const answer = proxy.armHttp({ id: "answer", path: "b.md", action: "holdResponse" });
  const big = request("/api/fs/b.md");
  assert.equal(await settled(big, 300), "resolved", "a 5-byte answer does not fit a 4-byte bound");
  assert.ok((await big).error);
  assert.equal(answer.heldCount, 0);
  assert.deepEqual(proxy.errors().map((e) => [e.code, e.rule]), [["QUEUE_LIMIT", "hold"], ["QUEUE_LIMIT", "answer"]]);
});

test("a frame over the queue bound is refused before a rule holds it", async (t) => {
  const { proxy, dial } = await scriptedRig(t, undefined, { maxQueueMessages: 1 });
  const hold = proxy.armFrame({ path: "a.md", direction: "server->client", count: Infinity });
  const { peer, closed } = await dial();
  peer.send("one");
  peer.send("two");
  await closed;
  assert.equal(hold.hits, 1, "the refused frame was never claimed");
  await proxy.waitFor((e) => e.event === "retire");
  assert.equal(hold.heldCount, 0);
  const [arms, clean] = verdicts(proxy);
  assert.deepEqual(arms, ["HELD_UNRELEASED"]);
  assert.deepEqual(clean, ["HELD_UNRELEASED", "QUEUE_LIMIT"]);
});

test("a finished connection lets go of its held frames and still reports them unreleased", async (t) => {
  const { proxy, dial } = await scriptedRig(t);
  const hold = proxy.armFrame({ id: "kept", path: "a.md", direction: "client->server" });
  const { client, peer } = await dial();
  client.send("held");
  await hold.waitForHeld(1);
  peer.close(1000);
  client.close(1000);
  await proxy.waitFor((e) => e.event === "retire");
  assert.equal(hold.heldCount, 0);
  const problems = (() => { try { proxy.verifyArms(); } catch (e) { return e.problems; } })();
  assert.deepEqual(problems, [{ code: "HELD_UNRELEASED", rule: "kept", held: 1 }]);
});

test("a source cut ends its stream at the frame boundary: frames queued behind it are discarded", async (t) => {
  const { proxy, dial } = await scriptedRig(t);
  const first = proxy.armFrame({ path: "a.md", direction: "server->client", type: "first" });
  proxy.armFrame({ path: "a.md", direction: "server->client", type: "second", action: "disconnect", side: "upstream" });
  const { client, peer, received } = await dial();
  for (const type of ["first", "second", "third"]) peer.send(JSON.stringify({ type }));
  await proxy.waitFor((e) => e.event === "frame" && e.type === "third");
  const delivered = once(client, "message");
  first.releaseOne();
  await delivered;
  const pong = once(client, "pong");
  client.ping();
  await pong;
  assert.deepEqual(received.map((m) => JSON.parse(m.data).type), ["first"]);
  assert.ok(proxy.trace().some((e) => e.event === "discard" && e.reason === "source-cut" && e.type === "third"));
  assert.equal(client.readyState, WebSocket.OPEN, "an upstream-only cut leaves the page connected");
  proxy.assertClean();
});

test("an upstream refusal of a document socket is relayed and reported once, not as an error", async (t) => {
  const { proxy, server } = await scriptedRig(t);
  server.removeAllListeners("upgrade");
  server.on("upgrade", (_req, socket) => socket.end("HTTP/1.1 404 Not Found\r\nConnection: close\r\nContent-Length: 0\r\n\r\n"));
  const socket = new WebSocket(`${proxy.url.replace("http:", "ws:")}/api/doc/ws?path=a.md`);
  const message = await new Promise((resolve) => socket.once("error", (e) => resolve(e.message)));
  assert.match(message, /404/);
  await proxy.waitFor((e) => e.event === "retire");
  await sleep(30);
  assert.deepEqual(proxy.trace().filter((e) => e.event === "refused").map((e) => e.status), [404]);
  assert.deepEqual(proxy.errors(), []);
});

test("a held frame the page's source sent before a cut from the other direction is still delivered", async (t) => {
  const { proxy, dial } = await scriptedRig(t);
  const hold = proxy.armFrame({ id: "hold", path: "a.md", direction: "server->client", type: "updates" });
  proxy.armFrame({ id: "cut", path: "a.md", direction: "client->server", type: "push", action: "disconnect", side: "upstream" });
  const { client, peer, received } = await dial();
  peer.send(JSON.stringify({ type: "updates" }));
  await hold.waitForHeld(1);
  client.send(JSON.stringify({ type: "push" }));
  await proxy.waitFor((e) => e.event === "disconnect" && e.rule === "cut");
  assert.equal(hold.release(), 1);
  const outcome = await proxy.waitFor((e) => (e.event === "forward" || e.event === "discard") && e.type === "updates");
  assert.equal(outcome.event, "forward", "the frame preceded the cut");
  const pong = once(client, "pong");
  client.ping();
  await pong;
  assert.deepEqual(received.map((m) => JSON.parse(m.data).type), ["updates"]);
  assert.deepEqual(verdicts(proxy), [[], []]);
});

test("an armed frame queued behind a source cut fails its rule", async (t) => {
  const { proxy, dial } = await scriptedRig(t);
  // The held first frame keeps the cut queued until every frame behind it has
  // reached its rule, however the frames were batched on the wire.
  const first = proxy.armFrame({ id: "first", path: "a.md", direction: "server->client", type: "first" });
  proxy.armFrame({ id: "cut", path: "a.md", direction: "server->client", type: "second", action: "disconnect", side: "upstream" });
  const drop = proxy.armFrame({ id: "drop", path: "a.md", direction: "server->client", type: "third", action: "drop" });
  const { peer } = await dial();
  for (const type of ["first", "second", "third"]) peer.send(JSON.stringify({ type }));
  await drop.waitForHit(1);
  first.releaseOne();
  await proxy.waitFor((e) => (e.event === "discard" || e.event === "drop") && e.type === "third");
  const problems = (() => { try { proxy.verifyArms(); } catch (e) { return e.problems; } })();
  assert.deepEqual(problems?.map((p) => [p.code, p.rule, p.reasons]), [["ARM_FAILED", "drop", ["SOURCE_CUT"]]]);
});

for (const [settle, expected] of [["release", [["ARM_FAILED", "late", ["SOURCE_CUT"]]]], ["dropHeld", undefined]]) {
  test(`a hold behind a cut of its own source fails its rule when released, not when dropped (${settle})`, async (t) => {
    const { proxy, dial } = await scriptedRig(t);
    const first = proxy.armFrame({ id: "first", path: "a.md", direction: "server->client", type: "first" });
    proxy.armFrame({ id: "cut", path: "a.md", direction: "server->client", type: "second", action: "disconnect", side: "upstream" });
    const late = proxy.armFrame({ id: "late", path: "a.md", direction: "server->client", type: "third" });
    const { peer } = await dial();
    for (const type of ["first", "second", "third"]) peer.send(JSON.stringify({ type }));
    await late.waitForHeld(1);
    first.releaseOne();
    await proxy.waitFor((e) => e.event === "disconnect" && e.rule === "cut");
    assert.equal(late[settle](), 1);
    const outcome = await proxy.waitFor((e) => (e.event === "forward" || e.event === "discard") && e.type === "third");
    assert.deepEqual([outcome.event, outcome.reason], ["discard", "source-cut"]);
    const problems = (() => { try { proxy.verifyArms(); } catch (e) { return e.problems; } })();
    assert.deepEqual(problems?.map((p) => [p.code, p.rule, p.reasons]), expected);
  });
}

test("a hold released to a page that is gone fails its rule", async (t) => {
  const { proxy, dial } = await scriptedRig(t);
  const hold = proxy.armFrame({ id: "hold", path: "a.md", direction: "server->client", type: "updates" });
  proxy.armFrame({ id: "cut", path: "a.md", direction: "client->server", type: "push", action: "disconnect", side: "client" });
  const { client, peer, closed } = await dial();
  peer.send(JSON.stringify({ type: "updates" }));
  await hold.waitForHeld(1);
  client.send(JSON.stringify({ type: "push" }));
  await closed;
  assert.equal(hold.release(), 1);
  const outcome = await proxy.waitFor((e) => (e.event === "forward" || e.event === "discard") && e.type === "updates");
  assert.deepEqual([outcome.event, outcome.reason], ["discard", "destination-gone"]);
  const problems = (() => { try { proxy.verifyArms(); } catch (e) { return e.problems; } })();
  assert.deepEqual(problems?.map((p) => [p.code, p.rule, p.reasons]), [["ARM_FAILED", "hold", ["DESTINATION_GONE"]]]);
});

test("a hold released but still queued when its connection ends fails its rule", async (t) => {
  const { proxy, dial } = await scriptedRig(t);
  const first = proxy.armFrame({ id: "first", path: "a.md", direction: "server->client", type: "first" });
  const second = proxy.armFrame({ id: "second", path: "a.md", direction: "server->client", type: "second" });
  const { client, peer } = await dial();
  for (const type of ["first", "second"]) peer.send(JSON.stringify({ type }));
  await second.waitForHeld(1);
  assert.equal(second.release(), 1, "released, and queued behind the frame still held");
  peer.close(1000);
  client.close(1000);
  await proxy.waitFor((e) => e.event === "retire");
  assert.equal(first.heldCount, 0);
  const problems = (() => { try { proxy.verifyArms(); } catch (e) { return e.problems; } })();
  assert.deepEqual(problems?.map((p) => [p.code, p.rule, p.reasons ?? p.held]),
    [["HELD_UNRELEASED", "first", 1], ["ARM_FAILED", "second", ["CONNECTION_CLOSED"]]]);
});

test("a disconnect before forwarding fails when the side it names is already gone", async (t) => {
  const { proxy, dial } = await scriptedRig(t);
  proxy.armFrame({ id: "first", path: "a.md", direction: "server->client", type: "updates", action: "disconnect", side: "client" });
  const second = proxy.armFrame({ id: "second", path: "a.md", direction: "server->client", type: "push-ok",
    action: "disconnect", side: "client" });
  const { peer, closed } = await dial();
  peer.send(JSON.stringify({ type: "updates" }));
  await closed;
  peer.send(JSON.stringify({ type: "push-ok" }));
  await second.waitForHit(1);
  await proxy.waitFor((e) => (e.event === "action-failed" || e.event === "disconnect") && e.type === "push-ok");
  const problems = (() => { try { proxy.verifyArms(); } catch (e) { return e.problems; } })();
  assert.deepEqual(problems?.map((p) => [p.code, p.rule, p.reasons]), [["ARM_FAILED", "second", ["CUT_TARGET_GONE"]]]);
});

const BIG = 24 * 1024 * 1024;
const bigFrame = (type, size) => Buffer.from(JSON.stringify({ type, payload: "x".repeat(size) }));

for (const bound of ["messages", "bytes"]) {
  test(`a frame being written still counts against the queue's ${bound} bound`, async (t) => {
    const options = bound === "messages" ? { maxQueueMessages: 2 } : { maxQueueBytes: BIG + 8 * 1024 * 1024 };
    const { proxy, dial } = await scriptedRig(t, undefined, options);
    const { client, peer } = await dial();
    client.pause();
    peer.send(bigFrame("a", BIG), { binary: false });
    await proxy.waitFor((e) => e.event === "frame" && e.type === "a");
    assert.ok(!proxy.trace().some((e) => e.event === "forward"), "the first frame is still being written");
    if (bound === "messages") {
      peer.send(JSON.stringify({ type: "b" }));
      peer.send(JSON.stringify({ type: "c" }));
    } else {
      peer.send(bigFrame("b", 10 * 1024 * 1024), { binary: false });
    }
    await proxy.waitFor((e) => e.event === "frame" && e.type === (bound === "messages" ? "c" : "b"));
    assert.deepEqual(proxy.errors().map((e) => e.code), ["QUEUE_LIMIT"]);
  });
}

test("a hold released into a write that fails fails its rule", async (t) => {
  const { proxy, dial } = await scriptedRig(t);
  const hold = proxy.armFrame({ id: "hold", path: "a.md", direction: "server->client", type: "updates" });
  const { client, peer } = await dial();
  client.pause();
  peer.send(bigFrame("updates", BIG), { binary: false });
  await hold.waitForHeld(1);
  assert.equal(hold.release(), 1);
  await sleep(50);
  assert.ok(!proxy.trace().some((e) => e.event === "forward"), "the released frame is still being written");
  client._socket.resetAndDestroy();
  const outcome = await proxy.waitFor((e) => (e.event === "forward" || e.event === "discard") && e.type === "updates");
  assert.deepEqual([outcome.event, outcome.reason], ["discard", "send-failed"]);
  const problems = (() => { try { proxy.verifyArms(); } catch (e) { return e.problems; } })();
  assert.deepEqual(problems?.map((p) => [p.code, p.rule, p.reasons]), [["ARM_FAILED", "hold", ["SEND_FAILED"]]]);
});

test("a write that fails is discarded, never recorded as forwarded, and fails its rule", async (t) => {
  const { proxy, dial } = await scriptedRig(t);
  proxy.armFrame({ id: "after", path: "a.md", direction: "server->client", type: "updates", action: "disconnect",
    when: "after", side: "upstream" });
  const { client, peer } = await dial();
  client.pause();
  peer.send(bigFrame("updates", BIG), { binary: false });
  await proxy.waitFor((e) => e.event === "frame" && e.type === "updates");
  await sleep(50);
  assert.ok(!proxy.trace().some((e) => e.event === "forward"), "a frame is forwarded only once its write completed");
  client._socket.resetAndDestroy();
  const outcome = await proxy.waitFor((e) => (e.event === "forward" || e.event === "discard") && e.type === "updates");
  assert.deepEqual([outcome.event, outcome.reason], ["discard", "send-failed"]);
  const problems = (() => { try { proxy.verifyArms(); } catch (e) { return e.problems; } })();
  assert.deepEqual(problems?.map((p) => [p.code, p.rule, p.reasons]), [["ARM_FAILED", "after", ["SEND_FAILED"]]]);
});

test("event socket and static error records hold no raw query value", async (t) => {
  const { proxy, request } = await scriptedRig(t, (req, res) => res.destroy());
  await request(`/reset/app.css?k=${SECRET}`);
  const raw = net.connect(Number(new URL(proxy.url).port), "127.0.0.1");
  raw.on("error", () => {});
  await once(raw, "connect");
  raw.write(`GET /events?k=${SECRET} HTTP/1.1\r\nHost: x\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n` +
    "Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n");
  const passed = await proxy.waitFor((e) => e.event === "upgrade-passthrough");
  raw.destroy();
  assert.equal(passed.url, "/events?<redacted>");
  assert.deepEqual(proxy.errors().map((e) => [e.code, e.url]), [["UPSTREAM_ERROR", "/reset/app.css?<redacted>"]]);
  assert.ok(!JSON.stringify([proxy.trace(), proxy.errors()]).includes(SECRET));
});

test("a classic file write cut short is still counted and checked against forbid", async (t) => {
  const { proxy } = await scriptedRig(t);
  proxy.forbid({ id: "no-put", method: "PUT", route: "fs", path: "a.md" });
  const raw = net.connect(Number(new URL(proxy.url).port), "127.0.0.1");
  raw.on("error", () => {});
  await once(raw, "connect");
  raw.write("PUT /api/fs/a.md HTTP/1.1\r\nHost: x\r\nContent-Length: 10\r\n\r\n12345");
  await sleep(50);
  raw.destroy();
  await proxy.waitFor((e) => e.event === "http-aborted");
  assert.equal(proxy.putCount("a.md"), 1);
  assert.deepEqual(proxy.httpRecords().map((r) => [r.method, r.path, r.outcome]), [["PUT", "a.md", "client-cancelled"]]);
  assert.deepEqual(proxy.errors(), []);
  assert.deepEqual(verdicts(proxy), [[], ["FORBIDDEN_REQUEST"]]);
});

/** Write one raw request head to the proxy and resolve its status line, empty when none came within a second. */
async function statusLine(port, head) {
  const socket = net.connect(port, "127.0.0.1");
  socket.on("error", () => {});
  socket.setTimeout(1000, () => socket.destroy());
  await once(socket, "connect");
  socket.write(head);
  const chunks = [];
  socket.on("data", (chunk) => chunks.push(chunk));
  await once(socket, "close");
  return Buffer.concat(chunks).toString().split("\r\n")[0];
}
const UPGRADE = "Connection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\n" +
  "Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n";

test("a target outside origin-form is refused before any rule, record or forbid sees it", async (t) => {
  const seen = [];
  const { proxy, server, targetUrl } = await scriptedRig(t, (req, res) => { seen.push(req.url); res.end("ok"); });
  server.prependListener("upgrade", (req) => seen.push(req.url));
  proxy.forbid({ id: "no-put", method: "PUT", path: "a.md" });
  const hold = proxy.armHttp({ id: "hold", method: "PUT", route: "fs", path: "a.md", action: "holdRequest" });
  const port = Number(new URL(proxy.url).port);
  const host = new URL(targetUrl).host;
  const targets = [
    "//api/fs/a.md", // the first segment would be read as a host
    `//${host}/api/fs/a.md`, // scheme-relative, even naming the server itself
    "/\\example.invalid/api/fs/a.md", // URL parsing reads a backslash as a slash
    `${targetUrl}/api/fs/a.md`, // absolute-form, even naming the server itself
    "http://example.invalid/api/fs/a.md",
    "*",
  ];
  const lines = [];
  for (const target of targets) {
    lines.push(await statusLine(port, `PUT ${target} HTTP/1.1\r\nHost: x\r\nContent-Length: 2\r\n\r\nhi`));
  }
  lines.push(await statusLine(port, `GET //${host}/api/doc/ws?path=a.md HTTP/1.1\r\nHost: x\r\n${UPGRADE}\r\n`));
  assert.deepEqual(lines, Array(targets.length + 1).fill("HTTP/1.1 400 Bad Request"));
  assert.deepEqual(proxy.errors().map((e) => e.code), Array(targets.length + 1).fill("BAD_TARGET"));
  assert.deepEqual(seen, [], "nothing reached the server");
  assert.deepEqual(proxy.httpRecords(), []);
  assert.equal(proxy.putCount("a.md"), 0);
  assert.equal(hold.hits, 0);
  assert.ok(!proxy.trace().some((e) => e.event === "connection" || e.event === "forbidden"));
});

test("a request is forwarded with the target its rules matched, not the raw one", async (t) => {
  const seen = [];
  const { proxy, server } = await scriptedRig(t, (req, res) => { seen.push(req.url); res.end("ok"); });
  server.prependListener("upgrade", (req) => seen.push(req.url));
  const port = Number(new URL(proxy.url).port);
  const file = await statusLine(port, "GET /x/../api/fs/a.md?q=1 HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n");
  const page = await statusLine(port, "GET /x/../static/app.css HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n");
  const raw = net.connect(port, "127.0.0.1");
  raw.on("error", () => {});
  await once(raw, "connect");
  raw.write(`GET /x/../events?k=1 HTTP/1.1\r\nHost: x\r\n${UPGRADE}\r\n`);
  await proxy.waitFor((e) => e.event === "upgrade-passthrough");
  await once(raw, "data");
  raw.destroy();
  assert.deepEqual([file, page], ["HTTP/1.1 200 OK", "HTTP/1.1 200 OK"]);
  assert.deepEqual(seen, ["/api/fs/a.md?q=1", "/static/app.css", "/events?k=1"]);
  assert.deepEqual(proxy.httpRecords().map((r) => [r.method, r.route, r.path]), [["GET", "fs", "a.md"]]);
});

test("a request target that does not parse is refused without taking the proxy process down", async () => {
  // In a child process: an uncaught throw in a listener would end the process.
  const module = JSON.stringify(new URL("./doc-hold-proxy.mjs", import.meta.url).href);
  const script = `
    import http from "node:http";
    import net from "node:net";
    import { once } from "node:events";
    const { startDocHoldProxy } = await import(${module});
    const seen = [];
    const server = http.createServer((_req, res) => res.end("ok"));
    server.on("upgrade", (req, s) => {
      seen.push(req.url);
      s.end("HTTP/1.1 404 Not Found\\r\\nConnection: close\\r\\nContent-Length: 0\\r\\n\\r\\n");
    });
    server.listen(0, "127.0.0.1");
    await once(server, "listening");
    const proxy = await startDocHoldProxy({ targetUrl: "http://127.0.0.1:" + server.address().port });
    const port = Number(new URL(proxy.url).port);
    async function first(head) {
      const s = net.connect(port, "127.0.0.1");
      s.on("error", () => {});
      await once(s, "connect");
      s.write(head);
      const chunks = [];
      s.on("data", (c) => chunks.push(c));
      await once(s, "close");
      return Buffer.concat(chunks).toString().split("\\r\\n")[0];
    }
    const plain = await first("GET // HTTP/1.1\\r\\nHost: x\\r\\n\\r\\n");
    const ws = (target) => first("GET " + target + " HTTP/1.1\\r\\nHost: x\\r\\nConnection: Upgrade\\r\\n" +
      "Upgrade: websocket\\r\\nSec-WebSocket-Version: 13\\r\\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\\r\\n\\r\\n");
    const upgrade = await ws("//?t=x");
    // Neither raw target makes a valid upstream socket URL; a throw in the
    // upgrade listener would end the process.
    const absolute = await ws("http://example.invalid/api/doc/ws?path=a.md");
    const fragment = await ws("/api/doc/ws?path=a.md#f");
    const after = await new Promise((resolve) => http.get(proxy.url + "/static/app.css", { agent: false }, (res) => {
      res.resume();
      res.on("end", () => resolve(res.statusCode));
    }).on("error", () => resolve(null)));
    console.log(JSON.stringify({ plain, upgrade, absolute, fragment, after, seen, errors: proxy.errors().map((e) => e.code) }));
    await proxy.close();
    process.exit(0);
  `;
  const result = await new Promise((resolve) => {
    execFile(process.execPath, ["--input-type=module", "-e", script], { timeout: 15000 },
      (error, stdout) => resolve({ code: error ? (error.code ?? error.signal) : 0, stdout }));
  });
  assert.equal(result.code, 0, "the proxy process survived");
  assert.deepEqual(JSON.parse(result.stdout), {
    plain: "HTTP/1.1 400 Bad Request", upgrade: "HTTP/1.1 400 Bad Request", absolute: "HTTP/1.1 400 Bad Request",
    fragment: "HTTP/1.1 404 Not Found", after: 200, seen: ["/api/doc/ws?path=a.md"],
    errors: ["BAD_TARGET", "BAD_TARGET", "BAD_TARGET"],
  });
});

/**
 * A stand-in server that names itself in every answer: HTTP answers JSON
 * `{ server, path }` (201 for a file creation, 400 for a body that is not
 * JSON), and every socket greets with `{ server, path }` and answers each
 * message with `{ server, echo }`. It keeps every request it received, body
 * included.
 */
async function namedUpstream(name) {
  const seen = [];
  const sockets = new Set();
  const server = http.createServer(async (req, res) => {
    const chunks = [];
    for await (const chunk of req) chunks.push(chunk);
    const body = Buffer.concat(chunks).toString("utf8");
    const url = new URL(req.url, "http://127.0.0.1");
    seen.push({ method: req.method, path: url.pathname, body });
    let parsed = null;
    try { parsed = JSON.parse(body); } catch { /* Answered 400 below. */ }
    const status = req.method === "POST" && body && parsed === null ? 400
      : req.method === "POST" && url.pathname.endsWith("/api/fs") ? 201 : 200;
    res.writeHead(status, { "content-type": "application/json" });
    res.end(JSON.stringify({ server: name, path: parsed?.path ?? null }));
  });
  server.on("connection", (socket) => { sockets.add(socket); socket.on("close", () => sockets.delete(socket)); });
  const wss = new WebSocketServer({ server, perMessageDeflate: false });
  wss.on("connection", (socket, req) => {
    socket.on("error", () => {});
    socket.send(JSON.stringify({ server: name, path: new URL(req.url, "http://127.0.0.1").searchParams.get("path") }));
    socket.on("message", (data) => socket.send(JSON.stringify({ server: name, echo: data.toString() })));
  });
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  return {
    url: `http://127.0.0.1:${server.address().port}`, port: server.address().port, seen,
    async close() {
      for (const client of wss.clients) client.terminate();
      for (const socket of sockets) socket.destroy();
      await Promise.all([new Promise((r) => wss.close(r)), new Promise((r) => server.close(r))]);
    },
  };
}

/** Two named servers, `a` and `b`, and a proxy in front of `a`. */
async function twoServerRig(t, options = {}) {
  const a = await namedUpstream("a");
  const b = await namedUpstream("b");
  const proxy = await startDocHoldProxy({ targetUrl: a.url, deadlineMs: 3000, ...options });
  const clients = new Set();
  t.after(async () => {
    for (const client of clients) client.terminate();
    await proxy.close();
    await a.close();
    await b.close();
  });

  /**
   * A socket through the proxy; resolves with its greeting and a `next()` for
   * the following message, which is `{ closed: code }` once the socket closed
   * with nothing left to read.
   */
  async function dial(pathname) {
    const socket = new WebSocket(`${proxy.url.replace("http:", "ws:")}${pathname}`);
    clients.add(socket);
    socket.on("error", () => {});
    const messages = [];
    let wake = null;
    let closed = null;
    socket.on("message", (data) => { messages.push(JSON.parse(data.toString())); wake?.(); });
    socket.on("close", (code) => { closed = code; wake?.(); });
    const next = (timeoutMs = 2000) => new Promise((resolve, reject) => {
      const timer = setTimeout(() => reject(new Error(`no message on ${pathname}`)), timeoutMs);
      const check = () => {
        if (!messages.length && closed === null) return;
        clearTimeout(timer);
        wake = null;
        resolve(messages.length ? messages.shift() : { closed });
      };
      wake = check;
      check();
    });
    await once(socket, "open");
    return { socket, greeting: await next(), next };
  }

  /** One request through the proxy; resolves `{ status, json }` or `{ error }` and never rejects. */
  function send(method, path, body = undefined) {
    return new Promise((resolve) => {
      const req = http.request(new URL(path, proxy.url), {
        method, agent: false, headers: { authorization: `Bearer ${SECRET}`, "content-type": "application/json" },
      }, (res) => {
        const chunks = [];
        res.on("data", (chunk) => chunks.push(chunk));
        res.on("error", (e) => resolve({ error: e.code }));
        res.on("end", () => {
          const text = Buffer.concat(chunks).toString("utf8");
          let json = null;
          try { json = JSON.parse(text); } catch { /* Kept null. */ }
          resolve({ status: res.statusCode, json });
        });
      });
      req.on("error", (e) => resolve({ error: e.code }));
      req.end(body);
    });
  }
  const create = (body, prefix = "") => send("POST", `${prefix}/api/fs?t=${SECRET}`, typeof body === "string" ? body : JSON.stringify(body));
  const resolveConflict = (body) => send("POST", `/api/session-conflicts/resolve?t=${SECRET}`, JSON.stringify(body));
  return { a, b, proxy, dial, send, create, resolveConflict };
}

const sha256 = (text) => createHash("sha256").update(text, "utf8").digest("hex");
const CONTENT = "body that must stay out of every record: h\u00e9llo \u2713";

test("routes: a file creation and a conflict resolution, with the file route's boundary first", () => {
  const u = (s) => new URL(s, "http://127.0.0.1");
  assert.deepEqual(httpRouteOf("POST", u("/api/fs")), { route: "create", path: null });
  assert.deepEqual(httpRouteOf("POST", u("/t/x/api/fs?t=x")), { route: "create", path: null });
  assert.equal(httpRouteOf("GET", u("/api/fs")), null, "listing files is not a creation");
  assert.equal(httpRouteOf("POST", u("/api/fsx")), null);
  assert.deepEqual(httpRouteOf("POST", u("/api/fs/dir/api/fs")), { route: "fs", path: "dir/api/fs" },
    "a file named like the creation route stays a file");
  assert.deepEqual(httpRouteOf("POST", u("/t/x/api/session-conflicts/resolve")), { route: "resolve", path: null });
  assert.equal(httpRouteOf("GET", u("/api/session-conflicts/resolve")), null);
  assert.equal(httpRouteOf("POST", u("/api/session-conflicts/resolve/x")), null);
  assert.deepEqual(httpRouteOf("POST", u("/api/fs/a/api/session-conflicts/resolve")),
    { route: "fs", path: "a/api/session-conflicts/resolve" });
  assert.deepEqual(httpRouteOf("POST", u("/api/doc/sync")), { route: "sync", path: null });
});

test("retarget sends new sockets and requests to the new server; an open pair and a held request stay", async (t) => {
  const { a, b, proxy, dial, send } = await twoServerRig(t);
  const old = await dial("/t/x/api/doc/ws?path=old.md");
  assert.deepEqual(old.greeting, { server: "a", path: "old.md" });
  const hold = proxy.armHttp({ id: "held-sync", route: "sync", path: "held.md", action: "holdRequest" });
  const held = send("POST", "/api/doc/sync", JSON.stringify({ path: "held.md" }));
  await hold.waitForHeld(1);

  proxy.retarget(b.url);
  old.socket.send("after");
  assert.deepEqual(await old.next(), { server: "a", echo: "after" }, "the open pair still talks to the old server");
  assert.deepEqual((await dial("/api/doc/ws?path=new.md")).greeting, { server: "b", path: "new.md" });
  assert.deepEqual((await dial("/ws")).greeting, { server: "b", path: null }, "a passed-through socket goes to the new server");
  assert.deepEqual(await send("GET", "/index.html"), { status: 200, json: { server: "b", path: null } });
  assert.deepEqual(await send("POST", "/api/doc/sync", JSON.stringify({ path: "s.md" })), { status: 200, json: { server: "b", path: "s.md" } });
  assert.deepEqual(await send("PUT", "/api/fs/f.md", "x"), { status: 200, json: { server: "b", path: null } });
  hold.release();
  assert.deepEqual(await held, { status: 200, json: { server: "a", path: "held.md" } }, "a request in flight keeps its server");
  assert.deepEqual(a.seen.map((r) => r.path), ["/api/doc/sync"]);
  assert.deepEqual(b.seen.map((r) => r.path), ["/index.html", "/api/doc/sync", "/api/fs/f.md"]);

  const events = proxy.trace().filter((e) => e.event === "retarget");
  assert.equal(events.length, 1);
  assert.deepEqual(Object.keys(events[0]), ["seq", "t", "event", "port"]);
  assert.equal(events[0].port, b.port);
  proxy.assertClean();
});

test("retarget refuses what the proxy's own target refuses, keeps the old server, and refuses after close", async (t) => {
  const { b, proxy, send } = await twoServerRig(t);
  for (const bad of ["http://example.com:80", "http://localhost:1", "https://127.0.0.1:1", `http://127.0.0.1:1/?t=${SECRET}`,
    "http://127.0.0.1:1/x", "http://u:p@127.0.0.1:1", "http://127.0.0.1:1/#f"]) {
    assert.throws(() => proxy.retarget(bad), { code: "LOOPBACK_ORIGIN_REQUIRED" }, bad);
  }
  assert.deepEqual(await send("GET", "/index.html"), { status: 200, json: { server: "a", path: null } });
  assert.equal(proxy.trace().filter((e) => e.event === "retarget").length, 0);
  assert.ok(!JSON.stringify([proxy.trace(), proxy.errors()]).includes(SECRET));
  await proxy.close();
  assert.throws(() => proxy.retarget(b.url), { code: "PROXY_CLOSED" });
});

test("a file creation is recorded by its body's path, kind, size, hash and answer, never its content", async (t) => {
  const { a, proxy, create } = await twoServerRig(t);
  const file = { path: "notes/new.md", is_dir: false, content: CONTENT };
  assert.deepEqual(await create(file, "/t/x"), { status: 201, json: { server: "a", path: "notes/new.md" } });
  assert.deepEqual(await create({ path: "notes/dir", is_dir: true }), { status: 201, json: { server: "a", path: "notes/dir" } });
  assert.deepEqual(a.seen[0], { method: "POST", path: "/t/x/api/fs", body: JSON.stringify(file) }, "the body is forwarded unchanged");
  const records = proxy.httpRecords();
  assert.deepEqual(records.map(({ method, route, path, url, status, outcome, rule, isDir, contentBytes, contentSha256, cause }) =>
    ({ method, route, path, url, status, outcome, rule, isDir, contentBytes, contentSha256, cause })), [
    { method: "POST", route: "create", path: "notes/new.md", url: "/t/x/api/fs?t=<token>", status: 201, outcome: "forwarded",
      rule: null, isDir: false, contentBytes: Buffer.byteLength(CONTENT, "utf8"), contentSha256: sha256(CONTENT), cause: null },
    { method: "POST", route: "create", path: "notes/dir", url: "/api/fs?t=<token>", status: 201, outcome: "forwarded",
      rule: null, isDir: true, contentBytes: null, contentSha256: null, cause: null },
  ]);
  assert.equal(proxy.createCount("notes/new.md"), 1);
  assert.equal(proxy.createCount("notes/dir"), 1);
  assert.equal(proxy.createCount("other.md"), 0);
  assert.equal(proxy.putCount("notes/new.md"), 0);
  const everything = JSON.stringify([proxy.trace(), proxy.dumpTrace(), records, proxy.errors()]);
  assert.ok(!everything.includes("must stay out"), "the content leaked into a record");
  assert.ok(!everything.includes(SECRET), "a token leaked into a record");
  proxy.assertClean();
});

test("a file creation is held, answered and dropped by the path in its body", async (t) => {
  const { a, proxy, create } = await twoServerRig(t);
  const hold = proxy.armHttp({ id: "hold-create", route: "create", path: "held.md", action: "holdRequest" });
  proxy.armHttp({ id: "fake-create", route: "create", path: "fake.md", action: "respond", status: 409, json: { error: "exists" } });
  const late = proxy.armHttp({ id: "late-create", route: "create", path: "late.md", action: "holdResponse" });
  proxy.armHttp({ id: "drop-create", route: "create", path: "lost.md", action: "dropResponse" });
  const held = create({ path: "held.md", is_dir: false, content: "x" });
  await hold.waitForHeld(1);
  assert.deepEqual(await create({ path: "other.md", is_dir: false, content: "y" }), { status: 201, json: { server: "a", path: "other.md" } },
    "another path is not held");
  assert.deepEqual(a.seen.map((r) => JSON.parse(r.body).path), ["other.md"], "the held creation has not reached the server");
  assert.deepEqual(await create({ path: "fake.md", is_dir: false, content: "z" }), { status: 409, json: { error: "exists" } });
  const answer = create({ path: "late.md", is_dir: false, content: "w" });
  await late.waitForHeld(1);
  assert.equal(await settled(answer), "pending");
  const lost = await create({ path: "lost.md", is_dir: false, content: "v" });
  assert.match(lost.error ?? "", /ECONNRESET|EPIPE/);
  hold.release();
  late.release();
  assert.deepEqual(await held, { status: 201, json: { server: "a", path: "held.md" } });
  assert.deepEqual(await answer, { status: 201, json: { server: "a", path: "late.md" } });
  assert.deepEqual(a.seen.map((r) => JSON.parse(r.body).path).sort(), ["held.md", "late.md", "lost.md", "other.md"]);
  assert.deepEqual(proxy.httpRecords().map((r) => [r.path, r.status, r.outcome, r.rule]), [
    ["held.md", 201, "forwarded", "hold-create"],
    ["other.md", 201, "forwarded", null],
    ["fake.md", 409, "synthetic", "fake-create"],
    ["late.md", 201, "released", "late-create"],
    ["lost.md", 201, "dropped-response", "drop-create"],
  ]);
  proxy.assertClean();
});

test("a forbidden file creation fails assertClean, and only for its path", async (t) => {
  const { proxy, create } = await twoServerRig(t);
  proxy.forbid({ id: "no-create", route: "create", path: "x.md" });
  assert.equal((await create({ path: "y.md", is_dir: false, content: "" })).status, 201);
  assert.deepEqual(verdicts(proxy), [[], []]);
  assert.equal((await create({ path: "x.md", is_dir: false, content: "" })).status, 201);
  assert.deepEqual(verdicts(proxy), [[], ["FORBIDDEN_REQUEST"]]);
  const error = (() => { try { proxy.assertClean(); } catch (e) { return e; } })();
  assert.deepEqual(error.problems.map(({ code, rule, method, route, path }) => ({ code, rule, method, route, path })),
    [{ code: "FORBIDDEN_REQUEST", rule: "no-create", method: "POST", route: "create", path: "x.md" }]);
});

test("a creation body that is not JSON or names no path is forwarded unchanged and recorded without a path", async (t) => {
  const { a, proxy, create } = await twoServerRig(t);
  const arm = proxy.armHttp({ id: "never", route: "create", path: "x.md", action: "respond", status: 500 });
  assert.deepEqual(await create("not json {"), { status: 400, json: { server: "a", path: null } });
  assert.deepEqual(await create({ path: 7, content: "q" }), { status: 201, json: { server: "a", path: 7 } });
  assert.deepEqual(a.seen.map((r) => r.body), ["not json {", JSON.stringify({ path: 7, content: "q" })]);
  assert.deepEqual(proxy.httpRecords().map(({ route, path, status, outcome, cause }) => ({ route, path, status, outcome, cause })), [
    { route: "create", path: null, status: 400, outcome: "forwarded", cause: "parse" },
    { route: "create", path: null, status: 201, outcome: "forwarded", cause: "parse" },
  ]);
  assert.equal(arm.hits, 0);
  assert.deepEqual(proxy.errors(), []);
  assert.deepEqual(await create({ path: "x.md", is_dir: false, content: "" }), { status: 500, json: null }, "the proxy still works");
  proxy.assertClean();
});

test("a conflict resolution is recorded by its fields with every text reduced to its length", async (t) => {
  const { a, proxy, resolveConflict } = await twoServerRig(t);
  const text = "the person's own words \u00e9";
  const body = { path: "a.md", action: "overwrite", authority_version: 3, authority_epoch: "e1", text, content: CONTENT,
    disk_side: { mtime_ns: 5, name: "a.md" } };
  assert.deepEqual(await resolveConflict(body), { status: 200, json: { server: "a", path: "a.md" } });
  assert.deepEqual(await resolveConflict({ path: "b.md", action: "reload", text: null }), { status: 200, json: { server: "a", path: "b.md" } });
  assert.equal(a.seen[0].body, JSON.stringify(body), "the body is forwarded unchanged");
  const records = proxy.resolveRecords();
  assert.deepEqual(records.map(({ method, route, path, status, outcome, fields, cause }) => ({ method, route, path, status, outcome, fields, cause })), [
    { method: "POST", route: "resolve", path: "a.md", status: 200, outcome: "forwarded", cause: null, fields: {
      path: "a.md", action: "overwrite", authority_version: 3, authority_epoch: "e1",
      text: { hasText: true, textBytes: Buffer.byteLength(text, "utf8") },
      content: { hasText: true, textBytes: Buffer.byteLength(CONTENT, "utf8") },
      disk_side: { mtime_ns: 5, name: "a.md" } } },
    { method: "POST", route: "resolve", path: "b.md", status: 200, outcome: "forwarded", cause: null,
      fields: { path: "b.md", action: "reload", text: null } },
  ]);
  records[0].fields.disk_side.name = "changed";
  assert.equal(proxy.resolveRecords()[0].fields.disk_side.name, "a.md", "records are copies");
  assert.equal(proxy.httpRecords().length, 2);
  const everything = JSON.stringify([proxy.trace(), proxy.dumpTrace(), proxy.httpRecords(), records, proxy.errors()]);
  assert.ok(!everything.includes("own words") && !everything.includes("must stay out"), "a text leaked into a record");
  proxy.assertClean();
});

test("a conflict resolution is answered by the path in its body and checked against forbid", async (t) => {
  const { a, proxy, resolveConflict } = await twoServerRig(t);
  assert.throws(() => proxy.armHttp({ route: "nope", path: "a.md", action: "holdRequest" }), { code: "INVALID_HTTP_ARM" });
  assert.throws(() => proxy.forbid({ route: "nope" }), { code: "INVALID_FORBID" });
  proxy.armHttp({ id: "stale", route: "resolve", path: "a.md", action: "respond", status: 409, json: { error: "stale_resolution" } });
  proxy.forbid({ id: "no-resolve-b", route: "resolve", path: "b.md" });
  assert.deepEqual(await resolveConflict({ path: "a.md", action: "overwrite", text: "t" }), { status: 409, json: { error: "stale_resolution" } });
  assert.deepEqual(await resolveConflict({ path: "c.md", action: "reload" }), { status: 200, json: { server: "a", path: "c.md" } });
  assert.deepEqual(a.seen.map((r) => JSON.parse(r.body).path), ["c.md"], "the answered resolution never reached the server");
  assert.deepEqual(proxy.resolveRecords().map((r) => [r.path, r.status, r.outcome, r.rule]),
    [["a.md", 409, "synthetic", "stale"], ["c.md", 200, "forwarded", null]]);
  assert.deepEqual(verdicts(proxy), [[], []]);
  await resolveConflict({ path: "b.md", action: "reload" });
  assert.deepEqual(verdicts(proxy), [[], ["FORBIDDEN_REQUEST"]]);
});

test("a creation or resolution body over the bound is refused and reported, never forwarded", async (t) => {
  const { a, proxy, create, resolveConflict } = await twoServerRig(t, { maxBodyBytes: 256 });
  const big = "x".repeat(4096);
  assert.match((await create({ path: "big.md", is_dir: false, content: big })).error ?? "", /ECONNRESET|EPIPE/);
  assert.match((await resolveConflict({ path: "big.md", action: "overwrite", text: big })).error ?? "", /ECONNRESET|EPIPE/);
  assert.deepEqual(a.seen, []);
  assert.deepEqual(proxy.errors().map(({ code, method, route }) => ({ code, method, route })),
    [{ code: "BODY_LIMIT", method: "POST", route: "create" }, { code: "BODY_LIMIT", method: "POST", route: "resolve" }]);
  assert.equal(proxy.createCount("big.md"), 0);
  assert.deepEqual(proxy.resolveRecords(), []);
  assert.equal((await create({ path: "small.md", is_dir: false, content: "s" })).status, 201, "a body within the bound passes");
  assert.throws(() => proxy.assertClean(), { code: "PROXY_NOT_CLEAN" });
});

/**
 * A proxy in front of a server that answers before reading a body: `/silent`
 * paths are dropped unanswered, `/echo` answers the received body's length
 * and hash, and every other request gets 413 at once, after which the server
 * drops the connection while the body is still arriving.
 */
async function earlyAnswerRig(t, options = {}) {
  const sockets = new Set();
  const server = http.createServer((req, res) => {
    const url = new URL(req.url, "http://127.0.0.1");
    if (url.pathname.includes("silent")) { req.socket.destroy(); return; }
    if (url.pathname === "/echo") {
      const hash = createHash("sha256");
      let bytes = 0;
      req.on("data", (chunk) => { bytes += chunk.length; hash.update(chunk); });
      req.on("end", () => res.end(JSON.stringify({ bytes, sha256: hash.digest("hex") })));
      return;
    }
    res.writeHead(413, { "content-type": "text/plain", "content-length": 9, connection: "close" });
    res.end("too large", () => req.socket.destroy());
  });
  server.on("connection", (socket) => { sockets.add(socket); socket.on("error", () => {}); socket.on("close", () => sockets.delete(socket)); });
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  const proxy = await startDocHoldProxy({ targetUrl: `http://127.0.0.1:${server.address().port}`, deadlineMs: 3000, ...options });
  t.after(async () => {
    await proxy.close();
    for (const socket of sockets) socket.destroy();
    await new Promise((r) => server.close(r));
  });

  /** Stream `body` through the proxy in 256 KiB writes; resolves `{ status, body }` or `{ error }`. */
  function upload(method, path, body) {
    return new Promise((resolve) => {
      const req = http.request(new URL(path, proxy.url), { method, agent: false }, (res) => {
        const chunks = [];
        res.on("data", (chunk) => chunks.push(chunk));
        res.on("error", (e) => resolve({ error: e.code }));
        res.on("end", () => resolve({ status: res.statusCode, body: Buffer.concat(chunks).toString("utf8") }));
      });
      req.on("error", (e) => resolve({ error: e.code }));
      let at = 0;
      const pump = () => {
        while (at < body.length) {
          const slice = body.subarray(at, at + 256 * 1024);
          at += slice.length;
          if (!req.write(slice)) { req.once("drain", pump); return; }
        }
        req.end();
      };
      pump();
    });
  }
  return { proxy, upload };
}

test("a server that answers early and closes while a large body is still sent: the page gets its answer, not a 502", async (t) => {
  const { proxy, upload } = await earlyAnswerRig(t);
  const big = "x".repeat(8 * 1024 * 1024);
  const json = (fields) => Buffer.from(JSON.stringify({ path: "big.md", ...fields }));
  const answers = [
    await upload("POST", "/upload", Buffer.from(big)),
    await upload("POST", "/api/fs", json({ is_dir: false, content: big })),
    await upload("PUT", "/api/fs/big.md", Buffer.from(big)),
    await upload("POST", "/api/doc/sync", json({ text: big })),
    await upload("POST", "/api/session-conflicts/resolve", json({ action: "overwrite", text: big })),
  ];
  assert.deepEqual(answers, Array(5).fill({ status: 413, body: "too large" }), "pass-through, create, fs, sync and resolve all relay the 413");
  assert.deepEqual(proxy.httpRecords().map((r) => [r.method, r.route, r.path, r.status, r.outcome]), [
    ["POST", "create", "big.md", 413, "forwarded"],
    ["PUT", "fs", "big.md", 413, "forwarded"],
    ["POST", "sync", "big.md", 413, "forwarded"],
    ["POST", "resolve", "big.md", 413, "forwarded"],
  ]);
  await proxy.waitFor((e) => e.event === "body-write-failed" && e.route === "resolve", 1000).catch(() => {});
  assert.ok(proxy.httpRecords().every((r) => /^E[A-Z]+$/.test(r.bodyWriteCause ?? "")), "each route keeps the refused write's cause");
  assert.deepEqual(proxy.trace().filter((e) => e.event === "body-write-failed" && e.request === undefined)
    .map((e) => [e.method, e.url]), [["POST", "/upload"]], "pass-through traces its refused write");
  assert.deepEqual(proxy.errors(), [], "an answered request is no upstream error");
  proxy.assertClean();

  // Without an answer, the same socket failure is still the request's failure.
  assert.deepEqual(await upload("PUT", "/api/fs/silent.md", Buffer.from("x")), { status: 502, body: "" });
  assert.deepEqual(await upload("POST", "/silent", Buffer.from("x")), { status: 502, body: "" });
  assert.deepEqual(proxy.errors().map((e) => e.code), ["UPSTREAM_ERROR", "UPSTREAM_ERROR"]);
  assert.deepEqual(proxy.httpRecords().at(-1).status, 502);
  assert.equal(proxy.httpRecords().at(-1).outcome, "upstream-error");
});

test("a pass-through body is forwarded whole, also past the body bound, where it streams on", async (t) => {
  const { proxy, upload } = await earlyAnswerRig(t, { maxBodyBytes: 64 * 1024 });
  for (const size of [0, 1000, 64 * 1024, 3 * 1024 * 1024 + 7]) {
    const body = Buffer.alloc(size, size % 251);
    const answer = await upload("POST", "/echo", body);
    assert.equal(answer.status, 200, `a ${size}-byte body`);
    assert.deepEqual(JSON.parse(answer.body), { bytes: size, sha256: createHash("sha256").update(body).digest("hex") });
  }
  assert.deepEqual(proxy.errors(), []);
  proxy.assertClean();
});
