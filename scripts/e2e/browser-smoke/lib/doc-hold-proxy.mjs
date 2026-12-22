import http from "node:http";
import net from "node:net";
import { EventEmitter } from "node:events";
import { performance } from "node:perf_hooks";
import WebSocket, { WebSocketServer } from "ws";
import { maskTokens } from "./token-mask.mjs";

const C2S = "client->server";
const S2C = "server->client";
const DIRECTIONS = new Set([C2S, S2C]);
const FRAME_ACTIONS = new Set(["hold", "drop", "disconnect"]);
const HTTP_ACTIONS = new Set(["holdRequest", "holdResponse", "dropResponse", "respond"]);
const HTTP_ROUTES = new Set(["sync", "fs"]);
const SIDES = new Set(["client", "upstream", "both"]);
const WHENS = new Set(["before", "after"]);
const fault = (code, detail) =>
  Object.assign(new Error(detail === undefined ? code : `${code}: ${maskTokens(detail)}`), { code });
const positive = (n) => Number.isSafeInteger(n) && n > 0;
const optionalFunction = (f) => f === undefined || typeof f === "function";
const optionalString = (s) => s === undefined || typeof s === "string";

/** The workspace path a document socket names, or null when the URL is not one. */
export function docSocketPath(url) {
  return url.pathname.endsWith("/api/doc/ws") ? url.searchParams.get("path") : null;
}

/** `{ route, path }` for a document sync or a file request, else null. */
export function httpRouteOf(method, url) {
  if (method === "POST" && url.pathname.endsWith("/api/doc/sync")) return { route: "sync", path: null };
  const at = url.pathname.indexOf("/api/fs/");
  if (at < 0 || url.pathname.length === at + 8) return null;
  const raw = url.pathname.slice(at + 8);
  try {
    return { route: "fs", path: decodeURIComponent(raw) };
  } catch {
    return { route: "fs", path: raw };
  }
}

/**
 * Loopback HTTP and WebSocket relay in front of one chan server, with fault
 * rules armed per document: frames on `/api/doc/ws` (matched by the decoded
 * `path` query parameter and the direction), and `POST /api/doc/sync` and
 * `/api/fs/<path>` requests. Every other request and socket passes through.
 * The trace never holds a header and masks `t=` tokens in every string.
 */
export async function startDocHoldProxy({
  targetUrl, deadlineMs = 10000,
  maxQueueBytes = 64 * 1024 * 1024, maxQueueMessages = 4096,
  maxBodyBytes = 72 * 1024 * 1024, maxTraceEvents = 100000,
} = {}) {
  const target = new URL(targetUrl);
  if (target.protocol !== "http:" || target.hostname !== "127.0.0.1" ||
      target.username || target.password || target.search || target.hash || target.pathname !== "/") {
    throw fault("LOOPBACK_ORIGIN_REQUIRED");
  }
  if (![deadlineMs, maxQueueBytes, maxQueueMessages, maxBodyBytes, maxTraceEvents].every(positive)) {
    throw fault("INVALID_LIMIT");
  }
  const t0 = performance.now();
  const events = new EventEmitter();
  const trace = [];
  const errors = [];
  const httpLog = [];
  const forbidden = [];
  const violations = [];
  const arms = [];
  const pairs = new Set();
  const sockets = new Set();
  const perPath = new Map();
  const wss = new WebSocketServer({ noServer: true, perMessageDeflate: false });
  let seq = 0, connections = 0, armNumber = 0, traceFull = false, closed = false;

  function record(value) {
    if (traceFull) return null;
    if (trace.length >= maxTraceEvents) {
      traceFull = true;
      errors.push({ code: "TRACE_LIMIT", detail: String(maxTraceEvents) });
      return null;
    }
    const entry = { seq: ++seq, t: Number((performance.now() - t0).toFixed(3)) };
    for (const [key, item] of Object.entries(value)) {
      if (item !== undefined) entry[key] = typeof item === "string" ? maskTokens(item) : item;
    }
    trace.push(entry);
    events.emit("record", entry);
    return entry;
  }
  function proxyError(code, detail = "") {
    const entry = { code, detail: maskTokens(detail) };
    errors.push(entry);
    record({ event: "error", code, detail: entry.detail });
  }
  function watch(socket) {
    if (sockets.has(socket)) return socket;
    sockets.add(socket);
    socket.on("close", () => sockets.delete(socket));
    socket.on("error", () => {});
    return socket;
  }

  // ---- Rules ----

  function makeArm(kind, spec, fields) {
    const { id, ordinal = 1, count = 1, match, deadlineMs: armDeadline = deadlineMs } = spec;
    if (!optionalString(id) || !positive(ordinal) || !(positive(count) || count === Infinity) ||
        !optionalFunction(match) || !positive(armDeadline)) {
      throw fault("INVALID_ARM", id ?? kind);
    }
    const arm = {
      id: id ?? `${kind}-${armNumber + 1}`, kind, ...fields, ordinal, count, match,
      seen: 0, hits: 0, disabled: false, expired: false, held: [], timer: null, number: ++armNumber,
    };
    if (arms.some((other) => other.id === arm.id)) throw fault("DUPLICATE_ARM", arm.id);
    arm.timer = setTimeout(() => {
      if (closed || satisfied(arm)) return;
      arm.expired = true;
      proxyError("ARM_DEADLINE", `${arm.id} hits=${arm.hits}`);
    }, armDeadline);
    arm.timer.unref?.();
    arms.push(arm);
    record({ event: "arm", rule: arm.id, kind, action: arm.action, path: arm.path });
    return arm;
  }
  const satisfied = (arm) => (arm.count === Infinity ? arm.hits > 0 : arm.hits >= arm.count);

  /** First enabled arm accepting this event, counting it as seen and hit. */
  function claim(kind, filter, meta, payload) {
    for (const arm of arms) {
      if (arm.kind !== kind || arm.disabled || !filter(arm)) continue;
      if (arm.match) {
        let accepted;
        try {
          accepted = arm.match(payload, meta);
        } catch (error) {
          proxyError("MATCH_THREW", `${arm.id}: ${error?.message ?? error}`);
          continue;
        }
        if (!accepted) continue;
      }
      arm.seen++;
      if (arm.seen < arm.ordinal || (arm.count !== Infinity && arm.hits >= arm.count)) continue;
      arm.hits++;
      if (satisfied(arm)) clearTimeout(arm.timer);
      events.emit("hit", arm);
      return arm;
    }
    return null;
  }

  function settle(item, state) {
    if (item.state !== "held") return false;
    item.state = state;
    item.arm.held = item.arm.held.filter((other) => other !== item);
    record({ event: state === "released" ? "release" : "drop-held", rule: item.arm.id, ...item.label });
    item.settled(state);
    return true;
  }

  function handle(arm) {
    const control = {
      id: arm.id,
      get hits() { return arm.hits; },
      get heldCount() { return arm.held.length; },
      release() {
        const items = [...arm.held];
        for (const item of items) settle(item, "released");
        return items.length;
      },
      releaseOne() {
        const item = arm.held[0];
        if (!item) throw fault("NOTHING_HELD", arm.id);
        settle(item, "released");
      },
      dropHeld() {
        const items = [...arm.held];
        for (const item of items) settle(item, "dropped");
        return items.length;
      },
      disable() {
        arm.disabled = true;
        record({ event: "disable", rule: arm.id });
      },
      waitForHit(n = 1, timeoutMs = deadlineMs) {
        return waitUntil(() => arm.hits >= n, timeoutMs, `HIT_TIMEOUT ${arm.id}`);
      },
      waitForHeld(n = 1, timeoutMs = deadlineMs) {
        return waitUntil(() => arm.held.length >= n, timeoutMs, `HELD_TIMEOUT ${arm.id}`);
      },
    };
    return control;
  }

  function waitUntil(test, timeoutMs, code) {
    if (test()) return Promise.resolve();
    if (closed) return Promise.reject(fault("PROXY_CLOSED"));
    return new Promise((resolve, reject) => {
      const check = () => { if (test()) finish(null); };
      const finish = (error) => {
        clearTimeout(timer);
        events.off("record", check);
        events.off("hit", check);
        events.off("closed", onClosed);
        error ? reject(error) : resolve();
      };
      const onClosed = () => finish(fault("PROXY_CLOSED"));
      const timer = setTimeout(() => finish(fault(code)), timeoutMs);
      events.on("record", check);
      events.on("hit", check);
      events.on("closed", onClosed);
    });
  }

  // ---- Document sockets ----

  function enqueue(pair, direction, item) {
    const queue = pair.queues[direction];
    if (queue.items.length >= maxQueueMessages || queue.bytes + item.size > maxQueueBytes) {
      proxyError("QUEUE_LIMIT", `connection ${pair.ordinal} ${direction}`);
      cut(pair, "both", null);
      return;
    }
    queue.items.push(item);
    queue.bytes += item.size;
    pump(pair, direction);
  }

  function closeSocket(socket, code, reason) {
    if (!socket || socket.readyState === WebSocket.CLOSED || socket.readyState === WebSocket.CLOSING) return;
    if (socket.readyState !== WebSocket.OPEN) { socket.terminate(); return; }
    const sendable = code === 1000 || (code >= 1001 && code <= 1003) || (code >= 1007 && code <= 1014) ||
      (code >= 3000 && code <= 4999);
    if (sendable) socket.close(code, reason);
    else if (code === 1005) socket.close();
    else socket.terminate();
  }

  function cut(pair, side, item) {
    record({
      event: "disconnect", connection: pair.ordinal, path: pair.path, side,
      rule: item?.arm?.id, type: item?.type, direction: item?.direction,
    });
    if (side !== "upstream") { pair.cut.client = true; pair.client ? pair.client.terminate() : pair.socket.destroy(); }
    if (side !== "client") { pair.cut.upstream = true; pair.up.terminate(); }
  }

  function pump(pair, direction) {
    const queue = pair.queues[direction];
    while (queue.items.length) {
      const item = queue.items[0];
      if (item.state === "held") return;
      if (direction === S2C && !pair.client && !pair.cut.client) return;
      queue.items.shift();
      queue.bytes -= item.size;
      const to = direction === C2S ? pair.up : pair.client;
      const gone = direction === C2S ? pair.cut.upstream : pair.cut.client;
      if (item.close) {
        if (!gone) closeSocket(to, item.code, item.reason);
        continue;
      }
      if (item.state === "dropped" || item.action === "drop") {
        record({ event: "drop", rule: item.arm?.id, ...item.label });
        continue;
      }
      if (item.action === "disconnect" && item.arm.when === "before") { cut(pair, item.arm.side, item); continue; }
      if (gone || to?.readyState !== WebSocket.OPEN) {
        record({ event: "discard", ...item.label });
      } else {
        to.send(item.bytes, { binary: item.binary });
        record({ event: "forward", rule: item.arm?.id, ...item.label });
      }
      if (item.action === "disconnect") cut(pair, item.arm.side, item);
    }
  }

  function onFrame(pair, direction, data, binary) {
    if (closed) return;
    const bytes = Buffer.from(data);
    let type = null;
    let frame = null;
    if (!binary) {
      try {
        frame = JSON.parse(bytes.toString("utf8"));
        if (typeof frame?.type === "string") type = frame.type;
      } catch { /* Text need not be JSON. */ }
    }
    const number = ++pair.frames[direction];
    const label = { connection: pair.ordinal, path: pair.path, direction, frame: number, type };
    record({ event: "frame", ...label, length: bytes.length, binary });
    const meta = { path: pair.path, direction, type, connection: pair.ordinal, pathConnection: pair.pathOrdinal, frame: number };
    const arm = claim("frame", (rule) => rule.path === pair.path && rule.direction === direction &&
      (rule.type === undefined || rule.type === type) &&
      (rule.connection === undefined || rule.connection === pair.pathOrdinal), meta, frame);
    const item = { bytes, binary, size: bytes.length, type, direction, label, arm, action: arm?.action, state: "open" };
    if (arm?.action === "hold") {
      item.state = "held";
      item.settled = () => pump(pair, direction);
      arm.held.push(item);
      record({ event: "hold", rule: arm.id, ...label });
    }
    enqueue(pair, direction, item);
  }

  function onClose(pair, direction, code, reason) {
    const side = direction === C2S ? "client" : "upstream";
    if (pair.cut[side] || closed) return;
    record({ event: "close", connection: pair.ordinal, path: pair.path, side, code });
    enqueue(pair, direction, { close: true, code, reason: Buffer.from(reason ?? "").toString(), size: 0, state: "open" });
  }

  function connectDocument(req, socket, head, path) {
    const ordinal = ++connections;
    const pathOrdinal = (perPath.get(path) ?? 0) + 1;
    perPath.set(path, pathOrdinal);
    const headers = { ...req.headers };
    for (const name of Object.keys(headers)) {
      if (name.startsWith("sec-websocket-") || name === "connection" || name === "upgrade") delete headers[name];
    }
    const protocols = req.headers["sec-websocket-protocol"]?.split(",").map((s) => s.trim()).filter(Boolean) ?? [];
    const up = new WebSocket(`ws://${target.host}${req.url}`, protocols, {
      headers, perMessageDeflate: false, handshakeTimeout: deadlineMs,
    });
    const pair = {
      ordinal, pathOrdinal, path, up, socket, client: null,
      queues: { [C2S]: { items: [], bytes: 0 }, [S2C]: { items: [], bytes: 0 } },
      frames: { [C2S]: 0, [S2C]: 0 }, cut: { client: false, upstream: false },
    };
    pairs.add(pair);
    watch(socket);
    record({ event: "connection", connection: ordinal, path, pathConnection: pathOrdinal, url: req.url });
    up.on("unexpected-response", (_request, response) => {
      record({ event: "refused", connection: ordinal, path, status: response.statusCode });
      pair.cut.client = true;
      if (socket.writable) {
        socket.end(`HTTP/1.1 ${response.statusCode} ${response.statusMessage ?? ""}\r\n` +
          "Connection: close\r\nContent-Length: 0\r\n\r\n");
      }
      response.resume();
      up.terminate();
      pairs.delete(pair);
    });
    up.on("open", () => {
      if (closed || pair.cut.client) { up.terminate(); return; }
      wss.options.handleProtocols = () => up.protocol || false;
      wss.handleUpgrade(req, socket, head, (client) => {
        pair.client = client;
        client.on("error", () => {});
        client.on("message", (data, binary) => onFrame(pair, C2S, data, binary));
        client.on("close", (code, reason) => onClose(pair, C2S, code, reason));
        record({ event: "open", connection: ordinal, path });
        pump(pair, S2C);
      });
    });
    up.on("message", (data, binary) => onFrame(pair, S2C, data, binary));
    up.on("error", (error) => {
      if (!pair.cut.upstream && !closed) proxyError("UPSTREAM_ERROR", `connection ${ordinal}: ${error.message}`);
    });
    up.on("close", (code, reason) => {
      if (!pair.client && !pair.cut.client) socket.destroy();
      onClose(pair, S2C, code, reason);
    });
    socket.on("close", () => { if (!pair.client && up.readyState !== WebSocket.CLOSED) up.terminate(); });
  }

  // ---- HTTP ----

  function readBody(stream) {
    return new Promise((resolve, reject) => {
      const chunks = [];
      let size = 0;
      stream.on("data", (chunk) => {
        size += chunk.length;
        if (size > maxBodyBytes) { stream.destroy(); reject(fault("BODY_LIMIT")); return; }
        chunks.push(chunk);
      });
      stream.on("end", () => resolve(Buffer.concat(chunks)));
      stream.on("error", reject);
      stream.on("aborted", () => reject(fault("ABORTED")));
    });
  }

  function upstreamRequest(req, body) {
    return new Promise((resolve, reject) => {
      const up = http.request(target, { method: req.method, path: req.url, headers: req.headers }, resolve);
      up.on("socket", watch);
      up.on("error", reject);
      up.end(body);
    });
  }

  function finish(entry, status, outcome) {
    entry.status = status;
    entry.outcome = outcome;
    record({ event: "http-done", request: entry.seq, method: entry.method, route: entry.route, path: entry.path,
      status, outcome, rule: entry.rule });
  }

  async function forwardAndStream(req, res, body, entry) {
    if (res.destroyed || res.writableEnded) { finish(entry, null, "abandoned"); return; }
    let response;
    try {
      response = await upstreamRequest(req, body);
    } catch (error) {
      proxyError("UPSTREAM_ERROR", `${entry.method} ${entry.path}: ${error.message}`);
      if (!res.headersSent) { res.writeHead(502); res.end(); }
      finish(entry, 502, "upstream-error");
      return;
    }
    res.writeHead(response.statusCode, response.headers);
    response.on("error", () => res.destroy());
    response.pipe(res);
    response.on("end", () => finish(entry, response.statusCode, "forwarded"));
  }

  async function forwardBuffered(req, body, entry) {
    const response = await upstreamRequest(req, body);
    const payload = await readBody(response);
    record({ event: "upstream-answered", request: entry.seq, status: response.statusCode, rule: entry.rule });
    return { response, payload };
  }

  async function onDocRequest(req, res, url, route) {
    let body;
    try {
      body = await readBody(req);
    } catch (error) {
      proxyError(error.code ?? "REQUEST_READ", `${req.method} ${url.pathname}`);
      res.destroy();
      return;
    }
    let path = route.path;
    let parsed = null;
    if (route.route === "sync") {
      try {
        parsed = JSON.parse(body.toString("utf8"));
        if (typeof parsed?.path === "string") path = parsed.path;
      } catch { /* The server answers a body that is not JSON. */ }
    }
    const entry = { seq: httpLog.length + 1, method: req.method, route: route.route, path, url: maskTokens(req.url),
      status: null, outcome: "pending", rule: null };
    httpLog.push(entry);
    record({ event: "http", request: entry.seq, method: entry.method, route: entry.route, path, url: entry.url });
    const meta = { method: req.method, route: route.route, path, request: entry.seq, url: entry.url };
    for (const rule of forbidden) {
      if ((rule.method === undefined || rule.method === req.method) && (rule.route === undefined || rule.route === route.route) &&
          (rule.path === undefined || rule.path === path)) {
        violations.push({ rule: rule.id, request: entry.seq, method: req.method, route: route.route, path });
        record({ event: "forbidden", rule: rule.id, request: entry.seq, method: req.method, route: route.route, path });
      }
    }
    const arm = claim("http", (rule) => (rule.method === undefined || rule.method === req.method) &&
      (rule.route === undefined || rule.route === route.route) && rule.path === path, meta, parsed ?? body);
    entry.rule = arm?.id ?? null;
    const label = { request: entry.seq, method: req.method, route: route.route, path };
    if (!arm) { await forwardAndStream(req, res, body, entry); return; }
    if (arm.action === "respond") {
      const payload = arm.json === undefined ? Buffer.from(arm.body ?? "") : Buffer.from(JSON.stringify(arm.json));
      res.writeHead(arm.status, { ...(arm.json === undefined ? {} : { "content-type": "application/json" }),
        ...arm.headers, "content-length": payload.length });
      res.end(payload);
      finish(entry, arm.status, "synthetic");
      return;
    }
    if (arm.action === "holdRequest") {
      const item = { arm, label, state: "held" };
      item.settled = (state) => {
        if (state === "released") void forwardAndStream(req, res, body, entry);
        else { res.destroy(); finish(entry, null, "dropped-held"); }
      };
      arm.held.push(item);
      record({ event: "hold", rule: arm.id, ...label });
      return;
    }
    let answer;
    try {
      answer = await forwardBuffered(req, body, entry);
    } catch (error) {
      proxyError("UPSTREAM_ERROR", `${entry.method} ${entry.path}: ${error.message}`);
      if (!res.headersSent) { res.writeHead(502); res.end(); }
      finish(entry, 502, "upstream-error");
      return;
    }
    if (arm.action === "dropResponse") {
      res.destroy();
      req.socket.destroy();
      finish(entry, answer.response.statusCode, "dropped-response");
      return;
    }
    const item = { arm, label, state: "held" };
    item.settled = (state) => {
      if (state === "dropped" || res.destroyed) { res.destroy(); finish(entry, null, "dropped-held"); return; }
      const headers = { ...answer.response.headers, "content-length": answer.payload.length };
      delete headers["transfer-encoding"];
      res.writeHead(answer.response.statusCode, headers);
      res.end(answer.payload);
      finish(entry, answer.response.statusCode, "released");
    };
    arm.held.push(item);
    record({ event: "hold", rule: arm.id, ...label, status: answer.response.statusCode });
  }

  function passThrough(req, res) {
    const up = http.request(target, { method: req.method, path: req.url, headers: req.headers }, (response) => {
      res.writeHead(response.statusCode, response.headers);
      response.on("error", () => res.destroy());
      response.pipe(res);
    });
    up.on("socket", watch);
    up.on("error", () => {
      if (res.headersSent) res.destroy();
      else { res.writeHead(502); res.end(); }
    });
    res.on("close", () => { if (!res.writableFinished) up.destroy(); });
    req.pipe(up);
  }

  const server = http.createServer((req, res) => {
    if (closed) { res.destroy(); return; }
    const url = new URL(req.url, target);
    const route = httpRouteOf(req.method, url);
    if (route) void onDocRequest(req, res, url, route);
    else passThrough(req, res);
  });
  server.on("connection", watch);
  server.on("upgrade", (req, socket, head) => {
    if (closed) { socket.destroy(); return; }
    const path = docSocketPath(new URL(req.url, target));
    if (path !== null) { connectDocument(req, socket, head, path); return; }
    watch(socket);
    record({ event: "upgrade-passthrough", url: req.url });
    const up = watch(net.connect({ host: target.hostname, port: target.port || 80 }));
    up.on("connect", () => {
      up.write(`${req.method} ${req.url} HTTP/${req.httpVersion}\r\n` +
        req.rawHeaders.reduce((s, value, i) => s + value + (i % 2 ? "\r\n" : ": "), "") + "\r\n");
      up.write(head);
      up.pipe(socket);
      socket.pipe(up);
    });
    socket.on("close", () => up.destroy());
    up.on("close", () => socket.destroy());
  });
  server.listen(0, "127.0.0.1");
  await new Promise((resolve, reject) => { server.once("listening", resolve); server.once("error", reject); });

  function problems() {
    const found = [];
    for (const arm of arms) {
      if (arm.hits === 0) found.push({ code: "ARM_UNUSED", rule: arm.id, disabled: arm.disabled });
      else if (!satisfied(arm)) found.push({ code: "ARM_SHORT", rule: arm.id, hits: arm.hits, count: arm.count });
      if (arm.expired) found.push({ code: "ARM_EXPIRED", rule: arm.id });
      if (arm.held.length) found.push({ code: "HELD_UNRELEASED", rule: arm.id, held: arm.held.length });
    }
    return found;
  }

  return {
    url: `http://127.0.0.1:${server.address().port}`,

    /** Arm a rule on document socket frames; the action defaults to `hold`. */
    armFrame(spec = {}) {
      const { path, direction, type, connection, action = "hold", side = "both", when = "before" } = spec;
      if (closed) throw fault("PROXY_CLOSED");
      if (typeof path !== "string" || !DIRECTIONS.has(direction) || !optionalString(type) ||
          !(connection === undefined || positive(connection)) || !FRAME_ACTIONS.has(action) ||
          !SIDES.has(side) || !WHENS.has(when)) {
        throw fault("INVALID_FRAME_ARM", spec.id ?? path);
      }
      return handle(makeArm("frame", spec, { path, direction, type, connection, action, side, when }));
    },

    /** Arm a rule on `POST /api/doc/sync` (route "sync") or `/api/fs/<path>` (route "fs"). */
    armHttp(spec = {}) {
      const { path, method, route, action, status, json, body, headers = {} } = spec;
      if (closed) throw fault("PROXY_CLOSED");
      if (typeof path !== "string" || !optionalString(method) || !(route === undefined || HTTP_ROUTES.has(route)) ||
          !HTTP_ACTIONS.has(action) || (action === "respond" && !(Number.isSafeInteger(status) && status >= 100 && status <= 599)) ||
          !optionalString(body) || typeof headers !== "object") {
        throw fault("INVALID_HTTP_ARM", spec.id ?? path);
      }
      return handle(makeArm("http", spec, { path, method, route, action, status, json, body, headers }));
    },

    /** Record every request matching the spec as a violation `assertClean` reports. */
    forbid({ id, method, route, path } = {}) {
      if (!optionalString(id) || !optionalString(method) || !(route === undefined || HTTP_ROUTES.has(route)) ||
          !optionalString(path)) {
        throw fault("INVALID_FORBID");
      }
      const rule = { id: id ?? `forbid-${forbidden.length + 1}`, method, route, path };
      forbidden.push(rule);
      record({ event: "forbid", rule: rule.id, method, route, path });
      return rule.id;
    },

    putCount(path) { return httpLog.filter((r) => r.route === "fs" && r.method === "PUT" && r.path === path).length; },
    syncCount(path) { return httpLog.filter((r) => r.route === "sync" && r.path === path).length; },
    httpRecords() { return httpLog.map((entry) => ({ ...entry })); },
    trace() { return trace.map((entry) => ({ ...entry })); },
    dumpTrace() { return maskTokens(JSON.stringify(trace)); },
    errors() { return errors.map((entry) => ({ ...entry })); },

    /** Resolve with the first trace entry matching `predicate`. */
    waitFor(predicate, timeoutMs = deadlineMs) {
      const found = trace.find(predicate);
      if (found) return Promise.resolve({ ...found });
      let hit = null;
      return waitUntil(() => {
        hit = trace.find(predicate) ?? null;
        return hit !== null;
      }, timeoutMs, "RECORD_TIMEOUT").then(() => ({ ...hit }));
    },

    /** Throw unless every arm fired its full count in time and holds nothing. */
    verifyArms() {
      const found = problems();
      if (found.length) {
        throw Object.assign(fault("ARMS_NOT_CLEAN", JSON.stringify(found)), { problems: found });
      }
      return arms.map((arm) => ({ id: arm.id, hits: arm.hits }));
    },

    /** Throw on any arm problem, proxy error or forbidden request. */
    assertClean() {
      const found = [
        ...problems(),
        ...errors.map((entry) => ({ code: entry.code, detail: entry.detail })),
        ...violations.map((entry) => ({ code: "FORBIDDEN_REQUEST", ...entry })),
      ];
      if (found.length) {
        throw Object.assign(fault("PROXY_NOT_CLEAN", JSON.stringify(found)), { problems: found });
      }
    },

    async close() {
      if (closed) return;
      closed = true;
      for (const arm of arms) clearTimeout(arm.timer);
      events.emit("closed");
      const ended = [];
      for (const pair of pairs) {
        for (const socket of [pair.client, pair.up]) {
          if (!socket || socket.readyState === WebSocket.CLOSED) continue;
          ended.push(new Promise((resolve) => socket.once("close", resolve)));
          socket.terminate();
        }
        pair.socket.destroy();
      }
      for (const socket of sockets) socket.destroy();
      await Promise.all([
        new Promise((resolve) => server.close(resolve)),
        new Promise((resolve) => wss.close(resolve)),
        ...ended,
      ]);
    },
  };
}
