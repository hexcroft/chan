import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";
import { sha256Text } from "../../api/client";
import { sha256Hex } from "./sha256";

// Node's hash and WebCrypto, typed here: the package declares no types for
// Node's modules, and jsdom's `crypto` has no `subtle`, which `sha256Text`
// needs.
const { createHash, webcrypto } = await vi.importActual<{
  createHash(algorithm: string): { update(text: string, encoding: string): { digest(encoding: string): string } };
  webcrypto: Crypto;
}>("node:crypto");

function nodeSha256(text: string): string {
  return createHash("sha256").update(text, "utf8").digest("hex");
}

function utf8Length(text: string): number {
  return new TextEncoder().encode(text).length;
}

const MIB2 = 2 * 1024 * 1024;

// Sixteen UTF-8 bytes of two-, three- and four-byte characters, so blocks
// and the padding cut through multibyte characters.
const MIXED_UNIT = "日本語😀ab\n";

beforeEach(() => {
  vi.stubGlobal("crypto", webcrypto);
});

afterEach(() => {
  vi.unstubAllGlobals();
});

describe("sha256Hex", () => {
  test("matches the FIPS 180 vectors", () => {
    expect(sha256Hex("")).toBe("e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
    expect(sha256Hex("abc")).toBe("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    expect(sha256Hex("abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"))
      .toBe("248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1");
  });

  // Lengths around the one-block and two-block padding edges: 55 bytes is
  // the most one block pads, 56 the least that needs a second.
  test.each([0, 1, 55, 56, 63, 64, 65, 119, 120, 128])("matches node:crypto and sha256Text on %i ASCII bytes", async (n) => {
    const text = "x".repeat(n);
    expect(utf8Length(text)).toBe(n);
    expect(sha256Hex(text)).toBe(nodeSha256(text));
    expect(sha256Hex(text)).toBe(await sha256Text(text));
  });

  test.each([
    ["two-byte", "é".repeat(28)],
    ["three-byte", "日本語".repeat(7)],
    ["long three-byte", "日本語".repeat(100)],
    ["astral", "😀🎉👍🏽𝄞".repeat(5)],
    ["astral across a block edge", "a😀".repeat(13)],
    ["mixed", MIXED_UNIT.repeat(9)],
    ["mixed line endings and a byte order mark", "\ufeffone\r\ntwo\rthree\né\n"],
  ])("matches node:crypto and sha256Text on %s text", async (_name, text) => {
    expect(utf8Length(text)).toBeGreaterThan(text.length);
    expect(sha256Hex(text)).toBe(nodeSha256(text));
    expect(sha256Hex(text)).toBe(await sha256Text(text));
  });

  test("matches node:crypto and sha256Text on a text of exactly 2 MiB", async () => {
    const text = MIXED_UNIT.repeat(MIB2 / 16);
    expect(utf8Length(text)).toBe(MIB2);
    expect(sha256Hex(text)).toBe(nodeSha256(text));
    expect(sha256Hex(text)).toBe(await sha256Text(text));
  });

  test("reports the time of one 2 MiB hash", () => {
    const text = MIXED_UNIT.repeat(MIB2 / 16);
    const times: number[] = [];
    for (let i = 0; i < 5; i += 1) {
      const start = performance.now();
      sha256Hex(text);
      times.push(performance.now() - start);
    }
    times.sort((a, b) => a - b);
    console.log(`sha256Hex 2 MiB: median ${times[2]!.toFixed(1)} ms of 5 (${times.map((t) => t.toFixed(1)).join(", ")})`);
  });
});
