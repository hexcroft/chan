// Environment shims for the vitest jsdom runs.
//
// The page's own storage comes from the shared installPageStorage (see
// web-shared's src/__tests__/pageStorage.ts). A second shim ends each
// file's timers with its page, and the guard at the end fails a test whose
// mounted terminal could not initialize.

import { afterAll, afterEach, expect } from "vitest";

import { installPageStorage } from "../web-shared/src/__tests__/pageStorage";
import { trackTimers } from "./src/demo/timers";

installPageStorage();

// A page's timers end with the page, and the jsdom environment's do not: it
// leaves Node's timers in place, so a debounce, a retry or a poll a module
// armed for the file's page is still pending when the environment's teardown
// removes `window`, and the worker runs on until the pool stops it. One that
// comes due in that gap runs against no window and fails the run with every
// test passing. End what the file left armed once its last hook has run, as a
// browser does when the page goes. Under vitest's default `stack` hook order
// a setup file's `afterAll` runs after the file's own, so the file's
// teardowns still find their timers.
const fileTimers = trackTimers();
afterAll(() => {
  fileTimers.release();
  failOnTerminalInitFailures();
});

// TerminalTab reports a Ghostty load that failed on the console and shows the
// failure in the terminal's area, so a test that opens a terminal without the
// shared widget fixture would pass against a terminal that never opened.
// Two records catch it, and either fails the test it came from once the
// test's own teardown has run (a setup file's `afterEach` runs last); one
// that arrives after the last test fails the file, once its timers are
// released:
//
// - the report, matched by its prefix, while the test has not replaced
//   console.warn;
// - the load error a terminal shows in its own area (TerminalTab's
//   `.terminal-load-failure`), counted from the DOM, which no console
//   replacement hides. A file that makes a load fail on purpose takes the
//   count its case expects with `takeShownLoadFailures`.
const TERMINAL_INIT_FAILURE = "[chan] ghostty-web failed to load";
const terminalInitFailures: string[] = [];
const environmentWarn = console.warn;
console.warn = function (this: Console, ...args: unknown[]) {
  if (typeof args[0] === "string" && args[0].startsWith(TERMINAL_INIT_FAILURE)) {
    terminalInitFailures.push(args.map((arg) => String(arg)).join(" "));
  }
  return environmentWarn.apply(this, args);
};

const TERMINAL_LOAD_FAILURE = ".terminal-load-failure";
let shownLoadFailures = 0;

function countShownLoadFailures(records: MutationRecord[]): void {
  for (const record of records) {
    for (const node of record.addedNodes) {
      if (!(node instanceof Element)) continue;
      if (node.matches(TERMINAL_LOAD_FAILURE)) shownLoadFailures += 1;
      shownLoadFailures += node.querySelectorAll(TERMINAL_LOAD_FAILURE).length;
    }
  }
}

// A file in the node environment has no document to watch.
const loadFailureWatch =
  typeof MutationObserver === "undefined" || typeof document === "undefined"
    ? null
    : new MutationObserver(countShownLoadFailures);
loadFailureWatch?.observe(document.documentElement, { childList: true, subtree: true });

/// How many terminal load errors were shown since the last call.
export function takeShownLoadFailures(): number {
  countShownLoadFailures(loadFailureWatch?.takeRecords() ?? []);
  const shown = shownLoadFailures;
  shownLoadFailures = 0;
  return shown;
}

/// Throw for the terminal initialization failures recorded since the last
/// call, naming the test file and the fixture that opens a terminal in a
/// mounted test.
export function failOnTerminalInitFailures(): void {
  const failures = terminalInitFailures.splice(0);
  const shown = takeShownLoadFailures();
  if (failures.length === 0 && shown === 0) return;
  const found = [
    ...(failures.length > 0 ? [`Reported: ${failures.join(" | ")}`] : []),
    ...(shown > 0 ? [`${shown} showed the terminal load error`] : []),
  ];
  throw new Error(
    "a mounted terminal failed to initialize: open it on the real widget through the shared fixture in " +
      'src/__tests__/ghosttyTab.ts (vi.mock "../terminal/backend" with ghosttyBackendModule). ' +
      `In ${expect.getState().testPath ?? "this file"}. ` +
      found.join(". "),
  );
}

afterEach(failOnTerminalInitFailures);
