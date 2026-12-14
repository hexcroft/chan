// The app's source files, read once from disk, for the source-text contracts
// that scan what ships: no native dialogs, one randomUUID mint, and the
// audited Tauri IPC modules. A file reads them here, in the node environment,
// rather than through an eager `?raw` import.meta.glob, which sends every
// file through vite's transform once per contract.

import { readdirSync, readFileSync } from "node:fs";
import { dirname, join, relative, sep } from "node:path";
import { fileURLToPath } from "node:url";

// Not `new URL("..", import.meta.url)`: vite rewrites that pattern as an
// asset reference.
const SRC = join(dirname(fileURLToPath(import.meta.url)), "..");
const SOURCE_FILE = /\.(?:ts|tsx|js|jsx|svelte)$/;

function walk(dir: string, found: string[]): string[] {
  for (const entry of readdirSync(dir, { withFileTypes: true })) {
    const path = join(dir, entry.name);
    if (entry.isDirectory()) walk(path, found);
    else if (SOURCE_FILE.test(entry.name)) found.push(path);
  }
  return found;
}

/// Every .ts, .tsx, .js, .jsx and .svelte file under src/, keyed as
/// import.meta.glob keys it: the path from src/ with a leading "./".
export const sources: Record<string, string> = Object.fromEntries(
  walk(SRC, [])
    .sort()
    .map((path) => [`./${relative(SRC, path).split(sep).join("/")}`, readFileSync(path, "utf8")]),
);

/// A test or a shared test fixture, which names globals to stub or spy on
/// them rather than to use them.
export function isTestSource(rel: string): boolean {
  return /\.test\.[mc]?[tj]sx?$/.test(rel) || rel.includes("/__tests__/");
}
