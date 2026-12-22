import { describe, expect, it } from "vitest";
import {
  answer,
  diskState,
  echo,
  edit,
  errorFrame,
  flushFrame,
  hello,
  holdsStop,
  L1,
  L2,
  land,
  live,
  load,
  peer,
  pushFailed,
  pushOk,
  pushStale,
  reply,
  resume,
  rig,
  saveTyping,
  sentPushes,
  seqs,
  settle,
  snapshot,
  text,
  type,
  type Rig,
} from "../../__tests__/replicaPump";
import { ChangeSet } from "@codemirror/state";
import {
  applyLocalTransaction,
  holdInput,
  loadReplica,
  MAX_SEQ,
  queueOf,
  replicaDoc,
  resolveQuestion,
  restoreFromRecovery,
  serializeForRecovery,
  stopReplica,
  unprovedRetirements,
  type Replica,
} from "./replica";
import type { PushFrame } from "./wire";
import { PROOF_RETRY_MS, PROOF_SPACING_MS, SILENCE_MS } from "./pump";

function sentUpTo(t: Rig, id = "c1"): number | undefined {
  return t.host.r.held.get(id)?.sentUpTo;
}

/// `r` with `text` typed at its end, as a lost page left it.
function typedOn(r: Replica, text: string): Replica {
  const len = r.state.doc.length;
  return applyLocalTransaction(r, ChangeSet.of({ from: len, insert: text }, len)).replica;
}

function queued(t: Rig): [string, number][] {
  return queueOf(t.host.r).map((u) => [u.client, u.seq]);
}

/// A load of `content` whose allocator has `left` numbers to give before the last, every earlier one landed.
function nearLimit(left: number, content = "a"): Replica {
  const top = MAX_SEQ - left - 1;
  return {
    ...load(content),
    nextSeq: top + 1,
    held: new Map([["c1", { minted: top, sentUpTo: top, landedUpTo: top, landedEpoch: L1, inherited: false }]]),
  };
}

/// Types `text` at the end of T as the mirror takes input while numbering is not allowed: held unnumbered, T advancing.
function holdTyped(t: Rig, text: string): void {
  const len = replicaDoc(t.host.r).length;
  t.host.apply(holdInput(t.host.r, ChangeSet.of({ from: len, insert: text }, len)));
  t.pump.kick();
}

describe("the push slot", () => {
  it("holds one push through its echo until push-ok, then sends the next", () => {
    const t = rig();
    const s = live(t);
    type(t, "b");
    type(t, "c");
    expect(s.pushes()).toHaveLength(1);
    const first = s.lastPush();
    expect(first.updates.map((u) => u.seq)).toEqual([1]);
    s.deliver(echo(first));
    expect(seqs(t)).toEqual([2]);
    expect(s.pushes()).toHaveLength(1);
    s.deliver(pushOk(2));
    expect(s.lastPush()).toMatchObject({ version: 2, updates: [{ seq: 2 }] });
    land(s);
    expect(seqs(t)).toEqual([]);
    expect(s.closed).toBe(false);
  });

  it("drops the socket on an ok before its echo, with no push in flight, or past the head it reached", () => {
    const early = rig();
    const s1 = live(early);
    type(early, "b");
    s1.deliver(pushOk(2));
    expect(s1.closed).toBe(true);
    expect([seqs(early), sentUpTo(early)]).toEqual([[1], 1]);
    early.clock.advance(1000);
    expect(early.net.socket.query).toMatchObject({ client: "c1", version: 1 });

    // At the head the frames reached, but its echo never came.
    const unechoed = rig();
    const s4 = live(unechoed);
    type(unechoed, "b");
    s4.deliver(peer(1, { from: 0, insert: "P" }, 1), pushOk(2));
    expect(s4.closed).toBe(true);
    expect(s4.pushes()).toHaveLength(1);

    const none = rig();
    const s2 = live(none);
    s2.deliver(pushOk(1));
    expect(s2.closed).toBe(true);

    const ahead = rig();
    const s3 = live(ahead);
    type(ahead, "b");
    s3.deliver(echo(s3.lastPush()), pushOk(3));
    expect(s3.closed).toBe(true);
  });

  it("keeps one slot across both transports: a Save with a socket push in flight attaches only", () => {
    const t = rig();
    const s = live(t);
    type(t, "b");
    void t.pump.save();
    expect(s.closed).toBe(true);
    expect(t.net.syncs).toHaveLength(1);
    expect(t.net.sync.body.push).toBeUndefined();
    expect(t.net.sync.body.flush).toBe(true);
    expect(sentUpTo(t)).toBe(1);
  });
});

describe("a push reply from another epoch", () => {
  it("latches nothing on a push-failed and drops the attempt", () => {
    const t = rig();
    const s = live(t);
    type(t, "b");
    s.deliver(pushFailed(1, "quota", L2));
    expect(t.pump.reading().recordFailure).toBeNull();
    expect(s.closed).toBe(true);
  });

  it("drops the attempt on a push-ok after the echo", () => {
    const t = rig();
    const s = live(t);
    type(t, "b");
    s.deliver(echo(s.lastPush()), pushOk(2, L2));
    expect(s.closed).toBe(true);
  });
});

describe("push-stale", () => {
  it("sends the same numbers again at once when the base is at the stale head", () => {
    const t = rig();
    const s = live(t);
    type(t, "b");
    s.deliver(pushStale(1));
    expect(s.pushes()).toHaveLength(2);
    expect(s.lastPush()).toMatchObject({ version: 1, updates: [{ clientID: "c1", seq: 1 }] });
    expect(t.host.r.nextSeq).toBe(2);
  });

  it("sends again only after the push retry backoff when a stale names the head the last stale named, doubling, and from 250 ms again after a push-ok", () => {
    const t = rig();
    const s = live(t);
    type(t, "b");
    s.deliver(pushStale(1));
    expect(s.pushes()).toHaveLength(2);
    let sent = 2;
    for (const delay of [250, 500, 1000]) {
      s.deliver(pushStale(1));
      type(t, "c");
      t.clock.advance(delay - 1);
      expect(s.pushes()).toHaveLength(sent);
      t.clock.advance(1);
      sent += 1;
      expect(s.pushes()).toHaveLength(sent);
    }
    expect(s.closed).toBe(false);
    land(s);
    type(t, "d");
    const head = s.lastPush().version;
    s.deliver(pushStale(head));
    expect(s.pushes()).toHaveLength(sent + 2);
    s.deliver(pushStale(head));
    t.clock.advance(249);
    expect(s.pushes()).toHaveLength(sent + 2);
    t.clock.advance(1);
    expect(s.pushes()).toHaveLength(sent + 3);
    expect(s.lastPush()).toMatchObject({ version: head });
  });

  it("sends again at once after each stale that follows a catch-up", () => {
    const t = rig();
    const s = live(t);
    type(t, "b");
    s.deliver(peer(1, { from: 0, insert: "P" }, 1), pushStale(2));
    s.deliver(peer(2, { from: 0, insert: "Q" }, 2), pushStale(3));
    s.deliver(peer(3, { from: 0, insert: "R" }, 3), pushStale(4));
    expect(s.pushes().map((p) => p.version)).toEqual([1, 2, 3, 4]);
    expect(text(t)).toBe("RQPab");
  });

  it("sends again only after the push retry backoff when a stale names a head at or below one a stale already named, however they alternate", () => {
    const t = rig();
    const s = live(t);
    type(t, "b");
    s.deliver(pushStale(1));
    expect(s.pushes()).toHaveLength(2);
    let sent = 2;
    for (const [stale, delay] of [[0, 250], [1, 500], [0, 1000]]) {
      s.deliver(pushStale(stale));
      t.clock.advance(delay - 1);
      expect([stale, s.pushes().length]).toEqual([stale, sent]);
      t.clock.advance(1);
      sent += 1;
      expect([stale, s.pushes().length]).toEqual([stale, sent]);
    }
    expect([s.closed, t.host.r.base?.version, s.lastPush().version]).toEqual([false, 1, 1]);
  });

  it("sends again at once on the first stale of a new lineage, whatever head a stale named in the one before", () => {
    const t = rig();
    const s = live(t);
    type(t, "b");
    s.deliver(peer(1, { from: 0, insert: "x" }, 1), pushStale(2));
    expect(s.pushes().map((p) => p.version)).toEqual([1, 2]);
    s.drop();
    t.clock.advance(1000);
    const next = t.net.socket;
    next.deliver(hello(), snapshot("xa", 1, "lineage", 0, {}, L2));
    expect(next.pushes().map((p) => [p.epoch, p.version])).toEqual([[L2, 1]]);
    next.deliver(peer(2, { from: 0, insert: "z" }, 1, L2), pushStale(2, L2));
    expect(next.pushes().map((p) => [p.epoch, p.version])).toEqual([[L2, 1], [L2, 2]]);
  });

  it("sends again over the head the frames already reached", () => {
    const t = rig();
    const s = live(t);
    type(t, "b");
    s.deliver(peer(1, { from: 0, insert: "P" }, 1), pushStale(2));
    expect(text(t)).toBe("Pab");
    expect(s.lastPush()).toMatchObject({ version: 2, updates: [{ seq: 1 }] });
    expect(s.closed).toBe(false);
  });

  it("reattaches in backoff when the stale head is past the frames received", () => {
    const t = rig();
    const s = live(t);
    type(t, "b");
    s.deliver(pushStale(3));
    expect(s.closed).toBe(true);
    expect(s.pushes()).toHaveLength(1);
    t.clock.advance(999);
    expect(t.net.sockets).toHaveLength(1);
    t.clock.advance(1);
    expect(t.net.sockets).toHaveLength(2);
  });
});

describe("push-failed", () => {
  it("latches the message, keeps queue, sent bound and socket, and retries from 250 ms doubling to 4 s", () => {
    const t = rig();
    const s = live(t);
    type(t, "b");
    let sent = 1;
    for (const delay of [250, 500, 1000, 2000, 4000, 4000]) {
      s.deliver(pushFailed(1, "no space left"));
      expect(t.pump.reading().recordFailure).toBe("no space left");
      expect([seqs(t), sentUpTo(t), s.closed]).toEqual([[1], 1, false]);
      t.clock.advance(delay - 1);
      expect(s.pushes()).toHaveLength(sent);
      t.clock.advance(1);
      sent += 1;
      expect(s.pushes()).toHaveLength(sent);
      expect(s.lastPush().updates.map((u) => u.seq)).toEqual([1]);
    }
    land(s);
    expect(t.pump.reading().recordFailure).toBeNull();
    type(t, "c");
    s.deliver(pushFailed(2));
    t.clock.advance(249);
    expect(s.pushes()).toHaveLength(sent + 1);
    t.clock.advance(1);
    expect(s.pushes()).toHaveLength(sent + 2);
  });

  it("does not let typing cut the backoff short", () => {
    const t = rig();
    const s = live(t);
    type(t, "b");
    s.deliver(pushFailed(1));
    type(t, "c");
    t.pump.kick();
    t.clock.advance(249);
    type(t, "d");
    expect(s.pushes()).toHaveLength(1);
    t.clock.advance(1);
    expect(s.pushes()).toHaveLength(2);
    expect(s.lastPush().updates.map((u) => u.seq)).toEqual([1, 2, 3]);
  });
});

describe("the record failure's retry deadline", () => {
  it("holds a socket's push after a push-failed over the sync route, through the change of transport", async () => {
    const t = rig();
    const s1 = live(t);
    // An explicit Save carries the edit the view hands over; its push fails, at a 250 ms deadline.
    const saved = saveTyping(t, "b");
    const push = t.net.sync.body.push!;
    expect(push.updates.map((u) => u.seq)).toEqual([1]);
    reply(t.net.sync, [hello(), resume(1), ...diskState(), pushFailed(1, "quota")]);
    await settle();
    expect(await saved).toBe("record-failed");
    const s2 = t.net.socket;
    expect(s2).not.toBe(s1);
    answer(t, s2);
    type(t, "c");
    expect(s2.pushes()).toHaveLength(0);
    t.clock.advance(249);
    expect(s2.pushes()).toHaveLength(0);
    t.clock.advance(1);
    expect(s2.lastPush().updates.map((u) => u.seq)).toEqual([1, 2]);
  });

  it("holds an explicit Save's push too: a Save inside the deadline asks for its flush alone, and the push goes when the deadline runs out", async () => {
    const t = rig();
    const s1 = live(t);
    type(t, "b");
    s1.deliver(pushFailed(1));
    const saved = t.pump.save();
    expect(t.net.sync.body).toMatchObject({ flush: true, version: 1 });
    expect(t.net.sync.body.push).toBeUndefined();
    expect(sentUpTo(t)).toBe(1);
    reply(t.net.sync, [hello(), resume(1), ...diskState(), flushFrame(false)]);
    await settle();
    expect(await saved).toBe("unsettled");
    const s2 = answer(t);
    expect(s2.pushes()).toHaveLength(0);
    t.clock.advance(249);
    expect([s2.pushes().length, t.net.syncs.length]).toEqual([0, 1]);
    t.clock.advance(1);
    expect(s2.lastPush().updates.map((u) => u.seq)).toEqual([1]);
  });

  it("holds a fallback exchange's push too, from an attachment a whole exchange proved", async () => {
    const t = rig();
    t.pump.start();
    t.net.socket.drop();
    reply(t.net.sync, [hello(), resume(1), ...diskState()]);
    await settle();
    type(t, "b");
    expect(t.net.sync.body.push?.updates.map((u) => u.seq)).toEqual([1]);
    reply(t.net.sync, [hello(), resume(1), ...diskState(), pushFailed(1)]);
    await settle();
    expect(t.host.r.attachedClient).toBe("c1");
    // A wake dials at once, inside the deadline; the socket fails before its hello, and the sync route takes the attach.
    t.pump.wake({ gapMs: SILENCE_MS, suspended: false });
    t.net.socket.drop();
    expect(t.net.syncs).toHaveLength(3);
    expect(t.net.sync.body.push).toBeUndefined();
  });

  it("clears the record failure on the failed work's exact echo, before any push-ok, keeping a flush error and a conflict", () => {
    const t = rig();
    const s = live(t);
    type(t, "b");
    s.deliver(flushFrame(true, "EIO"), { type: "conflict", active: true, disk_side: "d1" });
    s.deliver(pushFailed(1, "quota"));
    t.clock.advance(250);
    expect(s.pushes()).toHaveLength(2);
    expect(t.pump.reading().recordFailure).toBe("quota");
    s.deliver(echo(s.lastPush()));
    expect(t.pump.reading()).toMatchObject({ recordFailure: null, flushError: "EIO", conflict: true });
    expect(t.pump.settledNow()).toBe(true);
    s.deliver(flushFrame(false), { type: "conflict", active: false });
    expect(t.pump.reading().status).toBe("saved");
  });

  it("starts again at 250 ms once the failed work is confirmed", () => {
    const t = rig();
    const s = live(t);
    type(t, "b");
    const pushed = s.lastPush();
    s.deliver(pushFailed(1));
    t.clock.advance(250);
    s.deliver(pushFailed(1));
    t.clock.advance(500);
    expect(s.pushes()).toHaveLength(3);
    // Confirmed by its echo in the next attach's resume, with no push-ok on any socket.
    s.drop();
    t.clock.advance(1000);
    const s2 = t.net.socket;
    s2.deliver(hello(), resume(1, L1, pushed.updates));
    expect([seqs(t), t.pump.reading().recordFailure]).toEqual([[], null]);
    type(t, "c");
    s2.deliver(pushFailed(2));
    t.clock.advance(249);
    expect(s2.pushes()).toHaveLength(1);
    t.clock.advance(1);
    expect(s2.pushes()).toHaveLength(2);
  });
});

describe("not-recorded", () => {
  function refused(): { t: Rig; pushed: PushFrame["updates"] } {
    const t = rig();
    const s = live(t);
    type(t, "b");
    const pushed = s.lastPush().updates;
    s.deliver(errorFrame("not-recorded"));
    expect(s.closed).toBe(true);
    // At once, under the same client and position, with nothing poisoned.
    expect(t.net.sockets).toHaveLength(2);
    expect(t.net.socket.query).toMatchObject({ client: "c1", epoch: L1, version: 1 });
    expect(t.net.socket.query.snapshot).toBeUndefined();
    expect([t.host.r.poisoned, t.host.r.pendingReset]).toEqual([false, false]);
    return { t, pushed };
  }

  it("settles a landed push by its echo in the resume, sending nothing again", () => {
    const { t, pushed } = refused();
    t.net.socket.deliver(hello(), resume(1, L1, pushed));
    expect(seqs(t)).toEqual([]);
    expect(t.net.socket.pushes()).toHaveLength(0);
    expect(t.pump.reading().status).toBe("saved");
  });

  it("sends an absent push again under the same numbers", () => {
    const { t } = refused();
    answer(t);
    expect(t.net.socket.lastPush()).toMatchObject({ version: 1, updates: [{ clientID: "c1", seq: 1 }] });
    expect(t.host.r.nextSeq).toBe(2);
  });
});

describe("errors", () => {
  it("poisons on bad-seq and behind-receipt and reattaches in backoff for a snapshot", () => {
    for (const reason of ["bad-seq", "behind-receipt"]) {
      const t = rig();
      const s = live(t);
      type(t, "b");
      s.deliver(errorFrame(reason));
      expect(s.closed).toBe(true);
      expect(t.host.r.poisoned).toBe(true);
      t.clock.advance(999);
      expect(t.net.sockets).toHaveLength(1);
      t.clock.advance(1);
      expect(t.net.socket.query.snapshot).toBe(1);
    }
  });

  it("asks for a snapshot without poisoning on malformed-frame and bad-changeset", () => {
    for (const reason of ["malformed-frame", "bad-changeset"]) {
      const t = rig();
      const s = live(t);
      type(t, "b");
      s.deliver(errorFrame(reason));
      expect([t.host.r.poisoned, t.host.r.pendingReset]).toEqual([false, true]);
      t.clock.advance(1000);
      expect(t.net.socket.query.snapshot).toBe(1);
    }
  });

  it("acts on no reason of an error frame that lacks its message, ending the attempt as malformed", () => {
    const t = rig();
    const s = live(t);
    type(t, "b");
    s.deliver({ type: "error", reason: "version-overflow" });
    expect(s.closed).toBe(true);
    expect(t.host.r.stopped).toBeNull();
    t.clock.advance(1000);
    expect(t.net.sockets).toHaveLength(2);
  });

  it("reattaches in backoff on any other reason, reading only the reason", () => {
    const t = rig();
    const s = live(t);
    type(t, "b");
    s.deliver(errorFrame("superseded", "version-overflow attach-failed not-recorded"));
    expect(s.closed).toBe(true);
    expect([t.host.r.stopped, t.host.probes.length, t.net.sockets.length]).toEqual([null, 0, 1]);
    t.clock.advance(1000);
    expect(t.net.socket.query).toEqual(expect.objectContaining({ client: "c1", version: 1 }));
    expect(t.net.socket.query.snapshot).toBeUndefined();
  });

  it("reattaches in backoff after closed, and asks for a snapshot after two answers in a row it cannot follow", () => {
    const t = rig();
    const s1 = live(t);
    s1.deliver({ type: "closed", reason: "idle" });
    expect(s1.closed).toBe(true);
    t.clock.advance(1000);
    const s2 = t.net.socket;
    s2.deliver(hello(), resume(5));
    expect(s2.closed).toBe(true);
    expect(t.host.r.pendingReset).toBe(false);
    t.clock.advance(2000);
    t.net.socket.deliver(hello(), resume(5));
    expect(t.host.r.pendingReset).toBe(true);
    t.clock.advance(3999);
    expect(t.net.sockets).toHaveLength(3);
    t.clock.advance(1);
    expect(t.net.socket.query.snapshot).toBe(1);
  });
});

describe("a document the server refuses as too large", () => {
  it("is named as a size block, with the attach tried again in backoff until an answer lifts it", () => {
    const t = rig();
    t.pump.start();
    type(t, "b");
    const s1 = t.net.socket;
    s1.deliver(hello(), errorFrame("doc-too-large"));
    expect(s1.closed).toBe(true);
    expect(t.pump.reading()).toMatchObject({ sizeBlocked: "over-budget", status: "offline" });
    expect(t.host.r.stopped).toBeNull();
    t.clock.advance(1000);
    answer(t);
    expect(t.pump.reading().sizeBlocked).toBeNull();
  });

  it("answers a Save it refuses as blocked", async () => {
    const t = rig();
    live(t);
    const saved = t.pump.save();
    reply(t.net.sync, [hello(), errorFrame("doc-too-large")]);
    await settle();
    expect(await saved).toBe("blocked");
    expect(t.pump.reading().sizeBlocked).toBe("over-budget");
  });
});

describe("terminal frames", () => {
  const STOPS = [
    ["moved", { type: "moved", path: "elsewhere.md" }],
    ["version-overflow", errorFrame("version-overflow")],
  ] as const;

  it("stops on moved in place of the attach answer", () => {
    const t = rig();
    t.pump.start();
    type(t, "b");
    t.net.socket.deliver(hello(), { type: "moved" });
    holdsStop(t, "moved", "ab");
  });

  const UNSAFE = Number.MAX_SAFE_INTEGER + 1;

  it("stops as version-overflow on a push reply at a position no page can name, with or without a push in flight", () => {
    const pushing = rig();
    const s = live(pushing);
    type(pushing, "b");
    s.deliver(pushOk(UNSAFE));
    holdsStop(pushing, "version-overflow", "ab");

    const idle = rig();
    const s2 = live(idle);
    s2.deliver(pushStale(UNSAFE));
    holdsStop(idle, "version-overflow", "a");
  });

  it("stops as version-overflow on an attach answer or a live frame at an unsafe position, storing T", () => {
    const answering = rig();
    answering.pump.start();
    type(answering, "b");
    answering.net.socket.deliver(hello(), snapshot("a", UNSAFE, "gap", 0));
    holdsStop(answering, "version-overflow", "ab");

    const living = rig();
    const s = live(living);
    type(living, "b");
    s.deliver(peer(1, { from: 0, insert: "P" }, UNSAFE));
    holdsStop(living, "version-overflow", "ab");
  });

  it("dials nothing for a load at an unsafe version, stopped from the start", async () => {
    const t = rig(loadReplica({
      workspaceWindow: true, draft: false, editableText: true, content: "a",
      authorityEpoch: L1, authorityVersion: UNSAFE, mtimeNs: "100", maxEditableBytes: 2097152,
    }, "c1"));
    t.pump.start();
    expect(t.net.sockets).toHaveLength(0);
    expect(await t.pump.save()).toBe("stopped");
    holdsStop(t, "version-overflow", "a");
  });

  it("stops with the engine's reason on a stop a step from elsewhere took", () => {
    const t = rig();
    const s = live(t);
    type(t, "b");
    t.host.apply(stopReplica(t.host.r, "moved"));
    t.pump.kick();
    expect(s.closed).toBe(true);
    holdsStop(t, "moved", "ab");
  });

  for (const [why, frame] of STOPS) {
    it(`stops on ${why} over the socket, with no redial or push after timers and a wake`, () => {
      const t = rig();
      const s = live(t);
      type(t, "b");
      s.deliver(frame);
      expect(t.host.r.poisoned).toBe(false);
      holdsStop(t, why, "ab");
    });

    it(`stops on ${why} over the sync route, with no redial or push after timers and a wake`, async () => {
      const t = rig();
      t.pump.start();
      type(t, "b");
      t.net.socket.drop();
      reply(t.net.sync, [hello(), resume(1), frame]);
      await settle();
      holdsStop(t, why, "ab");
    });
  }
});

describe("the size rules", () => {
  /// S `a` under a 4-byte budget, with one unsent update past the budget and a later one that brings T back under it.
  function overThenBack(): Rig {
    const t = rig();
    t.host.maxEditableBytes = 4;
    t.pump.start();
    type(t, "xxxxxx");
    edit(t, { from: 1, to: 7, insert: "b" });
    expect([text(t), seqs(t)]).toEqual(["ab", [1, 2]]);
    return t;
  }

  it("replaces an unsent run over the budget once its record and T are stored, then pushes the built update", () => {
    const t = overThenBack();
    answer(t);
    expect(t.host.spent).toEqual([{ id: "c1", upTo: 2 }]);
    expect(t.host.stores).toBe(1);
    expect(t.net.socket.lastPush()).toMatchObject({ version: 1, updates: [{ clientID: "c1", seq: 3 }] });
    expect(queueOf(t.host.r).map((u) => u.built)).toEqual([true]);
    expect(t.host.r.retired.get("c1")).toBe(2);
    expect(t.pump.reading().sizeBlocked).toBeNull();
  });

  it("asks the host for no fresh allocator for a repair below the last number", () => {
    const t = overThenBack();
    answer(t);
    expect(seqs(t)).toEqual([3]);
    expect(t.net.socket.lastPush().updates.map((u) => [u.clientID, u.seq])).toEqual([["c1", 3]]);
    expect(t.host.ids).toBe(0);
  });

  it("holds the run and says why while the record or the store is unproved, and replaces once both are", () => {
    const t = overThenBack();
    t.host.spentOk = false;
    answer(t);
    expect(t.net.socket.pushes()).toHaveLength(0);
    expect([t.pump.reading().sizeBlocked, t.host.stores, seqs(t)]).toEqual(["unproved-spent", 0, [1, 2]]);
    t.host.spentOk = true;
    t.host.storeOk = false;
    t.clock.advance(PROOF_RETRY_MS);
    expect([t.pump.reading().sizeBlocked, seqs(t)]).toEqual(["unproved-store", [1, 2]]);
    t.host.storeOk = true;
    t.clock.advance(PROOF_RETRY_MS);
    expect(seqs(t)).toEqual([3]);
    expect(t.pump.reading().sizeBlocked).toBeNull();
    expect(t.net.socket.pushes()).toHaveLength(1);
  });

  it("tries an unproved repair again at most once a second, however much is typed", () => {
    const t = rig();
    t.host.maxEditableBytes = 10;
    t.host.spentOk = false;
    t.pump.start();
    type(t, "x".repeat(12));
    edit(t, { from: 1, to: 13, insert: "b" });
    answer(t);
    expect(t.host.spent).toHaveLength(1);
    for (let i = 0; i < 6; i += 1) {
      t.clock.advance(150);
      type(t, "y");
    }
    t.clock.advance(99);
    expect(t.host.spent).toHaveLength(1);
    expect(t.pump.reading().sizeBlocked).toBe("unproved-spent");
    t.clock.advance(1);
    expect(t.host.spent).toHaveLength(2);
    t.host.spentOk = true;
    type(t, "z");
    t.clock.advance(999);
    expect(t.host.spent).toHaveLength(2);
    t.clock.advance(1);
    expect(t.host.spent).toHaveLength(3);
    expect(t.pump.reading().sizeBlocked).toBeNull();
    expect(t.net.socket.lastPush().updates.map((u) => u.seq)).toEqual([10]);
  });

  it("tries an unproved repair again on an edit or kick a second or more after the last try, and 30 s after its first failure whatever kicks came between", () => {
    const t = rig();
    t.host.maxEditableBytes = 10;
    t.host.spentOk = false;
    t.pump.start();
    type(t, "x".repeat(12));
    edit(t, { from: 1, to: 13, insert: "b" });
    answer(t);
    expect(t.host.spent).toHaveLength(1);
    t.clock.advance(10_000);
    t.pump.kick();
    expect(t.host.spent).toHaveLength(2);
    t.clock.advance(19_999);
    expect(t.host.spent).toHaveLength(2);
    expect(t.pump.reading().sizeBlocked).toBe("unproved-spent");
    t.clock.advance(1);
    expect(t.host.spent).toHaveLength(3);
    t.clock.advance(PROOF_SPACING_MS);
    type(t, "y");
    expect(t.host.spent).toHaveLength(4);
    t.host.spentOk = true;
    t.clock.advance(PROOF_SPACING_MS);
    type(t, "z");
    expect(t.host.spent.map((s) => s.upTo)).toEqual([2, 2, 2, 3, 4]);
    expect(t.pump.reading().sizeBlocked).toBeNull();
    expect(t.net.socket.lastPush().updates.map((u) => u.seq)).toEqual([5]);
  });

  it("holds T over the budget, and the hold ends when its update leaves the queue", () => {
    const t = rig();
    t.host.maxEditableBytes = 4;
    const s = live(t);
    type(t, "xxxxxx");
    expect(s.pushes()).toHaveLength(0);
    expect(t.pump.reading()).toMatchObject({ sizeBlocked: "over-budget", status: "unsaved" });
    expect(t.host.spent).toEqual([]);
    s.drop();
    t.clock.advance(1000);
    t.net.socket.deliver(hello(), snapshot("z", 4, "lineage", 0, {}, "2".repeat(32)));
    expect(t.host.r.question?.why).toBe("lineage");
    expect(t.pump.reading().sizeBlocked).toBeNull();
  });

  it("distrusts nothing while the spent record of a sent update over the budget is unproved", () => {
    const t = rig();
    const s = live(t);
    type(t, "xxxxxx");
    edit(t, { from: 1, to: 7, insert: "b" });
    t.host.maxEditableBytes = 4;
    t.host.spentOk = false;
    s.deliver(pushStale(1));
    expect(t.host.spent).toEqual([{ id: "c1", upTo: 2 }]);
    expect(t.host.r.distrusted.size).toBe(0);
    expect(t.pump.reading().sizeBlocked).toBe("unproved-spent");
    expect(s.closed).toBe(false);
  });

  it("never pushes numbers whose spent record is proved, after a failed store and a rebase that brings the run under the budget", () => {
    const t = rig();
    t.host.maxEditableBytes = 3;
    const s = live(t);
    t.host.storeOk = false;
    type(t, "bbb");
    edit(t, { from: 3, to: 4 });
    expect(t.host.spent).toEqual([{ id: "c1", upTo: 2 }]);
    expect(t.pump.reading().sizeBlocked).toBe("unproved-store");
    // A peer's deletion leaves every text of the run within the budget.
    s.deliver(peer(1, { from: 0, to: 1 }, 1));
    type(t, "c");
    const seqsPushed = (): number[] => s.pushes().flatMap((p) => p.updates.map((u) => u.seq));
    expect(seqsPushed()).toEqual([]);
    t.host.storeOk = true;
    t.clock.advance(PROOF_RETRY_MS);
    expect(seqsPushed().some((n) => n <= 3)).toBe(false);
    expect(s.lastPush().updates.map((u) => u.seq)).toEqual([4]);
    expect(queueOf(t.host.r).map((u) => [u.seq, u.built])).toEqual([[4, true]]);
  });

  it("carries no update over the budget in a Save, and marks none sent", () => {
    const t = rig();
    t.host.maxEditableBytes = 4;
    const s = live(t);
    type(t, "xxxxxx");
    expect(s.pushes()).toHaveLength(0);
    void t.pump.save();
    expect(t.net.sync.body.push).toBeUndefined();
    expect(t.host.r.held.get("c1")?.sentUpTo).toBe(0);
  });

  it("distrusts a sent update over the budget once its record is proved, and reattaches for a snapshot", () => {
    const t = rig();
    const s = live(t);
    type(t, "xxxxxx");
    edit(t, { from: 1, to: 7, insert: "b" });
    t.host.maxEditableBytes = 4;
    s.deliver(pushStale(1));
    expect(t.host.spent).toEqual([{ id: "c1", upTo: 2 }]);
    expect(t.host.r.distrusted.has("c1")).toBe(true);
    expect(s.closed).toBe(true);
    expect(t.net.sockets).toHaveLength(2);
    expect(t.net.socket.query.snapshot).toBe(1);
  });

  it("carries an update too large for a socket frame by one sync exchange bound to its base", async () => {
    const t = rig();
    t.host.maxEditableBytes = 32 * 1024 * 1024;
    const s = live(t);
    type(t, "x".repeat(16 * 1024 * 1024));
    expect(s.pushes()).toHaveLength(0);
    expect(s.closed).toBe(true);
    const { body } = t.net.sync;
    expect(body.push?.updates.map((u) => u.seq)).toEqual([1]);
    expect([body.epoch, body.version, body.push?.epoch, body.push?.version]).toEqual([L1, 1, L1, 1]);
    expect(body.flush).toBeUndefined();
    reply(t.net.sync, [hello(), resume(1), echo(body.push!), pushOk(2)]);
    await settle();
    expect(seqs(t)).toEqual([]);
    expect(t.pump.reading().status).toBe("saved");
    t.clock.advance(1000);
    expect(t.net.sockets).toHaveLength(2);
  });
});

describe("a refused carry", () => {
  it("is not tried again by itself: the update is held as over the budget", async () => {
    const t = rig();
    t.host.maxEditableBytes = 32 * 1024 * 1024;
    live(t);
    type(t, "x".repeat(16 * 1024 * 1024));
    expect(t.net.syncs).toHaveLength(1);
    t.net.sync.resolve({ status: 413, body: null });
    await settle();
    t.clock.advance(1000);
    answer(t);
    expect(t.net.syncs).toHaveLength(1);
    expect(t.net.socket.pushes()).toHaveLength(0);
    expect(t.pump.reading()).toMatchObject({ exchangeRefused: 413, sizeBlocked: "over-budget" });
  });
});

describe("runs under more than one id", () => {
  it("attaches again under the allocator once an inherited run has settled", () => {
    const lost = typedOn(load("a", "x"), "b");
    const t = rig(restoreFromRecovery(serializeForRecovery(lost), "c1"));
    const s = live(t);
    expect(s.query.client).toBe("x");
    expect(s.lastPush().updates).toMatchObject([{ clientID: "x", seq: 1 }]);
    type(t, "c");
    expect(queued(t)).toEqual([["x", 1], ["c1", 1]]);
    land(s);
    expect(s.closed).toBe(true);
    expect(t.net.socket.query).toMatchObject({ client: "c1", version: 2 });
    answer(t);
    expect(t.net.socket.lastPush().updates).toMatchObject([{ clientID: "c1", seq: 1 }]);
  });
});

describe("the last number", () => {
  it("numbers held input under a fresh allocator once the last run settles, and attaches under it", () => {
    const base = load("a");
    const r: Replica = {
      ...base,
      nextSeq: MAX_SEQ - 1,
      held: new Map([["c1", { minted: MAX_SEQ - 2, sentUpTo: MAX_SEQ - 2, landedUpTo: MAX_SEQ - 2, landedEpoch: L1, inherited: false }]]),
    };
    const t = rig(r);
    const s = live(t);
    type(t, "b");
    type(t, "c");
    expect(t.host.r.heldInput).not.toBeNull();
    expect(s.lastPush().updates.map((u) => u.seq)).toEqual([MAX_SEQ - 1]);
    land(s);
    expect(t.host.r.clientId).toBe("f1");
    expect(t.host.r.heldInput).toBeNull();
    expect(queued(t)).toEqual([["f1", 1]]);
    expect(s.closed).toBe(true);
    expect(t.net.socket.query.client).toBe("f1");
    answer(t);
    expect(t.net.socket.lastPush().updates).toMatchObject([{ clientID: "f1", seq: 1 }]);
    expect(text(t)).toBe("abc");
  });

  it("holds an oversize run whose replacement needs a fresh allocator the host cannot give, storing T once, and replaces it under one once given", () => {
    const t = rig(nearLimit(2));
    t.host.maxEditableBytes = 4;
    t.host.freshOk = false;
    t.pump.start();
    type(t, "xxxxxx");
    edit(t, { from: 1, to: 7, insert: "b" });
    expect([text(t), seqs(t), t.host.r.nextSeq]).toEqual(["ab", [MAX_SEQ - 2, MAX_SEQ - 1], MAX_SEQ]);
    const s = answer(t);
    expect(s.pushes()).toHaveLength(0);
    expect(t.pump.reading()).toMatchObject({ sizeBlocked: "no-allocator", status: "unsaved" });
    expect([t.host.stores, text(t), seqs(t), t.host.spent]).toEqual([1, "ab", [MAX_SEQ - 2, MAX_SEQ - 1], []]);
    t.pump.kick();
    t.clock.advance(PROOF_RETRY_MS);
    expect([t.host.stores, s.pushes().length, t.pump.reading().sizeBlocked]).toEqual([1, 0, "no-allocator"]);
    t.host.freshOk = true;
    t.clock.advance(PROOF_SPACING_MS);
    t.pump.kick();
    const fresh = `f${t.host.ids}`;
    expect(queued(t)).toEqual([[fresh, 1]]);
    expect(t.host.spent).toEqual([{ id: "c1", upTo: MAX_SEQ - 1 }]);
    expect([t.host.stores, text(t), t.pump.reading().sizeBlocked]).toEqual([2, "ab", null]);
    expect(t.net.socket.query.client).toBe(fresh);
    answer(t);
    expect(t.net.socket.lastPush().updates.map((u) => [u.clientID, u.seq])).toEqual([[fresh, 1]]);
  });

  it("holds input at the last number while the host has no fresh allocator, storing T once, and numbers it under one once given", () => {
    const t = rig(nearLimit(1));
    t.host.freshOk = false;
    const s = live(t);
    type(t, "b");
    type(t, "c");
    land(s);
    expect([text(t), seqs(t), t.host.r.clientId]).toEqual(["abc", [], "c1"]);
    expect(t.pump.reading()).toMatchObject({ numberingHeld: true, sizeBlocked: "no-allocator", status: "unsaved" });
    expect([t.host.stores, t.host.ids]).toEqual([1, 1]);
    t.pump.kick();
    t.pump.kick();
    expect(t.host.ids).toBe(1);
    t.clock.advance(PROOF_RETRY_MS);
    expect([t.host.stores, seqs(t), s.pushes().length]).toEqual([1, [], 1]);
    t.host.freshOk = true;
    t.clock.advance(PROOF_SPACING_MS);
    t.pump.kick();
    const fresh = `f${t.host.ids}`;
    expect(queued(t)).toEqual([[fresh, 1]]);
    expect(t.pump.reading()).toMatchObject({ numberingHeld: false, sizeBlocked: null });
    answer(t);
    expect(t.net.socket.lastPush().updates.map((u) => [u.clientID, u.seq])).toEqual([[fresh, 1]]);
    expect(text(t)).toBe("abc");
  });

  it("pushes Keep mine at the last number under a fresh allocator only once the retired run is proved spent, trying again every 30 s", () => {
    const t = rig(nearLimit(1, "a\nb\nc"));
    t.pump.start();
    edit(t, { from: 0, to: 1, insert: "A" });
    expect([seqs(t), t.host.r.nextSeq]).toEqual([[MAX_SEQ - 1], MAX_SEQ]);
    // A clean merge with no number left to give it asks.
    t.host.spentOk = false;
    t.net.socket.deliver(hello(), snapshot("a\nb\nC", 2, "gap", "unknown"));
    expect(t.host.r.question?.why).toBe("conflict");
    t.host.apply(resolveQuestion(t.host.r, "mine", "f9"));
    t.pump.kick();
    expect(queued(t)).toEqual([["f9", 1]]);
    const s = answer(t);
    expect(s.query.client).toBe("f9");
    expect(s.pushes()).toHaveLength(0);
    expect(t.host.spent).toEqual([{ id: "c1", upTo: MAX_SEQ - 1 }]);
    expect(t.pump.reading()).toMatchObject({ sizeBlocked: "unproved-spent", status: "unsaved" });
    t.pump.kick();
    t.pump.kick();
    expect(t.host.spent).toHaveLength(1);
    t.clock.advance(PROOF_SPACING_MS);
    expect([t.host.spent.length, s.pushes().length]).toEqual([2, 0]);
    t.clock.advance(PROOF_SPACING_MS);
    t.pump.kick();
    expect([t.host.spent.length, s.pushes().length]).toEqual([3, 0]);
    t.host.spentOk = true;
    t.clock.advance(PROOF_RETRY_MS - 2 * PROOF_SPACING_MS - 1);
    expect([t.host.spent.length, s.pushes().length]).toEqual([3, 0]);
    t.clock.advance(1);
    expect(t.host.spent).toEqual(Array(4).fill({ id: "c1", upTo: MAX_SEQ - 1 }));
    expect(s.lastPush()).toMatchObject({ version: 2, updates: [{ clientID: "f9", seq: 1 }] });
    expect(t.pump.reading().sizeBlocked).toBeNull();
    expect(text(t)).toBe("A\nb\nc");
    // A retirement proved once stays proved: the next push proves nothing again.
    land(s);
    type(t, "!");
    expect(s.lastPush().updates).toMatchObject([{ clientID: "f9", seq: 2 }]);
    expect(t.host.spent).toHaveLength(4);
  });

  it("holds no Save back behind the block of a batch that left the queue, while the reading still names the retirement storage refused", async () => {
    const t = rig(nearLimit(1, "a\nb\nc"));
    t.pump.start();
    edit(t, { from: 0, to: 1, insert: "A" });
    t.host.spentOk = false;
    t.net.socket.deliver(hello(), snapshot("a\nb\nC", 2, "gap", "unknown"));
    t.host.apply(resolveQuestion(t.host.r, "mine", "f9"));
    t.pump.kick();
    const s = answer(t);
    expect([s.pushes().length, t.pump.reading().sizeBlocked]).toEqual([0, "unproved-spent"]);
    s.drop();
    t.clock.advance(1000);
    t.net.socket.deliver(hello(), snapshot("A\nb\nc", 3, "gap", 0));
    expect([seqs(t), t.host.r.question]).toEqual([[], null]);
    expect(t.pump.reading()).toMatchObject({ status: "unsaved", sizeBlocked: "unproved-spent" });
    const saved = t.pump.save();
    reply(t.net.sync, [hello(), resume(3), ...diskState(), flushFrame(false)]);
    await settle();
    expect(await saved).toBe("saved");
  });
});

describe("held input below the last number", () => {
  it("stays unnumbered and unsent while numbering is not allowed, and once it is takes one number, in order behind the queue, and goes", () => {
    const t = rig();
    t.host.numbering = false;
    const s = live(t);
    type(t, "b");
    holdTyped(t, "c");
    holdTyped(t, "d");
    land(s);
    t.clock.advance(60_000);
    expect([text(t), seqs(t), s.pushes().length]).toEqual(["abcd", [], 1]);
    expect(t.pump.reading()).toMatchObject({ numberingHeld: true, status: "unsaved" });
    t.host.numbering = true;
    t.pump.kick();
    expect([seqs(t), t.host.r.heldInput]).toEqual([[2], null]);
    expect(s.lastPush().updates).toMatchObject([{ clientID: "c1", seq: 2 }]);
    type(t, "e");
    t.host.numbering = false;
    holdTyped(t, "f");
    expect(seqs(t)).toEqual([2, 3]);
    t.host.numbering = true;
    t.pump.kick();
    t.pump.kick();
    expect(seqs(t)).toEqual([2, 3, 4]);
    land(s);
    expect(s.lastPush().updates.map((u) => u.seq)).toEqual([3, 4]);
    land(s);
    expect([text(t), seqs(t), s.pushes().length]).toEqual(["abcdef", [], 3]);
  });
});

describe("retirements", () => {
  it("proves a run an answer retired at once, with nothing to push, and reads saved then", () => {
    const adopted = rig();
    adopted.pump.start();
    type(adopted, "b");
    adopted.net.socket.deliver(hello(), snapshot("ab", 2, "gap", 0));
    expect([seqs(adopted), adopted.host.spent, adopted.net.socket.pushes().length]).toEqual([[], [{ id: "c1", upTo: 1 }], 0]);
    expect([adopted.pump.reading().status, adopted.pump.settledNow()]).toEqual(["saved", true]);

    const theirs = rig();
    const s = live(theirs);
    type(theirs, "b");
    s.drop();
    theirs.clock.advance(1000);
    theirs.net.socket.deliver(hello(), snapshot("z", 4, "lineage", 0, {}, L2));
    expect(theirs.host.r.question?.why).toBe("lineage");
    expect(theirs.host.spent).toEqual([{ id: "c1", upTo: 1 }]);
    theirs.host.apply(resolveQuestion(theirs.host.r, "theirs"));
    theirs.pump.kick();
    expect([text(theirs), theirs.pump.reading().status, sentPushes(theirs)]).toEqual(["z", "saved", 1]);
  });

  it("keeps a tab unsaved while a retired run is not proved, trying again at most once a second and every 30 s", () => {
    const t = rig();
    t.host.spentOk = false;
    t.pump.start();
    type(t, "b");
    t.net.socket.deliver(hello(), snapshot("ab", 2, "gap", 0));
    expect([t.host.spent.length, t.pump.reading().status, t.pump.settledNow()]).toEqual([1, "unsaved", false]);
    // Nothing is queued, and the reading still says why the tab is not saved.
    expect([seqs(t), t.pump.reading().sizeBlocked, t.pump.reading().awaitingOwner]).toEqual([[], "unproved-spent", null]);
    t.pump.kick();
    t.pump.kick();
    expect(t.host.spent).toHaveLength(1);
    t.clock.advance(PROOF_SPACING_MS);
    expect(t.host.spent).toHaveLength(2);
    t.clock.advance(PROOF_RETRY_MS - PROOF_SPACING_MS - 1);
    expect([t.host.spent.length, t.pump.reading().status]).toEqual([2, "unsaved"]);
    t.host.spentOk = true;
    t.clock.advance(1);
    expect([t.host.spent.length, t.pump.reading().status, t.pump.settledNow()]).toEqual([3, "saved", true]);
    expect(t.pump.reading().sizeBlocked).toBeNull();
    expect(t.net.socket.pushes()).toHaveLength(0);
  });

  it("gives every try in a drive that is due its turn, a retired run's record and an oversize repair alike, and a failure in it books no other drive", () => {
    const t = rig();
    t.host.maxEditableBytes = 4;
    t.host.spentOk = false;
    t.pump.start();
    type(t, "x");
    // Another lineage with another text: the reset asks and retires c1:1, whose record does not prove.
    t.net.socket.deliver(hello(), snapshot("z", 4, "lineage", 0, {}, L2));
    t.host.apply(resolveQuestion(t.host.r, "theirs"));
    t.pump.kick();
    // An unsent run whose first text is over the budget: a repair would replace it, its record first.
    type(t, "xxxx");
    edit(t, { from: 1, to: 5 });
    expect([text(t), seqs(t), unprovedRetirements(t.host.r)]).toEqual(["z", [2, 3], [{ id: "c1", upTo: 1 }]]);
    const tries = (): number[] => [1, 3].map((upTo) => t.host.spent.filter((s) => s.upTo === upTo).length);
    const before = tries();
    // With nothing kicking: the try the kicks booked for the spacing's end, then the retry timer at 30 s and at 60 s.
    t.clock.advance(60_000);
    expect(tries().map((n, i) => n - before[i])).toEqual([3, 3]);
    expect(t.pump.reading().sizeBlocked).toBe("unproved-spent");
    t.clock.advance(5000);
    t.pump.kick();
    expect(tries().map((n, i) => n - before[i])).toEqual([4, 4]);
  });

  it("books no try for the kick its own step brings back, as the app's hub sends one for every step", async () => {
    const t = rig();
    t.host.onApply = () => queueMicrotask(() => t.pump.kick());
    t.host.maxEditableBytes = 10;
    t.host.storeOk = false;
    const s = live(t);
    type(t, "x".repeat(12));
    edit(t, { from: 1, to: 13, insert: "b" });
    await settle();
    expect([t.host.spent, t.host.stores, t.pump.reading().sizeBlocked]).toEqual([[{ id: "c1", upTo: 2 }], 1, "unproved-store"]);
    for (let i = 0; i < 60; i += 1) {
      t.clock.advance(1000);
      await settle();
    }
    // The spacing's end the first step's kick booked, then the retry timer at 30 s and at 60 s.
    expect([t.host.stores, s.pushes().length, seqs(t)]).toEqual([4, 0, [1, 2]]);
  });

  it("drops a retirement's block once it is proved, before the batch it held back goes", () => {
    const t = rig(nearLimit(1, "a\nb\nc"));
    t.host.spentOk = false;
    t.pump.start();
    edit(t, { from: 0, to: 1, insert: "A" });
    t.net.socket.deliver(hello(), snapshot("a\nb\nC", 2, "gap", "unknown"));
    t.host.apply(resolveQuestion(t.host.r, "mine", "f9"));
    t.pump.kick();
    const s = answer(t);
    expect([s.pushes().length, t.pump.reading().sizeBlocked]).toEqual([0, "unproved-spent"]);
    s.drop();
    t.host.spentOk = true;
    t.clock.advance(PROOF_SPACING_MS);
    expect([t.pump.reading().sizeBlocked, t.net.sockets.length, t.net.socket.pushes().length]).toEqual([null, 3, 0]);
    answer(t);
    expect(t.net.socket.lastPush().updates).toMatchObject([{ clientID: "f9", seq: 1 }]);
  });
});
