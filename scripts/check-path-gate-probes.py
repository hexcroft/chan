#!/usr/bin/env python3
"""Check that the chan-server compile-fail probes fail exactly where planted.

`crates/chan-server/src/routes/gate_probe.rs` holds one probe per value of the
`chan_gate_probe` cfg. Each probe's planted line ends in a `// gate-probe:
<value>` comment, and the identifier it plants is a field or method access on
that line: `read` reaches the read view, which must compile, and every other
value reaches past a module boundary, which must not. Each probe is compiled
alone with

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
and output that is not cargo's JSON all fail. Both feature sets always run, so
a failure in the first does not hide the second.

  check-path-gate-probes.py [--repo-root DIR] [--probe-file PATH] [-v]

--repo-root names the workspace (default: this script's checkout).
--probe-file reads the markers from PATH instead of the module; the spans are
still expected at the module's place in the tree, which is what cargo builds.
-v prints each invocation and its verdict to stderr.

Cargo's stderr (its progress and any error it hits before rustc runs) passes
through to this script's stderr; only stdout, the JSON, is read.

Exits 0 when all 14 compiles end as expected, 1 with one line per invocation
that did not, and 2 when it cannot run (no cargo on PATH, an unreadable probe
file, a missing, repeated or unknown marker, or a planted identifier that is
not on its marker's line exactly once).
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
CHAR_LITERAL = re.compile(r"'(?:\\.|[^\\'])'")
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


def split_comment(line: str) -> tuple[str, str]:
    """The line's code before its `//` comment, and the comment.

    String and character literals in the code are blanked to spaces, keeping
    every column, so neither an identifier nor a `//` inside one counts.
    """
    code: list[str] = []
    in_string = False
    index = 0
    while index < len(line):
        char = line[index]
        if in_string:
            if char == "\\" and index + 1 < len(line):
                code.append("  ")
                index += 2
                continue
            in_string = char != '"'
            code.append(char if char == '"' else " ")
        elif char == '"':
            in_string = True
            code.append(char)
        elif line.startswith("//", index):
            return "".join(code), line[index:]
        elif (literal := CHAR_LITERAL.match(line, index)) is not None:
            code.append("'" + " " * (len(literal.group()) - 2) + "'")
            index = literal.end()
            continue
        else:
            code.append(char)
        index += 1
    return "".join(code), ""


def planted_sites(text: str, source: str) -> dict[str, Site]:
    """Each probe's site, read from its marker. CannotRun names every marker
    that is missing, repeated or unknown, and every planted identifier that
    is not in its line's code exactly once."""
    by_value = {probe.value: probe for probe in PROBES}
    lines_of: dict[str, list[int]] = {}
    problems: list[str] = []
    # rustc numbers lines by `\n` alone; str.splitlines would also split on
    # form feeds and Unicode separators and shift every line after one.
    lines = [line.removesuffix("\r") for line in text.split("\n")]
    for number, line in enumerate(lines, 1):
        marker = MARKER.search(split_comment(line)[1])
        if marker is None:
            continue
        value = marker.group("value").strip()
        if value not in by_value:
            problems.append(f"{source}:{number}: unknown gate-probe marker {value!r}")
            continue
        lines_of.setdefault(value, []).append(number)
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
        code = split_comment(lines[number - 1])[0]
        access = re.compile(rf"(?<!\.)\.{re.escape(probe.identifier)}(?!\w)")
        found = [match.start() for match in access.finditer(code)]
        if len(found) != 1:
            problems.append(
                f"{source}:{number}: the {probe.value!r} probe's code has "
                f"`.{probe.identifier}` {len(found)} times, expected once"
            )
            continue
        # The identifier starts one past the dot; columns are 1-based.
        sites[probe.value] = Site(number, found[0] + 2)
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
class Diagnostic:
    package_id: str
    manifest_path: str
    target_kind: tuple[str, ...]
    target_name: str
    level: str
    code: str | None
    message: str
    primary: tuple[Span, ...]

    def summary(self) -> str:
        where = ", ".join(f"{s.file_name}:{s.line}:{s.column}" for s in self.primary)
        return f"{self.code or 'no code'} at {where or 'no primary span'}: {self.message}"


@dataclass(frozen=True)
class Output:
    # compiler-message records of any kind, bookkeeping included: a failed
    # compile with none at all is cargo failing before rustc reported.
    messages: int
    diagnostics: tuple[Diagnostic, ...]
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


def compiler_message(record: dict[str, Any]) -> Diagnostic | None:
    message = field(record, "message", dict)
    target = field(record, "target", dict)
    kind = field(target, "kind", list)
    if not all(isinstance(k, str) for k in kind):
        raise Malformed(f"target kind is {kind!r}")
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
        field(record, "package_id", str),
        field(record, "manifest_path", str),
        tuple(kind),
        field(target, "name", str),
        level,
        code,
        text,
        primary,
    )


def parse_output(completed: Completed) -> Output:
    """Cargo's JSON records. Every stdout line must be one: with
    --message-format=json cargo prints nothing else there."""
    lines = completed.stdout.split("\n")
    if lines and lines[-1] == "":
        lines.pop()
    messages = 0
    diagnostics: list[Diagnostic] = []
    problems: list[str] = []
    for number, line in enumerate(lines, 1):
        try:
            record = json.loads(line)
        except ValueError:
            return Output(messages, (), (f"stdout line {number} is not JSON: {line[:120]!r}",))
        try:
            reason = field(record, "reason", str)
            if reason == "compiler-message":
                messages += 1
                diagnostic = compiler_message(record)
                if diagnostic is not None:
                    diagnostics.append(diagnostic)
            elif reason == "build-finished":
                success = field(record, "success", bool)
                if success != (completed.returncode == 0):
                    problems.append(
                        f"build-finished says success={str(success).lower()} "
                        f"but cargo exited {completed.returncode}"
                    )
            elif reason not in ("compiler-artifact", "build-script-executed"):
                raise Malformed(f"unknown record reason {reason!r}")
        except Malformed as error:
            return Output(messages, (), (f"stdout line {number} is not a cargo record: {error}",))
    return Output(messages, tuple(diagnostics), tuple(problems))


def same_file(path: str | Path, expected: Path, root: Path) -> bool:
    """Whether PATH, absolute or relative to ROOT and with either separator,
    names EXPECTED."""
    candidate = Path(str(path).replace("\\", "/"))
    if not candidate.is_absolute():
        candidate = root / candidate
    return os.path.normcase(os.path.realpath(candidate)) == os.path.normcase(
        os.path.realpath(expected)
    )


def in_lib_target(diagnostic: Diagnostic, where: Layout) -> bool:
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
    output = parse_output(completed)
    if output.problems:
        return list(output.problems)
    if completed.returncode != 0 and output.messages == 0:
        return [
            f"cargo crashed: exit {completed.returncode} with no compiler message "
            "(its stderr above says why)"
        ]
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
