// The budget a hub takes where its load read no file, and so was served none: the server's write limit, which the shared fixture pins on both sides.

import { readFileSync } from "node:fs";
import { expect, test } from "vitest";
import { TEXT_WRITE_LIMIT_BYTES } from "./tabDocs.svelte";

// Contract: fixtures/text-limits/limits.json, the server's text write limit (chan-workspace's `TEXT_WRITE_LIMIT`), shared with the server.
const FIXTURE = "../../../fixtures/text-limits/limits.json";

test("the budget of a hub whose load read no file is the server's write limit, as the shared fixture holds it", () => {
  const fixture = JSON.parse(readFileSync(FIXTURE, "utf8")) as { text_write_limit_bytes: number };

  expect(fixture).toEqual({ text_write_limit_bytes: 2097152 });
  expect(TEXT_WRITE_LIMIT_BYTES).toBe(2097152);
  expect(TEXT_WRITE_LIMIT_BYTES).toBe(fixture.text_write_limit_bytes);
});
