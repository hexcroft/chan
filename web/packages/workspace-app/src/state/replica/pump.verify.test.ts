import { describe, expect, it } from "vitest";
import {
  diskState,
  hello,
  L1,
  live,
  load,
  peer,
  peerEntry,
  reply,
  resume,
  rig,
  seqs,
  settle,
  snapshot,
  text,
  type,
  type Rig,
} from "../../__tests__/replicaPump";

/// A pump over a load of `content` that must find `content` in the file before it stands on it, started with its first socket dialing.
function verifying(content: string): Rig {
  const t = rig(load(content));
  t.host.verifyText = content;
  t.pump.start();
  return t;
}

describe("a load that verifies the file", () => {
  it("reads unsaved until the first answer matches, by a snapshot of the text or an empty resume over it, and then goes on", () => {
    for (const how of ["snapshot", "resume"]) {
      const t = verifying("a");
      expect([how, t.pump.reading().verifying, t.pump.reading().status === "saved"]).toEqual([how, true, false]);
      expect([how, t.pump.settledNow()]).toEqual([how, false]);
      const answerFrame = how === "snapshot" ? snapshot("a", 1, "gap", 0) : resume(1);
      t.net.socket.deliver(hello(), answerFrame);
      expect([how, t.host.verifiedCalls, t.pump.reading().verifying, t.pump.reading().status]).toEqual([how, 1, false, "saved"]);
      type(t, "b");
      expect([how, t.net.socket.lastPush().updates.map((u) => u.seq)]).toEqual([how, [1]]);
    }
  });

  it("asks on a snapshot of another text, keeping T, with nothing queued and T empty", () => {
    const t = verifying("");
    t.net.socket.deliver(hello(), snapshot("x", 2, "gap", 0));
    expect(text(t)).toBe("");
    expect(t.host.r.question).toMatchObject({ why: "no-base", base: null });
    expect(t.host.r.question?.theirs.text.toString()).toBe("x");
    expect([t.host.verifiedCalls, t.pump.reading().verifying, t.pump.reading().status]).toEqual([1, false, "unsaved"]);
  });

  it("asks on a snapshot of another text with edits queued, keeping T and pushing nothing", () => {
    const t = verifying("a\nb");
    type(t, "!");
    t.net.socket.deliver(hello(), snapshot("a\nb\nc", 2, "gap", 0));
    expect(text(t)).toBe("a\nb!");
    expect(t.host.r.question?.why).toBe("no-base");
    expect(t.net.socket.pushes()).toHaveLength(0);
  });

  it("never lets a resume carrying an update move T: it attaches again for a snapshot and judges that, sure that nothing it never sent landed", () => {
    const t = verifying("a");
    const first = t.net.socket;
    first.deliver(hello(), resume(1, L1, [peerEntry(1, { from: 0, insert: "P" })]));
    expect(text(t)).toBe("a");
    expect(first.closed).toBe(true);
    expect([t.net.sockets.length, t.net.socket.query.snapshot]).toEqual([2, 1]);
    expect(t.pump.reading().verifying).toBe(true);
    t.net.socket.deliver(hello(), snapshot("Pa", 2, "gap", 0));
    expect(text(t)).toBe("a");
    expect(t.host.r.question?.theirs.text.toString()).toBe("Pa");
    expect(t.host.r.question?.unknownOutcome).toBe(false);
    expect(t.host.verifiedCalls).toBe(1);
  });

  it("never lets a live update move T while a check is still open", () => {
    const t = rig(load("a"));
    const s = live(t);
    t.host.verifyText = "a";
    s.deliver(peer(1, { from: 0, insert: "P" }, 1));
    expect(text(t)).toBe("a");
    expect(s.closed).toBe(true);
    expect(t.net.socket.query.snapshot).toBe(1);
  });

  it("judges an answer over the sync route the same way", async () => {
    const t = verifying("a");
    t.net.socket.drop();
    reply(t.net.sync, [hello(), resume(1, L1, [peerEntry(1, { from: 0, insert: "P" })]), ...diskState()]);
    await settle();
    expect(text(t)).toBe("a");
    expect(t.pump.reading().verifying).toBe(true);
    expect(t.net.socket.query.snapshot).toBe(1);
    t.net.socket.drop();
    expect(t.net.sync.body.snapshot).toBe(1);
    reply(t.net.sync, [hello(), snapshot("Pa", 2, "gap", 0)]);
    await settle();
    expect([text(t), seqs(t), t.host.r.question?.why]).toEqual(["a", [], "no-base"]);
    expect(t.host.verifiedCalls).toBe(1);
  });

  it("takes an empty resume as no proof when S is not the text the file must hold, and judges a snapshot instead", () => {
    const t = rig(load("a"));
    t.host.verifyText = "b";
    t.pump.start();
    const first = t.net.socket;
    first.deliver(hello(), resume(1));
    expect([first.closed, t.net.sockets.length, t.net.socket.query.snapshot]).toEqual([true, 2, 1]);
    expect([t.host.verifiedCalls, t.pump.reading().verifying]).toEqual([0, true]);
  });

  it("retries in backoff a server that answers the snapshot it was asked for with a resume again, moving nothing", () => {
    const t = verifying("a");
    t.net.socket.deliver(hello(), resume(1, L1, [peerEntry(1, { from: 0, insert: "P" })]));
    const second = t.net.socket;
    second.deliver(hello(), resume(1, L1, [peerEntry(1, { from: 0, insert: "P" })]));
    expect([second.closed, t.net.sockets.length, text(t)]).toEqual([true, 2, "a"]);
    t.clock.advance(1000);
    expect([t.net.sockets.length, t.net.socket.query.snapshot]).toEqual([3, 1]);
  });
});
