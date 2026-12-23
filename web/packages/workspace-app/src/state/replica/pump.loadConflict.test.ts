// A pump made over a disk conflict its load already knew of: it holds that conflict and its disk side from its first reading, before it dials, through a socket that says nothing, a hello, a resume on either transport, a lost socket and its retry, a freeze and a thaw. A `conflict` frame on either transport or a snapshot replaces or ends it as it does one a frame started, a read's fresher side updates it, and while it holds no flush frame's time and size are reported as the file's.

import { describe, expect, it } from "vitest";
import { diskState, FakeClock, FakeHost, FakeNet, flushFrame, hello, load, reply, resume, settle, snapshot, type Rig } from "../../__tests__/replicaPump";
import { createPump, type ConflictDiskSide } from "./pump";

const LOADED: ConflictDiskSide = { mtimeNs: "200", side: "s1" };
const FLUSH_NS = "1751234999000000001";

/// A pump over "a" at version 1, made over the conflict side `disk`, not started.
function made(disk: ConflictDiskSide | null): Rig {
  const host = new FakeHost(load("a"));
  const net = new FakeNet();
  const clock = new FakeClock();
  return { host, net, clock, pump: createPump(host, net, clock, disk) };
}

function held(t: Rig): { conflict: boolean; conflictDisk: ConflictDiskSide | null } {
  const { conflict, conflictDisk } = t.pump.reading();
  return { conflict, conflictDisk };
}

describe("a pump made over a conflict its load knew of", () => {
  it("reads that conflict and its side before it starts, does not read saved, and its start tells its readers of no change", () => {
    const t = made(LOADED);
    const unstarted = { ...held(t), saved: t.pump.reading().status === "saved", dialed: t.net.sockets.length };
    t.pump.start();

    expect({ unstarted, started: held(t), told: t.host.changes }).toStrictEqual({
      unstarted: { conflict: true, conflictDisk: LOADED, saved: false, dialed: 0 },
      started: { conflict: true, conflictDisk: LOADED },
      told: 0,
    });
  });

  it("keeps a side whose time is null, a conflict over a file that is gone", () => {
    const t = made({ mtimeNs: null, side: "gone" });

    expect(held(t)).toStrictEqual({ conflict: true, conflictDisk: { mtimeNs: null, side: "gone" } });
  });

  it("keeps it over a socket that says nothing, a hello, a resume, a lost socket and its retry, a freeze and a thaw", () => {
    const t = made(LOADED);
    t.pump.start();
    const silent = held(t);
    t.net.socket.deliver(hello());
    const greeted = held(t);
    t.net.socket.deliver(resume(1));
    const resumed = held(t);
    t.net.socket.drop();
    const dropped = held(t);
    t.clock.advance(1000);
    t.net.socket.deliver(hello(), resume(1));
    const retried = held(t);
    t.pump.freeze();
    const frozen = held(t);
    t.pump.thaw();

    const kept = { conflict: true, conflictDisk: LOADED };
    expect({ silent, greeted, resumed, dropped, retried, frozen, thawed: held(t), sockets: t.net.sockets.length }).toStrictEqual({
      silent: kept, greeted: kept, resumed: kept, dropped: kept, retried: kept, frozen: kept, thawed: kept, sockets: 3,
    });
  });

  it("keeps it over a Save's exchange whose resume no conflict state has followed yet", async () => {
    const t = made(LOADED);
    t.pump.start();
    t.net.socket.deliver(hello(), resume(1));
    void t.pump.save();
    reply(t.net.sync, [hello(), resume(1)]);
    await settle();

    expect(held(t)).toStrictEqual({ conflict: true, conflictDisk: LOADED });
  });

  it("ends it at the inactive conflict state a Save's exchange carries after its resume", async () => {
    const t = made(LOADED);
    t.pump.start();
    t.net.socket.deliver(hello(), resume(1));
    const before = held(t);
    const saved = t.pump.save();
    reply(t.net.sync, [hello(), resume(1), ...diskState(), flushFrame(false)]);
    await settle();

    expect({ before, after: held(t), saved: await saved }).toStrictEqual({
      before: { conflict: true, conflictDisk: LOADED },
      after: { conflict: false, conflictDisk: null },
      saved: "saved",
    });
  });

  it("takes the side an active conflict frame names in its place, the time null where the frame names none", () => {
    const t = made(LOADED);
    t.pump.start();
    t.net.socket.deliver(hello(), resume(1), { type: "conflict", active: true, disk_side: "s2" });

    expect(held(t)).toStrictEqual({ conflict: true, conflictDisk: { mtimeNs: null, side: "s2" } });
  });

  it("ends it at an inactive conflict frame", () => {
    const t = made(LOADED);
    t.pump.start();
    t.net.socket.deliver(hello(), resume(1));
    const before = held(t);
    t.net.socket.deliver({ type: "conflict", active: false });

    expect({ before, after: held(t), saved: t.pump.reading().status }).toStrictEqual({
      before: { conflict: true, conflictDisk: LOADED },
      after: { conflict: false, conflictDisk: null },
      saved: "saved",
    });
  });

  it("ends it at a conflict-free snapshot, whose time and size are the file's", () => {
    const t = made(LOADED);
    t.pump.start();
    const before = held(t);
    t.net.socket.deliver(hello(), snapshot("a", 1, "first", "unknown", { mtime_ns: FLUSH_NS, size: 1 }));

    expect({ before, after: held(t), stats: t.host.stats }).toStrictEqual({
      before: { conflict: true, conflictDisk: LOADED },
      after: { conflict: false, conflictDisk: null },
      stats: [{ mtimeNs: FLUSH_NS, size: 1 }],
    });
  });

  it("takes the side a conflicted snapshot names in its place, and reports no file time from it", () => {
    const t = made(LOADED);
    t.pump.start();
    const before = held(t);
    t.net.socket.deliver(hello(), snapshot("a", 1, "first", "unknown", {
      mtime_ns: FLUSH_NS, size: 1, conflicted: true, conflict_disk_mtime_ns: "900", conflict_disk_side: "s9",
    }));

    expect({ before, after: held(t), stats: t.host.stats }).toStrictEqual({
      before: { conflict: true, conflictDisk: LOADED },
      after: { conflict: true, conflictDisk: { mtimeNs: "900", side: "s9" } },
      stats: [],
    });
  });

  it("takes the fresher side a read names, before any frame", () => {
    const t = made(LOADED);
    t.pump.heardConflictDisk({ mtimeNs: "300", side: "s3" });
    const unstarted = held(t);
    t.pump.start();
    t.net.socket.deliver(hello(), resume(1));
    t.pump.heardConflictDisk({ mtimeNs: null, side: "s4" });

    expect({ unstarted, live: held(t) }).toStrictEqual({
      unstarted: { conflict: true, conflictDisk: { mtimeNs: "300", side: "s3" } },
      live: { conflict: true, conflictDisk: { mtimeNs: null, side: "s4" } },
    });
  });

  it("reports no flush frame's time and size as the file's while it holds, and reports them again once an inactive frame ends it", () => {
    const t = made(LOADED);
    t.pump.start();
    t.net.socket.deliver(hello(), resume(1), { type: "flush", dirty: true, mtime_ns: "100", size: 1 });
    const during = { held: held(t), stats: [...t.host.stats] };
    t.net.socket.deliver({ type: "conflict", active: false }, { type: "flush", dirty: false, mtime_ns: FLUSH_NS, size: 1 });

    expect({ during, after: t.host.stats }).toStrictEqual({
      during: { held: { conflict: true, conflictDisk: LOADED }, stats: [] },
      after: [{ mtimeNs: FLUSH_NS, size: 1 }],
    });
  });
});

describe("a pump made over no conflict", () => {
  it("reads clean and saved before it starts, and a read's side starts no conflict", () => {
    const t = made(null);
    t.pump.heardConflictDisk({ mtimeNs: "300", side: "s3" });

    expect({ ...held(t), status: t.pump.reading().status }).toStrictEqual({ conflict: false, conflictDisk: null, status: "saved" });
  });
});
