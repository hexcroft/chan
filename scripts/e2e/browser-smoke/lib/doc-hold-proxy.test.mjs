import assert from "node:assert/strict";
import { once } from "node:events";
import http from "node:http";
import net from "node:net";
import test from "node:test";
import WebSocket, { WebSocketServer } from "ws";
import { docSocketPath, httpRouteOf, startDocHoldProxy } from "./doc-hold-proxy.mjs";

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
