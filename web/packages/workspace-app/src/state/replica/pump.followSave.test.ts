// An explicit Save while a pumped document's place is being found out (its pump follows the moved file, or checks whether the file is gone) answers `moving` at once and sends nothing: where a write would land is not known yet. A Save still waiting behind an exchange when a follow starts answers the same way in that turn and is never sent after. A Save whose own exchange the follow cuts short answers what that exchange already read of a failure, the error of its forced flush read just ahead of the word included, and otherwise unknown, never a result the cut itself decides.

import { describe, expect, it } from "vitest";
import { ATTACH_RETRY_MIN_MS, createPump, type PumpSocket, type SaveResult } from "./pump";
import {
  diskState,
  echo,
  errorFrame,
  FakeClock,
  FakeHost,
  FakeNet,
  flushFrame,
  hello,
  L1,
  live,
  load,
  pushFailed,
  pushOk,
  reply,
  resume,
  rig,
  saveTyping,
  settle,
  snapshot,
  type,
  type Rig,
} from "../../__tests__/replicaPump";
import type { PushFrame } from "./wire";

const A = "n.md";
const B = "docs/b.md";
const X = "5e".repeat(16);

function moved(from: string, to: string, done: boolean): Record<string, unknown> {
  return { type: "moved", from, to, epoch: L1, intent_id: X, done };
}

/// A network whose sockets never open: every attach goes over the sync route.
class SyncOnlyNet extends FakeNet {
  override openSocket(): PumpSocket {
    throw new Error("no sockets here");
  }
}

/// What a Save has answered so far: undefined while it has not.
function answerOf(saving: Promise<SaveResult>): { result: SaveResult | undefined } {
  const seen: { result: SaveResult | undefined } = { result: undefined };
  void saving.then((result) => {
    seen.result = result;
  });
  return seen;
}

describe("an explicit Save while the place of the file is being found out", () => {
  it("answers moving at once during a follow, sending nothing and asking no flush, and the follow's lookup stays attach-only", async () => {
    const t = rig();
    const s = live(t);
    type(t, "b");
    s.deliver(moved(A, B, false));
    const seen = answerOf(t.pump.save());
    await settle();
    const answered = { result: seen.result, syncs: t.net.syncs.length, sockets: t.net.sockets.length };
    t.clock.advance(ATTACH_RETRY_MIN_MS);
    const lookup = t.net.socket;
    lookup.deliver(hello());

    expect({ answered, dials: t.net.dials.slice(1), lookupSent: lookup.sent }).toEqual({
      answered: { result: "moving", syncs: 0, sockets: 1 },
      dials: [{ via: "ws", path: A }],
      lookupSent: [],
    });
  });

  it("answers moving at once while an absence check is out, sending nothing", async () => {
    const t = rig();
    t.pump.start();
    type(t, "b");
    t.net.socket.deliver(hello(), errorFrame("attach-failed"));
    const seen = answerOf(t.pump.save());
    await settle();

    expect({ result: seen.result, syncs: t.net.syncs.length, sockets: t.net.sockets.length, probes: t.host.probes.length })
      .toEqual({ result: "moving", syncs: 0, sockets: 1, probes: 1 });
  });

  it("answers a Save left waiting behind a sync prefix as moving in the turn a follow starts inside that prefix, and never sends it", async () => {
    const host = new FakeHost(load("a"));
    const net = new SyncOnlyNet();
    const clock = new FakeClock();
    const t: Rig = { host, net, clock, pump: createPump(host, net, clock) };
    t.pump.start();
    reply(t.net.sync, [hello(), resume(1), ...diskState()]);
    await settle();
    type(t, "b");
    const carry = t.net.sync;
    const pushed = carry.body.push!;
    const seen = answerOf(t.pump.save());
    await settle();
    const waiting = { result: seen.result, syncs: t.net.syncs.length };
    reply(carry, [hello(), resume(1), ...diskState(), echo(pushed), pushOk(2), moved(A, B, false)]);
    await settle();
    const started = { result: seen.result, syncs: t.net.syncs.length, following: t.pump.following()?.phase };
    t.clock.advance(ATTACH_RETRY_MIN_MS);
    await settle();
    const lookup = t.net.sync.body;

    expect({ waiting, started, syncs: t.net.syncs.length, lookup: { push: lookup.push, flush: lookup.flush } }).toEqual({
      waiting: { result: undefined, syncs: 2 },
      started: { result: "moving", syncs: 2, following: "old-path" },
      syncs: 3,
      lookup: { push: undefined, flush: undefined },
    });
  });

  it("answers a Save whose exchange a follow cuts short unknown, never what the cut decides, or the record failure its own exchange read", async () => {
    const tooLarge = rig();
    const s = live(tooLarge);
    s.deliver(errorFrame("doc-too-large"));
    const cut = answerOf(tooLarge.pump.save());
    await settle();
    const out = tooLarge.net.syncs.length;
    tooLarge.pump.moveHint("provisional");
    await settle();

    const failed = rig();
    live(failed);
    const saving = answerOf(saveTyping(failed, "b"));
    reply(failed.net.sync, [hello(), resume(1), ...diskState(), pushFailed(1), moved(A, B, false)]);
    await settle();

    expect({ out, cut: cut.result, failed: saving.result, following: failed.pump.following()?.phase })
      .toEqual({ out: 1, cut: "unknown", failed: "record-failed", following: "old-path" });
  });
});

describe("controls", () => {
  // Green at both: a Save once a follow has committed goes out as any Save, with its flush, and answers what its own exchange says.
  it("a Save after the follow committed goes out with its flush and answers saved", async () => {
    const t = rig();
    const s = live(t);
    s.deliver(moved(A, B, false));
    t.clock.advance(ATTACH_RETRY_MIN_MS);
    t.net.socket.deliver(hello(), moved(A, B, true));
    t.net.socket.deliver(hello(), resume(1));
    const saving = t.pump.save();
    const body = t.net.sync.body;
    reply(t.net.sync, [hello(), resume(1), ...diskState(), flushFrame(false)]);
    await settle();

    expect({ at: t.host.at, flush: body.flush, result: await saving }).toEqual({ at: { path: B, renames: 1 }, flush: true, result: "saved" });
  });
});

describe("a Save whose own reply read the error of its forced flush, with a word behind it that the place is unresolved", () => {
  /// A live socket, a Save carrying `b`, and its reply in order: the resume with its own disk state, the push's echo and ok, the forced flush's error, then `behind`.
  async function failedFlushThen(t: Rig, ...behind: unknown[]): Promise<SaveResult> {
    live(t);
    const saving = saveTyping(t, "b");
    const p = t.net.sync.body.push!;
    reply(t.net.sync, [hello(), resume(1), ...diskState(), echo(p), pushOk(2), flushFrame(true, "EIO"), ...behind]);
    await settle();
    return saving;
  }

  it("answers flush-error when a move behind it starts a follow, the error latched", async () => {
    const t = rig();
    const result = await failedFlushThen(t, moved(A, B, false));

    expect({ result, following: t.pump.following()?.phase, error: t.pump.reading().flushError }).toEqual({ result: "flush-error", following: "old-path", error: "EIO" });
  });

  it("answers flush-error when a removed behind it starts the check", async () => {
    const t = rig();
    const result = await failedFlushThen(t, { type: "removed" });

    expect({ result, checking: t.pump.reading().checking }).toEqual({ result: "flush-error", checking: true });
  });

  // Green at both: with nothing behind it the forced flush is the reply's last frame.
  it("answers flush-error with nothing behind it", async () => {
    const t = rig();
    const result = await failedFlushThen(t);

    expect({ result, following: t.pump.following(), error: t.pump.reading().flushError }).toEqual({ result: "flush-error", following: null, error: "EIO" });
  });

  // Green at both: an error the server restates ahead of the push's reply is the disk's state, not this Save's flush.
  it("answers unknown when the only error was restated ahead of the push's reply, and a move behind that reply starts a follow", async () => {
    const t = rig();
    live(t);
    const saving = saveTyping(t, "b");
    const p = t.net.sync.body.push!;
    reply(t.net.sync, [hello(), resume(1), ...diskState(), flushFrame(true, "EIO"), echo(p), pushOk(2), moved(A, B, false)]);
    await settle();

    expect({ result: await saving, following: t.pump.following()?.phase }).toEqual({ result: "unknown", following: "old-path" });
  });
});

describe("a Save whose own reply read the error of its forced flush, with a stop behind it", () => {
  /// A live socket, a Save carrying `b`, and its reply: the resume with its own disk state, then what `rest` gives for the push the Save carried. The Save's answer, and what the pump reads after it.
  async function savedThen(rest: (pushed: PushFrame) => unknown[]) {
    const t = rig();
    live(t);
    const saving = saveTyping(t, "b");
    const p = t.net.sync.body.push!;
    reply(t.net.sync, [hello(), resume(1), ...diskState(), ...rest(p)]);
    await settle();
    const reading = t.pump.reading();
    return { result: await saving, stop: reading.stop, unverified: reading.unverified, flushError: reading.flushError };
  }

  it.each([
    ["a done:true on the live attachment", moved(A, B, true), { stop: "moved", unverified: true }],
    ["a moved with no fields", { type: "moved" }, { stop: "moved", unverified: true }],
    ["the server's move-unverified", errorFrame("move-unverified", "The move could not be verified."), { stop: "moved", unverified: true }],
    ["the server's version-overflow", errorFrame("version-overflow"), { stop: "version-overflow", unverified: false }],
  ])("answers flush-error when %s stops the load behind it, the stop kept", async (_what, behind, stopped) => {
    expect(await savedThen((p) => [echo(p), pushOk(2), flushFrame(true, "EIO"), behind])).toEqual({ result: "flush-error", ...stopped, flushError: "EIO" });
  });

  // Green at both: with no error of the Save's own forced flush read, the stop answers.
  it("answers stopped when a move nothing proves stops the load behind a clean forced flush", async () => {
    expect(await savedThen((p) => [echo(p), pushOk(2), flushFrame(false), moved(A, B, true)])).toEqual({ result: "stopped", stop: "moved", unverified: true, flushError: null });
  });

  // Green at both: an error the server restates after the resume's own disk state, ahead of the push's reply, is the disk's state, not this Save's flush.
  it("answers stopped when the only error was restated ahead of the push's reply and a move nothing proves stops the load", async () => {
    expect(await savedThen((p) => [flushFrame(true, "EIO"), echo(p), pushOk(2), moved(A, B, true)])).toEqual({ result: "stopped", stop: "moved", unverified: true, flushError: "EIO" });
  });

  // Green at both: the disk state an answer carries is no flush of this Save, whether a resume's own state or a snapshot with the error the server restates after it.
  it.each([
    ["an error in the resume's own disk state", [hello(), resume(1), { type: "conflict", active: false }, flushFrame(true, "EIO"), moved(A, B, true)]],
    ["the error restated after a snapshot", [hello(), snapshot("a", 1, "gap", 0), flushFrame(true, "EIO"), moved(A, B, true)]],
  ])("answers stopped when a Save carrying nothing reads %s and a move nothing proves stops the load", async (_what, frames) => {
    const t = rig();
    live(t);
    const saving = t.pump.save();
    reply(t.net.sync, frames);
    await settle();

    expect({ result: await saving, stop: t.pump.reading().stop, unverified: t.pump.reading().unverified }).toEqual({ result: "stopped", stop: "moved", unverified: true });
  });

  // Green at both: a failed push suppresses the forced flush, so a flush error read after it is no answer of this Save's flush.
  it.each([
    ["nothing", [], "record-failed", null],
    ["a move nothing proves", [moved(A, B, true)], "stopped", "moved"],
  ] as const)("answers as a failed push does when a flush with an error follows the push-failed and %s comes behind it", async (_what, behind, result, stop) => {
    expect(await savedThen(() => [pushFailed(1, "quota"), flushFrame(true, "EIO"), ...behind])).toMatchObject({ result, stop });
  });
});
