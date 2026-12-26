#!/usr/bin/env python3
"""Check that the chan-server compile-fail probes fail exactly where planted.

`crates/chan-server/src/routes/gate_probe.rs` holds one probe per value of the
`chan_gate_probe` cfg. Each probe's planted line ends in a `// gate-probe:
<value>` comment, and the identifier it plants is a field or method access on
that line: `read` reaches the read view, which must compile, and every other
value reaches past a module boundary, which must not. The module is lexed
whole, as rustc lexes it, so a marker is a `//` line comment and an access is
a `.` token then the identifier's token: nothing inside a block comment
(nested or spanning lines) or a string, byte, C, raw or char literal counts.
A planted line holds no macro invocation, and its access is not inside one,
since a macro decides what rustc compiles in place of the written tokens.
Each probe is compiled alone with

  cargo rustc -p chan-server --lib --locked --profile check \\
      --message-format=json [--no-default-features] \\
      -- --cfg 'chan_gate_probe="<value>"'

under RUSTFLAGS="-D warnings", first with default features and then without
them, the `read` control first in each, so a full run is 14 compiles. The
control must exit 0 with no diagnostic from any package or target. A negative
probe must exit nonzero with exactly one diagnostic: an error from the
chan-server lib target carrying the expected code, whose one primary span
starts at the planted identifier. A warning, including one `-D warnings`
raised to an error (its code is a lint name, not an E-code), a diagnostic from
another package or target, a second error, a crash without a compiler message
and output that is not cargo's JSON all fail, and so does an expected error
with any span, primary, secondary or on a child note, that a macro expansion
produced. Every compile must end in exactly one build-finished record, the
last on stdout, whose success agrees with the exit status; the control must
also report a compiler-artifact record from the chan-server lib target. A
cargo ended by a signal fails whatever it printed. Both feature sets always
run, so a failure in the first does not hide the second.

  check-path-gate-probes.py [--repo-root DIR] [--probe-file PATH] [-v]

--repo-root names the workspace (default: this script's checkout).
--probe-file reads the markers from PATH instead of the module; the spans are
still expected at the module's place in the tree, which is what cargo builds.
-v prints each invocation and its verdict to stderr.

Cargo's stderr (its progress and any error it hits before rustc runs) passes
through to this script's stderr; only stdout, the JSON, is read.

Exits 0 when all 14 compiles end as expected, 1 with one line per invocation
that did not, and 2 when it cannot run (no cargo on PATH, an unreadable or
unlexable probe file, a missing, repeated or unknown marker, a planted
identifier that is not on its marker's line exactly once, or a macro on or
around a planted line).
"""

from __future__ import annotations

import argparse
import json
import os
import re
import shlex
import shutil
import subprocess
import sys
from collections.abc import Callable, Mapping, Sequence
from dataclasses import dataclass
from pathlib import Path
from typing import Any

ROOT = Path(__file__).resolve().parents[1]
MANIFEST = "crates/chan-server/Cargo.toml"
PROBE_MODULE = "crates/chan-server/src/routes/gate_probe.rs"
LIB_TARGET = "chan_server"
CFG_NAME = "chan_gate_probe"
RUSTFLAGS = "-D warnings"


@dataclass(frozen=True)
class Probe:
    value: str
    # The field or method name the probe's line plants after a `.`.
    identifier: str
    # The error the compile must stop with; None for the control, which must
    # compile clean.
    code: str | None


# As each feature set runs them: the control first.
PROBES = (
    Probe("read", "read_view", None),
    Probe("mutator", "write_text", "E0599"),
    Probe("getter", "try_workspace", "E0599"),
    Probe("cell", "cell", "E0616"),
    Probe("pin", "pinned", "E0616"),
    Probe("capability", "binding", "E0616"),
    Probe("scope", "scope", "E0616"),
)


@dataclass(frozen=True)
class FeatureSet:
    label: str
    flags: tuple[str, ...]


FEATURE_SETS = (
    FeatureSet("default features", ()),
    FeatureSet("no default features", ("--no-default-features",)),
)

MARKER = re.compile(r"//\s*gate-probe:(?P<value>.*)$")
# rustc's own error codes; any other code names a lint.
ERROR_CODE = re.compile(r"E\d{4}")


class CannotRun(Exception):
    """The check cannot run: the exit-2 case."""


@dataclass(frozen=True)
class Site:
    """Where a probe's planted identifier starts, 1-based as rustc counts."""

    line: int
    column: int


@dataclass(frozen=True)
class Layout:
    root: Path
    manifest: Path
    module: Path


def layout(root: Path) -> Layout:
    return Layout(root, root / MANIFEST, root / PROBE_MODULE)


# Rust's token shapes, enough to tell code from comments and literals across
# the whole file. Prefixed literals come before identifiers so `b"x"` is not
# `b` then a string, and char literals before lifetimes so `'a'` is a char. A
# block comment or a raw string only opens here and lex() finds its end: block
# comments nest, and a raw string ends at a quote with its own count of `#`.
_TOKEN = re.compile(
    r"""
    (?P<space>[ \t\n\r\x0b\x0c\x85\u200e\u200f\u2028\u2029]+)
  | (?P<comment>//[^\n]*)
  | (?P<block_comment>/\*)
  | (?P<raw_string>(?:br|cr|r)(?P<hashes>\#*)")
  | (?P<string>[bc]?"[^"\\]*(?:\\(?s:.)[^"\\]*)*")
  | (?P<char>b?'(?:[^'\\\n\r\t]|\\(?:x[0-9a-fA-F]{2}|u\{[0-9a-fA-F_]*\}|[^\n]))')
  | (?P<lifetime>'(?:r\#)?[^\W\d]\w*)
  | (?P<unterminated>[bc]?"|b?')
  | (?P<raw_ident>r\#[^\W\d]\w*)
  | (?P<ident>[^\W\d]\w*)
  | (?P<number>(?:0b[0-9_]*|0o[0-9_]*|0x[0-9a-fA-F_]*|[0-9][0-9_]*)
        (?:\.(?![.]|[^\W\d])(?:[0-9][0-9_]*(?:[eE][+-]?[0-9_]*)?)?|[eE][+-]?[0-9_]*)?
        (?:[^\W\d]\w*)?)
  | (?P<punct>>>=|<<=|\.\.\.|\.\.=|::|->|=>|==|!=|<=|>=|&&|\|\||\+=|-=|\*=|/=
        |%=|\^=|&=|\|=|<<|>>|\.\.|[-+*/%^!&|=<>@.,;:\#$?~])
  | (?P<open>[(\[{])
  | (?P<close>[)\]}])
  | (?P<bad>(?s:.))
    """,
    re.VERBOSE,
)
_LITERALS = frozenset({"raw_string", "string", "char", "number"})
_BLOCK_MARK = re.compile(r"/\*|\*/")
_CLOSER = {"(": ")", "[": "]", "{": "}"}
# No keyword names a macro, so `if !x` or `return !x` invokes none.
KEYWORDS = frozenset(
    "as async await break const continue crate dyn else enum extern false fn for if impl in let"
    " loop match mod move mut pub ref return self Self static struct super trait true type unsafe"
    " use where while abstract become box do final gen macro override priv try typeof unsized"
    " virtual yield".split()
)


@dataclass(frozen=True)
class Token:
    # comment (a `//` line comment, doc comments included), literal,
    # lifetime, ident, raw_ident, punct, open or close.
    kind: str
    text: str
    line: int
    column: int


class LexError(Exception):
    """Source rustc would not lex, or delimiters that do not pair."""

    def __init__(self, message: str, line: int, column: int) -> None:
        super().__init__(f"{line}:{column}: {message}")


def block_comment_end(text: str, start: int) -> int:
    """The offset just past the block comment opening at START, counting
    nested comments as rustc does, or -1 when it never closes."""
    depth = 0
    pos = start
    while (mark := _BLOCK_MARK.search(text, pos)) is not None:
        depth += 1 if mark.group() == "/*" else -1
        pos = mark.end()
        if depth == 0:
            return pos
    return -1


def lex(text: str) -> list[Token]:
    """Every token of TEXT but whitespace and block comments, at rustc's
    1-based line and column: lines end at `\\n` alone and columns count
    characters. Line comments stay, since the markers are in them."""
    tokens: list[Token] = []
    # rustc drops a leading byte order mark before it counts columns.
    pos = 1 if text.startswith("\ufeff") else 0
    line, line_start = 1, pos
    while pos < len(text):
        column = pos - line_start + 1
        match = _TOKEN.match(text, pos)
        # `bad` takes any one character, so a match always has a group.
        if match is None or match.lastgroup is None:
            raise LexError("no token", line, column)
        kind, end = match.lastgroup, match.end()
        if kind == "block_comment":
            end = block_comment_end(text, pos)
            if end < 0:
                raise LexError("unterminated block comment", line, column)
        elif kind == "raw_string":
            close = '"' + match.group("hashes")
            found = text.find(close, end)
            if found < 0:
                raise LexError("unterminated raw string", line, column)
            end = found + len(close)
        elif kind == "unterminated":
            raise LexError("unterminated literal", line, column)
        elif kind == "bad":
            raise LexError(f"unexpected character {match.group()!r}", line, column)
        if kind not in ("space", "block_comment"):
            shape = "literal" if kind in _LITERALS else kind
            tokens.append(Token(shape, text[pos:end], line, column))
        newlines = text.count("\n", pos, end)
        if newlines:
            line += newlines
            line_start = text.rfind("\n", pos, end) + 1
        pos = end
    return tokens


def macro_name(code: Sequence[Token], index: int) -> Token | None:
    """CODE[index] when it names a macro: a name that is not a keyword with a
    lone `!` after it, as in `fake!(..)`, `std::println!{..}` and the
    `macro_rules!` that defines one."""
    token = code[index]
    named = token.kind == "raw_ident" or (token.kind == "ident" and token.text not in KEYWORDS)
    bang = index + 1 < len(code) and (code[index + 1].kind, code[index + 1].text) == ("punct", "!")
    return token if named and bang else None


def macro_input(code: Sequence[Token]) -> dict[int, Token]:
    """The index in CODE of every token between a macro's delimiters, mapped
    to the macro's name: rustc compiles the expansion there, not those
    tokens. LexError when the delimiters do not pair."""
    opens: dict[int, Token] = {}
    for index in range(len(code)):
        name = macro_name(code, index)
        if name is None:
            continue
        after = index + 2
        # `macro_rules! r#fake` defines `fake` just as `macro_rules! fake` does.
        named = after < len(code) and code[after].kind in ("ident", "raw_ident")
        if name.text == "macro_rules" and named:
            after += 1
        if after < len(code) and code[after].kind == "open":
            opens[after] = name
    inside: dict[int, Token] = {}
    groups: list[tuple[Token, Token | None]] = []
    for index, token in enumerate(code):
        if token.kind == "open":
            enclosing = groups[-1][1] if groups else None
            groups.append((token, opens.get(index, enclosing)))
        elif token.kind == "close":
            if not groups or _CLOSER[groups[-1][0].text] != token.text:
                raise LexError(f"unmatched `{token.text}`", token.line, token.column)
            groups.pop()
        elif groups and groups[-1][1] is not None:
            inside[index] = groups[-1][1]
    if groups:
        opened = groups[-1][0]
        raise LexError(f"unclosed `{opened.text}`", opened.line, opened.column)
    return inside


def planted_sites(text: str, source: str) -> dict[str, Site]:
    """Each probe's site, read from its marker. CannotRun names every marker
    that is missing, repeated or unknown, every planted identifier that is
    not a member access on its marker's line exactly once, every planted
    line that invokes a macro or lies inside one, and source that does not
    lex."""
    by_value = {probe.value: probe for probe in PROBES}
    try:
        tokens = lex(text)
        code = [token for token in tokens if token.kind != "comment"]
        in_macro = macro_input(code)
    except LexError as error:
        raise CannotRun(f"{source}:{error}") from error
    lines_of: dict[str, list[int]] = {}
    problems: list[str] = []
    for token in tokens:
        marker = MARKER.search(token.text) if token.kind == "comment" else None
        if marker is None:
            continue
        value = marker.group("value").strip()
        if value not in by_value:
            problems.append(f"{source}:{token.line}: unknown gate-probe marker {value!r}")
            continue
        lines_of.setdefault(value, []).append(token.line)
    sites: dict[str, Site] = {}
    for probe in PROBES:
        numbers = lines_of.get(probe.value, [])
        if len(numbers) != 1:
            places = f"lines {', '.join(map(str, numbers))}" if numbers else "no line"
            problems.append(
                f"{source}: gate-probe marker {probe.value!r} on {places}, expected one"
            )
            continue
        number = numbers[0]
        on_line = [index for index, token in enumerate(code) if token.line == number]
        found = [
            index
            for index in on_line
            if (code[index].kind, code[index].text) == ("ident", probe.identifier)
            and index > 0
            and (code[index - 1].kind, code[index - 1].text) == ("punct", ".")
        ]
        if len(found) != 1:
            problems.append(
                f"{source}:{number}: the {probe.value!r} probe's code has "
                f"`.{probe.identifier}` {len(found)} times, expected once"
            )
            continue
        macros = [name for name in (macro_name(code, index) for index in on_line) if name]
        if macros:
            problems.append(
                f"{source}:{number}: the {probe.value!r} probe's line invokes "
                f"`{macros[0].text}!`, which decides what compiles there"
            )
            continue
        macro = in_macro.get(found[0])
        if macro is not None:
            problems.append(
                f"{source}:{number}: the {probe.value!r} probe's `.{probe.identifier}` is "
                f"input to `{macro.text}!` from line {macro.line}, not code"
            )
            continue
        # rustc's span for a member access starts at the identifier.
        sites[probe.value] = Site(number, code[found[0]].column)
    if problems:
        raise CannotRun("; ".join(problems))
    return sites


def read_sites(path: Path) -> dict[str, Site]:
    try:
        # Bytes, not text mode: universal newlines would turn a lone `\r`
        # into a line break that rustc does not count.
        text = path.read_bytes().decode("utf-8-sig")
    except (OSError, UnicodeDecodeError) as error:
        raise CannotRun(f"cannot read the probe file {path}: {error}") from error
    return planted_sites(text, str(path))


@dataclass(frozen=True)
class Invocation:
    features: FeatureSet
    probe: Probe
    argv: tuple[str, ...]


def invocations() -> list[Invocation]:
    return [
        Invocation(
            features,
            probe,
            (
                "cargo",
                "rustc",
                "-p",
                "chan-server",
                "--lib",
                "--locked",
                "--profile",
                "check",
                "--message-format=json",
                *features.flags,
                "--",
                "--cfg",
                f'{CFG_NAME}="{probe.value}"',
            ),
        )
        for features in FEATURE_SETS
        for probe in PROBES
    ]


@dataclass(frozen=True)
class Completed:
    returncode: int
    stdout: str


# The one place a probe compile runs: argv, environment and working directory
# in, exit status and stdout out. Tests hand main() their own.
Runner = Callable[[Sequence[str], Mapping[str, str], Path], Completed]


def run_cargo(argv: Sequence[str], env: Mapping[str, str], cwd: Path) -> Completed:
    try:
        result = subprocess.run(
            list(argv),
            env=dict(env),
            cwd=cwd,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            encoding="utf-8",
            errors="replace",
            check=False,
        )
    except OSError as error:
        raise CannotRun(f"cannot run {argv[0]}: {error}") from error
    return Completed(result.returncode, result.stdout)


@dataclass(frozen=True)
class Span:
    file_name: str
    line: int
    column: int


@dataclass(frozen=True)
class Origin:
    """The package and target a cargo record names."""

    package_id: str
    manifest_path: str
    target_kind: tuple[str, ...]
    target_name: str


@dataclass(frozen=True)
class Diagnostic(Origin):
    level: str
    code: str | None
    message: str
    primary: tuple[Span, ...]
    # Each span, of the message or of a child note, a macro expansion made.
    expansions: tuple[str, ...]

    def summary(self) -> str:
        where = ", ".join(f"{s.file_name}:{s.line}:{s.column}" for s in self.primary)
        return f"{self.code or 'no code'} at {where or 'no primary span'}: {self.message}"


@dataclass(frozen=True)
class Output:
    # compiler-message records of any kind, bookkeeping included: a failed
    # compile with none at all is cargo failing before rustc reported.
    messages: int
    diagnostics: tuple[Diagnostic, ...]
    # Each compiler-artifact record's origin: a unit cargo built or found
    # fresh.
    artifacts: tuple[Origin, ...]
    # Every record's reason, in stdout order.
    reasons: tuple[str, ...]
    problems: tuple[str, ...]


class Malformed(Exception):
    """A stdout line that is JSON but not a cargo record this check reads."""


def field(record: Any, key: str, kind: type) -> Any:
    value = record.get(key) if isinstance(record, dict) else None
    # JSON true and false are ints to isinstance; no int field takes them.
    if not isinstance(value, kind) or (kind is int and isinstance(value, bool)):
        raise Malformed(f"field {key!r} is {value!r}")
    return value


def is_bookkeeping(level: str, code: str | None, spans: list[Any], message: str) -> bool:
    """rustc's closing lines: the failure notes pointing at `--explain` and
    the `aborting due to` count, which report no fault of their own."""
    return level == "failure-note" or (
        level == "error" and code is None and not spans and message.startswith("aborting due to")
    )


def origin_of(record: dict[str, Any]) -> Origin:
    target = field(record, "target", dict)
    kind = field(target, "kind", list)
    if not all(isinstance(k, str) for k in kind):
        raise Malformed(f"target kind is {kind!r}")
    return Origin(
        field(record, "package_id", str),
        field(record, "manifest_path", str),
        tuple(kind),
        field(target, "name", str),
    )


def expansion_of(span: Any) -> str | None:
    """The macro whose expansion made SPAN, or None for source as written.
    rustc writes the key on every span, null for written source."""
    if not isinstance(span, dict) or "expansion" not in span:
        raise Malformed("a span has no 'expansion' field")
    if span["expansion"] is None:
        return None
    return field(span["expansion"], "macro_decl_name", str)


def expansions(message: dict[str, Any], child: bool = False) -> list[str]:
    """Each span of MESSAGE, or of a child note or help under it, that a
    macro expansion made: the planted line's tokens are then not what rustc
    compiled and checked there."""
    found: list[str] = []
    for span in field(message, "spans", list):
        macro = expansion_of(span)
        if macro is None:
            continue
        if child:
            role = "a child's span"
        elif field(span, "is_primary", bool):
            role = "the primary span"
        else:
            role = "a secondary span"
        found.append(f"{role} comes from {macro}")
    for note in field(message, "children", list):
        found += expansions(note, child=True)
    return found


def compiler_message(record: dict[str, Any]) -> Diagnostic | None:
    origin = origin_of(record)
    message = field(record, "message", dict)
    level = field(message, "level", str)
    text = field(message, "message", str)
    spans = field(message, "spans", list)
    code = None if message.get("code") is None else field(message["code"], "code", str)
    if is_bookkeeping(level, code, spans, text):
        return None
    primary = tuple(
        Span(
            field(span, "file_name", str),
            field(span, "line_start", int),
            field(span, "column_start", int),
        )
        for span in spans
        if field(span, "is_primary", bool)
    )
    return Diagnostic(
        origin.package_id,
        origin.manifest_path,
        origin.target_kind,
        origin.target_name,
        level,
        code,
        text,
        primary,
        tuple(expansions(message)),
    )


def parse_output(completed: Completed) -> Output:
    """Cargo's JSON records. Every stdout line must be one: with
    --message-format=json cargo prints nothing else there."""
    lines = completed.stdout.split("\n")
    if lines and lines[-1] == "":
        lines.pop()
    messages = 0
    diagnostics: list[Diagnostic] = []
    artifacts: list[Origin] = []
    reasons: list[str] = []
    problems: list[str] = []
    for number, line in enumerate(lines, 1):
        try:
            record = json.loads(line)
        except ValueError:
            problem = f"stdout line {number} is not JSON: {line[:120]!r}"
            return Output(messages, (), (), (), (problem,))
        try:
            reason = field(record, "reason", str)
            if reason == "compiler-message":
                messages += 1
                diagnostic = compiler_message(record)
                if diagnostic is not None:
                    diagnostics.append(diagnostic)
            elif reason == "compiler-artifact":
                artifacts.append(origin_of(record))
            elif reason == "build-finished":
                success = field(record, "success", bool)
                if success != (completed.returncode == 0):
                    problems.append(
                        f"build-finished says success={str(success).lower()} "
                        f"but cargo exited {completed.returncode}"
                    )
            elif reason != "build-script-executed":
                raise Malformed(f"unknown record reason {reason!r}")
        except Malformed as error:
            problem = f"stdout line {number} is not a cargo record: {error}"
            return Output(messages, (), (), (), (problem,))
        reasons.append(reason)
    return Output(
        messages, tuple(diagnostics), tuple(artifacts), tuple(reasons), tuple(problems)
    )


def completion_problems(output: Output) -> list[str]:
    """Cargo ends every build, failed or not, with one build-finished record
    and prints nothing after it. Without that the stream was cut short, so
    the diagnostics it carries may not be all there were."""
    finished = [
        number for number, reason in enumerate(output.reasons, 1) if reason == "build-finished"
    ]
    if not finished:
        return ["no build-finished record: cargo's output stops before its build ended"]
    problems: list[str] = []
    if len(finished) > 1:
        lines = ", ".join(map(str, finished))
        problems.append(
            f"{len(finished)} build-finished records, on stdout lines {lines}, expected one"
        )
    if finished[0] < len(output.reasons):
        after = output.reasons[finished[0]]
        problems.append(f"stdout line {finished[0] + 1} ({after}) comes after build-finished")
    return problems


def same_file(path: str | Path, expected: Path, root: Path) -> bool:
    """Whether PATH, absolute or relative to ROOT and with either separator,
    names EXPECTED."""
    candidate = Path(str(path).replace("\\", "/"))
    if not candidate.is_absolute():
        candidate = root / candidate
    return os.path.normcase(os.path.realpath(candidate)) == os.path.normcase(
        os.path.realpath(expected)
    )


def in_lib_target(diagnostic: Origin, where: Layout) -> bool:
    """Whether a record, a diagnostic or an artifact, comes from this tree's
    chan-server lib target: its manifest, then the target's kind and name."""
    return (
        same_file(diagnostic.manifest_path, where.manifest, where.root)
        and diagnostic.target_kind == ("lib",) and diagnostic.target_name == LIB_TARGET
    )


def is_warning(diagnostic: Diagnostic) -> bool:
    """A warning as rustc reports it, or one `-D warnings` raised to an error:
    that keeps the lint's name as its code."""
    return diagnostic.level == "warning" or (
        diagnostic.code is not None and ERROR_CODE.fullmatch(diagnostic.code) is None
    )


def describe(diagnostic: Diagnostic, where: Layout) -> str:
    level = diagnostic.level
    if not same_file(diagnostic.manifest_path, where.manifest, where.root):
        origin = f"{level} from another package {diagnostic.package_id}"
    elif not in_lib_target(diagnostic, where):
        kind = "/".join(diagnostic.target_kind)
        origin = f"{level} from the chan-server {kind} target {diagnostic.target_name}"
    elif is_warning(diagnostic):
        origin = "warning" if level == "warning" else f"lint {level}"
    else:
        origin = level
    return f"{origin}: {diagnostic.summary()}"


def control_problems(completed: Completed, output: Output, where: Layout) -> list[str]:
    problems = [describe(d, where) for d in output.diagnostics]
    if completed.returncode != 0:
        alone = "" if problems else " with no diagnostic"
        problems.insert(0, f"cargo exited {completed.returncode}{alone}")
    elif not any(in_lib_target(artifact, where) for artifact in output.artifacts):
        # A clean exit says only that cargo finished; the lib's own artifact
        # record says it checked the lib with the probe in it.
        problems.append("no compiler-artifact record from the chan-server lib target")
    return problems


def negative_problems(
    probe: Probe, site: Site, completed: Completed, output: Output, where: Layout
) -> list[str]:
    foreign: list[Diagnostic] = []
    warnings: list[Diagnostic] = []
    errors: list[Diagnostic] = []
    for diagnostic in output.diagnostics:
        if not in_lib_target(diagnostic, where):
            foreign.append(diagnostic)
        elif is_warning(diagnostic):
            warnings.append(diagnostic)
        else:
            errors.append(diagnostic)
    # An error with the expected code is the one held to the site, so any
    # other is named a second error rather than the first one's wrong code.
    errors.sort(key=lambda d: d.code != probe.code)
    problems = [
        *(["unexpected success: the probe compiled"] if completed.returncode == 0 else []),
        *(describe(d, where) for d in foreign),
        *(describe(d, where) for d in warnings),
        *(f"second error: {d.summary()}" for d in errors[1:]),
    ]
    if errors:
        problems += mismatches(probe, site, errors[0], where)
    elif completed.returncode != 0:
        problems.append(
            f"cargo exited {completed.returncode} with "
            + ("no diagnostic" if not output.diagnostics else "no error from the chan-server lib")
        )
    return problems


def mismatches(probe: Probe, site: Site, error: Diagnostic, where: Layout) -> list[str]:
    """How the one lib error differs from the probe's expected error."""
    problems: list[str] = []
    if error.level != "error":
        problems.append(f"wrong level {error.level}: {error.summary()}")
    if error.code != probe.code:
        problems.append(f"wrong code {error.code or 'none'}: {error.summary()}")
    problems += [f"macro expansion, {made}: {error.summary()}" for made in error.expansions]
    if len(error.primary) != 1:
        problems.append(f"{len(error.primary)} primary spans, expected one: {error.summary()}")
        return problems
    span = error.primary[0]
    for label, matches in (
        ("file", same_file(span.file_name, where.module, where.root)),
        ("line", span.line == site.line),
        ("column", span.column == site.column),
    ):
        if not matches:
            problems.append(f"wrong {label}: {error.summary()}")
    return problems


def verdict(invocation: Invocation, site: Site, completed: Completed, where: Layout) -> list[str]:
    """What is wrong with one compile, or nothing."""
    if completed.returncode < 0:
        # An interrupted compile proves nothing, whatever it printed first.
        return [f"cargo ended by signal {-completed.returncode}"]
    output = parse_output(completed)
    if output.problems:
        return list(output.problems)
    if completed.returncode != 0 and output.messages == 0:
        return [
            f"cargo crashed: exit {completed.returncode} with no compiler message "
            "(its stderr above says why)"
        ]
    unfinished = completion_problems(output)
    if unfinished:
        return unfinished
    if invocation.probe.code is None:
        return control_problems(completed, output, where)
    return negative_problems(invocation.probe, site, completed, output, where)


def heading(invocation: Invocation, site: Site) -> str:
    probe = invocation.probe
    if probe.code is None:
        role = "the control, expects a clean compile"
    else:
        role = f"expects {probe.code} at {PROBE_MODULE}:{site.line}:{site.column}"
    return f"{invocation.features.label}, probe {probe.value} ({role})"


def main(argv: list[str], runner: Runner | None = None) -> int:
    parser = argparse.ArgumentParser(
        prog="check-path-gate-probes.py",
        description="Compile each chan-server gate probe and check where it fails.",
    )
    parser.add_argument("--repo-root", type=Path, default=ROOT)
    parser.add_argument("--probe-file", type=Path)
    parser.add_argument("-v", "--verbose", action="store_true")
    args = parser.parse_args(argv)
    where = layout(args.repo_root)
    env = dict(os.environ)
    # Exactly the value the gate's other cargo commands use: cargo keys its
    # dependency artifacts on RUSTFLAGS, so any other value rebuilds them.
    env["RUSTFLAGS"] = RUSTFLAGS
    failures: list[str] = []
    try:
        sites = read_sites(args.probe_file or where.module)
        if runner is None:
            if shutil.which("cargo") is None:
                raise CannotRun("cargo not found on PATH")
            runner = run_cargo
        for invocation in invocations():
            site = sites[invocation.probe.value]
            if args.verbose:
                command = shlex.join(invocation.argv)
                print(f"RUSTFLAGS={shlex.quote(RUSTFLAGS)} {command}", file=sys.stderr)
            problems = verdict(invocation, site, runner(invocation.argv, env, where.root), where)
            if args.verbose:
                print(f"  {'; '.join(problems) or 'ok'}", file=sys.stderr)
            if problems:
                failures.append(f"{heading(invocation, site)}: {'; '.join(problems)}")
    except CannotRun as error:
        print(f"error: {error}", file=sys.stderr)
        return 2
    for failure in failures:
        print(f"error: {failure}", file=sys.stderr)
    if failures:
        return 1
    compiles = len(PROBES) * len(FEATURE_SETS)
    print(
        f"path gate probes ok: {len(PROBES)} probes in {len(FEATURE_SETS)} feature sets "
        f"({compiles} compiles)"
    )
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
