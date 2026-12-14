// @vitest-environment node

// The configuration reference, checked against the keys `chan config`
// accepts and against the Settings rail rather than remembered.
//
// `CONFIG_KEYS` in crates/chan/src/config.rs is the list of every key, with
// its section prefix (`editor.*`, `server.*`). The reference's
// `~/.chan/preferences.toml` and `~/.chan/server.toml` tables carry the same
// keys without the prefix, each with its reachability and its surface. The
// two lists live in different languages with no shared module, so the key
// list is read from the Rust source.

import { readFileSync } from "node:fs";
import { describe, expect, test } from "vitest";

import { SETTINGS_SECTIONS } from "./sections";

// Paths from the package root, the vitest cwd.
const doc = readFileSync("../../../docs/config-reference.md", "utf8");
const rust = readFileSync("../../../crates/chan/src/config.rs", "utf8");

type ConfigKey = { key: string; kind: string };
type Row = { key: string; reachability: string; surface: string; line: string };

/// The `key` and `kind` of each `ConfigKeySpec` in `CONFIG_KEYS`.
function configKeys(): ConfigKey[] {
  const start = rust.indexOf("const CONFIG_KEYS: &[ConfigKeySpec] = &[");
  const end = rust.indexOf("\n];", start);
  const body = rust.slice(start, end);
  return [...body.matchAll(/key: "([^"]+)",\s*kind: ConfigValueKind::(\w+)/g)].map(([, key, kind]) => ({
    key: key!,
    kind: kind!,
  }));
}

/// The rows of the two preference tables, keyed as `chan config` keys them.
function referenceRows(): Row[] {
  const rows: Row[] = [];
  let prefix: string | null = null;
  for (const line of doc.split("\n")) {
    if (line.startsWith("### ")) {
      prefix = line.includes("`~/.chan/server.toml`") ? "server." : line.includes("`~/.chan/preferences.toml`") ? "editor." : null;
      continue;
    }
    if (prefix === null || !/^\| `/.test(line)) continue;
    const cells = line.split("|").slice(1, -1).map((cell) => cell.trim());
    const field = cells[0]!.replace(/`/g, "");
    rows.push({ key: `${prefix}${field}`, reachability: cells[3]!, surface: cells[4]!, line });
  }
  return rows;
}

/// The Settings sections a row names, each the first hop after "Settings →".
function destinations(row: Row): string[] {
  return [...row.surface.matchAll(/Settings → ([^→;|()]+?)(?:→|;|$|\()/g)].map(([, label]) => label!.trim());
}

const keys = configKeys();
const rows = referenceRows();
const railLabels = new Set(SETTINGS_SECTIONS.map((s) => s.label));
const reachedFromSettings = (row: Row): boolean => /\bSettings\b/.test(row.reachability);

/// The collections Settings edits, each with the rail section that edits it.
/// Any other collection is authored outside Settings and must not claim it.
const SETTINGS_COLLECTIONS: Record<string, string> = {
  "editor.shortcuts": "Keyboard Shortcuts",
};

describe("the configuration reference", () => {
  // Source-text contract: the reference documents exactly the keys of CONFIG_KEYS, a Rust list no web module can read.
  test("documents exactly the keys chan config accepts", () => {
    expect(keys.length, "CONFIG_KEYS was read").toBeGreaterThan(0);
    expect(rows.map((row) => row.key).sort()).toEqual(keys.map((k) => k.key).sort());
  });

  // Source-text contract: CONFIG_KEYS says which keys are collections, which `chan config set` refuses.
  test("calls a key read-only to `set` exactly when it is a collection", () => {
    const rowOf = new Map(rows.map((row) => [row.key, row]));
    for (const { key, kind } of keys) {
      const row = rowOf.get(key);
      expect(row, `${key} has a row`).toBeDefined();
      expect(row!.reachability.startsWith("CLI get"), `${key} (${kind}): ${row!.reachability}`).toBe(kind === "Collection");
    }
  });

  // Source-text contract: a collection CONFIG_KEYS lists claims Settings only where a rail section edits it.
  test("reaches a collection from Settings only where Settings edits it", () => {
    for (const { key, kind } of keys) {
      if (kind !== "Collection") continue;
      const row = rows.find((r) => r.key === key)!;
      const section = SETTINGS_COLLECTIONS[key];
      expect(reachedFromSettings(row), `${key}: ${row.reachability}`).toBe(section !== undefined);
      if (section !== undefined) {
        expect(railLabels.has(section), `${section} is a rail section`).toBe(true);
        expect(destinations(row), `${key} names its section`).toContain(section);
      }
    }
  });

  test("names a Settings section that is on the rail for every key it reaches from Settings", () => {
    for (const row of rows) {
      const named = destinations(row);
      if (reachedFromSettings(row)) {
        expect(named, `${row.key} is reached from Settings but names no section: ${row.line}`).not.toEqual([]);
        for (const label of named) {
          expect(railLabels.has(label), `"${label}" is not a rail section, in row: ${row.line}`).toBe(true);
        }
      } else {
        // A key Settings does not reach says why, or that Settings only shows it.
        expect(row.surface, `${row.key}: ${row.line}`).toMatch(/^(?:Not surfaced|Read-only display)/);
      }
    }
  });

  test("names every rail section that holds a preference", () => {
    // Keyboard Shortcuts is named through `editor.shortcuts`; This workspace
    // is filled from the workspace's own endpoints, not from these tables.
    const named = new Set(rows.flatMap(destinations));
    for (const label of ["Global", "Editor", "Terminal", "File browser", "Graph", "Dashboard", "Search", "Keyboard Shortcuts"]) {
      expect(named.has(label), `no field is filed under ${label}`).toBe(true);
    }
  });
});
