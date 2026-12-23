import { createHash } from "node:crypto";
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
const HTTP_ROUTES = new Set(["sync", "fs", "create", "resolve"]);
const SIDES = new Set(["client", "upstream", "both"]);
// The end each direction's frames come from, and the direction each end sends.
const SOURCE = { [C2S]: "client", [S2C]: "upstream" };
const SENDS = { client: C2S, upstream: S2C };
const WHENS = new Set(["before", "after"]);
// Query parameters whose values a report may show. `t` is the session token;
// every other parameter is reduced to a placeholder, name included.
const SHOWN_QUERY = new Set(["path", "w"]);
const TOKEN_QUERY = new Set(["t"]);
const fault = (code, detail) =>
  Object.assign(new Error(detail === undefined ? code : `${code}: ${maskTokens(detail)}`), { code });
const positive = (n) => Number.isSafeInteger(n) && n > 0;
const optionalFunction = (f) => f === undefined || typeof f === "function";
const optionalString = (s) => s === undefined || typeof s === "string";
// An error's own code when it is a plain identifier (an errno name or one of
// this module's codes). Messages are never copied: they can carry anything.
const causeOf = (error) =>
  (typeof error?.code === "string" && /^[A-Z][A-Z0-9_]{0,63}$/.test(error.code) ? error.code : "UNKNOWN");

// The path and query a request is forwarded with: the target the rules were
// matched against, never the raw one.
const originForm = (url) => url.pathname + url.search;

/** The workspace path a document socket names, or null when the URL is not one. */
export function docSocketPath(url) {
  return url.pathname.endsWith("/api/doc/ws") ? url.searchParams.get("path") : null;
}

/**
 * `{ route, path }` for a document sync, a file request, a file creation
 * (`POST /api/fs`) or a session conflict resolution, else null. The last
 * three name their path in the JSON body, so `path` is null here. The file
 * route's boundary is resolved first, so a file whose name ends in
 * `/api/doc/sync` or `/api/fs` stays a file.
 */
export function httpRouteOf(method, url) {
  const at = url.pathname.indexOf("/api/fs/");
  if (at >= 0) {
    const raw = url.pathname.slice(at + 8);
    if (!raw) return null;
    try {
      return { route: "fs", path: decodeURIComponent(raw) };
    } catch {
      return { route: "fs", path: raw };
    }
  }
  if (method !== "POST") return null;
  if (url.pathname.endsWith("/api/doc/sync")) return { route: "sync", path: null };
  if (url.pathname.endsWith("/api/fs")) return { route: "create", path: null };
  if (url.pathname.endsWith("/api/session-conflicts/resolve")) return { route: "resolve", path: null };
  return null;
}

/** The upstream origin a proxy may forward to: plain HTTP on 127.0.0.1, nothing after the origin. */
function loopbackTarget(targetUrl) {
  const target = new URL(targetUrl);
  if (target.protocol !== "http:" || target.hostname !== "127.0.0.1" ||
      target.username || target.password || target.search || target.hash || target.pathname !== "/") {
    throw fault("LOOPBACK_ORIGIN_REQUIRED");
  }
  return target;
}

/** A JSON value with every string passed through `maskTokens`; own keys only, `__proto__` kept as data. */
function maskDeep(value) {
  if (typeof value === "string") return maskTokens(value);
  if (Array.isArray(value)) return value.map(maskDeep);
  if (value !== null && typeof value === "object") {
    return Object.fromEntries(Object.entries(value).map(([key, item]) => [key, maskDeep(item)]));
  }
  return value;
}
const isObject = (value) => value !== null && typeof value === "object" && !Array.isArray(value);
const utf8Bytes = (text) => Buffer.byteLength(text, "utf8");

/**
 * What a file creation's record holds of its body: never the content, only
 * its UTF-8 length and SHA-256. `cause` is "parse" when the body is not JSON
 * or names no string path.
 */
function createSummary(parsed, named) {
  const content = isObject(parsed) && typeof parsed.content === "string" ? parsed.content : null;
  return {
    isDir: isObject(parsed) && typeof parsed.is_dir === "boolean" ? parsed.is_dir : null,
    contentBytes: content === null ? null : utf8Bytes(content),
    contentSha256: content === null ? null : createHash("sha256").update(content, "utf8").digest("hex"),
    cause: named ? null : "parse",
  };
}

/**
 * What a conflict resolution's record holds of its body: its top-level
 * fields, except that a string `text` or `content` is reduced to its UTF-8
 * length.
 */
function resolveSummary(parsed, named) {
  const fields = isObject(parsed)
    ? Object.fromEntries(Object.entries(parsed).map(([key, value]) => [key,
      (key === "text" || key === "content") && typeof value === "string"
        ? { hasText: true, textBytes: utf8Bytes(value) }
        : maskDeep(value)]))
    : null;
  return { fields, cause: named ? null : "parse" };
}

/**
 * A request target as reports may hold it: the path, the `path` and `w`
 * query values, `t=<token>` for every token parameter however its name is
 * spelled, and `<redacted>` for any other parameter.
 */
export function reportUrl(raw) {
  let url;
  try {
    url = new URL(raw, "http://127.0.0.1");
  } catch {
    return "<unparsed>";
  }
  const parts = [];
  for (const [name, value] of url.searchParams) {
    if (SHOWN_QUERY.has(name)) parts.push(`${name}=${encodeURIComponent(value)}`);
    else if (TOKEN_QUERY.has(name)) parts.push(`${name}=<token>`);
    else parts.push("<redacted>");
  }
  return maskTokens(url.pathname) + (parts.length ? `?${parts.join("&")}` : "");
}

/**
 * Loopback HTTP and WebSocket relay in front of one chan server, with fault
 * rules armed per document: frames on `/api/doc/ws` (matched by the decoded
 * `path` query parameter and the direction), and `POST /api/doc/sync`,
 * `/api/fs/<path>`, `POST /api/fs` and `POST /api/session-conflicts/resolve`
 * requests (the last two matched by their JSON body's `path`). Every other
 * request and socket passes through. `retarget` moves later connections and
 * requests to another loopback server, such as a restarted one.
 *
 * A rule's action counts only once it has taken effect: a frame is forwarded
 * when its write completed, a disconnect after forwarding fires only then, and
 * a response hold or drop only once the server answered. A disconnect cuts at
 * a frame boundary: frames a cut end sent after the cut are discarded, and
 * those it sent before stay deliverable. A rule on that end's own frames cuts
 * right after its frame; any other cut, after everything the end had sent.
 * A held frame that is released and then not delivered fails its rule.
 * Held frames and held HTTP bodies count against the queue
 * bounds. The trace never holds a header or an error message, and reduces
 * every URL with `reportUrl`.
 */
export async function startDocHoldProxy({
  targetUrl, deadlineMs = 10000,
  maxQueueBytes = 64 * 1024 * 1024, maxQueueMessages = 4096,
  maxBodyBytes = 72 * 1024 * 1024, maxTraceEvents = 100000,
} = {}) {
  // Read once per request or socket, when it arrives: whatever is open or
  // in flight keeps the upstream it started on.
  let target = loopbackTarget(targetUrl);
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
  const heldHttp = new Set();
  const perPath = new Map();
  // A private pool, so no upstream socket is shared with requests made
  // outside the proxy and close() destroys only sockets the proxy opened.
  const agent = new http.Agent({ keepAlive: false });
  const wss = new WebSocketServer({ noServer: true, perMessageDeflate: false });
  let seq = 0, connections = 0, armNumber = 0, traceFull = false, closed = false, heldHttpBytes = 0;

  function record(value) {
    if (traceFull) return null;
    if (trace.length >= maxTraceEvents) {
      traceFull = true;
      errors.push({ code: "TRACE_LIMIT", limit: maxTraceEvents, detail: String(maxTraceEvents) });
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
  /** Record a failure from structured fields only; `detail` joins their values. */
  function proxyError(code, meta = {}) {
    const entry = { code };
    for (const [key, value] of Object.entries(meta)) {
      if (value !== undefined && value !== null) entry[key] = typeof value === "string" ? maskTokens(value) : value;
    }
    entry.detail = Object.entries(entry).filter(([key]) => key !== "code").map(([, value]) => value).join(" ");
    errors.push(entry);
    record({ event: "error", ...entry });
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
      seen: 0, hits: 0, pending: 0, done: 0, failed: 0, failures: new Set(), abandoned: 0,
      disabled: false, expired: false, held: [], timer: null, number: ++armNumber,
    };
    if (arms.some((other) => other.id === arm.id)) throw fault("DUPLICATE_ARM", arm.id);
    arm.timer = setTimeout(() => {
      if (closed || resolved(arm)) return;
      arm.expired = true;
      proxyError("ARM_DEADLINE", { rule: arm.id, hits: arm.hits, done: arm.done });
    }, armDeadline);
    arm.timer.unref?.();
    arms.push(arm);
    record({ event: "arm", rule: arm.id, kind, action: arm.action, path: arm.path });
    return arm;
  }
  const wanted = (arm, n) => (arm.count === Infinity ? n > 0 : n >= arm.count);
  /** Every claimed action has taken effect or failed, and enough were claimed. */
  const resolved = (arm) => arm.pending === 0 && wanted(arm, arm.done + arm.failed);

  /**
   * First enabled arm accepting this event. The slot is reserved here, so
   * ordinal and count hold, and stays pending until the action takes effect
   * (`complete`) or cannot (`failAction`).
   */
  function claim(kind, filter, meta, payload) {
    for (const arm of arms) {
      if (arm.kind !== kind || arm.disabled || !filter(arm)) continue;
      if (arm.match) {
        let accepted;
        try {
          accepted = arm.match(payload, meta);
        } catch {
          proxyError("MATCH_THREW", { rule: arm.id });
          continue;
        }
        if (!accepted) continue;
      }
      arm.seen++;
      if (arm.seen < arm.ordinal || (arm.count !== Infinity && arm.hits >= arm.count)) continue;
      arm.hits++;
      arm.pending++;
      events.emit("hit", arm);
      return arm;
    }
    return null;
  }
  function complete(arm) {
    arm.pending--;
    arm.done++;
    if (resolved(arm)) clearTimeout(arm.timer);
    events.emit("hit", arm);
  }
  function failAction(arm, reason, label = {}) {
    arm.pending--;
    arm.failed++;
    arm.failures.add(reason);
    record({ event: "action-failed", rule: arm.id, reason, ...label });
    if (resolved(arm)) clearTimeout(arm.timer);
    events.emit("hit", arm);
  }

  /**
   * A frame that will not be delivered fails the action it carries, or the
   * hold it was released from: that hold took effect, but the release the
   * test asked for delivered nothing.
   */
  function undelivered(item, reason) {
    if (!item.arm) return;
    if (item.action !== "hold") { failAction(item.arm, reason, item.label); return; }
    if (item.state !== "released") return;
    item.arm.failed++;
    item.arm.failures.add(reason);
    record({ event: "action-failed", rule: item.arm.id, reason, ...item.label });
  }

  function unhold(item, state) {
    item.state = state;
    item.arm.held = item.arm.held.filter((other) => other !== item);
    if (item.http) {
      heldHttp.delete(item);
      heldHttpBytes -= item.size;
    }
  }
  function settle(item, state) {
    if (item.state !== "held") return false;
    unhold(item, state);
    record({ event: state === "released" ? "release" : "drop-held", rule: item.arm.id, ...item.label });
    const settled = item.settled;
    item.settled = null;
    settled(state);
    return true;
  }
  /** Retire a held item whose connection is gone; it still counts as unreleased. */
  function abandon(item) {
    if (item.state !== "held") return;
    unhold(item, "abandoned");
    item.arm.abandoned++;
    item.settled = null;
    item.bytes = null;
    record({ event: "abandon-held", rule: item.arm.id, ...item.label });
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

  /** Whether a frame of `size` bytes fits the direction's queue, counting the write in flight. */
  function admit(pair, direction, size) {
    const queue = pair.queues[direction];
    const messages = queue.items.length + (queue.sending ? 1 : 0);
    if (messages < maxQueueMessages && queue.bytes + size <= maxQueueBytes) return true;
    proxyError("QUEUE_LIMIT", { connection: pair.ordinal, direction });
    cut(pair, "both", null);
    return false;
  }

  function enqueue(pair, direction, item) {
    const queue = pair.queues[direction];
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
    for (const end of ["client", "upstream"]) {
      if (side !== "both" && side !== end) continue;
      pair.cutAt[end] ??= item?.direction === SENDS[end] ? item.label.frame : pair.frames[SENDS[end]];
    }
    if (side !== "upstream") { pair.cut.client = true; pair.client ? pair.client.terminate() : pair.socket.destroy(); }
    if (side !== "client") { pair.cut.upstream = true; pair.up.terminate(); }
  }

  function live(pair, side) {
    if (side === "client") {
      return !pair.cut.client && (pair.client ? pair.client.readyState === WebSocket.OPEN : !pair.socket.destroyed);
    }
    return !pair.cut.upstream && (pair.up.readyState === WebSocket.OPEN || pair.up.readyState === WebSocket.CONNECTING);
  }

  /** Apply a disconnect action, failing it when no side it names is still connected. */
  function applyCut(pair, item) {
    const { side } = item.arm;
    const any = side === "both" ? live(pair, "client") || live(pair, "upstream") : live(pair, side);
    if (!any) { failAction(item.arm, "CUT_TARGET_GONE", item.label); return; }
    cut(pair, side, item);
    complete(item.arm);
  }

  /**
   * Deliver one direction's queue in order, one write at a time: the next
   * frame leaves only after the previous write completed, and its bytes stay
   * counted against the queue until then.
   */
  function pump(pair, direction) {
    const queue = pair.queues[direction];
    while (queue.items.length && !queue.sending) {
      const item = queue.items[0];
      if (item.state === "held") return;
      if (direction === S2C && !pair.client && !pair.cut.client) return;
      queue.items.shift();
      queue.bytes -= item.size;
      const to = direction === C2S ? pair.up : pair.client;
      const gone = direction === C2S ? pair.cut.upstream : pair.cut.client;
      const source = SOURCE[direction];
      const sourceCut = pair.cut[source] && (pair.cutAt[source] === null || item.label.frame > pair.cutAt[source]);
      if (item.close) {
        if (!gone) closeSocket(to, item.code, item.reason);
        continue;
      }
      if (sourceCut) {
        // The stream from a cut source ends at the cut; nothing it sent later passes.
        record({ event: "discard", reason: "source-cut", ...item.label });
        undelivered(item, "SOURCE_CUT");
        continue;
      }
      if (item.state === "dropped" || item.action === "drop") {
        record({ event: "drop", rule: item.arm?.id, ...item.label });
        if (item.arm && item.action !== "hold") complete(item.arm);
        continue;
      }
      if (item.action === "disconnect" && item.arm.when === "before") { applyCut(pair, item); continue; }
      if (gone || to?.readyState !== WebSocket.OPEN) {
        record({ event: "discard", reason: "destination-gone", ...item.label });
        undelivered(item, "DESTINATION_GONE");
        continue;
      }
      queue.sending = true;
      queue.bytes += item.size;
      to.send(item.bytes, { binary: item.binary }, (error) => {
        queue.sending = false;
        if (!pair.retired) queue.bytes -= item.size;
        item.bytes = null;
        if (error) {
          record({ event: "discard", reason: "send-failed", ...item.label });
          undelivered(item, "SEND_FAILED");
        } else {
          record({ event: "forward", rule: item.arm?.id, ...item.label });
          if (item.action === "disconnect") applyCut(pair, item);
        }
        pump(pair, direction);
      });
    }
  }

  function onFrame(pair, direction, data, binary) {
    if (closed || pair.retired) return;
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
    if (!admit(pair, direction, bytes.length)) return;
    const meta = { path: pair.path, direction, type, connection: pair.ordinal, pathConnection: pair.pathOrdinal, frame: number };
    const arm = claim("frame", (rule) => rule.path === pair.path && rule.direction === direction &&
      (rule.type === undefined || rule.type === type) &&
      (rule.connection === undefined || rule.connection === pair.pathOrdinal), meta, frame);
    const item = { bytes, binary, size: bytes.length, type, direction, label, arm, action: arm?.action, state: "open" };
    if (arm?.action === "hold") {
      item.state = "held";
      item.settled = () => pump(pair, direction);
      arm.held.push(item);
      complete(arm);
      record({ event: "hold", rule: arm.id, ...label });
    }
    enqueue(pair, direction, item);
  }

  function onClose(pair, direction, code, reason) {
    const side = direction === C2S ? "client" : "upstream";
    if (pair.cut[side] || closed || pair.retired) return;
    record({ event: "close", connection: pair.ordinal, path: pair.path, side, code });
    enqueue(pair, direction, { close: true, code, reason: Buffer.from(reason ?? "").toString(), size: 0, state: "open" });
  }

  /**
   * Once both ends are gone nothing queued can be delivered: release every
   * payload, count held frames as abandoned and fail actions still queued.
   */
  function retire(pair) {
    if (pair.retired) return;
    pair.retired = true;
    pairs.delete(pair);
    for (const queue of Object.values(pair.queues)) {
      for (const item of queue.items) {
        if (item.state === "held") abandon(item);
        else undelivered(item, "CONNECTION_CLOSED");
        item.bytes = null;
      }
      queue.items = [];
      queue.bytes = 0;
    }
    record({ event: "retire", connection: pair.ordinal, path: pair.path });
  }
  function ended(pair, side) {
    pair.ended[side] = true;
    if (pair.ended.client && pair.ended.upstream) retire(pair);
  }

  function connectDocument(req, socket, head, url, path) {
    const ordinal = ++connections;
    const pathOrdinal = (perPath.get(path) ?? 0) + 1;
    perPath.set(path, pathOrdinal);
    const headers = { ...req.headers };
    for (const name of Object.keys(headers)) {
      if (name.startsWith("sec-websocket-") || name === "connection" || name === "upgrade") delete headers[name];
    }
    const protocols = req.headers["sec-websocket-protocol"]?.split(",").map((s) => s.trim()).filter(Boolean) ?? [];
    const up = new WebSocket(`ws://${url.host}${originForm(url)}`, protocols, {
      headers, perMessageDeflate: false, handshakeTimeout: deadlineMs,
    });
    const pair = {
      ordinal, pathOrdinal, path, up, socket, client: null, retired: false,
      queues: { [C2S]: { items: [], bytes: 0, sending: false }, [S2C]: { items: [], bytes: 0, sending: false } },
      frames: { [C2S]: 0, [S2C]: 0 }, cut: { client: false, upstream: false },
      cutAt: { client: null, upstream: null }, ended: { client: false, upstream: false },
    };
    pairs.add(pair);
    watch(socket);
    record({ event: "connection", connection: ordinal, path, pathConnection: pathOrdinal, url: reportUrl(req.url) });
    up.on("unexpected-response", (_request, response) => {
      record({ event: "refused", connection: ordinal, path, status: response.statusCode });
      // The refusal is the outcome; terminating the handshake below is cleanup, not an upstream error.
      pair.cut.client = true;
      pair.cut.upstream = true;
      if (socket.writable) {
        socket.end(`HTTP/1.1 ${response.statusCode} ${response.statusMessage ?? ""}\r\n` +
          "Connection: close\r\nContent-Length: 0\r\n\r\n");
      }
      response.resume();
      up.terminate();
      retire(pair);
    });
    up.on("open", () => {
      if (closed || pair.cut.client) { up.terminate(); return; }
      wss.options.handleProtocols = () => up.protocol || false;
      wss.handleUpgrade(req, socket, head, (client) => {
        pair.client = client;
        client.on("error", () => {});
        client.on("message", (data, binary) => onFrame(pair, C2S, data, binary));
        client.on("close", (code, reason) => {
          onClose(pair, C2S, code, reason);
          ended(pair, "client");
        });
        record({ event: "open", connection: ordinal, path });
        pump(pair, S2C);
      });
    });
    up.on("message", (data, binary) => onFrame(pair, S2C, data, binary));
    up.on("error", (error) => {
      if (!pair.cut.upstream && !closed) proxyError("UPSTREAM_ERROR", { connection: ordinal, cause: causeOf(error) });
    });
    up.on("close", (code, reason) => {
      if (!pair.client && !pair.cut.client) socket.destroy();
      onClose(pair, S2C, code, reason);
      ended(pair, "upstream");
    });
    socket.on("close", () => {
      if (pair.client) return;
      if (up.readyState !== WebSocket.CLOSED) up.terminate();
      ended(pair, "client");
    });
  }

  // ---- HTTP ----

  /** The whole body, or a rejection with `abortCode` when the stream ends early. */
  function readBody(stream, abortCode) {
    return new Promise((resolve, reject) => {
      const chunks = [];
      let size = 0;
      stream.on("data", (chunk) => {
        size += chunk.length;
        if (size > maxBodyBytes) { reject(fault("BODY_LIMIT")); stream.destroy(); return; }
        chunks.push(chunk);
      });
      stream.on("end", () => resolve(Buffer.concat(chunks)));
      stream.on("error", () => reject(fault(abortCode)));
      stream.on("close", () => { if (!stream.complete) reject(fault(abortCode)); });
    });
  }

  /**
   * An upstream socket error after its answer arrived, such as a body write
   * refused by a server that answered early and closed: the answer stands
   * (its own end decides whether it was whole), and the cause is kept.
   */
  function bodyWriteFailed(meta, error, entry = null) {
    if (closed) return;
    const cause = causeOf(error);
    if (entry) {
      if (entry.bodyWriteCause) return;
      entry.bodyWriteCause = cause;
    }
    record({ event: "body-write-failed", ...meta, cause });
  }

  /**
   * Send one buffered request upstream and resolve with its answer. A socket
   * error is the request's failure only when no answer arrived before the
   * request closed.
   */
  function upstreamRequest(req, url, body, entry) {
    return new Promise((resolve, reject) => {
      let answered = false;
      let failure = null;
      const up = http.request(new URL(url.origin), { method: req.method, path: originForm(url), headers: req.headers, agent }, (response) => {
        answered = true;
        resolve(response);
      });
      entry.upstream = up;
      up.on("socket", watch);
      up.on("error", (error) => {
        if (answered) bodyWriteFailed(requestMeta(entry), error, entry);
        else failure ??= error;
      });
      up.on("close", () => { if (!answered) reject(failure ?? fault("UPSTREAM_CLOSED")); });
      up.end(body);
    });
  }

  /** Close the record once; later outcomes (a cancel racing an answer) are ignored. */
  function finish(entry, status, outcome) {
    if (entry.done) return;
    entry.done = true;
    entry.status = status;
    entry.outcome = outcome;
    entry.upstream = null;
    record({ event: "http-done", request: entry.seq, method: entry.method, route: entry.route, path: entry.path,
      status, outcome, rule: entry.rule });
  }
  const requestMeta = (entry) => ({ request: entry.seq, method: entry.method, route: entry.route, path: entry.path });

  /** The upstream failed before a whole answer arrived. */
  function upstreamFailed(entry, res, error) {
    if (entry.done) return;
    if (closed) { finish(entry, null, "proxy-closed"); return; }
    proxyError("UPSTREAM_ERROR", { ...requestMeta(entry), cause: causeOf(error) });
    if (entry.pendingArm) { failAction(entry.pendingArm, "UPSTREAM_ERROR", entry.label); entry.pendingArm = null; }
    finish(entry, 502, "upstream-error");
    if (!res.headersSent) { res.writeHead(502); res.end(); } else res.destroy();
  }

  async function forwardAndStream(req, url, res, body, entry) {
    if (entry.done) return;
    let response;
    try {
      response = await upstreamRequest(req, url, body, entry);
    } catch (error) {
      upstreamFailed(entry, res, error);
      return;
    }
    if (entry.done) { response.destroy(); return; }
    res.writeHead(response.statusCode, response.headers);
    response.on("error", () => {});
    response.on("end", () => finish(entry, response.statusCode, "forwarded"));
    response.on("close", () => {
      if (entry.done || response.complete) return;
      if (closed) { finish(entry, response.statusCode, "proxy-closed"); return; }
      proxyError("UPSTREAM_TRUNCATED", requestMeta(entry));
      finish(entry, response.statusCode, "upstream-truncated");
      res.destroy();
    });
    response.pipe(res);
  }

  async function forwardBuffered(req, url, body, entry) {
    const response = await upstreamRequest(req, url, body, entry);
    const payload = await readBody(response, "UPSTREAM_TRUNCATED");
    record({ event: "upstream-answered", request: entry.seq, status: response.statusCode, rule: entry.rule });
    return { response, payload };
  }

  /** Retain a held HTTP item within the shared queue bounds, or fail its action closed. */
  function holdHttp(entry, res, arm, size, settled, extra = {}) {
    if (heldHttp.size + 1 > maxQueueMessages || heldHttpBytes + size > maxQueueBytes) {
      proxyError("QUEUE_LIMIT", { ...requestMeta(entry), rule: arm.id });
      failAction(arm, "QUEUE_LIMIT", entry.label);
      entry.pendingArm = null;
      finish(entry, null, "queue-limit");
      res.destroy();
      return;
    }
    const item = { arm, label: entry.label, state: "held", http: true, size, settled };
    heldHttp.add(item);
    heldHttpBytes += size;
    arm.held.push(item);
    entry.heldItem = item;
    entry.pendingArm = null;
    complete(arm);
    record({ event: "hold", rule: arm.id, ...entry.label, ...extra });
  }

  /** Open a document request's public record and check it against every `forbid` rule. */
  function openEntry(req, route, path, summary = {}) {
    const entry = { seq: httpLog.length + 1, method: req.method, route: route.route, path, url: reportUrl(req.url),
      status: null, outcome: "pending", rule: null, ...summary };
    // Bookkeeping kept off the public record.
    Object.defineProperties(entry, Object.fromEntries(
      ["done", "upstream", "pendingArm", "heldItem", "label"].map((key) => [key, { writable: true, enumerable: false, value: null }])));
    entry.done = false;
    entry.label = { request: entry.seq, method: req.method, route: route.route, path };
    httpLog.push(entry);
    record({ event: "http", request: entry.seq, method: entry.method, route: entry.route, path, url: entry.url });
    for (const rule of forbidden) {
      if ((rule.method === undefined || rule.method === req.method) && (rule.route === undefined || rule.route === route.route) &&
          (rule.path === undefined || rule.path === path)) {
        violations.push({ rule: rule.id, request: entry.seq, method: req.method, route: route.route, path });
        record({ event: "forbidden", rule: rule.id, request: entry.seq, method: req.method, route: route.route, path });
      }
    }
    return entry;
  }

  async function onDocRequest(req, res, url, route) {
    // A file request names its path in the URL, so it is recorded and checked
    // before its body arrives: an upload cut short still counts.
    let entry = route.route === "fs" ? openEntry(req, route, route.path) : null;
    let body;
    try {
      body = await readBody(req, "ABORTED");
    } catch (error) {
      if (error.code === "BODY_LIMIT") proxyError("BODY_LIMIT", { request: entry?.seq, method: req.method, route: route.route });
      else record({ event: "http-aborted", request: entry?.seq, method: req.method, route: route.route });
      if (entry) finish(entry, null, error.code === "BODY_LIMIT" ? "body-limit" : closed ? "proxy-closed" : "client-cancelled");
      res.destroy();
      return;
    }
    let path = route.path;
    let parsed = null;
    if (route.route !== "fs") {
      try {
        parsed = JSON.parse(body.toString("utf8"));
        if (typeof parsed?.path === "string") path = parsed.path;
      } catch { /* The server answers a body that is not JSON. */ }
    }
    const named = typeof path === "string";
    const summary = route.route === "create" ? createSummary(parsed, named)
      : route.route === "resolve" ? resolveSummary(parsed, named) : {};
    entry ??= openEntry(req, route, path, summary);
    res.on("close", () => {
      if (entry.done || res.writableFinished) return;
      entry.upstream?.destroy();
      if (entry.heldItem) abandon(entry.heldItem);
      if (entry.pendingArm) {
        failAction(entry.pendingArm, closed ? "PROXY_CLOSED" : "CLIENT_GONE", entry.label);
        entry.pendingArm = null;
      }
      finish(entry, null, closed ? "proxy-closed" : "client-cancelled");
    });
    const meta = { method: req.method, route: route.route, path, request: entry.seq, url: entry.url };
    const arm = claim("http", (rule) => (rule.method === undefined || rule.method === req.method) &&
      (rule.route === undefined || rule.route === route.route) && rule.path === path, meta, parsed ?? body);
    entry.rule = arm?.id ?? null;
    if (!arm) { await forwardAndStream(req, url, res, body, entry); return; }
    entry.pendingArm = arm;
    if (arm.action === "respond") {
      const payload = arm.json === undefined ? Buffer.from(arm.body ?? "") : Buffer.from(JSON.stringify(arm.json));
      entry.pendingArm = null;
      complete(arm);
      finish(entry, arm.status, "synthetic");
      res.writeHead(arm.status, { ...(arm.json === undefined ? {} : { "content-type": "application/json" }),
        ...arm.headers, "content-length": payload.length });
      res.end(payload);
      return;
    }
    if (arm.action === "holdRequest") {
      holdHttp(entry, res, arm, body.length, (state) => {
        entry.heldItem = null;
        if (state === "released") void forwardAndStream(req, url, res, body, entry);
        else { finish(entry, null, "dropped-held"); res.destroy(); }
      });
      return;
    }
    let answer;
    try {
      answer = await forwardBuffered(req, url, body, entry);
    } catch (error) {
      upstreamFailed(entry, res, error);
      return;
    }
    if (entry.done) return;
    const status = answer.response.statusCode;
    if (arm.action === "dropResponse") {
      entry.pendingArm = null;
      complete(arm);
      finish(entry, status, "dropped-response");
      res.destroy();
      req.socket.destroy();
      return;
    }
    holdHttp(entry, res, arm, answer.payload.length, (state) => {
      entry.heldItem = null;
      if (state === "dropped") { finish(entry, null, "dropped-held"); res.destroy(); return; }
      const headers = { ...answer.response.headers, "content-length": answer.payload.length };
      delete headers["transfer-encoding"];
      finish(entry, status, "released");
      res.writeHead(status, headers);
      res.end(answer.payload);
    }, { status });
  }

  /**
   * Forward a request body whole once it has arrived, so the upstream gets it
   * in one write. Streamed chunk by chunk, a write can meet a server that
   * answered early and closed, and the failed write takes the unread answer
   * down with the socket. A body over `maxBodyBytes` streams on from there.
   */
  function sendBody(req, up) {
    let chunks = [];
    let size = 0;
    const onEnd = () => up.end(chunks.length ? Buffer.concat(chunks) : undefined);
    const onData = (chunk) => {
      size += chunk.length;
      chunks.push(chunk);
      if (size <= maxBodyBytes) return;
      req.off("data", onData);
      req.off("end", onEnd);
      for (const part of chunks) up.write(part);
      chunks = null;
      req.pipe(up);
    };
    req.on("data", onData);
    req.on("end", onEnd);
  }

  function passThrough(req, url, res) {
    let over = false;
    let answered = false;
    let failure = null;
    const fail = (code, meta) => {
      if (over) return;
      over = true;
      if (closed) return;
      proxyError(code, { method: req.method, url: reportUrl(req.url), ...meta });
      if (res.headersSent) res.destroy();
      else { res.writeHead(502); res.end(); }
    };
    const up = http.request(new URL(url.origin), { method: req.method, path: originForm(url), headers: req.headers, agent }, (response) => {
      answered = true;
      res.writeHead(response.statusCode, response.headers);
      response.on("error", () => {});
      response.on("end", () => { over = true; });
      response.on("close", () => { if (!response.complete) fail("UPSTREAM_TRUNCATED", { status: response.statusCode }); });
      response.pipe(res);
    });
    up.on("socket", watch);
    up.on("error", (error) => {
      if (answered) bodyWriteFailed({ method: req.method, url: reportUrl(req.url) }, error);
      else failure ??= error;
    });
    up.on("close", () => { if (!answered && failure) fail("UPSTREAM_ERROR", { cause: causeOf(failure) }); });
    res.on("close", () => {
      if (res.writableFinished || over) return;
      over = true;
      up.destroy();
    });
    sendBody(req, up);
  }

  /**
   * The request target as a URL on the upstream's origin, or null after
   * refusing it. Only origin-form is accepted: an absolute-form target, or a
   * scheme-relative one (`//host/path`, and `/\host/path`, which URL parsing
   * reads the same way), names another host or turns its first path segment
   * into one, and so slips past the routes the rules match on.
   */
  function targetOf(req, refuse) {
    const raw = req.url;
    let url = null;
    if (typeof raw === "string" && raw.startsWith("/") && !raw.startsWith("//")) {
      try {
        url = new URL(raw, target);
      } catch { /* Refused below. */ }
    }
    if (url?.origin === target.origin) return url;
    proxyError("BAD_TARGET", { method: req.method });
    refuse();
    return null;
  }

  const server = http.createServer((req, res) => {
    if (closed) { res.destroy(); return; }
    const url = targetOf(req, () => { res.writeHead(400, { connection: "close" }); res.end(); });
    if (!url) return;
    const route = httpRouteOf(req.method, url);
    if (route) void onDocRequest(req, res, url, route);
    else passThrough(req, url, res);
  });
  server.on("connection", watch);
  server.on("upgrade", (req, socket, head) => {
    if (closed) { socket.destroy(); return; }
    watch(socket);
    const url = targetOf(req, () => socket.end("HTTP/1.1 400 Bad Request\r\nConnection: close\r\nContent-Length: 0\r\n\r\n"));
    if (!url) return;
    const path = docSocketPath(url);
    if (path !== null) { connectDocument(req, socket, head, url, path); return; }
    record({ event: "upgrade-passthrough", url: reportUrl(req.url) });
    const up = watch(net.connect({ host: url.hostname, port: url.port || 80 }));
    up.on("connect", () => {
      up.write(`${req.method} ${originForm(url)} HTTP/${req.httpVersion}\r\n` +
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
      else if (!wanted(arm, arm.hits)) found.push({ code: "ARM_SHORT", rule: arm.id, hits: arm.hits, count: arm.count });
      if (arm.pending) found.push({ code: "ARM_PENDING", rule: arm.id, pending: arm.pending });
      if (arm.failed) found.push({ code: "ARM_FAILED", rule: arm.id, failed: arm.failed, reasons: [...arm.failures] });
      if (arm.expired) found.push({ code: "ARM_EXPIRED", rule: arm.id });
      const held = arm.held.length + arm.abandoned;
      if (held) found.push({ code: "HELD_UNRELEASED", rule: arm.id, held });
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

    /**
     * Arm a rule on `POST /api/doc/sync` (route "sync"), `/api/fs/<path>`
     * (route "fs"), `POST /api/fs` (route "create") or `POST
     * /api/session-conflicts/resolve` (route "resolve"); `path` is the body's
     * for every route but "fs".
     */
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
    createCount(path) { return httpLog.filter((r) => r.route === "create" && r.path === path).length; },
    httpRecords() { return httpLog.map((entry) => structuredClone({ ...entry })); },
    /** Copies of the conflict resolution records, each with its body's `fields` (texts reduced to lengths). */
    resolveRecords() { return httpLog.filter((r) => r.route === "resolve").map((entry) => structuredClone({ ...entry })); },

    /**
     * Send every later socket and request to another loopback server, held
     * to the same rule as `targetUrl`. Open sockets and requests in flight,
     * held ones included, stay on the upstream they started on.
     */
    retarget(targetUrl) {
      if (closed) throw fault("PROXY_CLOSED");
      target = loopbackTarget(targetUrl);
      record({ event: "retarget", port: Number(target.port || 80) });
    },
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

    /** Throw unless every arm's actions took effect in full, in time, and nothing is held. */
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
        ...errors.map((entry) => ({ ...entry })),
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
      const ending = [];
      for (const pair of [...pairs]) {
        for (const socket of [pair.client, pair.up]) {
          if (!socket || socket.readyState === WebSocket.CLOSED) continue;
          ending.push(new Promise((resolve) => socket.once("close", resolve)));
          socket.terminate();
        }
        pair.socket.destroy();
        retire(pair);
      }
      for (const item of [...heldHttp]) abandon(item);
      for (const socket of sockets) socket.destroy();
      agent.destroy();
      await Promise.all([
        new Promise((resolve) => server.close(resolve)),
        new Promise((resolve) => wss.close(resolve)),
        ...ending,
      ]);
    },
  };
}
