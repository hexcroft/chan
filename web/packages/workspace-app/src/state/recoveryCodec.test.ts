import { describe, expect, it } from "vitest";
import { ChangeSet } from "@codemirror/state";
import { draftClientPath, storageKeyPart } from "../api/fileIdentity";
import {
  applyLocalTransaction,
  loadReplica,
  noteHello,
  serializeForRecovery,
  type Replica,
} from "./replica/replica";
import type { ReplicaCopy } from "./replica/wire";
import {
  LEGACY_CONSUMED_KEY,
  LEGACY_PREFIXES,
  RECOVERY_PREFIX,
  SPENT_PREFIX,
  classifyStorageError,
  classifyStored,
  copyKey,
  copyPathPrefix,
  copyUnits,
  encodeCopy,
  isCopyId,
  parseCopyKey,
  type CopyEnvelope,
  type CopyPath,
  type CopyValue,
} from "./recoveryCodec";

const P: CopyPath = { root: "/w/a:b%c", draft: false, part: "dir/x:y%z.md" };
const ID = "6f0c1d0e-7a3b-4c5d-9e8f-0a1b2c3d4e5f";
const KEY = copyKey(P, ID, null);

function envelopeOf(kind: string, gen: number, lock: boolean, path: CopyPath = P): CopyEnvelope {
  return {
    format: 2, kind, root: path.root, draft: path.draft, part: path.part, id: ID,
    history: "h1", gen, preds: [{ key: `${copyPathPrefix(P)}old~2`, gen: 2 }], writtenAt: 1765843200000,
    lock, lineage: [{ id: "c1", upTo: 4 }], unverifiedLost: [{ id: "c0", key: null, gen: null }],
  };
}

const TEXT: CopyValue = { ...envelopeOf("text", 3, true), kind: "text", text: "hello\nworld" };

function edit(r: Replica, from: number, insert: string): Replica {
  return applyLocalTransaction(r, ChangeSet.of({ from, insert }, r.state.doc.length)).replica;
}

function loaded(content: string): Replica {
  return loadReplica({
    workspaceWindow: true, draft: false, editableText: true, content,
    authorityEpoch: "e".repeat(32), authorityVersion: 1, mtimeNs: "100", maxEditableBytes: 2097152,
  }, ID);
}

/// A live copy under ID: S "ab", T "Qab".
function liveCopy(): ReplicaCopy {
  return JSON.parse(JSON.stringify(serializeForRecovery(edit(loaded("ab"), 0, "Q"))));
}

/// A stopped copy under ID: T "Xab" as text only.
function plainCopy(): ReplicaCopy {
  return JSON.parse(JSON.stringify(serializeForRecovery(noteHello(edit(loaded("ab"), 0, "X"), undefined).replica)));
}

function replicaValue(copy: ReplicaCopy = liveCopy()): CopyValue {
  return { ...envelopeOf("replica", 3, true), kind: "replica", copy };
}

/// The stored JSON of `v` with one field changed.
function rawWith(v: CopyValue, mutate: (o: any) => void): string {
  const o = JSON.parse(encodeCopy(v));
  mutate(o);
  return JSON.stringify(o);
}

describe("copy keys", () => {
  it("encode root and part, so `:` and `%` in them round-trip", () => {
    expect(KEY).toBe(`chan:recovery:%2Fw%2Fa%3Ab%25c:f:dir%2Fx%3Ay%25z.md:${ID}`);
    expect(parseCopyKey(KEY)).toEqual({ ...P, id: ID, gen: null });
  });

  it("name an unprotected key's generation after a tilde", () => {
    expect(copyKey(P, ID, 7)).toBe(`${copyPathPrefix(P)}${ID}~7`);
    expect(parseCopyKey(copyKey(P, ID, 7))).toEqual({ ...P, id: ID, gen: 7 });
    expect(parseCopyKey(copyKey(P, ID, 0))).toEqual({ ...P, id: ID, gen: 0 });
  });

  it("keep a draft's part, which holds a colon and an encoded id", () => {
    const { draft, part } = storageKeyPart(draftClientPath({ path: "untitled/draft.md", draft_id: "d%1" }));
    expect([draft, part]).toEqual([true, "d%251:untitled/draft.md"]);
    const path: CopyPath = { root: "/w", draft, part };
    const key = copyKey(path, "c1", 2);
    expect(key).toBe("chan:recovery:%2Fw:d:d%25251%3Auntitled%2Fdraft.md:c1~2");
    expect(parseCopyKey(key)).toEqual({ ...path, id: "c1", gen: 2 });
  });

  it("keep the empty standalone root", () => {
    const path: CopyPath = { root: "", draft: false, part: "a.md" };
    expect(copyKey(path, "c1", null)).toBe("chan:recovery::f:a.md:c1");
    expect(parseCopyKey("chan:recovery::f:a.md:c1")).toEqual({ ...path, id: "c1", gen: null });
  });

  it("end a path's prefix with a colon, so no other path's key starts with it", () => {
    const short = copyPathPrefix({ root: "r", draft: false, part: "b" });
    expect(copyKey({ root: "r", draft: false, part: "b" }, "c1", null).startsWith(short)).toBe(true);
    expect(copyKey({ root: "r", draft: false, part: "bc" }, "c1", null).startsWith(short)).toBe(false);
    expect(copyKey({ root: "r", draft: true, part: "b" }, "c1", null).startsWith(short)).toBe(false);
  });

  it.each([
    ["another prefix", `${SPENT_PREFIX}c1`],
    ["the prefix without its colon", "chan:recoveryr:f:p:c1"],
    ["three parts", "chan:recovery:r:f:c1"],
    ["five parts", "chan:recovery:r:f:p:c1:x"],
    ["an unknown lifetime", "chan:recovery:r:x:p:c1"],
    ["an empty id", "chan:recovery:r:f:p:"],
    ["an id outside the alphabet", "chan:recovery:r:f:p:a.b"],
    ["an id of 65 characters", `chan:recovery:r:f:p:${"a".repeat(65)}`],
    ["an empty id with a generation", "chan:recovery:r:f:p:~3"],
    ["an empty generation", "chan:recovery:r:f:p:c1~"],
    ["a generation with a leading zero", "chan:recovery:r:f:p:c1~01"],
    ["a negative generation", "chan:recovery:r:f:p:c1~-1"],
    ["a fractional generation", "chan:recovery:r:f:p:c1~1.5"],
    ["a generation past the safe integers", "chan:recovery:r:f:p:c1~9007199254740992"],
    ["two generations", "chan:recovery:r:f:p:c1~1~2"],
    ["a malformed escape in the root", "chan:recovery:%E0%A4%A:f:a:x"],
    ["a malformed escape in the part", "chan:recovery:r:f:%:x"],
    ["a lowercase escape copyKey never writes", "chan:recovery:%2fw:f:a:x"],
    ["a raw character copyKey would escape", "chan:recovery:a b:f:a:x"],
    ["a raw lone surrogate", "chan:recovery:\uD800:f:a:x"],
  ])("refuse %s", (_name, key) => {
    expect(parseCopyKey(key)).toBeNull();
  });

  it("take ids of the wire's client-id alphabet only", () => {
    for (const id of ["c1", "__proto__", ID, "a".repeat(64), "A-z_9"]) expect(isCopyId(id)).toBe(true);
    for (const id of ["", "a".repeat(65), "a:b", "a~b", "a b", "\u00e9"]) expect(isCopyId(id)).toBe(false);
  });
});

describe("encodeCopy", () => {
  it("writes the envelope's fields in one order, then the text", () => {
    expect(encodeCopy(TEXT)).toBe(
      `{"format":2,"kind":"text","root":"/w/a:b%c","draft":false,"part":"dir/x:y%z.md","id":"${ID}",` +
      `"history":"h1","gen":3,"preds":[{"key":"chan:recovery:%2Fw%2Fa%3Ab%25c:f:dir%2Fx%3Ay%25z.md:old~2","gen":2}],` +
      `"writtenAt":1765843200000,"lock":true,"lineage":[{"id":"c1","upTo":4}],` +
      `"unverifiedLost":[{"id":"c0","key":null,"gen":null}],"text":"hello\\nworld"}`,
    );
  });

  it("writes equal values as equal bytes whatever order their fields were built in", () => {
    const reversed = Object.fromEntries(Object.entries(TEXT).reverse()) as CopyValue;
    expect(encodeCopy(reversed)).toBe(encodeCopy(TEXT));
  });

  it("writes a replica copy after the envelope", () => {
    const v = replicaValue();
    const raw = encodeCopy(v);
    expect(Object.keys(JSON.parse(raw)).at(-1)).toBe("copy");
    expect(JSON.parse(raw).copy).toEqual(liveCopy());
  });

  it.each<[string, CopyValue, string]>([
    ["text under a protected key", TEXT, KEY],
    ["not-chosen under an unprotected key", { ...envelopeOf("not-chosen", 5, false), kind: "not-chosen", text: "theirs" }, copyKey(P, ID, 5)],
    ["replica, live", replicaValue(), KEY],
    ["replica, plain", replicaValue(plainCopy()), KEY],
    ["text with an unknown lineage and no preds", { ...TEXT, lineage: "unknown", preds: [] }, KEY],
    ["text with a lost id's last write", { ...TEXT, unverifiedLost: [{ id: "c0", key: copyKey(P, "c0", null), gen: 4 }] }, KEY],
    ["text in a draft under the standalone root", { ...envelopeOf("text", 0, false, { root: "", draft: true, part: "d:x.md" }), kind: "text", text: "" },
      copyKey({ root: "", draft: true, part: "d:x.md" }, ID, 0)],
  ])("reads back valid: %s", (_name, v, key) => {
    expect(classifyStored(key, { raw: encodeCopy(v) })).toEqual({ class: "valid", value: v });
  });
});

describe("classifyStored", () => {
  const raw = encodeCopy(TEXT);
  const LEGACY = `${LEGACY_PREFIXES[0]}/w:a.md`;
  const LEGACY_DRAFT = `${LEGACY_PREFIXES[1]}d1:a.md`;

  it("leaves every key outside the copy and legacy prefixes as other, read or not", () => {
    for (const key of ["chan:other", RECOVERY_PREFIX.slice(0, -1), LEGACY_CONSUMED_KEY, `${SPENT_PREFIX}${ID}`, "chan:editor-buffer"]) {
      expect(classifyStored(key, { raw })).toEqual({ class: "other" });
      expect(classifyStored(key, { raw: null })).toEqual({ class: "other" });
      expect(classifyStored(key, { error: new Error("read") })).toEqual({ class: "other" });
    }
  });

  it("keeps a read that threw as unreadable, never as malformed", () => {
    const error = new DOMException("denied", "SecurityError");
    for (const key of [KEY, "chan:recovery:junk", LEGACY, LEGACY_DRAFT]) {
      expect(classifyStored(key, { error })).toEqual({ class: "unreadable", error });
    }
  });

  it("reads a missing value as absent under every prefix", () => {
    for (const key of [KEY, "chan:recovery:junk", LEGACY, LEGACY_DRAFT]) expect(classifyStored(key, { raw: null })).toEqual({ class: "absent" });
  });

  it("keeps both legacy prefixes as legacy, whatever they hold", () => {
    for (const key of [LEGACY, LEGACY_DRAFT]) {
      for (const value of ['{"content":"x"}', "not json", raw]) expect(classifyStored(key, { raw: value })).toEqual({ class: "legacy" });
    }
  });

  it("keeps another numeric format as foreign, before reading its key", () => {
    expect(classifyStored(KEY, { raw: '{"format":1}' })).toEqual({ class: "foreign", format: 1 });
    expect(classifyStored(KEY, { raw: rawWith(TEXT, (o) => (o.format = 3)) })).toEqual({ class: "foreign", format: 3 });
    expect(classifyStored("chan:recovery:%E0%A4%A:f:a:x", { raw: '{"format":2.5}' })).toEqual({ class: "foreign", format: 2.5 });
  });

  it.each([
    ["text that is not JSON", "not json"],
    ["cut JSON", raw.slice(0, -1)],
    ["an array", "[1,2]"],
    ["null", "null"],
    ["a string", '"text"'],
    ["a number", "2"],
    ["an object with no format", "{}"],
    ["a string format", '{"format":"2"}'],
    ["a null format", '{"format":null}'],
  ])("reads %s as disposable", (_name, value) => {
    expect(classifyStored(KEY, { raw: value })).toEqual({ class: "disposable" });
    expect(classifyStored("chan:recovery:%E0%A4%A:f:a:x", { raw: value })).toEqual({ class: "disposable" });
  });

  describe("keeps format 2 that is not valid as unchecked", () => {
    const envelope: CopyEnvelope = envelopeOf("text", 3, true);

    it("an unknown kind, with its envelope and text", () => {
      expect(classifyStored(KEY, { raw: rawWith(TEXT, (o) => (o.kind = "later")) }))
        .toEqual({ class: "unchecked", envelope: { ...envelope, kind: "later" }, text: "hello\nworld" });
    });

    it.each([
      ["text", (o: Record<string, unknown>) => delete o.text],
      ["text", (o: Record<string, unknown>) => (o.text = 5)],
      ["not-chosen", (o: Record<string, unknown>) => delete o.text],
    ])("a %s kind with no string text", (kind, mutate) => {
      const v: CopyValue = { ...envelopeOf(kind, 3, true), kind: kind as "text", text: "x" };
      expect(classifyStored(KEY, { raw: rawWith(v, mutate) })).toEqual({ class: "unchecked", envelope: envelopeOf(kind, 3, true), text: null });
    });

    it("a replica payload that fails its check, with the best text it holds", () => {
      const live = liveCopy();
      const failedLive = rawWith(replicaValue(live), (o) => (o.copy.nextSeq += 1));
      expect(classifyStored(KEY, { raw: failedLive })).toEqual({ class: "unchecked", envelope: envelopeOf("replica", 3, true), text: "ab" });
      const failedPlain = rawWith(replicaValue(plainCopy()), (o) => (o.copy.base = { epoch: "e", version: 1 }));
      expect(classifyStored(KEY, { raw: failedPlain })).toEqual({ class: "unchecked", envelope: envelopeOf("replica", 3, true), text: "Xab" });
      expect(classifyStored(KEY, { raw: rawWith(replicaValue(), (o) => delete o.copy) }))
        .toEqual({ class: "unchecked", envelope: envelopeOf("replica", 3, true), text: null });
    });

    it("a replica payload numbered under another id than the key's", () => {
      const other = JSON.parse(JSON.stringify(serializeForRecovery(loadReplica({
        workspaceWindow: true, draft: false, editableText: true, content: "ab",
        authorityEpoch: null, authorityVersion: null, mtimeNs: null, maxEditableBytes: 100,
      }, "c9"))));
      expect(classifyStored(KEY, { raw: encodeCopy(replicaValue(other)) }))
        .toEqual({ class: "unchecked", envelope: envelopeOf("replica", 3, true), text: "ab" });
    });

    it.each<[string, string, (o: Record<string, unknown>) => void]>([
      ["root", KEY, (o) => (o.root = "/w")],
      ["draft", KEY, (o) => (o.draft = true)],
      ["part", KEY, (o) => (o.part = "dir/x.md")],
      ["id", KEY, (o) => (o.id = "c1")],
      ["gen of an unprotected key", copyKey(P, ID, 4), (o) => (o.lock = false)],
      ["lock false under a protected key", KEY, (o) => (o.lock = false)],
      ["lock true under an unprotected key", copyKey(P, ID, 3), () => {}],
    ])("an envelope whose %s disagrees with its key", (_name, key, mutate) => {
      expect(classifyStored(key, { raw: rawWith(TEXT, mutate) })).toEqual({ class: "unchecked", envelope: null, text: "hello\nworld" });
    });

    it.each<[string, (o: Record<string, unknown>) => void]>([
      ["a kind that is not a string", (o) => (o.kind = 7)],
      ["a history that is not a string", (o) => (o.history = 5)],
      ["a negative gen", (o) => (o.gen = -1)],
      ["a fractional gen", (o) => (o.gen = 1.5)],
      ["no preds", (o) => delete o.preds],
      ["a pred key that is not a string", (o) => (o.preds = [{ key: 1, gen: 0 }])],
      ["a negative pred gen", (o) => (o.preds = [{ key: "k", gen: -1 }])],
      ["a writtenAt that is not a number", (o) => (o.writtenAt = "now")],
      ["a lock that is not a boolean", (o) => (o.lock = "yes")],
      ["a lineage word other than unknown", (o) => (o.lineage = "some")],
      ["a lineage id outside the alphabet", (o) => (o.lineage = [{ id: "a b", upTo: 1 }])],
      ["a negative lineage upTo", (o) => (o.lineage = [{ id: "c1", upTo: -1 }])],
      ["no unverifiedLost", (o) => delete o.unverifiedLost],
      ["a lost key that is not a string", (o) => (o.unverifiedLost = [{ id: "c1", key: 3, gen: null }])],
      ["a negative lost gen", (o) => (o.unverifiedLost = [{ id: "c1", key: null, gen: -1 }])],
      ["a lost id outside the alphabet", (o) => (o.unverifiedLost = [{ id: "", key: null, gen: null }])],
    ])("an envelope with %s", (_name, mutate) => {
      expect(classifyStored(KEY, { raw: rawWith(TEXT, mutate) })).toEqual({ class: "unchecked", envelope: null, text: "hello\nworld" });
    });

    it("an envelope whose writtenAt overflows to infinity", () => {
      const overflow = raw.replace('"writtenAt":1765843200000', '"writtenAt":1e999');
      expect(overflow).not.toBe(raw);
      expect(classifyStored(KEY, { raw: overflow })).toEqual({ class: "unchecked", envelope: null, text: "hello\nworld" });
    });

    it("a value under a key that does not decode, or does not parse", () => {
      for (const key of ["chan:recovery:%E0%A4%A:f:a:x", "chan:recovery:junk"]) {
        expect(classifyStored(key, { raw })).toEqual({ class: "unchecked", envelope: null, text: "hello\nworld" });
      }
    });
  });
});

describe("copyUnits", () => {
  it("counts key and value in UTF-16 code units", () => {
    // One emoji is two code units; one precomposed letter is one.
    expect(copyUnits("k", "\u{1F600}")).toBe(3);
    expect(copyUnits("ab", "\u00e9")).toBe(3);
    expect(copyUnits(KEY, encodeCopy(TEXT))).toBe(KEY.length + encodeCopy(TEXT).length);
  });
});

describe("classifyStorageError", () => {
  it.each<[string, unknown, string]>([
    ["a QuotaExceededError DOMException", new DOMException("full", "QuotaExceededError"), "quota"],
    ["a plain QuotaExceededError", { name: "QuotaExceededError" }, "quota"],
    ["a plain object with code 22", { code: 22 }, "quota"],
    ["NS_ERROR_DOM_QUOTA_REACHED by name", { name: "NS_ERROR_DOM_QUOTA_REACHED" }, "quota"],
    ["NS_ERROR_DOM_QUOTA_REACHED by code", { code: 1014 }, "quota"],
    ["a SecurityError DOMException", new DOMException("denied", "SecurityError"), "unavailable"],
    ["a plain SecurityError", { name: "SecurityError" }, "unavailable"],
    ["another DOMException", new DOMException("bad", "InvalidStateError"), "error"],
    ["an Error", new Error("boom"), "error"],
    ["a TypeError", new TypeError("boom"), "error"],
    ["a string naming the quota", "QuotaExceededError", "error"],
    ["null", null, "error"],
    ["undefined", undefined, "error"],
    ["an object whose name throws", Object.defineProperty({}, "name", { get: () => { throw new Error("x"); } }), "error"],
  ])("reads %s", (_name, error, refusal) => {
    expect(classifyStorageError(error)).toBe(refusal);
  });
});
