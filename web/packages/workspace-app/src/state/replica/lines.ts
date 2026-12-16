/// Line helpers the document replica shares with the live session: the
/// whole-line change between two texts and the metric that decides whether
/// a reset merges or asks.

import { ChangeSet, type Text } from "@codemirror/state";
import { diff } from "@codemirror/merge";

/// Distinct lines a line diff tells apart, one UTF-16 code unit each: every
/// unit but the surrogates, which the diff does not cut between.
const LINE_IDS = 0x10000 - 0x800;

/// The runs of lines that differ between `a` and `b`, as line indices: the
/// hunks of a diff of the lines, each line read as one unit, or, where the
/// two texts hold more distinct lines than there are units, the one run
/// between the lines they begin with alike and the lines they end with alike.
export function changedLineRuns(a: readonly string[], b: readonly string[]): { fromA: number; toA: number; fromB: number; toB: number }[] {
  const ids = new Map<string, number>();
  const units = (lines: readonly string[]): string | null => {
    let out = "";
    for (const line of lines) {
      let id = ids.get(line);
      if (id === undefined) {
        id = ids.size;
        if (id >= LINE_IDS) return null;
        ids.set(line, id);
      }
      out += String.fromCharCode(id < 0xd800 ? id : id + 0x800);
    }
    return out;
  };
  const unitsA = units(a);
  const unitsB = unitsA === null ? null : units(b);
  if (unitsA !== null && unitsB !== null) return [...diff(unitsA, unitsB)];
  let head = 0;
  while (head < a.length && head < b.length && a[head] === b[head]) head += 1;
  let tail = 0;
  while (tail < a.length - head && tail < b.length - head && a[a.length - 1 - tail] === b[b.length - 1 - tail]) tail += 1;
  return [{ fromA: head, toA: a.length - tail, fromB: head, toB: b.length - tail }];
}

/// The change from one text to another as whole changed lines, the shape
/// chan-server gives a text it learned whole (`synthetic_changes`): each run
/// of changed lines is replaced by the lines that take its place, and the
/// lines both texts hold alike are kept. It is what the session sends
/// wherever it knows an edit only as two texts: Overwrite server text, the
/// tab's text attached over a server text it descends from (`tryAttach`),
/// and an editor's text no collab carried while a push waited
/// (`attachAfterBatch`, a snapshot that rules the push out in `onSnapshot`).
/// A diff of characters keeps every character the two texts share: a line
/// typed above a line that begins alike goes as that line's first
/// characters and the rest, and another window's edit to the old line,
/// mapped over that, lands in the typed line. Here a changed line is sent
/// whole and a line the two texts hold alike is not sent again.
///
/// An edit built this way is still the difference of two texts, so the
/// session maps it under another writer's update only where that update
/// touches none of the lines it replaces (`touchesTextBuiltEdit`).
///
/// A line goes with the newline after it, and a run that reaches the end of
/// the text goes with the newline before each line, as the last line has
/// none after it.
export function lineChange(from: string, to: string): ChangeSet {
  const a = from.split("\n");
  return ChangeSet.of(lineRuns(from, a, to.split("\n"), lineStarts(a)), from.length);
}

type Spec = { from: number; to: number; insert: string };
type LineRun = Spec & { fromA: number; toA: number; fromB: number; toB: number };

/// Where each line of `a` begins in the text it was split from, plus one
/// past the end.
function lineStarts(a: readonly string[]): number[] {
  const starts: number[] = [0];
  for (const line of a) starts.push(starts[starts.length - 1]! + line.length + 1);
  return starts;
}

/// The runs of `changedLineRuns`, each with the span of `from` it replaces
/// and the text that takes its place, as `lineChange` sends them.
function lineRuns(from: string, a: readonly string[], b: readonly string[], starts: readonly number[]): LineRun[] {
  const out: LineRun[] = [];
  for (const run of changedLineRuns(a, b)) {
    if (run.fromA === run.toA && run.fromB === run.toB) continue;
    if (run.toA < a.length) {
      out.push({ ...run, from: starts[run.fromA]!, to: starts[run.toA]!,
        insert: b.slice(run.fromB, run.toB).map((line) => `${line}\n`).join("") });
      continue;
    }
    const added = b.slice(run.fromB);
    out.push({ ...run, from: run.fromA > 0 ? starts[run.fromA]! - 1 : 0, to: from.length,
      insert: added.length === 0 ? "" : (run.fromA > 0 ? "\n" : "") + added.join("\n") });
  }
  return out;
}

const isHigh = (unit: number): boolean => unit >= 0xd800 && unit <= 0xdbff;
const isLow = (unit: number): boolean => unit >= 0xdc00 && unit <= 0xdfff;

/// Whether a cut before index `i` of `s` falls inside a surrogate pair.
function splitsPair(s: string, i: number): boolean {
  return i > 0 && i < s.length && isHigh(s.charCodeAt(i - 1)) && isLow(s.charCodeAt(i));
}

/// Adds to `specs` the change of `a`, found at `at`, into `b`, less the
/// head and tail the two share. A cut inside a surrogate pair in either
/// text moves so the pair stays whole on its side of the cut, since a
/// change holding half a pair is a character no editor can show or
/// compose against.
function pushNarrowed(specs: Spec[], at: number, a: string, b: string): void {
  if (a === b) return;
  const most = Math.min(a.length, b.length);
  let head = 0;
  while (head < most && a.charCodeAt(head) === b.charCodeAt(head)) head += 1;
  if (splitsPair(a, head) || splitsPair(b, head)) head -= 1;
  let tail = 0;
  while (tail < most - head && a.charCodeAt(a.length - 1 - tail) === b.charCodeAt(b.length - 1 - tail)) tail += 1;
  if (splitsPair(a, a.length - tail) || splitsPair(b, b.length - tail)) tail -= 1;
  specs.push({ from: at + head, to: at + a.length - tail, insert: b.slice(head, b.length - tail) });
}

/// A span of a text, `from` up to `to`.
export interface Span {
  from: number;
  to: number;
}

/// A span of a text that holds a live composition. The spans of one
/// composition that another writer's text has split carry the same
/// `composition`.
export interface PreeditSpan extends Span {
  composition?: unknown;
}

/// The change from one text to another that touches only the characters
/// that differ, for a change sent into an editor where a person may be
/// composing: a span replaced whole deletes and re-inserts a live preedit
/// inside it, and the composition is lost.
///
/// Texts with as many lines pair their lines by index, each pair less its
/// shared head and tail. A line diff pairs repeated lines off by one
/// (stripping `"  \n\nab "` would delete the first line and replace the
/// last line whole), while every edit that keeps the line count, a strip,
/// a table cell, an in-line replacement, changes each line in place.
/// Texts with a different number of lines take `lineChange`'s runs: a run
/// as long on both sides is narrowed line by line, any other run over its
/// whole span.
///
/// `preedits` are the spans of `from` that hold a live composition; spans
/// side by side are separate compositions and are mapped each on its own.
/// Where the change above would delete some of a preedit's characters and
/// insert text, its composition is placed on its own. A composition is one
/// span, or the spans another writer's text has split it into, which share
/// a `composition`:
/// - its spans found in `to` in exactly one way, in order and each in text
///   of its own that the change above does not keep from elsewhere, are
///   kept there as they stand, and the texts between are
///   changed on their own, so the composition's end replaces them in
///   place; a span the change above leaves untouched counts where that
///   change puts it, text it inserts inside a span splitting the span, and
///   a composition with a span it deletes from without replacing is not
///   placed;
/// - found in no such way, or in more than one, it tells no occurrence
///   apart, so the change replaces each of its spans it meets with the
///   text that takes its place: the end then lands beside that text, no
///   copy of the preedit is added, and a cancelled composition leaves
///   exactly `to`.
/// Compositions are placed one at a time in the order the change meets
/// them, each searched for only between the spans kept already, since a
/// short span is found by chance in text the composition did not write.
/// A preedit the change above leaves whole, an insertion inside it
/// included, or only deletes from, is mapped as that change maps it. Only
/// text that holds a preedit is searched.
///
/// Throws a `TypeError` when either text holds a carriage return: callers
/// normalize line breaks first, and an editor reads a `\r` as a line break
/// that the split on `\n` here would not see.
export function textChange(from: string, to: string, preedits: readonly PreeditSpan[] = []): ChangeSet {
  if (from.includes("\r") || to.includes("\r")) throw new TypeError("textChange: text holds a carriage return");
  const specs: Spec[] = [];
  pushKeeping(specs, 0, from, to, liveSpans(preedits, 0, from.length));
  return ChangeSet.of(specs, from.length);
}

/// `change` over `oldDoc` with each of its hunks narrowed by `textChange`
/// on its own, keeping the `preedits` (spans of `oldDoc`) each hunk holds.
/// The text a change keeps between two hunks may hold a live preedit, and a
/// diff of the whole text would fold the two hunks and the preedit between
/// them into one replacement. A hunk that holds no preedit costs what it
/// did without them.
///
/// A composition that two hunks touch is placed in neither: each hunk sees
/// only its own part of it, and a piece kept in one could be another
/// writer's text while the rest of it is gone in the other. Each of its
/// spans a hunk replaces is then replaced whole.
///
/// Throws a `TypeError`, as `textChange` does, when the old text a hunk
/// covers or the text it inserts holds a carriage return. `ChangeSet.of`
/// splits a string at a `\r`, but a `Text` built from lines keeps a `\r`
/// inside one, in `oldDoc` and in a hunk's inserted text alike, and the
/// change rebuilt here from strings would turn it into a line break.
export function narrowPerHunk(change: ChangeSet, oldDoc: Text, preedits: readonly PreeditSpan[] = []): ChangeSet {
  const specs: Spec[] = [];
  const apart = acrossHunks(change, preedits);
  change.iterChanges((fromA, toA, _fromB, _toB, inserted) => {
    const a = oldDoc.sliceString(fromA, toA);
    const b = inserted.toString();
    if (a.includes("\r") || b.includes("\r")) throw new TypeError("textChange: text holds a carriage return");
    pushKeeping(specs, fromA, a, b, liveSpans(preedits, fromA, toA, apart));
  });
  return ChangeSet.of(specs, oldDoc.length);
}

/// The compositions of `preedits` that more than one hunk of `change`
/// deletes from. A hunk that only inserts deletes none of a composition's
/// characters and keeps the rest of it in order, so it does not count.
function acrossHunks(change: ChangeSet, preedits: readonly PreeditSpan[]): Set<unknown> {
  const hunkOf = new Map<unknown, number>();
  const out = new Set<unknown>();
  let hunk = 0;
  change.iterChanges((fromA, toA) => {
    hunk += 1;
    if (fromA === toA) return;
    for (const s of preedits) {
      if (s.composition === undefined || fromA >= s.to || toA <= s.from) continue;
      const seen = hunkOf.get(s.composition);
      if (seen !== undefined && seen !== hunk) out.add(s.composition);
      hunkOf.set(s.composition, hunk);
    }
  });
  return out;
}

/// A preedit span as one hunk sees it; `placed: false` marks a span whose
/// composition the hunk may not place.
type LiveSpan = PreeditSpan & { placed?: false };

/// The spans that hold characters of `[from, to)`, cut to it and shifted to
/// start at `from`, in order, with overlapping spans joined. Spans that only
/// touch stay apart: two compositions side by side are found in the new
/// text each by its own text. A span joined from two compositions belongs
/// to neither, and is not placed when either may not be. The spans of the
/// compositions in `apart` are marked not to be placed.
function liveSpans(spans: readonly PreeditSpan[], from: number, to: number, apart: ReadonlySet<unknown> = new Set()): LiveSpan[] {
  const cut: LiveSpan[] = [];
  for (const s of spans) {
    const lo = Math.max(s.from, from);
    const hi = Math.min(s.to, to);
    if (hi <= lo) continue;
    const span: LiveSpan = { from: lo - from, to: hi - from, composition: s.composition };
    if (apart.has(s.composition)) span.placed = false;
    cut.push(span);
  }
  cut.sort((x, y) => x.from - y.from);
  const out: LiveSpan[] = [];
  for (const s of cut) {
    const last = out[out.length - 1];
    if (last !== undefined && s.from < last.to) {
      last.to = Math.max(last.to, s.to);
      if (last.composition !== s.composition) last.composition = undefined;
      if (s.placed === false) last.placed = false;
    } else out.push({ ...s });
  }
  return out;
}

/// Adds to `specs` the change of `a`, found at `at`, into `b`, line by line
/// as `textChange` describes it.
function pushLines(specs: Spec[], at: number, a: string, b: string): void {
  const linesA = a.split("\n");
  const linesB = b.split("\n");
  const starts = lineStarts(linesA);
  if (linesA.length === linesB.length) {
    for (let i = 0; i < linesA.length; i += 1) pushNarrowed(specs, at + starts[i]!, linesA[i]!, linesB[i]!);
    return;
  }
  for (const run of lineRuns(a, linesA, linesB, starts)) {
    if (run.toA - run.fromA === run.toB - run.fromB) {
      for (let i = 0; i < run.toA - run.fromA; i += 1) {
        pushNarrowed(specs, at + starts[run.fromA + i]!, linesA[run.fromA + i]!, linesB[run.fromB + i]!);
      }
      continue;
    }
    pushNarrowed(specs, at + run.from, a.slice(run.from, run.to), run.insert);
  }
}

/// `pushLines`, with `preedits` (spans of `a`, in order, none overlapping
/// another) mapped as `textChange` describes.
function pushKeeping(specs: Spec[], at: number, a: string, b: string, preedits: readonly LiveSpan[]): void {
  if (preedits.length === 0) {
    pushLines(specs, at, a, b);
    return;
  }
  const base: Spec[] = [];
  pushLines(base, 0, a, b);
  const spans = cutAtPureHunks(base, preedits);
  const hit = spans.filter((p) => replaces(base, p));
  // A span the change leaves whole stays where the change puts it: kept
  // before any composition is placed, no placement crosses it and no diff
  // of the text between moves it.
  const stand: Kept[] = [];
  for (const p of spans) {
    const k = standsAt(base, p);
    if (k !== null) stand.push({ span: p, at: k });
  }
  const kept = hit.length === 0 ? stand : keptSpans(base, a, b, spans, hit, stand);
  if (kept.length === stand.length) {
    pushAbsorbing(specs, at, base, a, b, hit);
    return;
  }
  let fromA = 0;
  let fromB = 0;
  for (const k of kept) {
    pushBetween(specs, at, a.slice(fromA, k.span.from), b.slice(fromB, k.at), fromA, spans);
    fromA = k.span.to;
    fromB = k.at + k.span.to - k.span.from;
  }
  pushBetween(specs, at, a.slice(fromA), b.slice(fromB), fromA, spans);
}

/// `preedits` cut at every point inside one where `base` only inserts and
/// at both ends of every run of one `base` only deletes, so each piece
/// either stands where `base` puts it, as the composition's own characters
/// still do, or is one that `base` touches.
function cutAtPureHunks(base: readonly Spec[], preedits: readonly LiveSpan[]): LiveSpan[] {
  const cuts: number[] = [];
  for (const h of base) {
    if (h.from === h.to) cuts.push(h.from);
    else if (h.insert === "") cuts.push(h.from, h.to);
  }
  const out: LiveSpan[] = [];
  for (const p of preedits) {
    let from = p.from;
    for (const c of cuts) {
      if (c <= from || c >= p.to) continue;
      out.push({ ...p, from, to: c });
      from = c;
    }
    out.push({ ...p, from });
  }
  return out;
}

/// Whether a hunk of `base` deletes some of `p`'s characters and inserts
/// text. A hunk that only inserts inside a preedit deletes none of it:
/// mapped as it stands, the insertion stays and the composition's end
/// replaces the preedit's characters alone.
function replaces(base: readonly Spec[], p: Span): boolean {
  return base.some((s) => s.insert !== "" && s.from < s.to && s.from < p.to && s.to > p.from);
}

/// `base` (the change of `a` into `b`) with each of `hit` replaced whole
/// (`absorbed`), added to `specs` at `at`.
function pushAbsorbing(specs: Spec[], at: number, base: readonly Spec[], a: string, b: string, hit: readonly Span[]): void {
  for (const s of hit.length === 0 ? base : absorbed(base, a, b, hit)) specs.push({ from: at + s.from, to: at + s.to, insert: s.insert });
}

/// The change of `a` into `b`, the text between two kept spans, found at
/// `fromA`: changed on its own, with every preedit in it replaced whole.
/// Each is one the change of the whole text touches, since a span it
/// leaves whole is kept, and a composition was placed, or not, over the
/// whole text, so nothing here is searched again: a diff of this text
/// alone could keep a piece on a character the whole change keeps from
/// another writer.
function pushBetween(specs: Spec[], at: number, a: string, b: string, fromA: number, preedits: readonly Span[]): void {
  const base: Spec[] = [];
  pushLines(base, 0, a, b);
  const inside = preedits.filter((p) => p.from >= fromA && p.to <= fromA + a.length).map((p) => ({ from: p.from - fromA, to: p.to - fromA }));
  pushAbsorbing(specs, at + fromA, base, a, b, inside);
}

/// A preedit span kept as it stands, `at` where its text starts in `b`.
interface Kept {
  span: Span;
  at: number;
}

/// The spans kept where their text stands in `b`, in order: `stand`, the
/// spans the change leaves whole where it puts them, and those of the
/// compositions `hit` meets that are placed. A composition is all the
/// spans that share its `composition`, or one span that names none, and it
/// is kept whole or not at all; one marked not to be placed is not.
/// Compositions are placed in the order `hit` meets them, each between the
/// spans kept already, and those left are tried again after a pass that
/// kept one: a composition found twice in `b` may be found once between the
/// spans kept since.
function keptSpans(base: readonly Spec[], a: string, b: string, preedits: readonly LiveSpan[], hit: readonly LiveSpan[], stand: readonly Kept[]): Kept[] {
  const groups: PreeditSpan[][] = [];
  for (const h of hit) {
    if (h.placed === false || groups.some((g) => g.includes(h))) continue;
    groups.push(h.composition === undefined ? [h] : preedits.filter((q) => q.composition === h.composition));
  }
  let kept: Kept[] = [...stand];
  let open = groups;
  for (;;) {
    const left: PreeditSpan[][] = [];
    for (const g of open) {
      const at = placement(base, a, b, g, kept);
      if (at === null) left.push(g);
      else {
        const placed = g.map((span, i) => ({ span, at: at[i]! })).filter((p) => !kept.some((k) => k.span === p.span));
        kept = [...kept, ...placed].sort((x, y) => x.span.from - y.span.from);
      }
    }
    if (left.length === open.length) return kept;
    open = left;
  }
}

/// Where in `b` each of `spans` (one composition's, in order) starts, when
/// exactly one placement puts each span's text there in order, each in
/// text of its own, between the spans `kept` holds on either side of it;
/// null otherwise. A span no hunk of `base` touches is where `base` puts
/// it, and one `base` only deletes from is the composition's no longer, so
/// the composition is not placed: searched, its text could be found in
/// another writer's. A searched span is found only in text that claims no
/// character `base` keeps from elsewhere (`claimsNothingKept`). The
/// earliest placement and the latest bound every other, so the placement
/// is the only one when they are the same.
function placement(base: readonly Spec[], a: string, b: string, spans: readonly Span[], kept: readonly Kept[]): number[] | null {
  const texts = spans.map((s) => a.slice(s.from, s.to));
  const fixed = spans.map((s) => standsAt(base, s));
  if (spans.some((s, i) => fixed[i] === null && !replaces(base, s))) return null;
  const lo: number[] = [];
  const hi: number[] = [];
  for (const s of spans) {
    let l = 0;
    let h = b.length;
    for (const k of kept) {
      if (k.span.to <= s.from) l = Math.max(l, k.at + k.span.to - k.span.from);
      else if (k.span.from >= s.to) h = Math.min(h, k.at);
    }
    lo.push(l);
    hi.push(h);
  }
  const free = (i: number, k: number): boolean => claimsNothingKept(base, a.length, spans[i]!, k, texts[i]!.length);
  const first: number[] = [];
  let pos = 0;
  for (let i = 0; i < spans.length; i += 1) {
    const least = Math.max(lo[i]!, pos);
    let k = fixed[i] ?? b.indexOf(texts[i]!, least);
    while (fixed[i] === null && k >= 0 && !free(i, k)) k = b.indexOf(texts[i]!, k + 1);
    if (k < least || k + texts[i]!.length > hi[i]!) return null;
    first.push(k);
    pos = k + texts[i]!.length;
  }
  let end = b.length;
  for (let i = spans.length - 1; i >= 0; i -= 1) {
    const most = Math.min(hi[i]!, end) - texts[i]!.length;
    let k = fixed[i] ?? (most < lo[i]! ? -1 : b.lastIndexOf(texts[i]!, most));
    while (fixed[i] === null && k >= lo[i]! && !free(i, k)) k = k === 0 ? -1 : b.lastIndexOf(texts[i]!, k - 1);
    if (k !== first[i]) return null;
    end = k;
  }
  for (let i = 0; i < spans.length; i += 1) {
    const s = spans[i]!;
    const k = first[i]!;
    if (splitsPair(a, s.from) || splitsPair(a, s.to) || splitsPair(b, k) || splitsPair(b, k + texts[i]!.length)) return null;
  }
  return first;
}

/// Whether `b`'s text from `k` for `len` characters holds no character
/// that `base` (in order, over a text of `lengthA`) keeps from outside `s`:
/// text `base` inserts, or `s`'s own characters, may be found there, but a
/// character kept from elsewhere is another writer's or another
/// composition's, and a cancel of `s` found there would delete it.
function claimsNothingKept(base: readonly Spec[], lengthA: number, s: Span, k: number, len: number): boolean {
  const end = k + len;
  // A run of `a` that `base` keeps, `n` characters at `runA`, stands at
  // `runB` in `b`.
  const own = (runA: number, runB: number, n: number): boolean => {
    const lo = Math.max(runB, k);
    const hi = Math.min(runB + n, end);
    return hi <= lo || (runA + lo - runB >= s.from && runA + hi - runB <= s.to);
  };
  let fromA = 0;
  let fromB = 0;
  for (const h of base) {
    if (fromB >= end) return true;
    if (!own(fromA, fromB, h.from - fromA)) return false;
    fromB += h.from - fromA + h.insert.length;
    fromA = h.to;
  }
  return own(fromA, fromB, lengthA - fromA);
}

/// Where `s` starts in `b` when no hunk of `base` (in order) touches its
/// characters or inserts inside it; null otherwise.
function standsAt(base: readonly Spec[], s: Span): number | null {
  let shift = 0;
  for (const h of base) {
    if (h.to <= s.from) shift += h.insert.length - (h.to - h.from);
    else if (h.from >= s.to) break;
    else return null;
  }
  return s.from + shift;
}

/// `base` (the change of `a` into `b`, in order) widened so that each of
/// `spans` lies inside one replacement: every hunk of `base` that meets a
/// span, or touches the replacement it grows into, joins it, and the
/// replacement takes the text of `b` that `base` gives that range. The
/// hunks of `base` never touch, so the replacement covers only the spans
/// and the hunks they meet; another preedit it reaches loses there only
/// characters `base` deletes. A span that meets no hunk is replaced with
/// the same text, so it is a preedit no longer.
function absorbed(base: readonly Spec[], a: string, b: string, spans: readonly Span[]): Spec[] {
  const items: { from: number; to: number; hunk: Spec | null }[] = [
    ...base.map((s) => ({ from: s.from, to: s.to, hunk: s })),
    ...spans.map((p) => ({
      from: splitsPair(a, p.from) ? p.from - 1 : p.from,
      to: splitsPair(a, p.to) ? p.to + 1 : p.to,
      hunk: null,
    })),
  ];
  items.sort((x, y) => x.from - y.from || x.to - y.to);
  const out: Spec[] = [];
  // How much longer `b` is than `a` before the region being built.
  let shift = 0;
  let region: { from: number; to: number; grow: number; spans: number; hunks: Spec[] } | null = null;
  const close = (): void => {
    if (region === null) return;
    if (region.spans === 0 && region.hunks.length === 1) out.push(region.hunks[0]!);
    else {
      const start = region.from + shift;
      out.push({ from: region.from, to: region.to, insert: b.slice(start, start + region.to - region.from + region.grow) });
    }
    shift += region.grow;
    region = null;
  };
  for (const item of items) {
    if (region !== null && item.from <= region.to) region.to = Math.max(region.to, item.to);
    else {
      close();
      region = { from: item.from, to: item.to, grow: 0, spans: 0, hunks: [] };
    }
    if (item.hunk === null) region.spans += 1;
    else {
      region.hunks.push(item.hunk);
      region.grow += item.hunk.insert.length - (item.hunk.to - item.hunk.from);
    }
  }
  close();
  return out;
}

/// Whether `change` only deletes: no hunk inserts any text.
export function deletesOnly(change: ChangeSet): boolean {
  let inserts = false;
  change.iterChanges((_fromA, _toA, fromB, toB) => {
    if (toB > fromB) inserts = true;
  });
  return !inserts;
}

/// A text's lines for counting, as an editor shows them: the empty string
/// past a final newline is no line, so `"a\n"` and `"a"` both hold one and
/// `""` holds none. `lineChange` and `merge3` keep the raw split instead,
/// since they must give the final newline back.
export function metricLines(t: string): string[] {
  if (t === "") return [];
  const lines = t.split("\n");
  if (t.endsWith("\n")) lines.pop();
  return lines;
}

export function lineCount(t: string): number {
  return metricLines(t).length;
}

/// The lines of `s` a reset to `n` keeps. Both sides are counted through
/// `metricLines`: the empty string past a final newline is no line, yet
/// left on either side it matches a line of the other (`"a\n"` to `"b\n"`
/// would keep it, `"a\nb\n\nc\nd"` to `"a\nb\n"` would keep the blank line)
/// and turns a reset that replaces most lines into a merge. Past the
/// distinct-line limit of `changedLineRuns` its one prefix/suffix run
/// undercounts, which can only turn a merge into a question.
export function keptLines(s: string, n: string): number {
  const a = metricLines(s);
  let replaced = 0;
  for (const run of changedLineRuns(a, metricLines(n))) replaced += run.toA - run.fromA;
  return a.length - replaced;
}
