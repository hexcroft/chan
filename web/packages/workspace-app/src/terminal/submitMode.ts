import type { TerminalKeyboardProtocolState } from "./keymap";

/// A coding agent whose terminal submit encoding chan knows.
export type SubmitAgent =
  | "agy"
  | "claude"
  | "codex"
  | "grok"
  | "kimi"
  | "muse"
  | "opencode";

/// The server owns the submit bytes. "plain" requests an unbracketed
/// message followed by Enter without naming a coding agent.
export type PromptSubmitTarget = SubmitAgent | "plain";

// Both current and older servers recognize "codex" for bracketed paste
// plus Enter. Grok enables this mode under TERM=xterm-256color without
// announcing modifyOtherKeys or Kitty flags.
const DEFAULT_BRACKETED_SUBMIT_AGENT: SubmitAgent = "codex";

/// Only send paste markers to a program that enabled them. Kitty keyboard
/// flags alone say nothing about whether it accepts bracketed paste.
export function inferSubmitAgentFromKeyboardProtocol(
  protocol?: TerminalKeyboardProtocolState,
  bracketedPaste = false,
): PromptSubmitTarget {
  if (protocol && protocol.xtermModifyOtherKeys > 0) return "claude";
  return bracketedPaste ? DEFAULT_BRACKETED_SUBMIT_AGENT : "plain";
}

/// Prefer the spawn-derived server identity and fall back to protocol
/// inference only when the session frame omitted it.
export function submitAgentForTerminal(
  serverAgent: SubmitAgent | undefined,
  protocol?: TerminalKeyboardProtocolState,
  bracketedPaste = false,
): PromptSubmitTarget {
  return serverAgent ?? inferSubmitAgentFromKeyboardProtocol(protocol, bracketedPaste);
}
