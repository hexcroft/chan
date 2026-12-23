// The file's time and size as the server last wrote or read it on disk: a snapshot the pump takes and a flush frame that names a time report them to the host, for the tree's entry. A flush that failed, one that names no time, and every frame of a server that holds a disk conflict report nothing.

import { describe, expect, it } from "vitest";
import { answer, flushFrame, hello, live, reply, resume, rig, settle, snapshot } from "../../__tests__/replicaPump";

const SNAP_NS = "1751234567890123456";
const FLUSH_NS = "1751234999000000001";

describe("the file's time and size", () => {
  it("are reported from the snapshot the pump takes at its attach", () => {
    const t = rig();
    t.pump.start();
    t.net.socket.deliver(hello(), snapshot("a", 3, "first", "unknown", { mtime_ns: SNAP_NS, size: 9 }));
    expect(t.host.stats).toEqual([{ mtimeNs: SNAP_NS, size: 9 }]);
  });

  it("are reported from a live flush frame that names a time, with no size where it names none", () => {
    const t = rig();
    const s = live(t);
    s.deliver({ type: "flush", dirty: false, mtime_ns: FLUSH_NS, size: 12 });
    s.deliver({ type: "flush", dirty: true, mtime_ns: SNAP_NS });
    expect(t.host.stats).toEqual([{ mtimeNs: FLUSH_NS, size: 12 }, { mtimeNs: SNAP_NS, size: undefined }]);
  });

  it("are reported from the flush frames of a Save's own exchange", async () => {
    const t = rig();
    live(t);
    const saved = t.pump.save();
    reply(t.net.sync, [hello(), resume(1), { type: "conflict", active: false }, flushFrame(false), { type: "flush", dirty: false, mtime_ns: FLUSH_NS, size: 12 }]);
    await settle();
    expect({ saved: await saved, stats: t.host.stats }).toEqual({ saved: "saved", stats: [{ mtimeNs: FLUSH_NS, size: 12 }] });
  });

  it("are not reported from a flush that failed or one that names no time", () => {
    const t = rig();
    const s = live(t);
    s.deliver({ type: "flush", dirty: true, mtime_ns: FLUSH_NS, size: 12, error: "EIO" });
    s.deliver(flushFrame(false));
    expect(t.host.stats).toEqual([]);
  });

  it("are not reported while the server holds a disk conflict, from its snapshot or a flush frame after its conflict frame, and are again once the conflict ends", () => {
    const conflicted = rig();
    conflicted.pump.start();
    conflicted.net.socket.deliver(hello(), snapshot("a", 3, "first", "unknown", {
      mtime_ns: SNAP_NS, size: 9, conflicted: true, conflict_disk_mtime_ns: "1751235555000000000", conflict_disk_side: "side",
    }));
    conflicted.net.socket.deliver({ type: "flush", dirty: true, mtime_ns: SNAP_NS, size: 9 });
    const during = [...conflicted.host.stats];
    conflicted.net.socket.deliver({ type: "conflict", active: false });
    conflicted.net.socket.deliver({ type: "flush", dirty: false, mtime_ns: FLUSH_NS, size: 12 });

    const framed = rig();
    const s = answer(framed, (framed.pump.start(), framed.net.socket));
    s.deliver({ type: "conflict", active: true, disk_mtime_ns: "1751235555000000000", disk_side: "side" });
    s.deliver({ type: "flush", dirty: true, mtime_ns: SNAP_NS, size: 9 });

    expect({ during, after: conflicted.host.stats, framed: framed.host.stats }).toEqual({
      during: [], after: [{ mtimeNs: FLUSH_NS, size: 12 }], framed: [],
    });
  });
});
