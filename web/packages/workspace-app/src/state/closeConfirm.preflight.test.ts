// @vitest-environment jsdom
//
// The window's close and hide entry points on a desktop with the close
// preflight. Each goes to the close controller, which drains, asks and has
// the desktop finish: none sends the tabs' edits ahead of that drain, a
// hide asked for without the prompt goes ahead unasked when nothing is at
// risk and asks when edits are, a close never runs its caller's discard,
// and the window's terminal exit, empty window, moved terminal and tmux
// session reach the question. A page whose desktop could not be read
// refuses each close with a status line and touches nothing. An older
// desktop keeps the older flow, its early sends included.
//
// A fake desktop answers each invoke; the real tabs, recovery copies,
// close state and controller run on one simulated page. A mounted
// editor's flush is stood in for, so a test reads the order in which a
// close reads (holds) and sends a tab's pending edits.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import { fakeHost, microtasks, OLDER_COMMANDS, type FakeHost } from "../__tests__/closePreflightHost";
import { FakeLockManager } from "../__tests__/fakeLocks";
import { closePages, openPage, settle, type Page } from "../__tests__/recoveryHarness";
import type { FileTab, Tab } from "./tabs.svelte";

type Controller = typeof import("./closePreflight.svelte");
type Confirm = typeof import("./closeConfirm.svelte");

const SAVED = "saved\n";

let manager: FakeLockManager;
let host: FakeHost;
const discarded: number[] = [];
const CLOSE_COMMANDS = [
  "prepare_window_close",
  "answer_window_close",
  "hide_window_from_close_confirm",
  "request_tmux_detach",
  "close_window_refusal",
  "request_close_window",
];

beforeEach(() => {
  manager = new FakeLockManager();
  localStorage.clear();
});

afterEach(async () => {
  for (const stop of stops.splice(0)) stop();
  const cp = (await import("./closePreflight.svelte")) as Controller;
  cp.resetClosePreflightForTests();
  host?.remove();
  closePages();
  vi.restoreAllMocks();
  localStorage.clear();
});

interface Booted {
  p: Page;
  cp: Controller;
  confirm: Confirm;
}

let nextDecision = 1;

function decision(over: Record<string, unknown> = {}): Record<string, unknown> {
  return {
    id: `dec-${nextDecision++}`,
    last_shown: false,
    other_sessions: 0,
    terminal_exit: false,
    close_redirects_to_host: false,
    hide_consequence: "departing",
    ...over,
  };
}

type TabSpec = (p: Page, i: number) => Tab;

function file(content = "unsaved one"): TabSpec {
  return (p, i) => p.harness.fileTab({ id: `t${i + 1}`, path: `notes/n${i + 1}.md`, content, saved: SAVED }) as FileTab;
}

const clean = file(SAVED);

async function boot(
  tabs: TabSpec[] = [file()],
  over: { decision?: Record<string, unknown>; commands?: string[] | null } = {},
): Promise<Booted> {
  const p = await openPage(manager, "a");
  p.harness.resetLayout(tabs.map((make, i) => make(p, i)));
  p.flush();
  host = fakeHost(over.commands === undefined ? {} : { commands: over.commands });
  host.answer("prepare_window_close", (args) =>
    decision({ terminal_exit: (args as { terminalExit?: boolean }).terminalExit === true, ...over.decision }),
  );
  const cp = (await import("./closePreflight.svelte")) as Controller;
  const confirm = (await import("./closeConfirm.svelte")) as Confirm;
  cp.startClosePreflight();
  await settle(p);
  await microtasks();
  edits.length = 0;
  const first = p.harness.readTab("t1");
  if (first) {
    stops.push(p.tabs.registerPendingEditFlush(first.id, { send: () => void edits.push("send"), hold: () => (edits.push("hold"), false) }));
  }
  return { p, cp, confirm };
}

async function settled(b: Booted): Promise<void> {
  await microtasks();
  await settle(b.p);
  await microtasks();
}

/// What was done to the first tab's pending edits, in order.
const edits: Array<"hold" | "send"> = [];
const stops: Array<() => void> = [];

/// A close's own drain: it reads (holds) the input and stores the copy,
/// sends, and reads again once the sessions settled. A send ahead of it
/// shows as a hold and a send before this.
const DRAIN = ["hold", "send", "hold"];

function buttons(b: Booted): string[] | undefined {
  return b.cp.closeView.question?.buttons.map((x) => x.label);
}

describe("on a desktop with the close preflight", () => {
  test.each([
    ["the title bar's close", (c: Confirm) => void c.uiCloseConfirm()],
    ["an explicit close", (c: Confirm) => void c.requestNativeWindowClose()],
    ["the close command", (c: Confirm) => void c.flushAndCloseWindow({ discard: () => {} })],
    ["the hide command", (c: Confirm) => void c.flushAndHideWindow()],
  ])("%s sends the tabs' edits only in the close's own drain", async (_entry, start) => {
    const b = await boot();
    start(b.confirm);
    await settled(b);

    expect({ edits, prepares: host.sent("prepare_window_close").length }).toEqual({ edits: DRAIN, prepares: 1 });
  });

  test("a hide asked for without the prompt hides with the desktop's decision, unasked, when nothing is at risk", async () => {
    const b = await boot([clean], { decision: { hide_consequence: "hidden_live" } });
    await expect(b.confirm.flushAndHideWindow()).resolves.toBeNull();
    await settled(b);
    const hide = host.sent("hide_window_from_close_confirm")[0] as Record<string, unknown> | undefined;

    expect({
      shown: b.confirm.shownCloseQuestion(),
      prompt: b.confirm.closeConfirmState.open,
      hide: hide && [typeof hide.decision, hide.expectedConsequence],
    }).toEqual({ shown: null, prompt: false, hide: ["string", "hidden_live"] });
  });

  test("a hide asked for without the prompt asks first when edits are at risk", async () => {
    const b = await boot();
    await b.confirm.flushAndHideWindow();
    await settled(b);

    expect({ buttons: buttons(b), shown: b.confirm.shownCloseQuestion() !== null, hides: host.sent("hide_window_from_close_confirm") }).toEqual({
      buttons: ["Keep editing", "Keep on this device and close", "Hide", "Close without these edits"],
      shown: true,
      hides: [],
    });
  });

  test("a hide that ended without a question leaves no hide pending for the next close", async () => {
    const b = await boot([clean]);
    host.answer("prepare_window_close", () => null);
    await b.confirm.flushAndHideWindow();
    await settled(b);
    host.answer("prepare_window_close", () => decision());
    void b.confirm.uiCloseConfirm();
    await settled(b);

    expect({ shown: b.confirm.shownCloseQuestion() !== null, hides: host.sent("hide_window_from_close_confirm") }).toEqual({
      shown: true,
      hides: [],
    });
  });

  test("once the question a hide asked is answered, the next title-bar close asks", async () => {
    const b = await boot();
    await b.confirm.flushAndHideWindow();
    await settled(b);
    b.cp.answerWindowQuestion("keep-editing");
    await settled(b);
    b.p.harness.readTab("t1")!.content = SAVED;
    b.p.flush();
    void b.confirm.uiCloseConfirm();
    await settled(b);

    expect({ buttons: buttons(b), shown: b.confirm.shownCloseQuestion() !== null, hides: host.sent("hide_window_from_close_confirm") }).toEqual({
      buttons: ["Cancel", "Hide", "Close"],
      shown: true,
      hides: [],
    });
  });

  test("a hide's question that comes back with nothing at risk, after the page changed, still asks", async () => {
    const b = await boot();
    await b.confirm.flushAndHideWindow();
    await settled(b);
    b.p.tabs.setTabContentByPerson(b.p.harness.readTab("t1")!, SAVED);
    b.p.flush();
    b.cp.answerWindowQuestion("discard");
    await settled(b);

    expect({ buttons: buttons(b), shown: b.confirm.shownCloseQuestion() !== null, hides: host.sent("hide_window_from_close_confirm") }).toEqual({
      buttons: ["Cancel", "Hide", "Close"],
      shown: true,
      hides: [],
    });
  });

  test("the close command never runs its caller's discard: the desktop closes with the page's finalize", async () => {
    const b = await boot([clean]);
    host.answer("answer_window_close", () => new Promise(() => {}));
    const discard = vi.fn();
    await expect(b.confirm.flushAndCloseWindow({ discard })).resolves.toBeNull();
    await settled(b);
    const call = host.sent("answer_window_close")[0] as { close?: boolean; finalize?: { intent: string } } | undefined;

    expect({ discard: discard.mock.calls.length, close: call?.close, intent: call?.finalize?.intent }).toEqual({
      discard: 0,
      close: true,
      intent: "keep_on_device",
    });
  });

  test("the owning terminal's exit on the last shown window asks Keep Window or Close and Quit", async () => {
    const b = await boot([(p) => p.harness.terminalTab({ id: "shell" }) as Tab], { decision: { last_shown: true } });
    await expect(b.confirm.requestNativeWindowClose({ terminalExit: true })).resolves.toBe(true);
    await settled(b);

    expect({ buttons: buttons(b), exit: (host.sent("prepare_window_close")[0] as { terminalExit: boolean }).terminalExit }).toEqual({
      buttons: ["Keep Window", "Close and Quit"],
      exit: true,
    });
  });

  test("an empty window's explicit close offers only Close or Cancel, the title bar's Hide too", async () => {
    const b = await boot([], { decision: { last_shown: true } });
    await b.confirm.requestNativeWindowClose();
    await settled(b);
    const explicit = buttons(b);
    b.cp.answerWindowQuestion("cancel");
    await settled(b);
    void b.confirm.uiCloseConfirm();
    await settled(b);

    expect({ explicit, titleBar: buttons(b) }).toEqual({
      explicit: ["Cancel", "Close and Quit"],
      titleBar: ["Cancel", "Hide", "Close and Quit"],
    });
  });

  test("a terminal moved out of an emptied window is named in the close", async () => {
    const b = await boot([], { decision: { last_shown: true } });
    host.answer("answer_window_close", () => new Promise(() => {}));
    await b.confirm.requestNativeWindowClose({ moved: { session: null } });
    await settled(b);
    b.cp.answerWindowQuestion("close");
    await settled(b);

    expect((host.sent("answer_window_close")[0] as { moved?: unknown }).moved).toEqual({ session: null });
  });

  test("Detach hands the window's tmux session to the desktop", async () => {
    const b = await boot([(p) => p.harness.terminalTab({ id: "tmux", terminalSessionId: "tmux-shell", tmuxPane: { connection: 3, pane: "%1" } }) as Tab]);
    host.answer("request_tmux_detach", () => new Promise(() => {}));
    void b.confirm.uiCloseConfirm();
    await settled(b);
    b.cp.answerWindowQuestion("detach");
    await settled(b);

    expect(host.sent("request_tmux_detach")).toEqual([{ terminalSessionId: "tmux-shell" }]);
  });

  test("the older prompt's Close and Cancel answer the controller's question; a Close it does not offer is no answer", async () => {
    const b = await boot();
    void b.confirm.uiCloseConfirm();
    await settled(b);
    await b.confirm.answerCloseConfirm(true);
    await settled(b);
    const afterClose = { answers: host.sent("answer_window_close").length, shown: b.cp.closeView.question !== null };
    await b.confirm.answerCloseConfirm(false);
    await settled(b);

    expect({
      afterClose,
      answers: host.sent("answer_window_close").map((a) => (a as { close: boolean }).close),
      shown: b.cp.closeView.question,
    }).toEqual({ afterClose: { answers: 0, shown: true }, answers: [false], shown: null });
  });

  test("on a desktop without the native join, the older prompt's Close is no answer to a question with edits at risk", async () => {
    const b = await boot([file()], { decision: { close_redirects_to_host: undefined, hide_consequence: undefined } });
    void b.confirm.uiCloseConfirm();
    await settled(b);
    await b.confirm.answerCloseConfirm(true);
    await settled(b);

    expect({ answers: host.sent("answer_window_close"), shown: b.cp.closeView.question !== null }).toEqual({ answers: [], shown: true });
  });
});

describe("on a desktop the page could not read", () => {
  test.each([
    ["an explicit close", (c: Confirm) => c.requestNativeWindowClose(), true],
    ["the close command", (c: Confirm) => c.flushAndCloseWindow({ discard: () => discarded.push(1) }), null],
    ["the hide command", (c: Confirm) => c.flushAndHideWindow(), null],
  ] as const)("%s is refused with a status line and touches nothing", async (_entry, start, answer) => {
    discarded.length = 0;
    const b = await boot([file()], { commands: null });
    await expect(start(b.confirm)).resolves.toBe(answer);
    await settled(b);

    expect({
      status: b.cp.closeView.status,
      invokes: host.commands().filter((c) => CLOSE_COMMANDS.includes(c)),
      discarded: discarded.length,
      edits,
    }).toEqual({
      status: "the app has not confirmed this window yet, so it was not closed; try again in a moment",
      invokes: [],
      discarded: 0,
      edits: [],
    });
  });
});

describe("on a desktop older than the close preflight", () => {
  test.each([
    ["the close command", (c: Confirm) => void c.flushAndCloseWindow({ discard: () => {} }), ["hold", "send", "hold", "send"]],
    ["the hide command", (c: Confirm) => void c.flushAndHideWindow(), ["hold", "send"]],
  ])("%s keeps its early sends and no drain", async (_entry, start, expected) => {
    const b = await boot([file()], { commands: [...OLDER_COMMANDS, "hide_window_from_close_confirm"] });
    start(b.confirm);
    await settled(b);

    expect(edits).toEqual(expected);
  });
});
