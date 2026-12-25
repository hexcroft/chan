/// The judgement of an attach answer apart from its effect: what the engine makes of a resume or a snapshot over the replica it answers, and whether a load that verifies a saved text may take it at all. Nothing here installs anything (steps are pure values), so a caller can judge an answer and still decide whether its step goes in.

import {
  applyReset,
  applyResume,
  askAgainst,
  type AgainstOutcome,
  type ReceiveOutcome,
  type Replica,
  type ResetOutcome,
  type Step,
} from "./replica";
import type { SnapshotFrame, UpdatesFrame } from "./wire";

/// Engine outcomes that answer an attach. Any other outcome, a later engine's included, names a frame the connection cannot stand on.
export const ANSWERED: ReadonlySet<string> = new Set(["resumed", "applied", "refreshed", "withdrawn", "asked", "adopted", "push", "merged"]);

export type AnswerOutcome = ReceiveOutcome | ResetOutcome | AgainstOutcome;

/// What an attach answer comes to: the engine's step for it, not installed; a snapshot to ask for in its place; or a frame that is no attach answer.
export type Evaluation =
  | { readonly kind: "step"; readonly step: Step<AnswerOutcome> }
  | { readonly kind: "snapshot" }
  | { readonly kind: "invalid" };

/// Judges `frame`, the answer to an attach, over `replica`, the replica that attach left. `verifyText` is the text the file must hold before the load may stand on it, or null where nothing is to be verified. While there is one, only an empty resume over an S equal to it, or a snapshot of it, passes; a snapshot of any other text asks with both texts kept; any other resume could move T unseen, so a snapshot is asked for, to be judged instead.
export function evaluateAnswer(replica: Replica, frame: Record<string, unknown>, verifyText: string | null): Evaluation {
  if (frame.type === "updates") {
    if (verifyText !== null && !(isEmptyResume(frame) && replica.synced?.toString() === verifyText)) return { kind: "snapshot" };
    return { kind: "step", step: applyResume(replica, frame as unknown as UpdatesFrame) };
  }
  if (frame.type === "snapshot") {
    const snap = frame as unknown as SnapshotFrame;
    const step = verifyText === null || snap.doc === verifyText ? applyReset(replica, snap) : askAgainst(replica, snap, verifyText);
    return { kind: "step", step };
  }
  return { kind: "invalid" };
}

/// A resume that names no update: the server's text at the attach's position is S.
function isEmptyResume(f: Record<string, unknown>): boolean {
  return Array.isArray(f.updates) && f.updates.length === 0;
}
