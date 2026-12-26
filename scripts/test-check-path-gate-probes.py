#!/usr/bin/env python3
"""Show check-path-gate-probes.py passes probes that fail where planted and
refuses every other outcome.

Each case writes a probe module into a scratch tree laid out like the
workspace and hands main() a fake cargo through its runner seam. The fake
answers each of the 14 compiles with records shaped as cargo 1.95 and rustc
1.95 print them (built below: field names, nesting, the failure notes, a lint
`-D warnings` raises to an error, a macro expansion), and a case changes one
answer. Two cases spawn a process: the real-runner case runs a stand-in
script named cargo, and the formatter case pipes the probe module through the
pinned rustfmt, which it requires on PATH. No case compiles.

CHECK_PATH_GATE_PROBES names a copy of the checker to test instead of the
script beside this one.
"""

from __future__ import annotations

import importlib.util
import io
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import unittest
from contextlib import redirect_stderr, redirect_stdout
from dataclasses import dataclass
from pathlib import Path
from typing import Any
from unittest import mock

CHECKER = Path(
    os.environ.get("CHECK_PATH_GATE_PROBES")
    or Path(__file__).resolve().with_name("check-path-gate-probes.py")
)
spec = importlib.util.spec_from_file_location("check_path_gate_probes", CHECKER)
assert spec and spec.loader
checker = importlib.util.module_from_spec(spec)
# dataclasses resolves string annotations through the module's entry here.
sys.modules[spec.name] = checker
spec.loader.exec_module(checker)

# The checkout this file is in: its rust-toolchain.toml pins the formatter.
REPO = Path(__file__).resolve().parents[1]
MODULE = "crates/chan-server/src/routes/gate_probe.rs"
VALUES = ("read", "mutator", "getter", "cell", "pin", "capability", "scope")
IDENTIFIERS = {
    "read": "read_view",
    "mutator": "write_text",
    "getter": "try_workspace",
    "cell": "cell",
    "pin": "pinned",
    "capability": "binding",
    "scope": "scope",
}
CODES = {
    "mutator": "E0599",
    "getter": "E0599",
    "cell": "E0616",
    "pin": "E0616",
    "capability": "E0616",
    "scope": "E0616",
}
# Each probe's subject and planted line, as the module plants them.
PROBES = {
    "read": ("state: &crate::state::AppState", "let view = state.workspace.read_view();"),
    "mutator": ("view: &crate::state::ReadView", 'let _ = view.write_text("a.md", "x");'),
    "getter": ("state: &crate::state::AppState", "let _ = state.workspace.try_workspace();"),
    "cell": ("state: &crate::state::AppState", "let _ = &state.workspace.cell;"),
    "pin": ("view: &crate::state::ReadView", "let _ = &view.pinned;"),
    "capability": ("ticket: &crate::state::GateTicket", "let _ = &ticket.binding;"),
    "scope": ("state: &crate::state::AppState", "let _ = &state.workspace.scope;"),
}
# Lines after a planted line in its fn. The control maps what its marked line
# bound on a line of its own: rustfmt puts each link of one long chain from
# `state` to the map on its own line, which leaves the marker on the map's
# line and `.read_view()` on another.
FOLLOWING = {
    "read": ('let _ = view.map(|v| (v.read_text("a.md").is_ok(), v.list("").is_ok()));',),
}


def probe_module() -> str:
    lines = ["//! Compile-fail probes of module privacy.", "#![allow(dead_code)]", ""]
    for value, (subject, planted) in PROBES.items():
        lines += [
            f'#[cfg(chan_gate_probe = "{value}")]',
            f"fn {value}({subject}) {{",
            f"    {planted} // gate-probe: {value}",
            *(f"    {line}" for line in FOLLOWING.get(value, ())),
            "}",
            "",
        ]
    return "\n".join(lines)


PROBE_TEXT = probe_module()


def replaced(text: str, old: str, new: str) -> str:
    if text.count(old) != 1:
        raise AssertionError(f"fixture drift: {old!r} is not in the module exactly once")
    return text.replace(old, new)


def sites_of(text: str) -> dict[str, tuple[int, int]]:
    """Each planted identifier's 1-based line and column, found by the marker
    the line ends with."""
    sites = {}
    for number, line in enumerate(text.split("\n"), 1):
        for value, identifier in IDENTIFIERS.items():
            if line.endswith(f"// gate-probe: {value}"):
                sites[value] = (number, line.index(f".{identifier}") + 2)
    return sites


# Records, shaped as cargo 1.95 prints them with --message-format=json.


@dataclass(frozen=True)
class Origin:
    package_id: str
    manifest_path: str
    target: dict[str, Any]


def target(kind: str, name: str, src_path: Path) -> dict[str, Any]:
    return {
        "kind": [kind],
        "crate_types": ["bin" if kind == "test" else kind],
        "name": name,
        "src_path": str(src_path),
        "edition": "2024",
        "doc": kind != "test",
        "doctest": kind == "lib",
        "test": True,
    }


def chan_server(
    root: Path, kind: str = "lib", name: str = "chan_server", src: str = "src/lib.rs"
) -> Origin:
    crate = root / "crates/chan-server"
    return Origin(
        f"path+file://{crate.as_posix()}#0.140.0",
        str(crate / "Cargo.toml"),
        target(kind, name, crate / src),
    )


def dependency(root: Path) -> Origin:
    crate = root.parent / "registry/src/index.crates.io-1949cf8c6b5b557f/axum-0.8.9"
    return Origin(
        "registry+https://github.com/rust-lang/crates.io-index#axum@0.8.9",
        str(crate / "Cargo.toml"),
        target("lib", "axum", crate / "src/lib.rs"),
    )


def vendored_chan_server(root: Path) -> Origin:
    """A copy of chan-server outside this tree, as a vendored or patched
    dependency would be: its lib target has the same kind and name, and only
    its manifest tells it apart."""
    return chan_server(root.parent / "vendor")


def span(
    file_name: str, line: int, column: int, width: int = 6, primary: bool = True
) -> dict[str, Any]:
    return {
        "byte_end": 400 + width,
        "byte_start": 400,
        "column_end": column + width,
        "column_start": column,
        "expansion": None,
        "file_name": file_name,
        "is_primary": primary,
        "label": "private field" if primary else None,
        "line_end": line,
        "line_start": line,
        "suggested_replacement": None,
        "suggestion_applicability": None,
        "text": [{"highlight_end": column + width, "highlight_start": column, "text": ""}],
    }


def from_macro(spanned: dict[str, Any], macro: str, line: int) -> dict[str, Any]:
    """SPANNED, a span, as the expansion of MACRO invoked on LINE made it:
    rustc names the invocation's span, the macro and its definition's span."""
    return {
        **spanned,
        "expansion": {
            "span": span(MODULE, line, 13, 18, primary=False),
            "macro_decl_name": macro,
            "def_site_span": span(MODULE, 3, 1, 40, primary=False),
        },
    }


def note(level: str, text: str, spans: list[dict[str, Any]] | None = None) -> dict[str, Any]:
    return {
        "children": [],
        "code": None,
        "level": level,
        "message": text,
        "rendered": None,
        "spans": spans or [],
    }


def message(
    origin: Origin,
    level: str,
    code: str | None,
    text: str,
    spans: list[dict[str, Any]],
    children: list[dict[str, Any]] | None = None,
) -> dict[str, Any]:
    head = f"{level}[{code}]" if code else level
    explanation = "Erroneous code example:\n" if code and code.startswith("E") else None
    return {
        "reason": "compiler-message",
        "package_id": origin.package_id,
        "manifest_path": origin.manifest_path,
        "target": origin.target,
        "message": {
            "rendered": f"{head}: {text}\n",
            "$message_type": "diagnostic",
            "children": children or [],
            "level": level,
            "message": text,
            "spans": spans,
            "code": None if code is None else {"code": code, "explanation": explanation},
        },
    }


def error_at(origin: Origin, code: str, file_name: str, line: int, column: int) -> dict[str, Any]:
    text = (
        "no method named `write_text` found for reference `&ReadView` in the current scope"
        if code == "E0599"
        else "field `pinned` of struct `ReadView` is private"
    )
    return message(origin, "error", code, text, [span(file_name, line, column)])


def failure_note(origin: Origin, code: str) -> dict[str, Any]:
    text = f"For more information about this error, try `rustc --explain {code}`."
    return message(origin, "failure-note", None, text, [])


def denied_lint(origin: Origin, file_name: str, line: int) -> dict[str, Any]:
    """unused_parens under -D warnings: level error, the lint's name as its
    code, and a primary span on each parenthesis."""
    return message(
        origin,
        "error",
        "unused_parens",
        "unnecessary parentheses around assigned value",
        [span(file_name, line, 13, 1), span(file_name, line, 15, 1)],
        [
            note("note", "`-D unused-parens` implied by `-D warnings`"),
            note("help", "to override `-D warnings` add `#[allow(unused_parens)]`"),
        ],
    )


def plain_warning(origin: Origin, file_name: str, line: int) -> dict[str, Any]:
    return message(
        origin,
        "warning",
        "dead_code",
        "method `read_view` is never used",
        [span(file_name, line, 19, 9)],
        [note("note", "`#[warn(dead_code)]` (part of `#[warn(unused)]`) on by default")],
    )


def artifact(origin: Origin) -> dict[str, Any]:
    return {
        "reason": "compiler-artifact",
        "package_id": origin.package_id,
        "manifest_path": origin.manifest_path,
        "target": origin.target,
        "profile": {
            "opt_level": "0",
            "debuginfo": 2,
            "debug_assertions": True,
            "overflow_checks": True,
            "test": False,
        },
        "features": [],
        "filenames": [f"/target/debug/deps/lib{origin.target['name']}.rmeta"],
        "executable": None,
        "fresh": True,
    }


def finished(success: bool) -> dict[str, Any]:
    return {"reason": "build-finished", "success": success}


def stdout_of(*records: dict[str, Any] | str) -> str:
    return "".join(
        (r if isinstance(r, str) else json.dumps(r, separators=(",", ":"))) + "\n" for r in records
    )


def features_of(argv: tuple[str, ...]) -> str:
    return "no-default" if "--no-default-features" in argv else "default"


def value_of(argv: tuple[str, ...]) -> str:
    return argv[-1].split('"')[1]


class FakeCargo:
    """Answers each compile the way a tree whose probes all hold would, unless
    a case set another answer for it."""

    def __init__(self, root: Path, sites: dict[str, tuple[int, int]]) -> None:
        self.root = root
        self.sites = sites
        self.calls: list[tuple[tuple[str, ...], dict[str, str], Path]] = []
        self.answers: dict[tuple[str, str], Any] = {}

    def __call__(self, argv: Any, env: Any, cwd: Path) -> Any:
        argv = tuple(argv)
        self.calls.append((argv, dict(env), cwd))
        key = (features_of(argv), value_of(argv))
        return self.answers.get(key) or self.green(key[1])

    def green(self, value: str) -> Any:
        lib = chan_server(self.root)
        if value == "read":
            records = (artifact(dependency(self.root)), artifact(lib), finished(True))
            return checker.Completed(0, stdout_of(*records))
        line, column = self.sites[value]
        return checker.Completed(
            101,
            stdout_of(
                artifact(dependency(self.root)),
                error_at(lib, CODES[value], MODULE, line, column),
                failure_note(lib, CODES[value]),
                finished(False),
            ),
        )


class ProbeCheckTest(unittest.TestCase):
    def setUp(self) -> None:
        scratch = tempfile.TemporaryDirectory(prefix="gate-probes-")
        self.addCleanup(scratch.cleanup)
        self.root = Path(scratch.name) / "repo"
        (self.root / "crates/chan-server/src/routes").mkdir(parents=True)
        manifest = self.root / "crates/chan-server/Cargo.toml"
        manifest.write_text('[package]\nname = "chan-server"\n')
        self.write_module(PROBE_TEXT)
        self.cargo = FakeCargo(self.root, sites_of(PROBE_TEXT))
        self.lib = chan_server(self.root)

    def write_module(self, text: str, path: Path | None = None) -> Path:
        path = path or self.root / MODULE
        path.write_text(text, encoding="utf-8")
        return path

    def run_main(self, *extra: str, runner: Any = "fake") -> tuple[int, str, str]:
        out, err = io.StringIO(), io.StringIO()
        with redirect_stdout(out), redirect_stderr(err):
            code = checker.main(
                ["--repo-root", str(self.root), *extra],
                runner=self.cargo if runner == "fake" else runner,
            )
        return code, out.getvalue(), err.getvalue()

    def answer(
        self, value: str, returncode: int, *records: dict[str, Any] | str, features: str = "default"
    ) -> None:
        self.cargo.answers[(features, value)] = checker.Completed(returncode, stdout_of(*records))

    def site(self, value: str) -> tuple[int, int]:
        return self.cargo.sites[value]

    def assert_one_failure(
        self, value: str, *phrases: str, features: str = "default features"
    ) -> str:
        code, out, err = self.run_main()
        self.assertEqual(code, 1, err)
        self.assertEqual(out, "")
        lines = err.splitlines()
        self.assertEqual(len(lines), 1, err)
        self.assertTrue(lines[0].startswith(f"error: {features}, probe {value} ("), lines[0])
        for phrase in phrases:
            self.assertIn(phrase, lines[0])
        self.assertEqual(len(self.cargo.calls), 14)
        return lines[0]

    def assert_cannot_run(self, *phrases: str) -> None:
        code, out, err = self.run_main()
        self.assertEqual(code, 2, err)
        self.assertEqual(out, "")
        for phrase in phrases:
            self.assertIn(phrase, err)
        self.assertEqual(self.cargo.calls, [])


class GreenTest(ProbeCheckTest):
    def test_full_green_runs_fourteen_compiles_in_sequence_and_exits_zero(self) -> None:
        inherited = {"GATE_PROBE_TEST_INHERITED": "kept", "RUSTFLAGS": "-C opt-level=1"}
        with mock.patch.dict(os.environ, inherited):
            code, out, err = self.run_main()
        self.assertEqual((code, err), (0, ""))
        self.assertEqual(out, "path gate probes ok: 7 probes in 2 feature sets (14 compiles)\n")
        expected = [
            (
                "cargo", "rustc", "-p", "chan-server", "--lib", "--locked", "--profile", "check",
                "--message-format=json", *flags, "--", "--cfg", f'chan_gate_probe="{value}"',
            )
            for flags in ((), ("--no-default-features",))
            for value in VALUES
        ]
        self.assertEqual([argv for argv, _, _ in self.cargo.calls], expected)
        for _, env, cwd in self.cargo.calls:
            self.assertEqual(env["RUSTFLAGS"], "-D warnings")
            self.assertEqual(env["GATE_PROBE_TEST_INHERITED"], "kept")
            self.assertEqual(cwd, self.root)

    def test_sites_are_the_line_and_column_rustc_reports_for_the_identifier(self) -> None:
        # rustc 1.95 put E0599 for `    let _ = view.write_text(...)` at column
        # 18 and E0616 for `    let _ = &view.pinned;` at column 19.
        sites = checker.read_sites(self.root / MODULE)
        self.assertEqual((sites["mutator"].line, sites["mutator"].column), (12, 18))
        self.assertEqual((sites["pin"].line, sites["pin"].column), (27, 19))
        self.assertEqual({v: (s.line, s.column) for v, s in sites.items()}, sites_of(PROBE_TEXT))

    def test_failure_notes_and_the_aborting_count_are_not_diagnostics(self) -> None:
        line, column = self.site("mutator")
        self.answer(
            "mutator",
            101,
            error_at(self.lib, "E0599", MODULE, line, column),
            message(self.lib, "error", None, "aborting due to 1 previous error", []),
            message(
                self.lib, "failure-note", None, "Some errors have detailed explanations: E0599.", []
            ),
            message(
                self.lib,
                "failure-note",
                None,
                "For more information about an error, try `rustc --explain E0599`.",
                [],
            ),
            finished(False),
        )
        code, _, err = self.run_main()
        self.assertEqual((code, err), (0, ""))

    def test_span_file_may_be_absolute_or_use_backslashes(self) -> None:
        line, column = self.site("mutator")
        absolute = str(self.root / MODULE)
        self.answer(
            "mutator", 101, error_at(self.lib, "E0599", absolute, line, column), finished(False)
        )
        line, column = self.site("cell")
        backslashed = MODULE.replace("/", "\\")
        self.answer(
            "cell", 101, error_at(self.lib, "E0616", backslashed, line, column), finished(False)
        )
        code, _, err = self.run_main()
        self.assertEqual((code, err), (0, ""))

    def test_identifier_inside_a_string_literal_does_not_count(self) -> None:
        text = replaced(
            PROBE_TEXT, 'view.write_text("a.md", "x");', 'view.write_text(".write_text", "x");'
        )
        self.write_module(text)
        sites = checker.read_sites(self.root / MODULE)
        self.assertEqual((sites["mutator"].line, sites["mutator"].column), (12, 18))


class NegativeOutcomeTest(ProbeCheckTest):
    def test_unexpected_success_on_a_negative(self) -> None:
        self.answer("getter", 0, artifact(self.lib), finished(True))
        line = self.assert_one_failure("getter", "unexpected success")
        line_no, column = self.site("getter")
        self.assertIn(f"expects E0599 at {MODULE}:{line_no}:{column}", line)

    def test_wrong_error_code(self) -> None:
        line, column = self.site("cell")
        self.answer("cell", 101, error_at(self.lib, "E0609", MODULE, line, column), finished(False))
        failure = self.assert_one_failure("cell", "wrong code E0609")
        self.assertNotIn("wrong line", failure)
        self.assertNotIn("wrong column", failure)

    def test_wrong_span_file(self) -> None:
        line, column = self.site("pin")
        other = "crates/chan-server/src/routes/files.rs"
        self.answer("pin", 101, error_at(self.lib, "E0616", other, line, column), finished(False))
        failure = self.assert_one_failure("pin", "wrong file", other)
        self.assertNotIn("wrong line", failure)

    def test_wrong_span_line(self) -> None:
        line, column = self.site("pin")
        wrong = error_at(self.lib, "E0616", MODULE, line + 1, column)
        self.answer("pin", 101, wrong, finished(False))
        failure = self.assert_one_failure("pin", "wrong line")
        self.assertNotIn("wrong column", failure)
        self.assertNotIn("wrong file", failure)

    def test_wrong_span_column(self) -> None:
        line, column = self.site("capability")
        wrong = error_at(self.lib, "E0616", MODULE, line, column - 1)
        self.answer("capability", 101, wrong, finished(False))
        failure = self.assert_one_failure("capability", "wrong column")
        self.assertNotIn("wrong line", failure)

    def test_two_primary_spans_on_the_expected_error(self) -> None:
        line, column = self.site("scope")
        record = error_at(self.lib, "E0616", MODULE, line, column)
        record["message"]["spans"].append(span(MODULE, line, column + 7))
        self.answer("scope", 101, record, finished(False))
        self.assert_one_failure("scope", "2 primary spans, expected one")

    def test_dependency_error_without_the_expected_code(self) -> None:
        dep = dependency(self.root)
        self.answer(
            "mutator",
            101,
            message(dep, "error", "E0308", "mismatched types", [span("src/routing.rs", 7, 5)]),
            failure_note(dep, "E0308"),
            finished(False),
        )
        self.assert_one_failure(
            "mutator",
            "error from another package registry+",
            "E0308",
            "no error from the chan-server lib",
        )

    def test_dependency_error_with_the_expected_code_and_site(self) -> None:
        line, column = self.site("mutator")
        dep = dependency(self.root)
        self.answer("mutator", 101, error_at(dep, "E0599", MODULE, line, column), finished(False))
        self.assert_one_failure(
            "mutator", "error from another package", "no error from the chan-server lib"
        )

    def test_error_from_another_package_whose_lib_target_is_named_chan_server(self) -> None:
        line, column = self.site("mutator")
        copy = vendored_chan_server(self.root)
        self.assertEqual((copy.target["kind"], copy.target["name"]), (["lib"], "chan_server"))
        self.assertNotEqual(copy.manifest_path, self.lib.manifest_path)
        self.answer("mutator", 101, error_at(copy, "E0599", MODULE, line, column), finished(False))
        self.assert_one_failure(
            "mutator",
            f"error from another package {copy.package_id}",
            "no error from the chan-server lib",
        )

    def test_error_from_a_chan_server_bin_target(self) -> None:
        line, column = self.site("getter")
        tool = chan_server(self.root, "bin", "chan-server", "src/main.rs")
        self.answer("getter", 101, error_at(tool, "E0599", MODULE, line, column), finished(False))
        self.assert_one_failure("getter", "error from the chan-server bin target chan-server")

    def test_error_from_a_chan_server_test_target(self) -> None:
        line, column = self.site("cell")
        suite = chan_server(self.root, "test", "chan_server", "tests/gate.rs")
        self.answer("cell", 101, error_at(suite, "E0616", MODULE, line, column), finished(False))
        self.assert_one_failure("cell", "error from the chan-server test target chan_server")

    def test_second_error_beside_the_expected_one(self) -> None:
        line, column = self.site("pin")
        self.answer(
            "pin",
            101,
            error_at(self.lib, "E0599", MODULE, line - 5, 18),
            error_at(self.lib, "E0616", MODULE, line, column),
            failure_note(self.lib, "E0599"),
            finished(False),
        )
        failure = self.assert_one_failure("pin", f"second error: E0599 at {MODULE}:{line - 5}:18")
        self.assertNotIn("wrong", failure)

    def test_denied_warning_beside_the_expected_error(self) -> None:
        line, column = self.site("pin")
        self.answer(
            "pin",
            101,
            denied_lint(self.lib, MODULE, line - 1),
            error_at(self.lib, "E0616", MODULE, line, column),
            failure_note(self.lib, "E0616"),
            finished(False),
        )
        failure = self.assert_one_failure("pin", "lint error: unused_parens")
        self.assertNotIn("second error", failure)

    def test_plain_warning_beside_the_expected_error(self) -> None:
        line, column = self.site("cell")
        self.answer(
            "cell",
            101,
            plain_warning(self.lib, "crates/chan-server/src/state.rs", 40),
            error_at(self.lib, "E0616", MODULE, line, column),
            finished(False),
        )
        self.assert_one_failure("cell", "warning: dead_code")

    def test_failing_exit_with_only_failure_notes(self) -> None:
        self.answer("scope", 101, failure_note(self.lib, "E0616"), finished(False))
        self.assert_one_failure("scope", "cargo exited 101 with no diagnostic")


class ControlOutcomeTest(ProbeCheckTest):
    def test_warning_on_the_control(self) -> None:
        warning = plain_warning(self.lib, "crates/chan-server/src/state.rs", 40)
        self.answer("read", 0, warning, finished(True))
        self.assert_one_failure("read", "warning: dead_code")

    def test_denied_warning_on_the_control(self) -> None:
        line, _ = self.site("read")
        self.answer("read", 101, denied_lint(self.lib, MODULE, line), finished(False))
        self.assert_one_failure("read", "cargo exited 101", "lint error: unused_parens")

    def test_dependency_warning_on_the_control(self) -> None:
        warning = plain_warning(dependency(self.root), "src/lib.rs", 3)
        self.answer("read", 0, warning, finished(True))
        self.assert_one_failure("read", "warning from another package registry+")

    def test_warning_from_another_package_whose_lib_target_is_named_chan_server(self) -> None:
        line, _ = self.site("read")
        copy = vendored_chan_server(self.root)
        self.answer("read", 0, plain_warning(copy, MODULE, line), finished(True))
        self.assert_one_failure("read", f"warning from another package {copy.package_id}")

    def test_error_on_the_control(self) -> None:
        line, column = self.site("read")
        self.answer("read", 101, error_at(self.lib, "E0599", MODULE, line, column), finished(False))
        self.assert_one_failure(
            "read", "cargo exited 101", f"error: E0599 at {MODULE}:{line}:{column}"
        )


class CargoOutputTest(ProbeCheckTest):
    def test_cargo_crash_without_compiler_message(self) -> None:
        self.answer("getter", 101)
        self.assert_one_failure("getter", "cargo crashed: exit 101 with no compiler message")

    def test_build_script_failure_reads_as_a_crash(self) -> None:
        self.answer("read", 101, artifact(dependency(self.root)), finished(False))
        self.assert_one_failure("read", "cargo crashed: exit 101")

    def test_non_json_line_on_stdout(self) -> None:
        line, column = self.site("mutator")
        self.answer(
            "mutator",
            101,
            "warning: unused manifest key: package.gate",
            error_at(self.lib, "E0599", MODULE, line, column),
            finished(False),
        )
        self.assert_one_failure("mutator", "stdout line 1 is not JSON")

    def test_build_finished_success_disagrees_with_a_failing_exit(self) -> None:
        line, column = self.site("mutator")
        right = error_at(self.lib, "E0599", MODULE, line, column)
        self.answer("mutator", 101, right, finished(True))
        self.assert_one_failure("mutator", "build-finished says success=true but cargo exited 101")

    def test_build_finished_failure_disagrees_with_a_clean_exit(self) -> None:
        self.answer("read", 0, artifact(self.lib), finished(False))
        self.assert_one_failure("read", "build-finished says success=false but cargo exited 0")

    def test_unknown_record_reason(self) -> None:
        self.answer("read", 0, {"reason": "timing-info", "package_id": "x"}, finished(True))
        self.assert_one_failure("read", "unknown record reason 'timing-info'")

    def test_compiler_message_missing_a_field(self) -> None:
        line, column = self.site("getter")
        record = error_at(self.lib, "E0599", MODULE, line, column)
        del record["manifest_path"]
        self.answer("getter", 101, record, finished(False))
        self.assert_one_failure("getter", "is not a cargo record", "manifest_path")


NO_LIB_ARTIFACT = "no compiler-artifact record from the chan-server lib target"


class CompletionTest(ProbeCheckTest):
    def test_signal_after_the_expected_error(self) -> None:
        line, column = self.site("mutator")
        self.answer("mutator", -9, error_at(self.lib, "E0599", MODULE, line, column))
        self.assert_one_failure("mutator", "cargo ended by signal 9")

    def test_signal_fails_a_negative_whose_records_all_hold(self) -> None:
        line, column = self.site("pin")
        self.answer(
            "pin",
            -15,
            error_at(self.lib, "E0616", MODULE, line, column),
            failure_note(self.lib, "E0616"),
            finished(False),
        )
        self.assert_one_failure("pin", "cargo ended by signal 15")

    def test_control_with_empty_stdout(self) -> None:
        self.answer("read", 0)
        self.assert_one_failure("read", "no build-finished record")

    def test_no_build_finished_after_the_expected_error(self) -> None:
        line, column = self.site("mutator")
        self.answer(
            "mutator",
            101,
            error_at(self.lib, "E0599", MODULE, line, column),
            failure_note(self.lib, "E0599"),
        )
        self.assert_one_failure("mutator", "no build-finished record")

    def test_two_build_finished_records(self) -> None:
        line, column = self.site("cell")
        self.answer(
            "cell",
            101,
            error_at(self.lib, "E0616", MODULE, line, column),
            failure_note(self.lib, "E0616"),
            finished(False),
            finished(False),
        )
        self.assert_one_failure(
            "cell", "2 build-finished records, on stdout lines 3, 4, expected one"
        )

    def test_compiler_message_after_build_finished(self) -> None:
        line, column = self.site("scope")
        self.answer(
            "scope",
            101,
            error_at(self.lib, "E0616", MODULE, line, column),
            finished(False),
            failure_note(self.lib, "E0616"),
        )
        self.assert_one_failure(
            "scope", "stdout line 3 (compiler-message) comes after build-finished"
        )

    def test_artifact_after_build_finished_on_the_control(self) -> None:
        self.answer("read", 0, finished(True), artifact(self.lib))
        self.assert_one_failure(
            "read", "stdout line 2 (compiler-artifact) comes after build-finished"
        )

    def test_control_without_the_lib_artifact(self) -> None:
        self.answer("read", 0, artifact(dependency(self.root)), finished(True))
        self.assert_one_failure("read", NO_LIB_ARTIFACT)

    def test_control_with_an_artifact_from_another_package_only(self) -> None:
        copy = vendored_chan_server(self.root)
        self.assertEqual((copy.target["kind"], copy.target["name"]), (["lib"], "chan_server"))
        self.answer("read", 0, artifact(copy), finished(True))
        self.assert_one_failure("read", NO_LIB_ARTIFACT)

    def test_control_with_an_artifact_from_another_chan_server_target_only(self) -> None:
        tool = chan_server(self.root, "bin", "chan_server", "src/main.rs")
        self.answer("read", 0, artifact(tool), finished(True))
        self.assert_one_failure("read", NO_LIB_ARTIFACT)

    def test_artifact_missing_its_target(self) -> None:
        record = artifact(self.lib)
        del record["target"]
        self.answer("read", 0, record, finished(True))
        self.assert_one_failure("read", "stdout line 1 is not a cargo record", "'target'")


class MacroExpansionTest(ProbeCheckTest):
    def test_expected_error_whose_primary_span_a_macro_made(self) -> None:
        line, column = self.site("mutator")
        record = error_at(self.lib, "E0599", MODULE, line, column)
        spans = record["message"]["spans"]
        spans[0] = from_macro(spans[0], "fake!", line)
        self.answer("mutator", 101, record, finished(False))
        self.assert_one_failure("mutator", "macro expansion, the primary span comes from fake!")

    def test_expected_error_with_a_secondary_span_a_macro_made(self) -> None:
        # A macro that pastes a planted `.write_text` into its body: the
        # primary span stays on the written identifier, and a secondary one
        # points into the expansion.
        line, column = self.site("mutator")
        record = error_at(self.lib, "E0599", MODULE, line, column)
        inner = span(MODULE, 3, 30, 10, primary=False)
        record["message"]["spans"].append(from_macro(inner, "fake!", line))
        self.answer("mutator", 101, record, finished(False))
        self.assert_one_failure("mutator", "macro expansion, a secondary span comes from fake!")

    def test_expected_error_with_a_child_span_a_macro_made(self) -> None:
        line, column = self.site("cell")
        record = error_at(self.lib, "E0616", MODULE, line, column)
        inner = from_macro(span(MODULE, 3, 30, 4), "fake!", line)
        record["message"]["children"].append(note("note", "in this macro invocation", [inner]))
        self.answer("cell", 101, record, finished(False))
        self.assert_one_failure("cell", "macro expansion, a child's span comes from fake!")

    def test_span_without_an_expansion_field(self) -> None:
        line, column = self.site("getter")
        record = error_at(self.lib, "E0599", MODULE, line, column)
        del record["message"]["spans"][0]["expansion"]
        self.answer("getter", 101, record, finished(False))
        self.assert_one_failure("getter", "is not a cargo record", "no 'expansion' field")


class MarkerTest(ProbeCheckTest):
    def test_missing_marker_value(self) -> None:
        self.write_module(replaced(PROBE_TEXT, " // gate-probe: capability", ""))
        self.assert_cannot_run("gate-probe marker 'capability' on no line")

    def test_duplicated_marker_value(self) -> None:
        self.write_module(replaced(PROBE_TEXT, "// gate-probe: scope", "// gate-probe: cell"))
        self.assert_cannot_run(
            "gate-probe marker 'cell' on lines 22, 37", "marker 'scope' on no line"
        )

    def test_unknown_marker_value(self) -> None:
        self.write_module(replaced(PROBE_TEXT, "// gate-probe: getter", "// gate-probe: getters"))
        self.assert_cannot_run("unknown gate-probe marker 'getters'")

    def test_planted_identifier_missing_from_its_line(self) -> None:
        self.write_module(replaced(PROBE_TEXT, "&view.pinned;", "&view.pin;"))
        self.assert_cannot_run("the 'pin' probe's code has `.pinned` 0 times, expected once")

    def test_planted_identifier_twice_on_its_line(self) -> None:
        twice = "(&state.workspace.cell, &state.cell);"
        self.write_module(replaced(PROBE_TEXT, "&state.workspace.cell;", twice))
        self.assert_cannot_run("the 'cell' probe's code has `.cell` 2 times, expected once")

    def test_identifier_only_inside_the_trailing_comment(self) -> None:
        self.write_module(
            replaced(PROBE_TEXT, "let _ = &ticket.binding; // gate-probe: capability",
                     "let _ = &ticket; // was &ticket.binding // gate-probe: capability")
        )
        self.assert_cannot_run(
            "the 'capability' probe's code has `.binding` 0 times, expected once"
        )

    def test_name_without_a_dot_before_it_is_not_a_member_access(self) -> None:
        self.write_module(replaced(PROBE_TEXT, "let _ = &ticket.binding;", "let binding = &ticket;"))
        self.assert_cannot_run(
            "the 'capability' probe's code has `.binding` 0 times, expected once"
        )

    def test_macro_invocation_on_a_planted_line(self) -> None:
        # A macro takes the written tokens as input and expands to whatever
        # it likes, an error at the planted column included.
        self.write_module(
            replaced(
                PROBE_TEXT, 'let _ = view.write_text("a.md", "x");', "let _ = fake!(.write_text);"
            )
        )
        self.assert_cannot_run("the 'mutator' probe's line invokes `fake!`")

    def test_macro_beside_the_planted_access(self) -> None:
        planted = "let _ = (&state.workspace.scope, line!());"
        self.write_module(replaced(PROBE_TEXT, "let _ = &state.workspace.scope;", planted))
        self.assert_cannot_run("the 'scope' probe's line invokes `line!`")

    def test_planted_access_inside_a_macro_opened_on_an_earlier_line(self) -> None:
        planted = '    let _ = view.write_text("a.md", "x"); // gate-probe: mutator'
        split = '    let _ = fake!(view\n        .write_text("a.md", "x")); // gate-probe: mutator'
        self.write_module(replaced(PROBE_TEXT, planted, split))
        self.assert_cannot_run(
            "the 'mutator' probe's `.write_text` is input to `fake!` from line 12, not code"
        )

    def test_planted_access_inside_a_macro_rules_body(self) -> None:
        planted = '    let _ = view.write_text("a.md", "x"); // gate-probe: mutator'
        body = (
            "    macro_rules! fake {\n"
            '        () => { view.write_text("a.md", "x") }; // gate-probe: mutator\n'
            "    }"
        )
        self.write_module(replaced(PROBE_TEXT, planted, body))
        self.assert_cannot_run("`.write_text` is input to `macro_rules!` from line 12, not code")

    def test_planted_access_inside_a_raw_named_macro_rules_body(self) -> None:
        # The macro is never invoked, so rustc compiles the control clean
        # without reaching its access; cargo answers every compile as it would
        # for this module.
        planted = f"    {PROBES['read'][1]} // gate-probe: read\n    {FOLLOWING['read'][0]}"
        body = (
            "    #[allow(unused_macros)]\n"
            "    macro_rules! r#fake {\n"
            "        () => {\n"
            "            let view = state.workspace.read_view(); // gate-probe: read\n"
            "            let _ = view;\n"
            "        };\n"
            "    }"
        )
        text = replaced(PROBE_TEXT, planted, body)
        self.write_module(text)
        self.cargo.sites = sites_of(text)
        self.assert_cannot_run(
            "gate_probe.rs:9: the 'read' probe's `.read_view` is input to `macro_rules!` "
            "from line 7, not code"
        )

    def test_raw_named_macro_on_a_planted_line(self) -> None:
        # `r#fake!` invokes `fake!`, and `macro_rules! r#fake` defines it.
        planted = 'let _ = view.write_text("a.md", "x");'
        for line, invoked in (
            ('let _ = r#fake!(view.write_text("a.md", "x"));', "r#fake"),
            ('macro_rules! r#fake { () => { view.write_text("a.md", "x") }; }', "macro_rules"),
        ):
            with self.subTest(invoked=invoked):
                self.write_module(replaced(PROBE_TEXT, planted, line))
                self.assert_cannot_run(f"the 'mutator' probe's line invokes `{invoked}!`")

    def test_planted_access_inside_a_raw_named_macro_opened_on_an_earlier_line(self) -> None:
        planted = '    let _ = view.write_text("a.md", "x"); // gate-probe: mutator'
        split = '    let _ = r#fake!(view\n        .write_text("a.md", "x")); // gate-probe: mutator'
        self.write_module(replaced(PROBE_TEXT, planted, split))
        self.assert_cannot_run(
            "the 'mutator' probe's `.write_text` is input to `r#fake!` from line 12, not code"
        )

    def test_a_keyword_before_a_bang_is_not_a_macro(self) -> None:
        planted = "if !false { let _ = &state.workspace.cell; }"
        text = replaced(PROBE_TEXT, "let _ = &state.workspace.cell;", planted)
        self.write_module(text)
        sites = checker.read_sites(self.root / MODULE)
        self.assertEqual((sites["cell"].line, sites["cell"].column), sites_of(text)["cell"])


class LexTest(ProbeCheckTest):
    """The module is lexed whole: comments and literals hide markers and
    accesses wherever they start and end."""

    READ = "let view = state.workspace.read_view(); // gate-probe: read"

    def test_member_access_inside_a_block_comment_does_not_count(self) -> None:
        planted = "let view = state; /* .read_view() */"
        self.write_module(replaced(PROBE_TEXT, "let view = state.workspace.read_view();", planted))
        self.assert_cannot_run("the 'read' probe's code has `.read_view` 0 times, expected once")

    def test_control_commented_out_by_a_multi_line_block_comment(self) -> None:
        commented = f"    /*\n    {self.READ}\n    */"
        self.write_module(replaced(PROBE_TEXT, f"    {self.READ}", commented))
        self.assert_cannot_run("gate-probe marker 'read' on no line")

    def test_nested_block_comments_end_at_the_outer_close(self) -> None:
        commented = f"    /* outer /* inner */\n    {self.READ}\n    */"
        self.write_module(replaced(PROBE_TEXT, f"    {self.READ}", commented))
        self.assert_cannot_run("gate-probe marker 'read' on no line")

    def test_marker_inside_a_block_comment_is_not_a_marker(self) -> None:
        commented = " /* // gate-probe: read\n    */"
        self.write_module(replaced(PROBE_TEXT, " // gate-probe: read", commented))
        self.assert_cannot_run("gate-probe marker 'read' on no line")

    def test_member_access_inside_a_raw_string_does_not_count(self) -> None:
        planted = 'let view = r#"state".read_view()"workspace"#;'
        self.write_module(replaced(PROBE_TEXT, "let view = state.workspace.read_view();", planted))
        self.assert_cannot_run("the 'read' probe's code has `.read_view` 0 times, expected once")

    def test_marker_inside_a_multi_line_raw_string_is_not_a_marker(self) -> None:
        quoted = f'    let _ = r##"\n    {self.READ}\n    "##;'
        self.write_module(replaced(PROBE_TEXT, f"    {self.READ}", quoted))
        self.assert_cannot_run("gate-probe marker 'read' on no line")

    def test_marker_inside_multi_line_string_byte_and_c_string_literals(self) -> None:
        for prefix in ("", "b", "c"):
            with self.subTest(prefix=prefix):
                quoted = f'    let _ = {prefix}"\n    {self.READ}\n    ";'
                self.write_module(replaced(PROBE_TEXT, f"    {self.READ}", quoted))
                self.assert_cannot_run("gate-probe marker 'read' on no line")

    def test_lifetimes_and_char_literals_around_the_planted_access(self) -> None:
        text = replaced(
            PROBE_TEXT,
            "fn read(state: &crate::state::AppState) {",
            "fn read<'a>(state: &'a crate::state::AppState) {",
        )
        planted = "let view = ('\"', b'\\'', state.workspace.read_view(), '/').2;"
        text = replaced(text, "let view = state.workspace.read_view();", planted)
        self.write_module(text)
        sites = checker.read_sites(self.root / MODULE)
        self.assertEqual((sites["read"].line, sites["read"].column), sites_of(text)["read"])

    def test_unterminated_block_comment(self) -> None:
        self.write_module(PROBE_TEXT + "/* never closed\n")
        line = PROBE_TEXT.count("\n") + 1
        self.assert_cannot_run(f"gate_probe.rs:{line}:1: unterminated block comment")


class RunTest(ProbeCheckTest):
    def test_no_default_features_pass_runs_after_the_default_pass_failed(self) -> None:
        self.answer("getter", 0, artifact(self.lib), finished(True))
        line, column = self.site("cell")
        self.answer(
            "cell",
            101,
            error_at(self.lib, "E0609", MODULE, line, column),
            finished(False),
            features="no-default",
        )
        code, _, err = self.run_main()
        self.assertEqual(code, 1, err)
        lines = err.splitlines()
        self.assertEqual(len(lines), 2, err)
        self.assertTrue(lines[0].startswith("error: default features, probe getter ("), lines[0])
        self.assertIn("unexpected success", lines[0])
        self.assertTrue(lines[1].startswith("error: no default features, probe cell ("), lines[1])
        self.assertIn("wrong code E0609", lines[1])
        self.assertEqual(len(self.cargo.calls), 14)

    def test_main_exits_0_when_every_compile_ends_as_expected(self) -> None:
        self.assertEqual(self.run_main()[0], 0)

    def test_main_exits_1_with_one_line_per_failed_compile(self) -> None:
        for value in ("mutator", "scope"):
            self.answer(value, 0, finished(True))
            self.answer(value, 0, finished(True), features="no-default")
        code, out, err = self.run_main()
        self.assertEqual((code, out), (1, ""))
        self.assertEqual(len(err.splitlines()), 4, err)
        self.assertTrue(all(line.startswith("error: ") for line in err.splitlines()))

    def test_main_exits_2_when_the_probe_file_is_unreadable(self) -> None:
        (self.root / MODULE).unlink()
        self.assert_cannot_run("cannot read the probe file")

    def test_main_exits_2_without_cargo_on_path(self) -> None:
        empty = self.root / "empty-bin"
        empty.mkdir()
        with mock.patch.dict(os.environ, {"PATH": str(empty)}):
            code, out, err = self.run_main(runner=None)
        self.assertEqual((code, out), (2, ""))
        self.assertIn("cargo not found on PATH", err)

    def test_main_exits_2_when_cargo_cannot_start(self) -> None:
        def unstartable(argv: Any, env: Any, cwd: Path) -> Any:
            return checker.run_cargo([str(self.root / "no-such-cargo"), *argv[1:]], env, cwd)

        code, _, err = self.run_main(runner=unstartable)
        self.assertEqual(code, 2)
        self.assertIn("cannot run", err)

    def test_probe_file_option_reads_markers_from_another_file(self) -> None:
        elsewhere = self.write_module(PROBE_TEXT, self.root / "probe-copy.rs")
        self.write_module("// gate-probe: nothing\n")
        code, _, err = self.run_main("--probe-file", str(elsewhere))
        self.assertEqual((code, err), (0, ""))

    def test_verbose_prints_each_invocation_and_its_verdict(self) -> None:
        self.answer("pin", 0, finished(True), features="no-default")
        code, _, err = self.run_main("-v")
        self.assertEqual(code, 1)
        lines = err.splitlines()
        prefix = "RUSTFLAGS='-D warnings' cargo rustc "
        commands = [line for line in lines if line.startswith(prefix)]
        verdicts = [line for line in lines if line.startswith("  ")]
        self.assertEqual(len(commands), 14)
        self.assertEqual(len(verdicts), 14)
        first = "--message-format=json -- --cfg 'chan_gate_probe=\"read\"'"
        self.assertTrue(commands[0].endswith(first), commands[0])
        self.assertEqual(verdicts.count("  ok"), 13)
        self.assertIn("unexpected success", verdicts[11])

    @unittest.skipIf(os.name == "nt", "the stand-in cargo is a script with a shebang")
    def test_real_runner_passes_env_and_cwd_and_reads_stdout(self) -> None:
        bin_dir = self.root / "fake-bin"
        answers = self.root / "answers"
        bin_dir.mkdir()
        answers.mkdir()
        for features in ("default", "no-default"):
            for value in VALUES:
                completed = self.cargo.green(value)
                (answers / f"{features}-{value}.out").write_text(completed.stdout)
                (answers / f"{features}-{value}.rc").write_text(str(completed.returncode))
        cargo = bin_dir / "cargo"
        cargo.write_text(
            f"#!{sys.executable}\n"
            "import json, os, sys\n"
            "from pathlib import Path\n"
            "answers = Path(os.environ['FAKE_CARGO_ANSWERS'])\n"
            "key = ('no-default' if '--no-default-features' in sys.argv else 'default')"
            " + '-' + sys.argv[-1].split('\"')[1]\n"
            "with open(answers / 'calls.jsonl', 'a') as log:\n"
            "    call = [sys.argv[1:], os.environ.get('RUSTFLAGS'), os.getcwd()]\n"
            "    log.write(json.dumps(call) + '\\n')\n"
            "sys.stdout.write((answers / (key + '.out')).read_text())\n"
            "sys.exit(int((answers / (key + '.rc')).read_text()))\n"
        )
        cargo.chmod(0o755)
        path = f"{bin_dir}{os.pathsep}{os.environ.get('PATH', '')}"
        with mock.patch.dict(os.environ, {"PATH": path, "FAKE_CARGO_ANSWERS": str(answers)}):
            code, out, err = self.run_main(runner=None)
        self.assertEqual((code, err), (0, ""), out)
        calls = [json.loads(line) for line in (answers / "calls.jsonl").read_text().splitlines()]
        self.assertEqual(len(calls), 14)
        for argv, rustflags, cwd in calls:
            self.assertEqual(argv[:2], ["rustc", "-p"])
            self.assertEqual(rustflags, "-D warnings")
            self.assertEqual(os.path.realpath(cwd), os.path.realpath(self.root))


def members_at(sites: dict[str, Any], text: str) -> dict[str, tuple[int, int, str]]:
    """Each site's line and column, and the identifier TEXT has there."""
    lines = text.split("\n")
    found = {}
    for value, site in sites.items():
        word = re.match(r"\w*", lines[site.line - 1][site.column - 1 :])
        found[value] = (site.line, site.column, word.group() if word else "")
    return found


class FormatterTest(unittest.TestCase):
    def test_probe_module_is_rustfmt_stable_and_keeps_its_sites(self) -> None:
        # A marker must stay on its access's line once the module is
        # formatted, or the checked-in shape cannot be the one that lands.
        rustfmt = shutil.which("rustfmt")
        if rustfmt is None:
            self.fail("rustfmt is not on PATH; the probe module's shape needs the pinned formatter")
        result = subprocess.run(
            [rustfmt, "--edition", "2021", "--emit", "stdout"],
            input=PROBE_TEXT.encode("utf-8"),
            capture_output=True,
            cwd=REPO,
            timeout=120,
            check=False,
        )
        self.assertEqual((result.returncode, result.stderr.decode("utf-8", "replace")), (0, ""))
        formatted = result.stdout.decode("utf-8")
        original = members_at(checker.planted_sites(PROBE_TEXT, "the probe module"), PROBE_TEXT)
        self.assertEqual({value: member for value, (_, _, member) in original.items()}, IDENTIFIERS)
        try:
            kept = members_at(checker.planted_sites(formatted, "rustfmt's output"), formatted)
        except checker.CannotRun as error:
            self.fail(f"formatting moved a planted site: {error}")
        self.assertEqual(kept, original)
        self.assertEqual(formatted, PROBE_TEXT)


if __name__ == "__main__":
    unittest.main()
