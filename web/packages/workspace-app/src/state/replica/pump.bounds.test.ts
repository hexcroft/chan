// The byte bounds the pump hands the engine, at their edges and measured over the whole request as sent: a socket batch fills to 8 MiB, one update alone may take a socket frame to 16 MiB less one byte, and a sync request goes through 64 MiB inclusive, envelope and all. Texts are mostly control characters, one byte each but six once escaped, to keep them short.

import { ChangeSet } from "@codemirror/state";
import { describe, expect, it } from "vitest";
import { hello, L1, live, resume, rig, type } from "../../__tests__/replicaPump";
import { sha256Hex } from "./sha256";

const MiB = 1024 * 1024;
const ESC = "\u0001";

/// A text whose JSON-escaped form is exactly `bytes` long.
function filler(bytes: number): string {
  const n = Math.floor(bytes / 6);
  return ESC.repeat(n) + "x".repeat(bytes - 6 * n);
}

/// The updates of `texts` typed one after another at the end of `a`.
function updates(texts: string[]): { clientID: string; changes: unknown; seq: number }[] {
  let at = 1;
  return texts.map((insert, i) => {
    const u = { clientID: "c1", changes: ChangeSet.of({ from: at, insert }, at).toJSON(), seq: i + 1 };
    at += insert.length;
    return u;
  });
}

/// The socket frame of one push of `texts` at version 1. The fixed part of a frame or request is measured around a one-character text, less that character: an empty insert has no section of its own.
function frameBytes(texts: string[]): number {
  return JSON.stringify({ type: "push", version: 1, epoch: L1, updates: updates(texts) }).length;
}

/// The sync request that carries one push of `text` from the attachment at version 1.
function requestBytes(text: string): number {
  const push = { type: "push", version: 1, epoch: L1, updates: updates([text]) };
  return JSON.stringify({ path: "n.md", w: "w1", client: "c1", epoch: L1, version: 1, base_sha256: sha256Hex("a"), push }).length;
}

describe("the socket's bounds", () => {
  it("fills a batch to 8 MiB inclusive, and stops before the update that would pass it", () => {
    const first = filler(4 * MiB);
    for (const [bytes, carried] of [[8 * MiB, [1, 2]], [8 * MiB + 1, [1]]] as const) {
      const second = filler(bytes - (frameBytes([first, "x"]) - 1));
      expect(frameBytes([first, second])).toBe(bytes);
      const t = rig();
      t.host.maxEditableBytes = 64 * MiB;
      t.pump.start();
      type(t, first);
      type(t, second);
      const s = t.net.socket;
      s.deliver(hello(), resume(1));
      expect(s.lastPush().updates.map((u) => u.seq)).toEqual(carried);
    }
  }, 60_000);

  it("sends one update whose frame is 16 MiB less one byte by the socket, and one whose frame reaches 16 MiB by the sync route", () => {
    for (const bytes of [16 * MiB - 1, 16 * MiB]) {
      const insert = filler(bytes - (frameBytes(["x"]) - 1));
      expect(frameBytes([insert])).toBe(bytes);
      const t = rig();
      t.host.maxEditableBytes = 64 * MiB;
      const s = live(t);
      type(t, insert);
      if (bytes < 16 * MiB) {
        expect([s.pushes().length, t.net.syncs.length]).toEqual([1, 0]);
        expect(JSON.stringify(s.lastPush()).length).toBe(bytes);
      } else {
        expect([s.pushes().length, t.net.syncs.length]).toEqual([0, 1]);
        expect(t.net.sync.body.push?.updates.map((u) => u.seq)).toEqual([1]);
      }
    }
  }, 60_000);
});

describe("the sync route's bound", () => {
  it("carries a request of 64 MiB whole, and not one a byte over it, which is named as a size block", () => {
    for (const bytes of [64 * MiB, 64 * MiB + 1]) {
      const insert = filler(bytes - (requestBytes("x") - 1));
      expect(requestBytes(insert)).toBe(bytes);
      const t = rig();
      t.host.maxEditableBytes = 128 * MiB;
      live(t);
      type(t, insert);
      if (bytes === 64 * MiB) {
        expect(t.net.syncs).toHaveLength(1);
        expect(JSON.stringify(t.net.sync.body).length).toBe(bytes);
      } else {
        expect(t.net.syncs).toHaveLength(0);
        expect(t.pump.reading().sizeBlocked).toBe("over-budget");
        expect(t.host.r.held.get("c1")?.sentUpTo).toBe(0);
      }
    }
  }, 120_000);
});
