// The disk side a pump's reading keeps for a disk conflict: its time and name as a live frame or a snapshot names them, a frame's missing time read as a conflict over a file that is gone (null), kept through a lost socket, a retry and a freeze until an inactive frame or a conflict-free snapshot, and each change of it told to the reading's readers.

import { describe, expect, it } from "vitest";
import { hello, live, rig, snapshot } from "../../__tests__/replicaPump";

describe("the disk side of a conflict", () => {
  it("is the time and name a live frame names, its time null where the frame names none", () => {
    const t = rig();
    const s = live(t);
    s.deliver({ type: "conflict", active: true, disk_mtime_ns: "700", disk_side: "d1" });
    const named = t.pump.reading().conflictDisk;
    s.deliver({ type: "conflict", active: true, disk_side: "d2" });

    expect({ named, gone: t.pump.reading().conflictDisk }).toStrictEqual({
      named: { mtimeNs: "700", side: "d1" },
      gone: { mtimeNs: null, side: "d2" },
    });
  });

  it("is what a snapshot's conflict names, and a conflict-free snapshot ends it", () => {
    const t = rig();
    const s = live(t);
    s.deliver({ type: "conflict", active: true, disk_mtime_ns: "700", disk_side: "d1" });
    s.drop();
    t.clock.advance(1000);
    t.net.socket.deliver(hello(), snapshot("a", 1, "gap", 0, { conflicted: true, conflict_disk_mtime_ns: null, conflict_disk_side: "d3" }));
    const conflicted = t.pump.reading().conflictDisk;
    t.net.socket.drop();
    t.clock.advance(1000);
    t.net.socket.deliver(hello(), snapshot("a", 1, "gap", 0, { conflicted: false }));

    expect({ conflicted, clean: t.pump.reading().conflictDisk }).toStrictEqual({
      conflicted: { mtimeNs: null, side: "d3" },
      clean: null,
    });
  });

  it("ends with an inactive frame", () => {
    const t = rig();
    const s = live(t);
    s.deliver({ type: "conflict", active: true, disk_mtime_ns: "700", disk_side: "d1" });
    s.deliver({ type: "conflict", active: false });

    expect(t.pump.reading()).toMatchObject({ conflict: false, conflictDisk: null });
  });

  it("stays through a lost socket, its retry, a freeze and a thaw", () => {
    const t = rig();
    const s = live(t);
    s.deliver({ type: "conflict", active: true, disk_mtime_ns: "700", disk_side: "d1" });
    s.drop();
    const dropped = t.pump.reading().conflictDisk;
    t.clock.advance(1000);
    const retried = t.pump.reading().conflictDisk;
    t.pump.freeze();
    const frozen = t.pump.reading().conflictDisk;
    t.pump.thaw();

    const side = { mtimeNs: "700", side: "d1" };
    expect({ dropped, retried, frozen, thawed: t.pump.reading().conflictDisk }).toStrictEqual({ dropped: side, retried: side, frozen: side, thawed: side });
  });

  it("tells the reading's readers of each change of the side's name or time, and of nothing else", () => {
    const t = rig();
    const s = live(t);
    s.deliver({ type: "conflict", active: true, disk_mtime_ns: "700", disk_side: "d1" });
    const at = t.host.changes;
    s.deliver({ type: "conflict", active: true, disk_mtime_ns: "700", disk_side: "d2" });
    const renamed = t.host.changes - at;
    s.deliver({ type: "conflict", active: true, disk_mtime_ns: "800", disk_side: "d2" });
    const moved = t.host.changes - at - renamed;
    s.deliver({ type: "conflict", active: true, disk_mtime_ns: "800", disk_side: "d2" });

    expect({ renamed, moved, same: t.host.changes - at - renamed - moved }).toEqual({ renamed: 1, moved: 1, same: 0 });
  });
});
