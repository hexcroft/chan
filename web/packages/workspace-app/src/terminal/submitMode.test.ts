import { describe, expect, test } from "vitest";
import {
  inferSubmitAgentFromKeyboardProtocol,
  submitAgentForTerminal,
} from "./submitMode";
import { createTerminalKeyboardProtocolState } from "./keymap";

describe("submitMode", () => {
  test.each([false, true])("server identity wins with bracketed paste %s", (paste) => {
    const protocol = createTerminalKeyboardProtocolState();
    expect(submitAgentForTerminal("grok", protocol, paste)).toBe("grok");
    protocol.xtermModifyOtherKeys = 1;
    expect(submitAgentForTerminal("opencode", protocol, paste)).toBe("opencode");
    expect(submitAgentForTerminal(undefined, protocol, paste)).toBe("claude");
  });

  test("a terminal without protocol or paste state gets plain Enter", () => {
    expect(inferSubmitAgentFromKeyboardProtocol()).toBe("plain");
    expect(submitAgentForTerminal(undefined)).toBe("plain");
  });

  test.each([
    [false, "plain"],
    [true, "codex"],
  ] as const)("paste mode %s selects %s regardless of Kitty flags", (paste, target) => {
    const protocol = createTerminalKeyboardProtocolState();
    expect(inferSubmitAgentFromKeyboardProtocol(undefined, paste)).toBe(target);
    expect(inferSubmitAgentFromKeyboardProtocol(protocol, paste)).toBe(target);
    protocol.kitty.mainFlags = 8;
    expect(inferSubmitAgentFromKeyboardProtocol(protocol, paste)).toBe(target);
    protocol.kitty.screen = "alternate";
    protocol.kitty.alternateFlags = 8;
    expect(inferSubmitAgentFromKeyboardProtocol(protocol, paste)).toBe(target);
  });

  test("modifyOtherKeys selects claude even with Kitty flags", () => {
    const protocol = createTerminalKeyboardProtocolState();
    protocol.kitty.mainFlags = 8;
    protocol.xtermModifyOtherKeys = 1;
    expect(inferSubmitAgentFromKeyboardProtocol(protocol, false)).toBe("claude");
    expect(inferSubmitAgentFromKeyboardProtocol(protocol, true)).toBe("claude");
  });
});
