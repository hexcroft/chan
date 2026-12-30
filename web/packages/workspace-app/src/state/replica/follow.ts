/// Following a moved document to its new path: the record a pump keeps while it follows one, and the rules that read each answer on the way. A follow starts from a word that the document moved (a `moved` on a live attachment, a lookup's redirect, the page's own move answer), dials the old path and then each confirmed destination attach-only, and ends where an answer proves where the document is: at the old path (an abort, an unmoved item, a return), at a destination that resumes the same history, or in the stop that keeps the text where nothing proves it. Version or text equality never proves it: only a resume or a `gap` for the same epoch at the exact path does.
///
/// Pure: the pump dials, installs and commits. Nothing here sends, installs or changes a replica.

import { ANSWERED, type AnswerOutcome, type Evaluation } from "./evaluate";
import type { PumpAddress } from "./pump";
import type { Step } from "./replica";
import { sha256Hex } from "./sha256";
import { isErrorFrame, isUpdatesFrame, readMovedFrame, readNamedReset, type AttachQuery, type MovedFrame, type NamedReset } from "./wire";

/// Where a follow dials: the old path (the address it started from) until a confirmed redirect, then each destination a redirect names.
export type FollowPhase = "old-path" | "probe";

/// The strongest word of a move a follow holds: none (an answer that says nothing either way), provisional (a `moved` with `done:false`, or a durable item in the page's own move answer) or done (a confirmed redirect).
export type MoveEvidence = "none" | "provisional" | "done";

/// A follow takes at most this many confirmed hops: a ninth distinct one stops it.
const MAX_HOPS = 8;

export interface Follow {
  /// The address the follow started from: the one its commit moves.
  readonly from: PumpAddress;
  phase: FollowPhase;
  /// The path the current phase dials: the old path, then the destination the last redirect named.
  target: string;
  /// The intent of each confirmed redirect, in order. A `done:false` adds none, so it and the redirect of the same intent are one hop.
  readonly hops: string[];
  evidence: MoveEvidence;
  /// The one snapshot retry is taken: every dial asks for a snapshot until the follow ends.
  snapshot: boolean;
}

/// One attempt of a follow: the path it dialed and the query it sent.
export interface FollowAttempt {
  readonly path: string;
  readonly query: AttachQuery;
}

/// An answer to a follow's attempt as the pump read it: a `moved`, an `error`, a resume or snapshot with what the engine makes of it over the replica the attach would leave (`evaluateAnswer`, nothing installed), or any other frame.
export type FollowAnswer =
  | { readonly kind: "moved"; readonly frame: Record<string, unknown> }
  | { readonly kind: "error"; readonly frame: Record<string, unknown> }
  | { readonly kind: "state"; readonly frame: Record<string, unknown>; readonly evaluation: Evaluation }
  | { readonly kind: "other" };

/// What a follow does with an answer:
/// - `hop`: a confirmed redirect, whose destination is probed next (`takeHop`).
/// - `engine`: on the old path, the ordinary engine takes the answer at the address and the follow ends.
/// - `accept`: on a probe, the answer proves the document there, and its step is installed: after the commit at a destination, or as it is at the address itself.
/// - `stop`: a step that stops (a carriage return, a version past the safe integers), installed at the address, or with no step the server's own `version-overflow`.
/// - `retry`: the follow's one snapshot retry.
/// - `redial`: busy, or no answer: the phase is dialed again in backoff.
/// - `absence`: the old path refused the attach: whether the file is there.
/// - `unverified`: nothing proves where the document is: the stop that keeps the text.
export type FollowVerdict =
  | { readonly kind: "hop"; readonly moved: MovedFrame }
  | { readonly kind: "accept"; readonly step: Step<AnswerOutcome> }
  | { readonly kind: "stop"; readonly step: Step<AnswerOutcome> | null }
  | { readonly kind: "engine" | "retry" | "redial" | "absence" | "unverified" };

const UNVERIFIED: FollowVerdict = { kind: "unverified" };

const RANK: Record<MoveEvidence, number> = { none: 0, provisional: 1, done: 2 };

/// A follow at the old path `from`, holding `evidence`.
export function startFollow(from: PumpAddress, evidence: MoveEvidence): Follow {
  return { from, phase: "old-path", target: from.path, hops: [], evidence, snapshot: false };
}

/// A follow takes a stronger word of the move and nothing else: no word moves it back to the old path or restarts it.
export function raiseEvidence(f: Follow, evidence: MoveEvidence): void {
  if (RANK[evidence] > RANK[f.evidence]) f.evidence = evidence;
}

/// Takes a confirmed redirect to `moved.to`, which may be the old path again: two intents that take a document away and back are two hops, and the probe of the old path resumes there. False where the intent was confirmed before, or would be the ninth: the follow stops instead.
export function takeHop(f: Follow, moved: MovedFrame): boolean {
  if (f.hops.includes(moved.intentId) || f.hops.length >= MAX_HOPS) return false;
  f.hops.push(moved.intentId);
  f.phase = "probe";
  f.target = moved.to;
  raiseEvidence(f, "done");
  return true;
}

/// Reads an answer to the follow's current attempt. Every check names the attempt's own path and query: the epoch it named is L.
export function judgeAnswer(f: Follow, attempt: FollowAttempt, answer: FollowAnswer): FollowVerdict {
  switch (answer.kind) {
    case "moved":
      return judgeMoved(attempt, answer.frame);
    case "error":
      return judgeError(f, answer.frame);
    case "state":
      return f.phase === "old-path" ? judgeOldPath(f, attempt, answer.frame) : judgeProbe(f, attempt, answer.frame, answer.evaluation);
    case "other":
      return UNVERIFIED;
  }
}

/// Only a redirect counts on either phase: `done:true`, from the path the attempt dialed, for the epoch its query named. A `done:false` is never a first answer, so it is no word the follow can stand on, and neither is a frame with any field off.
function judgeMoved(attempt: FollowAttempt, frame: Record<string, unknown>): FollowVerdict {
  const moved = readMovedFrame(frame);
  if (moved === null || !moved.done || moved.from !== attempt.path || moved.epoch !== attempt.query.epoch) return UNVERIFIED;
  return { kind: "hop", moved };
}

/// Busy and every reason that says nothing of the document redial the phase, never asking the file route. A refusal at the old path may mean the file is gone; at a destination it proves nothing there.
function judgeError(f: Follow, frame: Record<string, unknown>): FollowVerdict {
  if (!isErrorFrame(frame) || typeof frame.message !== "string") return UNVERIFIED;
  switch (frame.reason) {
    case "move-unverified":
      return UNVERIFIED;
    case "attach-failed":
      return f.phase === "old-path" ? { kind: "absence" } : UNVERIFIED;
    case "version-overflow":
      return { kind: "stop", step: null };
    default:
      return { kind: "redial" };
  }
}

/// At the old path a resume, a `gap` or a same-epoch `lost` for L says the address still holds L (an abort, an unmoved item, a return), and the ordinary engine takes it there. Any other history at the address (`first`, `lineage`, another epoch) is the ordinary engine's only where no word of a move is held: after one it may be another file put where the document left.
function judgeOldPath(f: Follow, attempt: FollowAttempt, frame: Record<string, unknown>): FollowVerdict {
  const epoch = attempt.query.epoch;
  let foreign: boolean;
  if (frame.type === "updates") {
    if (!isUpdatesFrame(frame)) return UNVERIFIED;
    foreign = frame.epoch !== epoch;
  } else {
    const snap = readNamedReset(frame);
    if (snap === null || frame.path !== attempt.path) return UNVERIFIED;
    foreign = snap.epoch !== epoch || snap.reset === "first" || snap.reset === "lineage";
  }
  return foreign && f.evidence !== "none" ? UNVERIFIED : { kind: "engine" };
}

/// At a destination only the same history counts, checked in this order: the epoch L before any resync, then for a resume an engine step that answers, and for a snapshot the exact path, a `gap` and its proof, then a step that answers. A resume the engine cannot follow at its position, or one a verifying load turns into a snapshot request, takes the one snapshot retry; once that is taken, a resume answers nothing.
function judgeProbe(f: Follow, attempt: FollowAttempt, frame: Record<string, unknown>, evaluation: Evaluation): FollowVerdict {
  const epoch = attempt.query.epoch;
  if (frame.type === "updates") {
    if (!isUpdatesFrame(frame) || frame.epoch !== epoch || f.snapshot) return UNVERIFIED;
    if (evaluation.kind === "snapshot") return { kind: "retry" };
    if (evaluation.kind !== "step") return UNVERIFIED;
    if (evaluation.step.outcome === "resync") return { kind: "retry" };
    return stepVerdict(evaluation.step);
  }
  const snap = readNamedReset(frame);
  if (snap === null || snap.epoch !== epoch || frame.path !== attempt.path) return UNVERIFIED;
  if (snap.reset !== "gap" || !gapProves(snap, attempt.query) || evaluation.kind !== "step") return UNVERIFIED;
  return stepVerdict(evaluation.step);
}

/// A step that stops is installed at the address; one that answers the attach is accepted; any other (`ignored`, `mismatch`) proves nothing.
function stepVerdict(step: Step<AnswerOutcome>): FollowVerdict {
  if (step.outcome === "stopped") return { kind: "stop", step };
  return ANSWERED.has(step.outcome) ? { kind: "accept", step } : UNVERIFIED;
}

/// A `gap` proves continuity from the position the attach named onward, never below it (a lower head is one the server answers `lost`). At that very position it proves it only over the text whose hash the attach sent: the server compares the hash only within the tail it keeps, so a gap from below that tail carries no comparison of the server's.
function gapProves(snap: NamedReset, query: AttachQuery): boolean {
  if (query.version === undefined || snap.version < query.version) return false;
  return snap.version > query.version || sha256Hex(snap.doc) === query.base_sha256;
}
