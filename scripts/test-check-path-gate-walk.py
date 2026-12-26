#!/usr/bin/env python3
"""Exercise check-path-gate-walk.py: its lexer, item parser, rustfmt syntax
oracle, cfg evaluator, module reachability, file classes, writer inventory
and name rules.

The fixture is one realistic synthetic repository, written as data plus a
builder: a server crate (a crate root, `routes/mod.rs` with route modules, a
`#[cfg(all(test, unix))]` test-only module and the probe-only declaration,
the seven probe fns, a trusted `path_gate/` subtree that re-exports
`chan_workspace::Workspace` and calls denied names, walked route modules
using legitimate reads, a walked `*_tests.rs` module, `#[cfg(windows)]` and
`#[cfg(unix)]` items, a nested block comment and a raw string holding
forbidden names) and a workspace crate whose `impl Workspace` blocks are
generated from the inventory table. The full walk passes it with zero
findings under the default policy: it is the green control. Each case
copies it into a temporary directory, changes it one way and expects the
finding that names the change.

Every oracle run uses the real `rustfmt` of the pinned toolchain: each
fixture carries a copy of this repository's rust-toolchain.toml. The name
rule cases feed rustfmt each distinct file once and reuse its verdict for
identical bytes, so a seed with a syntax error still fails as an `oracle`
finding. The last cases read this repository's own tree.

CHECK_PATH_GATE_WALK names the checker file to load (default: the sibling
script), so a modified copy can run against these cases.
"""

from __future__ import annotations

import dataclasses
import importlib.util
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import unittest
from dataclasses import dataclass
from pathlib import Path
from typing import Optional
from unittest import mock

ROOT = Path(__file__).resolve().parents[1]
CHECKER = Path(
    os.environ.get("CHECK_PATH_GATE_WALK", str(Path(__file__).resolve().with_name("check-path-gate-walk.py")))
)
_spec = importlib.util.spec_from_file_location("check_path_gate_walk", CHECKER)
assert _spec and _spec.loader
walk = importlib.util.module_from_spec(_spec)
sys.modules[_spec.name] = walk
_spec.loader.exec_module(walk)

SERVER = "crates/chan-server/src"
WORKSPACE = "crates/chan-workspace/src"
PROBE_CFG = (
    '#[cfg(any(chan_gate_probe = "read", chan_gate_probe = "mutator", chan_gate_probe = "getter", '
    'chan_gate_probe = "cell", chan_gate_probe = "pin", chan_gate_probe = "capability", '
    'chan_gate_probe = "scope"))]'
)
INVALID_BODY = "fn f() { let n = ; }\n"
INVALID_PUB_BODY = "pub fn f() { let n = ; }\n"

LIB_RS = f"{SERVER}/lib.rs"
GATE_MOD_RS = f"{SERVER}/path_gate/mod.rs"
HOST_RS = f"{SERVER}/path_gate/host.rs"
READ_RS = f"{SERVER}/path_gate/read.rs"
ROUTES_RS = f"{SERVER}/routes/mod.rs"
FILES_RS = f"{SERVER}/routes/files.rs"
DRAFTS_RS = f"{SERVER}/routes/drafts.rs"
PROBE_RS = f"{SERVER}/routes/gate_probe.rs"
BACKSLASH_RS = f"{SERVER}/routes/backslash_name_tests.rs"
STATE_RS = f"{SERVER}/state.rs"
UPLOAD_TESTS_RS = f"{SERVER}/upload_tests.rs"


@dataclass(frozen=True)
class FixtureFile:
    """One server source of the fixture and the class the walk must give
    it."""

    rel: str
    klass: str
    text: str


# The crate root's and the routes module's declarations, one entry each, so
# a new fixture file needs one line here and one FixtureFile below.
ROOT_DECLARATIONS = (
    "mod embed_seed;",
    "mod path_gate;",
    "pub(crate) mod routes;",
    "mod state;",
    "mod upload_tests;",
    "#[cfg(test)]\nmod only_tests;",
)
ROUTE_DECLARATIONS = (
    "mod drafts;",
    "mod files;",
    "#[cfg(all(test, unix))]\nmod backslash_name_tests;",
    f"{PROBE_CFG}\nmod gate_probe;",
)


def crate_root(declarations: tuple = ROOT_DECLARATIONS) -> str:
    return "//! Fixture crate root.\n#![forbid(unsafe_code)]\n\n" + "\n".join(declarations) + "\n\npub fn serve() {}\n"


SERVER_FILES = (
    FixtureFile(LIB_RS, walk.CLASS_WALKED, crate_root()),
    FixtureFile(
        GATE_MOD_RS,
        walk.CLASS_TRUSTED,
        "mod host;\npub(crate) mod read;\n\npub(crate) use host::GateTicket;\npub(crate) use read::ReadView;\n",
    ),
    FixtureFile(
        HOST_RS,
        walk.CLASS_TRUSTED,
        """\
use std::path::Path;
use std::sync::Arc;

pub use chan_workspace::Workspace;

pub(crate) struct GateTicket {
    binding: u64,
}

pub(crate) struct Indexer;

impl Indexer {
    pub(crate) fn spawn() -> Self {
        Indexer
    }
}

pub(crate) fn host() {}

pub(crate) fn live_workspace(state: &crate::state::AppState) -> Option<Arc<Workspace>> {
    let _ = &state.name;
    None
}

pub(crate) fn publish(workspace: &Workspace, dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    std::fs::write(dir.join("a.md"), b"x")?;
    let _ = workspace.trash_list();
    workspace.write_text("a.md", "x");
    Ok(())
}
""",
    ),
    FixtureFile(
        READ_RS,
        walk.CLASS_TRUSTED,
        """\
pub(crate) fn read() {}

pub(crate) struct ReadView {
    pinned: u64,
}

impl ReadView {
    pub(crate) fn read_text(&self, _rel: &str) -> std::io::Result<String> {
        Ok(String::new())
    }

    pub(crate) fn list(&self, _rel: &str) -> std::io::Result<Vec<String>> {
        Ok(Vec::new())
    }
}
""",
    ),
    FixtureFile(ROUTES_RS, walk.CLASS_WALKED, "\n".join(ROUTE_DECLARATIONS) + "\n"),
    FixtureFile(
        FILES_RS,
        walk.CLASS_WALKED,
        """\
use crate::path_gate::ReadView;

pub(crate) async fn api_files() -> u8 {
    0
}

pub(crate) fn read_note(view: &ReadView) -> std::io::Result<String> {
    /* a nested /* block comment */ naming std::fs::write and live_workspace() */
    let _note = r#"state.workspace_root.trash_list(); std::fs::remove_file("x")"#;
    view.read_text("a.md")
}

#[cfg(windows)]
fn platform_note() -> &'static str {
    "windows"
}

#[cfg(unix)]
fn platform_note() -> &'static str {
    "unix"
}
""",
    ),
    FixtureFile(
        DRAFTS_RS,
        walk.CLASS_WALKED,
        """\
use crate::state::{op_import_contacts, AppState};

pub(crate) async fn promote(state: &AppState) {
    state.workspace.op_promote_draft();
}

pub(crate) async fn import(state: &AppState) {
    op_import_contacts(state);
}
""",
    ),
    FixtureFile(BACKSLASH_RS, walk.CLASS_TEST, "#[test]\nfn names() {}\n"),
    FixtureFile(
        PROBE_RS,
        walk.CLASS_PROBE,
        """\
#![allow(dead_code)]

#[cfg(chan_gate_probe = "read")]
fn read(state: &crate::state::AppState) {
    let _ = state.workspace.read_view().map(|v| (v.read_text("a.md").is_ok(), v.list("").is_ok())); // gate-probe: read
}

#[cfg(chan_gate_probe = "mutator")]
fn mutator(view: &crate::path_gate::ReadView) {
    let _ = view.write_text("a.md", "x"); // gate-probe: mutator
}

#[cfg(chan_gate_probe = "getter")]
fn getter(state: &crate::state::AppState) {
    let _ = state.workspace.try_workspace(); // gate-probe: getter
}

#[cfg(chan_gate_probe = "cell")]
fn cell(state: &crate::state::AppState) {
    let _ = &state.workspace.cell; // gate-probe: cell
}

#[cfg(chan_gate_probe = "pin")]
fn pin(view: &crate::path_gate::ReadView) {
    let _ = &view.pinned; // gate-probe: pin
}

#[cfg(chan_gate_probe = "capability")]
fn capability(ticket: &crate::path_gate::GateTicket) {
    let _ = &ticket.binding; // gate-probe: capability
}

#[cfg(chan_gate_probe = "scope")]
fn scope(state: &crate::state::AppState) {
    let _ = &state.workspace.scope; // gate-probe: scope
}
""",
    ),
    FixtureFile(
        STATE_RS,
        walk.CLASS_WALKED,
        """\
pub(crate) struct AppState {
    pub(crate) name: String,
    pub(crate) workspace: TenantWorkspace,
}

pub(crate) struct TenantWorkspace {
    cell: u64,
    scope: u64,
}

impl TenantWorkspace {
    pub(crate) fn op_promote_draft(&self) {}

    pub(crate) fn read_view(&self) -> Option<crate::path_gate::ReadView> {
        None
    }
}

pub(crate) fn op_import_contacts(state: &AppState) {
    let _ = &state.name;
}
""",
    ),
    FixtureFile(UPLOAD_TESTS_RS, walk.CLASS_WALKED, "pub(crate) fn helper() {}\n"),
    FixtureFile(f"{SERVER}/only_tests.rs", walk.CLASS_TEST, "#[test]\nfn only() {}\n"),
    FixtureFile(f"{SERVER}/embed_seed.rs", walk.CLASS_WALKED, '#![cfg(feature = "embed-model")]\n\npub(crate) fn seed() {}\n'),
)

# The `impl Workspace` methods placed in workspace_search.rs; every other
# inventory name goes to workspace.rs.
WORKSPACE_SEARCH_METHODS = ("search",)


def workspace_crate(inventory: dict) -> dict[str, str]:
    """The workspace crate: one `pub fn` per inventory name across two
    `impl Workspace` files, plus a restricted, a private and a trait
    method the inventory must not count."""
    names = sorted(inventory)
    main = "".join(f"    pub fn {name}(&self) {{}}\n\n" for name in names if name not in WORKSPACE_SEARCH_METHODS)
    search = "".join(f"    pub fn {name}(&self) {{}}\n" for name in names if name in WORKSPACE_SEARCH_METHODS)
    return {
        f"{WORKSPACE}/lib.rs": "mod workspace;\nmod workspace_search;\n\npub use workspace::Workspace;\n",
        f"{WORKSPACE}/workspace.rs": (
            "use std::path::PathBuf;\n\npub struct Workspace {\n    root: PathBuf,\n}\n\nimpl Workspace {\n"
            + main
            + "    pub(crate) fn open() {}\n\n    fn private(&self) {}\n}\n\n"
            + "impl Default for Workspace {\n    fn default() -> Self {\n        Self { root: PathBuf::new() }\n    }\n}\n"
        ),
        f"{WORKSPACE}/workspace_search.rs": "use crate::workspace::Workspace;\n\nimpl Workspace {\n" + search + "}\n",
    }


def build_fixture(server_files: tuple = SERVER_FILES, inventory: Optional[dict] = None) -> dict[str, str]:
    files = {entry.rel: entry.text for entry in server_files}
    files.update(workspace_crate(FIXTURE_INVENTORY if inventory is None else inventory))
    return files


FIXTURE_INVENTORY = dict(walk.DEFAULT_POLICY.inventory)
FIXTURE = build_fixture()
FIXTURE_CLASSES = {entry.rel: entry.klass for entry in SERVER_FILES}
FIXTURE_POLICY = dataclasses.replace(walk.DEFAULT_POLICY, inventory=dict(FIXTURE_INVENTORY))


def line_of(text: str, needle: str) -> int:
    """The 1-based line of the first line holding `needle`."""
    for number, line in enumerate(text.splitlines(), 1):
        if needle in line:
            return number
    raise AssertionError(f"{needle!r} not in text")


def _indented(snippet: str, indent: int) -> str:
    return "".join((" " * indent + line if line.strip() else "") + "\n" for line in snippet.splitlines())


def insert_text(text: str, snippet: str, fn: Optional[str] = None, after: Optional[str] = None, at_end: bool = False) -> tuple[str, int]:
    """`text` with `snippet` placed at the top of fn `fn`'s body (the first
    fn of that name after the line holding `after`, when given), appended
    (`at_end`), or at the top of the module after its inner attributes and
    inner doc comments; and the line the snippet starts on."""
    lines = text.splitlines(keepends=True)
    if at_end:
        prefix = text if not text or text.endswith("\n") else text + "\n"
        if prefix.strip() and not prefix.endswith("\n\n"):
            prefix += "\n"
        return prefix + _indented(snippet, 0), prefix.count("\n") + 1
    if fn is None:
        index = 0
        while index < len(lines) and lines[index].startswith(("//!", "#![")):
            index += 1
        lines.insert(index, _indented(snippet, 0))
        return "".join(lines), index + 1
    start = 0
    if after is not None:
        start = next(number for number, line in enumerate(lines) if after in line)
    pattern = re.compile(rf"\bfn {re.escape(fn)}\b")
    header = next(number for number in range(start, len(lines)) if pattern.search(lines[number]))
    opening = next(number for number in range(header, len(lines)) if lines[number].rstrip().endswith(("{", "{}")))
    outer = len(lines[opening]) - len(lines[opening].lstrip())
    if lines[opening].rstrip().endswith("{}"):
        # An empty one-line body opens up around the snippet.
        lines[opening] = lines[opening].rstrip()[:-1] + "\n"
        lines.insert(opening + 1, " " * outer + "}\n")
    lines.insert(opening + 1, _indented(snippet, outer + 4))
    return "".join(lines), opening + 2


class FixtureTree:
    """A throwaway repository holding the fixture, with edits on top."""

    def __init__(self, files: dict[str, str] | None = None) -> None:
        self._dir = tempfile.TemporaryDirectory(prefix="path-gate-walk-")
        self.root = Path(self._dir.name)
        shutil.copyfile(ROOT / "rust-toolchain.toml", self.root / "rust-toolchain.toml")
        for rel, text in {**FIXTURE, **(files or {})}.items():
            self.write(rel, text)

    def cleanup(self) -> None:
        for path in self.root.rglob("*"):
            if not path.is_symlink():
                path.chmod(0o700 if path.is_dir() else 0o600)
        self._dir.cleanup()

    def path(self, rel: str) -> Path:
        return self.root / rel

    def read(self, rel: str) -> str:
        return self.path(rel).read_text(encoding="utf-8")

    def write(self, rel: str, text: str) -> None:
        path = self.path(rel)
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text, encoding="utf-8")

    def append(self, rel: str, text: str) -> int:
        """Append `text` and return the line its first line lands on."""
        current = self.read(rel)
        if current and not current.endswith("\n"):
            current += "\n"
        self.write(rel, current + text)
        return current.count("\n") + 1

    def replace(self, rel: str, old: str, new: str) -> None:
        current = self.read(rel)
        assert current.count(old) == 1, (rel, old)
        self.write(rel, current.replace(old, new))

    def inject(self, rel: str, snippet: str, fn: Optional[str] = None, after: Optional[str] = None, at_end: bool = False) -> int:
        """Place `snippet` in file `rel` (see insert_text) and return the
        line it starts on."""
        text, line = insert_text(self.read(rel), snippet, fn, after, at_end)
        self.write(rel, text)
        return line

    def walk(self, mode: str = walk.MODE_STRUCTURE, policy=FIXTURE_POLICY, **kwargs) -> walk.WalkResult:
        return walk.run_walk(self.root, policy, mode, **kwargs)


def clean_env() -> dict[str, str]:
    env = dict(os.environ)
    for name in ("CLICOLOR_FORCE", "FORCE_COLOR", "CLICOLOR", "CLAUDECODE", "CLAUDE_CODE", "AI_AGENT"):
        env.pop(name, None)
    return env


class FixtureCase(unittest.TestCase):
    def setUp(self) -> None:
        self.tree = FixtureTree()
        self.addCleanup(self.tree.cleanup)

    def rules(self, result: walk.WalkResult) -> list[tuple[str, str, int]]:
        return [(finding.rule, finding.file, finding.line) for finding in result.findings]

    def assertClean(self, result: walk.WalkResult) -> None:
        self.assertEqual(result.oracle_errors, [])
        self.assertEqual([finding.render() for finding in result.findings], [])

    def assertFinding(self, result: walk.WalkResult, rule: str, rel: str, line: int | None = None) -> walk.Finding:
        self.assertEqual(result.oracle_errors, [])
        for finding in result.findings:
            if finding.rule == rule and finding.file == rel and (line is None or finding.line == line):
                return finding
        self.fail(
            f"no {rule} finding at {rel}:{line}; got:\n"
            + "\n".join(finding.render() for finding in result.findings)
        )

    def assertOnly(self, result: walk.WalkResult, expected: set[tuple[str, str]]) -> None:
        """Every finding has one of the expected (rule, file) pairs and each
        pair occurs."""
        self.assertEqual(result.oracle_errors, [])
        got = {(finding.rule, finding.file) for finding in result.findings}
        self.assertEqual(got, expected, "\n".join(finding.render() for finding in result.findings))

    def klass(self, result: walk.WalkResult, rel: str) -> str:
        return result.by_rel()[rel].klass


def kinds(text: str) -> list[tuple[str, str]]:
    return [(token.kind, token.text) for token in walk.lex(text)]


class LexerTests(unittest.TestCase):
    def test_whitespace_and_crlf_lines(self) -> None:
        tokens = walk.lex("fn a() {\r\n    x\r\n}\r\n")
        self.assertEqual([(t.text, t.line, t.col) for t in tokens], [
            ("fn", 1, 1), ("a", 1, 4), ("(", 1, 5), (")", 1, 6), ("{", 1, 8), ("x", 2, 5), ("}", 3, 1),
        ])
        self.assertEqual(tokens[5].offset, len("fn a() {\r\n    "))

    def test_byte_order_mark_is_skipped(self) -> None:
        tokens = walk.lex("\ufeffx")
        self.assertEqual([(t.kind, t.text, t.col) for t in tokens], [(walk.IDENT, "x", 1)])

    def test_line_and_doc_comments(self) -> None:
        self.assertEqual(
            kinds("// plain\n/// outer\n//! inner\n//// plain too\nx"),
            [(walk.DOC_OUTER, "/// outer"), (walk.DOC_INNER, "//! inner"), (walk.IDENT, "x")],
        )

    def test_nested_and_doc_block_comments(self) -> None:
        self.assertEqual(
            kinds("/* a /* b */ c */ x /** d */ /*! e */ /**/ /*** f */ y"),
            [(walk.IDENT, "x"), (walk.DOC_OUTER, "/** d */"), (walk.DOC_INNER, "/*! e */"), (walk.IDENT, "y")],
        )
        tokens = walk.lex("/* one\n two /* three\n */ */ z")
        self.assertEqual((tokens[0].text, tokens[0].line), ("z", 3))

    def test_identifiers_and_raw_identifiers(self) -> None:
        tokens = walk.lex("r#type foo _bar _ Self")
        self.assertEqual([(t.kind, t.text) for t in tokens], [
            (walk.RAW_IDENT, "r#type"), (walk.IDENT, "foo"), (walk.IDENT, "_bar"), (walk.IDENT, "_"), (walk.IDENT, "Self"),
        ])
        self.assertEqual(walk.ident_name(tokens[0]), "type")

    def test_lifetimes_and_labels_apart_from_chars(self) -> None:
        self.assertEqual(
            kinds("'a 'static 'outer: loop 'x' '\\'' '\\n' '\\u{1F600}' '\\\\' '\u00e9' '\"'"),
            [
                (walk.LIFETIME, "'a"), (walk.LIFETIME, "'static"), (walk.LIFETIME, "'outer"),
                (walk.PUNCT, ":"), (walk.IDENT, "loop"), (walk.CHAR, "'x'"), (walk.CHAR, "'\\''"),
                (walk.CHAR, "'\\n'"), (walk.CHAR, "'\\u{1F600}'"), (walk.CHAR, "'\\\\'"),
                (walk.CHAR, "'\u00e9'"), (walk.CHAR, "'\"'"),
            ],
        )
        self.assertEqual(
            kinds("fn f<'a>(x: &'a str) -> char { 'y' }")[2:4], [(walk.PUNCT, "<"), (walk.LIFETIME, "'a")]
        )

    def test_strings_byte_strings_raw_strings_and_c_strings(self) -> None:
        source = (
            '"a\\"b" b"x" r"raw" r#"a"b"# r##"x"#y"## br"x" br#"y"# c"z" cr"w" cr#"v"#'
        )
        self.assertEqual(kinds(source), [
            (walk.STR, '"a\\"b"'), (walk.BYTE_STR, 'b"x"'), (walk.RAW_STR, 'r"raw"'),
            (walk.RAW_STR, 'r#"a"b"#'), (walk.RAW_STR, 'r##"x"#y"##'), (walk.RAW_BYTE_STR, 'br"x"'),
            (walk.RAW_BYTE_STR, 'br#"y"#'), (walk.C_STR, 'c"z"'), (walk.RAW_C_STR, 'cr"w"'),
            (walk.RAW_C_STR, 'cr#"v"#'),
        ])
        tokens = walk.lex('"one\ntwo" r#"three\nfour"# x')
        self.assertEqual((tokens[2].text, tokens[2].line, tokens[2].col), ("x", 3, 8))

    def test_byte_literals(self) -> None:
        self.assertEqual(
            kinds("b'x' b'\\'' b'\\x7f'"),
            [(walk.BYTE, "b'x'"), (walk.BYTE, "b'\\''"), (walk.BYTE, "b'\\x7f'")],
        )

    def test_numeric_literals(self) -> None:
        self.assertEqual(kinds("0x1F 0o17 0b1010 1_000 1e10 1.5e-3 1.0f64 1u8 1f32 0xffu8 2."), [
            (walk.INT, "0x1F"), (walk.INT, "0o17"), (walk.INT, "0b1010"), (walk.INT, "1_000"),
            (walk.FLOAT, "1e10"), (walk.FLOAT, "1.5e-3"), (walk.FLOAT, "1.0f64"), (walk.INT, "1u8"),
            (walk.FLOAT, "1f32"), (walk.INT, "0xffu8"), (walk.FLOAT, "2."),
        ])

    def test_range_method_and_tuple_field_after_integers(self) -> None:
        self.assertEqual(kinds("1..2"), [(walk.INT, "1"), (walk.PUNCT, ".."), (walk.INT, "2")])
        self.assertEqual(
            kinds("1.foo()"),
            [(walk.INT, "1"), (walk.PUNCT, "."), (walk.IDENT, "foo"), (walk.OPEN, "("), (walk.CLOSE, ")")],
        )
        # rustc reads `0.1` after a dot as one float and splits it in the
        # parser; the lexer matches it.
        self.assertEqual(kinds("t.0.1"), [(walk.IDENT, "t"), (walk.PUNCT, "."), (walk.FLOAT, "0.1")])

    def test_punctuation_and_multi_char_operators(self) -> None:
        operators = (
            ">>= <<= ... ..= :: -> => == != <= >= && || += -= *= /= %= ^= &= |= << >> .. "
            "+ - * / % ^ ! & | = < > @ . , ; : # $ ? ~"
        ).split()
        self.assertEqual(kinds(" ".join(operators)), [(walk.PUNCT, op) for op in operators])
        self.assertEqual(kinds("a>>=b"), [(walk.IDENT, "a"), (walk.PUNCT, ">>="), (walk.IDENT, "b")])

    def test_delimiters(self) -> None:
        self.assertEqual(
            kinds("([{}])"),
            [(walk.OPEN, "("), (walk.OPEN, "["), (walk.OPEN, "{"), (walk.CLOSE, "}"), (walk.CLOSE, "]"), (walk.CLOSE, ")")],
        )

    def assertLexFails(self, text: str, message: str, line: int, col: int) -> None:
        with self.assertRaises(walk.LexError) as caught:
            walk.lex(text)
        self.assertIn(message, caught.exception.message)
        self.assertEqual((caught.exception.line, caught.exception.col), (line, col))

    def test_unterminated_string_fails(self) -> None:
        self.assertLexFails('x\n  "abc', "unterminated string", 2, 3)

    def test_unterminated_byte_string_fails(self) -> None:
        self.assertLexFails('b"abc', "unterminated string", 1, 1)

    def test_unterminated_raw_string_fails(self) -> None:
        self.assertLexFails('let s = r#"abc"; }', "unterminated raw string", 1, 9)

    def test_unterminated_char_fails(self) -> None:
        self.assertLexFails("let c = '\\n;", "character literal", 1, 9)

    def test_unterminated_byte_literal_fails(self) -> None:
        self.assertLexFails("let c = b'a;", "unterminated byte literal", 1, 9)

    def test_unterminated_block_comment_fails(self) -> None:
        self.assertLexFails("x /* a /* b */", "unterminated block comment", 1, 3)

    def test_unknown_character_fails(self) -> None:
        self.assertLexFails("let x = `y`;", "unknown character", 1, 9)
        self.assertLexFails("let x = \u20ac;", "unknown character", 1, 9)


class TokenTreeTests(unittest.TestCase):
    def test_groups_nest_children(self) -> None:
        trees = walk.build_trees(walk.lex("a (b [c] {d}) e"))
        self.assertEqual(len(trees), 3)
        group = trees[1]
        self.assertIsInstance(group, walk.Group)
        self.assertEqual(group.delim, "(")
        self.assertEqual([type(child).__name__ for child in group.children], ["Token", "Group", "Group"])
        self.assertEqual(group.close.text, ")")

    def test_unclosed_delimiter_fails(self) -> None:
        with self.assertRaises(walk.DelimiterError) as caught:
            walk.build_trees(walk.lex("fn f() {\n"))
        self.assertEqual((caught.exception.line, caught.exception.col), (1, 8))

    def test_unexpected_closing_delimiter_fails(self) -> None:
        with self.assertRaises(walk.DelimiterError):
            walk.build_trees(walk.lex("fn f() {} }"))

    def test_mismatched_delimiter_fails(self) -> None:
        with self.assertRaises(walk.DelimiterError) as caught:
            walk.build_trees(walk.lex("fn f() { (] }"))
        self.assertIn("mismatched", caught.exception.message)


def items_of(text: str) -> list:
    return walk.parse_file_text(text)[3]


def text_of(trees: list) -> str:
    return " ".join(token.text for token in walk.iter_tokens(trees))


class ParserTests(unittest.TestCase):
    def test_attributes_doc_comments_and_visibility(self) -> None:
        _tokens, _trees, inner, items = walk.parse_file_text(
            "//! Crate doc.\n#![allow(dead_code)]\n\n/// Item doc.\n#[derive(Debug)]\n"
            "#[cfg_attr(test, derive(Clone))]\npub(crate) struct A;\npub(super) fn b() {}\n"
            "pub(self) fn c() {}\npub(in crate::x) fn d() {}\npub fn e() {}\nfn f() {}\n"
            "#[unsafe(no_mangle)]\npub extern \"C\" fn g() {}\n#[rustfmt::skip]\nfn h() {}\n"
        )
        self.assertEqual([(a.path, a.inner, a.doc) for a in inner], [("doc", True, True), ("allow", True, False)])
        self.assertEqual([a.path for a in items[0].attrs], ["doc", "derive", "cfg_attr"])
        self.assertEqual(
            [item.vis for item in items],
            ["pub(crate)", "pub(super)", "pub(self)", "pub(in crate::x)", "pub", "", "pub", ""],
        )
        self.assertEqual(items[6].attrs[0].path, "no_mangle")
        self.assertEqual(items[7].attrs[0].path, "rustfmt::skip")

    def test_modules_inline_and_out_of_line(self) -> None:
        items = items_of("mod a;\npub mod b {\n    #![allow(unused)]\n    mod c;\n    fn d() {}\n}\n")
        self.assertEqual([(i.kind, i.name, i.inline) for i in items], [("mod", "a", False), ("mod", "b", True)])
        self.assertEqual([a.path for a in items[1].inner_attrs], ["allow"])
        self.assertEqual([(i.kind, i.name) for i in items[1].items], [("mod", "c"), ("fn", "d")])

    def test_use_trees(self) -> None:
        items = items_of(
            "use std::fs;\nuse ::std::io::{self, Read as R, Write as _};\n"
            "use crate::a::{b::{c, d::*}, e,};\nuse super::super::f;\nuse self::g as h;\n"
            "pub use {i, j::k};\nuse l::*;\nuse r#type::m;\nuse n::{};\n"
        )
        leaves = [[(leaf.path, leaf.alias, leaf.glob) for leaf in item.use_leaves] for item in items]
        self.assertEqual(leaves, [
            [(("std", "fs"), None, False)],
            [
                (("::", "std", "io", "self"), None, False),
                (("::", "std", "io", "Read"), "R", False),
                (("::", "std", "io", "Write"), "_", False),
            ],
            [(("crate", "a", "b", "c"), None, False), (("crate", "a", "b", "d"), None, True), (("crate", "a", "e"), None, False)],
            [(("super", "super", "f"), None, False)],
            [(("self", "g"), "h", False)],
            [(("i",), None, False), (("j", "k"), None, False)],
            [(("l",), None, True)],
            [(("type", "m"), None, False)],
            [],
        ])
        self.assertEqual(items[5].vis, "pub")

    def test_fn_qualifiers_generics_parameters_and_where(self) -> None:
        items = items_of(
            "const fn a() {}\nasync fn b() {}\nunsafe fn c() {}\nextern \"C\" fn d() {}\n"
            "const unsafe fn e() {}\nasync unsafe fn f() {}\n"
            "pub(crate) unsafe extern \"system\" fn g<T: Into<Vec<u8>>, const N: usize>(\n"
            "    x: T,\n    (a, b): (u8, u8),\n    #[allow(unused_mut)] mut c: [u8; N],\n"
            "    d: HashMap<String, Vec<u8>>,\n) -> Result<(), Box<dyn std::error::Error>>\nwhere\n"
            "    T: Clone,\n{\n    Ok(())\n}\n"
        )
        self.assertEqual(
            [(i.name, i.qualifiers, i.abi) for i in items],
            [
                ("a", ("const",), None), ("b", ("async",), None), ("c", ("unsafe",), None),
                ("d", ("extern",), '"C"'), ("e", ("const", "unsafe"), None), ("f", ("async", "unsafe"), None),
                ("g", ("unsafe", "extern"), '"system"'),
            ],
        )
        g = items[-1]
        self.assertEqual(text_of(g.generics), "< T : Into < Vec < u8 >> , const N : usize >")
        self.assertEqual(
            [(text_of(p.pattern), text_of(p.ty)) for p in g.params],
            [("x", "T"), ("( a , b )", "( u8 , u8 )"), ("mut c", "[ u8 ; N ]"), ("d", "HashMap < String , Vec < u8 >>")],
        )
        self.assertEqual([a.path for a in g.params[2].attrs], ["allow"])
        self.assertEqual(text_of(g.ret), "Result < ( ) , Box < dyn std :: error :: Error >>")
        self.assertEqual(text_of(g.where), "T : Clone ,")
        self.assertEqual(g.body.delim, "{")

    def test_self_parameters(self) -> None:
        items = items_of(
            "impl S {\n    fn a(self) {}\n    fn b(&self) {}\n    fn c(&mut self, x: u8) {}\n"
            "    fn d(&'a mut self) {}\n    fn e(mut self) {}\n    fn f(self: Arc<Self>) {}\n}\n"
        )
        params = [item.params[0] for item in items[0].items]
        self.assertTrue(all(param.is_self for param in params))
        self.assertEqual(text_of(params[-1].ty), "Arc < Self >")
        self.assertEqual(len(items[0].items[2].params), 2)

    def test_struct_shapes_and_fields(self) -> None:
        items = items_of(
            "struct U;\nstruct T(pub u8, Vec<(u8, u16)>);\n"
            "pub struct N<T>\nwhere\n    T: Copy,\n{\n    pub(crate) a: HashMap<String, Vec<T>>,\n"
            "    #[serde(default)]\n    b: fn(u8, u8) -> u8,\n    c: Pin<Box<dyn Future<Output = ()>>>,\n}\n"
            "struct W<T>(T)\nwhere\n    T: Copy;\n"
        )
        self.assertEqual([(i.name, i.shape) for i in items], [("U", "unit"), ("T", "tuple"), ("N", "named"), ("W", "tuple")])
        self.assertEqual([(f.name, f.vis, text_of(f.ty)) for f in items[1].fields], [
            ("0", "pub", "u8"), ("1", "", "Vec < ( u8 , u16 ) >"),
        ])
        self.assertEqual([(f.name, f.vis, text_of(f.ty)) for f in items[2].fields], [
            ("a", "pub(crate)", "HashMap < String , Vec < T >>"),
            ("b", "", "fn ( u8 , u8 ) -> u8"),
            ("c", "", "Pin < Box < dyn Future < Output = ( ) >> >"),
        ])
        self.assertEqual([a.path for a in items[2].fields[1].attrs], ["serde"])
        self.assertEqual(text_of(items[3].where), "T : Copy")

    def test_enum_and_union(self) -> None:
        items = items_of(
            "enum E {\n    A,\n    B(u8, String),\n    C { x: u8 },\n    #[default]\n    D = 4,\n}\n"
            "union U {\n    a: u32,\n    b: f32,\n}\n"
        )
        self.assertEqual(
            [(v.name, v.shape, len(v.fields), text_of(v.discriminant)) for v in items[0].variants],
            [("A", "unit", 0, ""), ("B", "tuple", 2, ""), ("C", "named", 1, ""), ("D", "unit", 0, "4")],
        )
        self.assertEqual((items[1].kind, [f.name for f in items[1].fields]), ("union", ["a", "b"]))

    def test_impl_forms(self) -> None:
        items = items_of(
            "impl A {}\nimpl<T> Trait for B<T> where T: Copy {}\nunsafe impl Send for C {}\n"
            "impl !Sync for D {}\nimpl<'a> From<&'a str> for E<'a> {}\nimpl<T: Into<Vec<u8>>> F<T> {}\n"
        )
        self.assertEqual(
            [(text_of(i.trait_ref), text_of(i.self_type), i.negative, i.qualifiers) for i in items],
            [
                ("", "A", False, ()), ("Trait", "B < T >", False, ()), ("Send", "C", False, ("unsafe",)),
                ("Sync", "D", True, ()), ("From < & 'a str >", "E < 'a >", False, ()), ("", "F < T >", False, ()),
            ],
        )
        self.assertEqual(text_of(items[1].where), "T : Copy")

    def test_trait_forms(self) -> None:
        items = items_of(
            "trait A {}\npub unsafe trait B: Send + Sync {}\nauto trait C {}\nunsafe auto trait D {}\n"
            "trait F {\n    const X: u8;\n    type T: Clone;\n    fn f(&self) -> u8;\n    fn g(&self) {}\n}\n"
        )
        self.assertEqual([(i.name, i.qualifiers) for i in items], [
            ("A", ()), ("B", ("unsafe",)), ("C", ("auto",)), ("D", ("unsafe", "auto")), ("F", ()),
        ])
        self.assertEqual(text_of(items[1].bounds), "Send + Sync")
        self.assertEqual([(i.kind, i.name) for i in items[4].items], [("const", "X"), ("type", "T"), ("fn", "f"), ("fn", "g")])

    def test_type_const_and_static(self) -> None:
        items = items_of(
            "type A = u8;\ntype B<T> = Vec<T>;\nconst C: u8 = 1;\nconst _: () = ();\n"
            "static D: &str = \"x\";\nstatic mut E: u8 = 0;\nconst F: fn() -> u8 = f;\n"
        )
        self.assertEqual(
            [(i.kind, i.name, text_of(i.ty), text_of(i.value), i.qualifiers) for i in items],
            [
                ("type", "A", "u8", "", ()), ("type", "B", "Vec < T >", "", ()), ("const", "C", "u8", "1", ()),
                ("const", "_", "( )", "( )", ()), ("static", "D", "& str", '"x"', ()),
                ("static", "E", "u8", "0", ("mut",)), ("const", "F", "fn ( ) -> u8", "f", ()),
            ],
        )

    def test_extern_crate_and_extern_blocks(self) -> None:
        items = items_of(
            "extern crate alloc;\nextern crate std as stdlib;\nextern crate self as me;\n"
            "extern \"C\" {\n    fn puts(s: *const u8) -> i32;\n    static errno: i32;\n}\n"
            "unsafe extern \"C\" {\n    pub safe fn abs(x: i32) -> i32;\n}\nextern {\n    fn v(x: u8, ...);\n}\n"
        )
        self.assertEqual([(i.kind, i.name, i.rename) for i in items[:3]], [
            ("extern_crate", "alloc", None), ("extern_crate", "std", "stdlib"), ("extern_crate", "self", "me"),
        ])
        self.assertEqual([(i.kind, i.abi) for i in items[3:]], [
            ("extern_block", '"C"'), ("extern_block", '"C"'), ("extern_block", None),
        ])
        self.assertEqual([(i.kind, i.name) for i in items[3].items], [("fn", "puts"), ("static", "errno")])
        self.assertEqual(items[4].items[0].qualifiers, ("safe",))
        self.assertEqual(len(items[5].items[0].params), 2)

    def test_macro_rules_and_item_macros(self) -> None:
        items = items_of(
            "macro_rules! m {\n    () => {};\n}\nmacro_rules! n (() => {});\nfoo! { a b c }\nbar!(x);\n"
            "a::b::baz![y];\n::c::d! {}\n"
        )
        self.assertEqual([(i.kind, i.name, i.macro_path) for i in items], [
            ("macro_rules", "m", "macro_rules"), ("macro_rules", "n", "macro_rules"), ("macro_call", "foo", "foo"),
            ("macro_call", "bar", "bar"), ("macro_call", "a::b::baz", "a::b::baz"), ("macro_call", "::c::d", "::c::d"),
        ])

    def test_associated_items(self) -> None:
        items = items_of(
            "impl Tr for S {\n    type T = u8;\n    const X: u8 = 1;\n    #[inline]\n    fn f(&self) {}\n"
            "    m!();\n}\nimpl S {\n    pub const Y: u8 = 2;\n    pub async fn g(&self) {}\n}\n"
        )
        self.assertEqual([(i.kind, i.name) for i in items[0].items], [
            ("type", "T"), ("const", "X"), ("fn", "f"), ("macro_call", "m"),
        ])
        self.assertEqual([(i.kind, i.vis) for i in items[1].items], [("const", "pub"), ("fn", "pub")])

    def test_walk_items_reaches_nested_items(self) -> None:
        items = items_of("mod a {\n    impl B {\n        fn c() {}\n    }\n}\n")
        self.assertEqual([i.kind for i in walk.walk_items(items)], ["mod", "impl", "fn"])

    def assertParseFails(self, text: str, message: str) -> None:
        with self.assertRaises(walk.ParseError) as caught:
            walk.parse_file_text(text)
        self.assertIn(message, caught.exception.message)

    def test_rejects_empty_use_group_entry(self) -> None:
        self.assertParseFails("use a::{b,,c};\n", "empty entry in `use` group")

    def test_rejects_unclosed_fn_parameter_list(self) -> None:
        with self.assertRaises(walk.DelimiterError):
            walk.parse_file_text("fn f( -> {}\n")

    def test_rejects_fn_parameter_without_type(self) -> None:
        self.assertParseFails("fn f( -> u8) {}\n", "expected `:` and a type in parameter")

    def test_rejects_field_without_type(self) -> None:
        self.assertParseFails("struct S { x: }\n", "field `x` has no type")

    def test_rejects_impl_without_trait_before_for(self) -> None:
        self.assertParseFails("impl for T {}\n", "expected a trait before `for`")

    def test_rejects_stray_keyword_at_item_level(self) -> None:
        self.assertParseFails("fn a() {}\nlet x = 1;\n", "expected an item, found `let`")

    def test_rejects_stray_semicolon_at_item_level(self) -> None:
        self.assertParseFails("struct S {};\n", "expected an item, found `;`")

    def test_rejects_unknown_trait_alias(self) -> None:
        self.assertParseFails("trait A = B;\n", "trait aliases are not supported")

    def test_rejects_unknown_declarative_macro_item(self) -> None:
        self.assertParseFails("macro m() {}\n", "expected an item, found `macro`")

    def test_rejects_unknown_specialization_default(self) -> None:
        self.assertParseFails("impl A {\n    default fn f() {}\n}\n", "expected an item, found `default`")

    def test_rejects_misplaced_inner_attribute(self) -> None:
        self.assertParseFails("fn a() {}\n#![allow(dead_code)]\n", "inner attribute")

    def test_rejects_dangling_doc_comment(self) -> None:
        self.assertParseFails("fn a() {}\n/// nothing follows\n", "expected an item after its attributes")

    def test_rejects_glob_with_alias(self) -> None:
        self.assertParseFails("use a::* as b;\n", "unexpected token in `use` tree")

    def test_rejects_free_fn_without_body(self) -> None:
        self.assertParseFails("fn f();\n", "has no body")

    def test_rejects_visibility_on_trait_item(self) -> None:
        self.assertParseFails("trait T {\n    pub fn f();\n}\n", "trait items take no visibility")

    def test_rejects_self_outside_group(self) -> None:
        self.assertParseFails("use a::self;\n", "expected a path segment")


class OracleClassificationTests(unittest.TestCase):
    def test_clean_exit_passes(self) -> None:
        self.assertEqual(walk.classify_oracle("a.rs", 0, "").status, "pass")

    def test_stderr_on_clean_exit_is_an_oracle_error(self) -> None:
        self.assertEqual(walk.classify_oracle("a.rs", 0, "Warning: something\n").status, "error")

    def test_parse_diagnostic_on_exit_one_fails_at_its_location(self) -> None:
        stderr = "error: expected expression, found `;`\n --> <stdin>:3:18\n  |\n"
        outcome = walk.classify_oracle("a.rs", 1, stderr)
        self.assertEqual((outcome.status, outcome.line, outcome.col), ("fail", 3, 18))

    def test_fatal_lexer_diagnostic_on_exit_101_fails(self) -> None:
        stderr = "error[E0748]: unterminated raw string\n --> <stdin>:1:18\n"
        self.assertEqual(walk.classify_oracle("a.rs", 101, stderr).status, "fail")

    def test_other_diagnostic_on_exit_101_is_an_oracle_error(self) -> None:
        stderr = "error: expected expression\n --> <stdin>:1:18\n"
        self.assertEqual(walk.classify_oracle("a.rs", 101, stderr).status, "error")

    def test_panic_is_an_oracle_error(self) -> None:
        stderr = "error[E0748]: unterminated raw string\n --> <stdin>:1:18\nthread 'main' panicked at x\n"
        self.assertEqual(walk.classify_oracle("a.rs", 101, stderr).status, "error")

    def test_exit_one_without_located_diagnostic_is_an_oracle_error(self) -> None:
        self.assertEqual(walk.classify_oracle("a.rs", 1, "stream did not contain valid UTF-8\n").status, "error")
        self.assertEqual(
            walk.classify_oracle("a.rs", 1, "error: 'rustfmt' is not installed for the toolchain\n").status, "error"
        )

    def test_unexpected_status_is_an_oracle_error(self) -> None:
        self.assertEqual(walk.classify_oracle("a.rs", 2, "error: x\n --> <stdin>:1:1\n").status, "error")

    def test_cwd_prefers_a_root_that_pins_the_toolchain(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            self.assertEqual(walk.oracle_cwd(root), walk.SCRIPT_ROOT)
            (root / "rust-toolchain.toml").write_text("[toolchain]\n")
            self.assertEqual(walk.oracle_cwd(root), root)


class OracleTests(FixtureCase):
    def test_fixture_passes_and_every_file_is_fed(self) -> None:
        result = self.tree.walk()
        self.assertClean(result)
        enumerated = {source.rel for source in result.sources.values()}
        self.assertEqual(result.fed, enumerated)
        self.assertEqual(enumerated, set(FIXTURE_CLASSES))

    def test_invalid_body_under_cfg_any_fails(self) -> None:
        line = self.tree.append(f"{SERVER}/lib.rs", "#[cfg(any())]\n" + INVALID_BODY)
        finding = self.assertFinding(self.tree.walk(), "oracle", f"{SERVER}/lib.rs", line + 1)
        self.assertEqual(finding.col, 18)

    def test_invalid_body_in_cfg_windows_module_fails(self) -> None:
        self.tree.append(f"{SERVER}/lib.rs", "#[cfg(windows)]\nmod win;\n")
        self.tree.write(f"{SERVER}/win.rs", INVALID_BODY)
        result = self.tree.walk()
        self.assertFinding(result, "oracle", f"{SERVER}/win.rs", 1)
        self.assertOnly(result, {("oracle", f"{SERVER}/win.rs")})
        self.assertEqual({config.os for config in result.by_rel()[f"{SERVER}/win.rs"].prod_configs}, {"windows"})

    def test_invalid_body_in_path_module_fails(self) -> None:
        self.tree.append(f"{SERVER}/lib.rs", '#[path = "elsewhere/placed.rs"]\nmod placed;\n')
        self.tree.write(f"{SERVER}/elsewhere/placed.rs", INVALID_BODY)
        result = self.tree.walk()
        self.assertOnly(result, {("oracle", f"{SERVER}/elsewhere/placed.rs")})

    def test_rustfmt_skip_on_module_declaration_does_not_skip_its_child(self) -> None:
        self.tree.append(f"{SERVER}/lib.rs", "#[rustfmt::skip]\nmod child;\n")
        self.tree.write(f"{SERVER}/child.rs", INVALID_PUB_BODY)
        finding = self.assertFinding(self.tree.walk(), "oracle", f"{SERVER}/child.rs", 1)
        self.assertEqual(finding.col, 22)

    def test_cfg_attr_rustfmt_skip_on_module_declaration_does_not_skip_its_child(self) -> None:
        self.tree.append(f"{SERVER}/lib.rs", "#[cfg_attr(windows, rustfmt::skip)]\nmod child;\n")
        self.tree.write(f"{SERVER}/child.rs", INVALID_PUB_BODY)
        self.assertFinding(self.tree.walk(), "oracle", f"{SERVER}/child.rs", 1)

    def test_file_level_rustfmt_skip_does_not_hide_a_body(self) -> None:
        self.tree.write(f"{SERVER}/upload_tests.rs", "#![rustfmt::skip]\n\n" + INVALID_BODY)
        self.assertFinding(self.tree.walk(), "oracle", f"{SERVER}/upload_tests.rs", 3)

    def test_inline_rustfmt_skip_module_does_not_hide_a_body(self) -> None:
        line = self.tree.append(f"{SERVER}/lib.rs", "#[rustfmt::skip]\nmod skipped {\n    " + INVALID_BODY + "}\n")
        self.assertFinding(self.tree.walk(), "oracle", f"{SERVER}/lib.rs", line + 2)

    def test_valid_but_unformatted_file_passes(self) -> None:
        self.tree.write(f"{SERVER}/upload_tests.rs", "pub(crate)   fn   helper( )->u8{0}\n\n\n\nfn  other ( ){ }")
        self.assertClean(self.tree.walk())

    def test_coverage_fires_when_one_enumerated_file_is_not_fed(self) -> None:
        dropped = f"{SERVER}/routes/files.rs"
        result = self.tree.walk(oracle_drop=frozenset({dropped}))
        self.assertOnly(result, {("oracle-coverage", dropped)})
        self.assertNotIn(dropped, result.fed)

    def test_missing_rustfmt_cannot_run(self) -> None:
        with self.assertRaises(walk.CannotRun):
            self.tree.walk(rustfmt=str(self.tree.root / "no-such-rustfmt"))


class CfgTests(FixtureCase):
    PRODUCTION = walk.configurations(walk.DEFAULT_POLICY, False)

    def predicate(self, text: str) -> walk.CfgPredicate:
        trees = walk.build_trees(walk.lex(text))
        return walk.parse_cfg_predicate(trees, walk.lex("x")[0])

    def holding(self, text: str, configs=None) -> set[tuple[str, tuple]]:
        predicate = self.predicate(text)
        return {
            (config.os, tuple(sorted(config.features)))
            for config in (configs or self.PRODUCTION)
            if walk.cfg_holds(predicate, config)
        }

    def test_nine_configurations_under_two_profiles(self) -> None:
        production = self.PRODUCTION
        self.assertEqual(len(production), 18)
        self.assertEqual(len({(c.os, c.features) for c in production}), 9)
        self.assertEqual({c.debug_assertions for c in production}, {False, True})
        self.assertFalse(any(c.test for c in production))
        self.assertTrue(all(c.test for c in walk.configurations(walk.DEFAULT_POLICY, True)))
        self.assertEqual(
            {c.features for c in production},
            {frozenset(), frozenset({"embeddings"}), frozenset({"embeddings", "embed-model"})},
        )

    def test_unix_windows_and_target_keys(self) -> None:
        self.assertEqual({os for os, _ in self.holding("unix")}, {"linux", "macos"})
        self.assertEqual({os for os, _ in self.holding("windows")}, {"windows"})
        self.assertEqual({os for os, _ in self.holding('target_os = "macos"')}, {"macos"})
        self.assertEqual({os for os, _ in self.holding('target_family = "windows"')}, {"windows"})
        self.assertEqual({os for os, _ in self.holding('target_family = "unix"')}, {"linux", "macos"})
        self.assertEqual(self.holding('target_os = "freebsd"'), set())
        self.assertEqual({os for os, _ in self.holding('all(unix, not(target_os = "macos"))')}, {"linux"})

    def test_feature_keys(self) -> None:
        self.assertEqual(len(self.holding('feature = "embeddings"')), 6)
        self.assertEqual(
            {features for _, features in self.holding('feature = "embed-model"')}, {("embed-model", "embeddings")}
        )
        self.assertEqual(len(self.holding('not(feature = "embeddings")')), 3)

    def test_test_panic_probe_and_profile_keys(self) -> None:
        self.assertEqual(self.holding("test"), set())
        self.assertEqual(len(self.holding("test", walk.configurations(walk.DEFAULT_POLICY, True))), 9)
        self.assertEqual(len(self.holding('panic = "unwind"')), 9)
        self.assertEqual(self.holding('panic = "abort"'), set())
        self.assertEqual(self.holding("chan_gate_probe"), set())
        self.assertEqual(self.holding('chan_gate_probe = "read"'), set())
        debug = [c for c in self.PRODUCTION if walk.cfg_holds(self.predicate("debug_assertions"), c)]
        self.assertEqual(len(debug), 9)
        self.assertTrue(all(c.debug_assertions for c in debug))
        self.assertEqual(self.holding("any()"), set())
        self.assertEqual(len(self.holding("all()")), 9)

    def test_malformed_predicates_fail(self) -> None:
        for text, message in (
            ("not(unix, windows)", "exactly one"),
            ("feature", "needs"),
            ('test = "x"', "takes no value"),
            ('all = "x"', "predicate list"),
            ('feature = "a\\n"', "plain string"),
            ("unix, windows", "exactly one"),
            ('target_arch = "x86_64"', "unknown cfg key `target_arch`"),
        ):
            with self.subTest(text=text):
                with self.assertRaises(walk.CfgError) as caught:
                    self.predicate(text)
                self.assertIn(message, caught.exception.message)

    def test_cfg_attr_expands_nested_path_cfg_and_skip(self) -> None:
        items = items_of(
            "#[cfg_attr(unix, cfg_attr(target_os = \"linux\", path = \"linux.rs\"), rustfmt::skip)]\n"
            "#[cfg_attr(windows, cfg(test))]\nmod m;\n"
        )
        attrs = items[0].attrs
        by_os = {c.os: c for c in self.PRODUCTION if not c.features and not c.debug_assertions}
        self.assertEqual([a.path for a in walk.effective_attrs(attrs, by_os["linux"])], ["path", "rustfmt::skip"])
        self.assertEqual([a.path for a in walk.effective_attrs(attrs, by_os["macos"])], ["rustfmt::skip"])
        self.assertEqual([a.path for a in walk.effective_attrs(attrs, by_os["windows"])], ["cfg"])
        self.assertTrue(walk.attrs_active(attrs, by_os["linux"]))
        self.assertFalse(walk.attrs_active(attrs, by_os["windows"]))

    def test_item_active_in_any_configuration(self) -> None:
        items = items_of("#[cfg(windows)]\nfn w() {}\n#[cfg(test)]\nfn t() {}\n#[cfg_attr(unix, cfg(any()))]\nfn n() {}\n")
        production = self.PRODUCTION
        self.assertTrue(walk.item_active(items[0].attrs, production))
        self.assertFalse(walk.item_active(items[1].attrs, production))
        self.assertTrue(walk.item_active(items[1].attrs, walk.configurations(walk.DEFAULT_POLICY, True)))
        self.assertTrue(walk.item_active(items[2].attrs, production))
        unix = [c for c in production if c.family == "unix"]
        self.assertFalse(walk.item_active(items[2].attrs, unix))

    def test_unknown_cfg_key_is_a_finding(self) -> None:
        line = self.tree.append(f"{SERVER}/upload_tests.rs", '#[cfg(target_arch = "x86_64")]\nfn arch() {}\n')
        finding = self.assertFinding(self.tree.walk(), "cfg", f"{SERVER}/upload_tests.rs", line)
        self.assertEqual(finding.col, 7)
        self.assertIn("target_arch", finding.message)

    def test_unknown_cfg_key_in_statement_cfg_attr_and_cfg_macro(self) -> None:
        self.tree.append(
            f"{SERVER}/upload_tests.rs",
            "fn body() {\n    #[cfg(miri)]\n    let _x = 1;\n    if cfg!(doc) {}\n}\n"
            "#[cfg_attr(sanitize = \"address\", allow(unused))]\nfn other() {}\n",
        )
        result = self.tree.walk()
        found = sorted((f.line, f.message) for f in result.findings if f.rule == "cfg")
        self.assertEqual([message for _, message in found], [
            "unknown cfg key `miri`", "unknown cfg key `doc`", "unknown cfg key `sanitize`",
        ])

    def test_file_head_inner_cfg_limits_its_configurations(self) -> None:
        result = self.tree.walk()
        seed = result.by_rel()[f"{SERVER}/embed_seed.rs"]
        self.assertEqual(seed.klass, walk.CLASS_WALKED)
        self.assertEqual({c.features for c in seed.prod_configs}, {frozenset({"embeddings", "embed-model"})})
        self.assertEqual(len(seed.prod_configs), 6)

    def test_file_head_inner_cfg_false_everywhere_leaves_the_file_unreached(self) -> None:
        self.tree.write(f"{SERVER}/embed_seed.rs", '#![cfg(target_os = "freebsd")]\n\npub(crate) fn seed() {}\n')
        self.assertOnly(self.tree.walk(), {("unreached", f"{SERVER}/embed_seed.rs")})


class ReachabilityTests(FixtureCase):
    def test_classes_of_the_fixture(self) -> None:
        result = self.tree.walk()
        self.assertClean(result)
        classes = {rel: source.klass for rel, source in result.by_rel().items()}
        self.assertEqual(classes, FIXTURE_CLASSES)
        self.assertEqual(result.by_rel()[f"{SERVER}/routes/files.rs"].module_paths, {"crate::routes::files"})

    def test_tests_named_file_without_cfg_test_is_walked(self) -> None:
        result = self.tree.walk()
        source = result.by_rel()[f"{SERVER}/upload_tests.rs"]
        self.assertEqual(source.klass, walk.CLASS_WALKED)
        self.assertTrue(source.prod and source.test)

    def test_cfg_all_test_unix_module_is_test_only(self) -> None:
        source = self.tree.walk().by_rel()[f"{SERVER}/routes/backslash_name_tests.rs"]
        self.assertEqual(source.klass, walk.CLASS_TEST)
        self.assertFalse(source.prod)
        self.assertEqual({c.os for c in source.test_configs}, {"linux", "macos"})

    def test_path_gate_child_is_trusted(self) -> None:
        self.tree.append(f"{SERVER}/path_gate/read.rs", "mod view;\n")
        self.tree.write(f"{SERVER}/path_gate/read/view.rs", "pub(crate) fn view() {}\n")
        result = self.tree.walk()
        self.assertClean(result)
        self.assertEqual(self.klass(result, f"{SERVER}/path_gate/read/view.rs"), walk.CLASS_TRUSTED)

    def test_path_module_children_resolve_as_a_mod_rs(self) -> None:
        self.tree.append(f"{SERVER}/lib.rs", '#[path = "elsewhere/host.rs"]\nmod placed;\n')
        self.tree.write(f"{SERVER}/elsewhere/host.rs", "mod kid;\n")
        self.tree.write(f"{SERVER}/elsewhere/kid.rs", "pub(crate) fn kid() {}\n")
        result = self.tree.walk()
        self.assertClean(result)
        kid = result.by_rel()[f"{SERVER}/elsewhere/kid.rs"]
        self.assertEqual((kid.klass, kid.module_paths), (walk.CLASS_WALKED, {"crate::placed::kid"}))

    def test_non_mod_rs_children_resolve_under_their_module_name(self) -> None:
        self.tree.append(f"{SERVER}/state.rs", "mod inner;\n")
        self.tree.write(f"{SERVER}/state/inner.rs", "mod deeper;\n")
        self.tree.write(f"{SERVER}/state/inner/deeper/mod.rs", "pub(crate) fn deeper() {}\n")
        result = self.tree.walk()
        self.assertClean(result)
        self.assertEqual(
            result.by_rel()[f"{SERVER}/state/inner/deeper/mod.rs"].module_paths, {"crate::state::inner::deeper"}
        )

    def test_path_inside_inline_module_of_a_non_mod_rs_file(self) -> None:
        self.tree.append(f"{SERVER}/state.rs", 'mod inline {\n    #[path = "other.rs"]\n    mod inner;\n}\n')
        self.tree.write(f"{SERVER}/state/inline/other.rs", "pub(crate) fn other() {}\n")
        result = self.tree.walk()
        self.assertClean(result)
        self.assertEqual(result.by_rel()[f"{SERVER}/state/inline/other.rs"].module_paths, {"crate::state::inline::inner"})

    def test_path_inside_inline_module_of_a_mod_rs_file(self) -> None:
        self.tree.append(f"{SERVER}/routes/mod.rs", 'mod inline {\n    #[path = "other.rs"]\n    mod inner;\n}\n')
        self.tree.write(f"{SERVER}/routes/inline/other.rs", "pub(crate) fn other() {}\n")
        self.assertClean(self.tree.walk())

    def test_path_on_inline_module_names_its_directory(self) -> None:
        self.tree.append(f"{SERVER}/state.rs", '#[path = "custom"]\nmod inline {\n    mod inner;\n}\n')
        self.tree.write(f"{SERVER}/custom/inner.rs", "pub(crate) fn inner() {}\n")
        self.assertClean(self.tree.walk())

    def test_cfg_attr_path_resolves_per_configuration(self) -> None:
        self.tree.append(
            f"{SERVER}/lib.rs",
            '#[cfg_attr(windows, path = "platform_windows.rs")]\n'
            '#[cfg_attr(not(windows), path = "platform_unix.rs")]\nmod platform;\n',
        )
        self.tree.write(f"{SERVER}/platform_windows.rs", "pub(crate) fn p() {}\n")
        self.tree.write(f"{SERVER}/platform_unix.rs", "pub(crate) fn p() {}\n")
        result = self.tree.walk()
        self.assertClean(result)
        self.assertEqual({c.os for c in result.by_rel()[f"{SERVER}/platform_windows.rs"].prod_configs}, {"windows"})
        self.assertEqual({c.os for c in result.by_rel()[f"{SERVER}/platform_unix.rs"].prod_configs}, {"linux", "macos"})

    def test_both_module_candidates_is_a_finding(self) -> None:
        self.tree.write(f"{SERVER}/state/mod.rs", "pub(crate) struct Other;\n")
        result = self.tree.walk()
        finding = self.assertFinding(result, "module", f"{SERVER}/lib.rs", line_of(FIXTURE[f"{SERVER}/lib.rs"], "mod state;"))
        self.assertIn("both", finding.message)

    def test_missing_module_file_is_a_finding(self) -> None:
        line = self.tree.append(f"{SERVER}/lib.rs", "mod missing;\n")
        finding = self.assertFinding(self.tree.walk(), "module", f"{SERVER}/lib.rs", line)
        self.assertIn("neither", finding.message)

    def test_missing_path_file_is_a_finding(self) -> None:
        line = self.tree.append(f"{SERVER}/lib.rs", '#[path = "nowhere.rs"]\nmod missing;\n')
        self.assertFinding(self.tree.walk(), "module", f"{SERVER}/lib.rs", line + 1)

    def test_file_neither_traversal_reaches_is_a_finding(self) -> None:
        self.tree.write(f"{SERVER}/stray.rs", "pub fn stray() {}\n")
        self.assertOnly(self.tree.walk(), {("unreached", f"{SERVER}/stray.rs")})

    def test_module_under_a_false_cfg_is_unreached(self) -> None:
        self.tree.append(f"{SERVER}/lib.rs", "#[cfg(any())]\nmod never;\n")
        self.tree.write(f"{SERVER}/never.rs", "pub fn never() {}\n")
        self.assertOnly(self.tree.walk(), {("unreached", f"{SERVER}/never.rs")})

    def test_second_module_gated_on_the_probe_key_is_a_finding(self) -> None:
        line = self.tree.append(f"{SERVER}/lib.rs", '#[cfg(chan_gate_probe = "read")]\nmod extra_probe;\n')
        self.tree.write(f"{SERVER}/extra_probe.rs", "fn probe() {}\n")
        result = self.tree.walk()
        self.assertFinding(result, "probe-module", f"{SERVER}/lib.rs", line + 1)
        self.assertOnly(result, {("probe-module", f"{SERVER}/lib.rs"), ("unreached", f"{SERVER}/extra_probe.rs")})

    def test_probe_gated_module_through_cfg_attr_is_a_finding(self) -> None:
        line = self.tree.append(f"{SERVER}/state.rs", '#[cfg_attr(unix, cfg(chan_gate_probe = "pin"))]\nmod hidden {}\n')
        self.assertFinding(self.tree.walk(), "probe-module", f"{SERVER}/state.rs", line + 1)

    def test_exact_probe_declaration_is_recognized(self) -> None:
        result = self.tree.walk()
        self.assertClean(result)
        probe = result.by_rel()[f"{SERVER}/routes/gate_probe.rs"]
        self.assertEqual(probe.klass, walk.CLASS_PROBE)
        self.assertFalse(probe.prod or probe.test)
        self.assertIn(probe.rel, result.fed)

    def test_probe_only_file_reached_by_a_traversal_is_a_finding(self) -> None:
        self.tree.append(f"{SERVER}/lib.rs", '#[path = "routes/gate_probe.rs"]\nmod probe_again;\n')
        result = self.tree.walk()
        self.assertOnly(result, {("class", f"{SERVER}/routes/gate_probe.rs")})
        self.assertEqual(self.klass(result, f"{SERVER}/routes/gate_probe.rs"), walk.CLASS_PROBE)

    def test_probe_values_in_any_sequence_are_recognized(self) -> None:
        reordered = PROBE_CFG.replace('chan_gate_probe = "read", ', "").replace(
            'chan_gate_probe = "scope"', 'chan_gate_probe = "scope", chan_gate_probe = "read",'
        )
        self.tree.replace(f"{SERVER}/routes/mod.rs", PROBE_CFG, reordered)
        self.assertClean(self.tree.walk())

    def assertProbeNearMiss(self, result: walk.WalkResult, rel: str, message: str) -> None:
        finding = self.assertFinding(result, "probe-module", rel)
        self.assertIn(message, finding.message)
        self.assertFinding(result, "unreached", f"{SERVER}/routes/gate_probe.rs")

    def test_probe_near_miss_with_a_value_missing(self) -> None:
        self.tree.replace(f"{SERVER}/routes/mod.rs", ', chan_gate_probe = "scope"', "")
        self.assertProbeNearMiss(self.tree.walk(), f"{SERVER}/routes/mod.rs", "must hold exactly")

    def test_probe_near_miss_with_a_repeated_value(self) -> None:
        self.tree.replace(f"{SERVER}/routes/mod.rs", '"scope"))]', '"scope", chan_gate_probe = "pin"))]')
        self.assertProbeNearMiss(self.tree.walk(), f"{SERVER}/routes/mod.rs", "repeats a value")

    def test_probe_near_miss_with_an_extra_key(self) -> None:
        self.tree.replace(f"{SERVER}/routes/mod.rs", '"scope"))]', '"scope", test))]')
        result = self.tree.walk()
        finding = self.assertFinding(result, "probe-module", f"{SERVER}/routes/mod.rs")
        self.assertIn("only `chan_gate_probe", finding.message)
        # `test` holds in the test traversal, which then reaches the file.
        self.assertEqual(self.klass(result, f"{SERVER}/routes/gate_probe.rs"), walk.CLASS_TEST)

    def test_probe_near_miss_with_another_module_name(self) -> None:
        self.tree.replace(f"{SERVER}/routes/mod.rs", "mod gate_probe;", "mod gate_probes;")
        self.tree.write(f"{SERVER}/routes/gate_probes.rs", "fn probe() {}\n")
        result = self.tree.walk()
        self.assertFinding(result, "probe-module", f"{SERVER}/routes/mod.rs")
        self.assertFinding(result, "unreached", f"{SERVER}/routes/gate_probes.rs")

    def test_probe_near_miss_declared_in_another_file(self) -> None:
        self.tree.replace(f"{SERVER}/routes/mod.rs", f"{PROBE_CFG}\nmod gate_probe;\n", "")
        self.tree.write(f"{SERVER}/state/gate_probe.rs", "fn probe() {}\n")
        line = self.tree.append(f"{SERVER}/state.rs", f"{PROBE_CFG}\nmod gate_probe;\n")
        result = self.tree.walk()
        self.assertFinding(result, "probe-module", f"{SERVER}/state.rs", line + 1)
        self.assertFinding(result, "unreached", f"{SERVER}/state/gate_probe.rs")
        self.assertFinding(result, "unreached", f"{SERVER}/routes/gate_probe.rs")

    def test_probe_near_miss_in_another_file_mounted_as_routes(self) -> None:
        self.tree.replace(f"{SERVER}/lib.rs", "pub(crate) mod routes;", '#[path = "other_routes.rs"]\npub(crate) mod routes;')
        self.tree.write(f"{SERVER}/other_routes.rs", f"{PROBE_CFG}\nmod gate_probe;\n")
        self.tree.write(f"{SERVER}/gate_probe.rs", "fn probe() {}\n")
        result = self.tree.walk()
        self.assertEqual(result.by_rel()[f"{SERVER}/other_routes.rs"].module_paths, {"crate::routes"})
        finding = self.assertFinding(result, "probe-module", f"{SERVER}/other_routes.rs", 2)
        self.assertIn("at the top of", finding.message)
        self.assertFinding(result, "unreached", f"{SERVER}/gate_probe.rs")

    def test_probe_near_miss_in_routes_file_mounted_as_another_module(self) -> None:
        self.tree.replace(f"{SERVER}/lib.rs", "pub(crate) mod routes;", '#[path = "routes/mod.rs"]\npub(crate) mod web;')
        result = self.tree.walk()
        self.assertEqual(result.by_rel()[f"{SERVER}/routes/mod.rs"].module_paths, {"crate::web"})
        finding = self.assertFinding(result, "probe-module", f"{SERVER}/routes/mod.rs")
        self.assertIn("is not module `crate::routes`", finding.message)
        self.assertFinding(result, "unreached", f"{SERVER}/routes/gate_probe.rs")

    def test_probe_near_miss_with_visibility(self) -> None:
        self.tree.replace(f"{SERVER}/routes/mod.rs", "mod gate_probe;", "pub(crate) mod gate_probe;")
        self.assertProbeNearMiss(self.tree.walk(), f"{SERVER}/routes/mod.rs", "takes no visibility")

    def test_unreadable_file_is_a_finding(self) -> None:
        if hasattr(os, "geteuid") and os.geteuid() == 0:
            self.skipTest("root reads any file")
        path = self.tree.path(f"{SERVER}/routes/files.rs")
        path.chmod(0)
        result = self.tree.walk()
        self.assertOnly(result, {("unreadable", f"{SERVER}/routes/files.rs")})
        self.assertNotIn(f"{SERVER}/routes/files.rs", result.fed)

    def test_file_that_is_not_utf8_is_a_finding(self) -> None:
        self.tree.path(f"{SERVER}/routes/files.rs").write_bytes(b"pub fn f() {}\n// \xff\n")
        self.assertOnly(self.tree.walk(), {("unreadable", f"{SERVER}/routes/files.rs")})

    def test_unbalanced_file_is_a_finding(self) -> None:
        self.tree.write(f"{SERVER}/routes/files.rs", "pub(crate) fn api_files() -> u8 {\n    0\n")
        result = self.tree.walk()
        self.assertFinding(result, "delimiter", f"{SERVER}/routes/files.rs", 1)
        self.assertOnly(result, {("delimiter", f"{SERVER}/routes/files.rs"), ("oracle", f"{SERVER}/routes/files.rs")})

    def test_unterminated_raw_string_is_a_finding(self) -> None:
        self.tree.write(f"{SERVER}/routes/files.rs", 'pub(crate) fn api_files() {\n    let _ = r#"open;\n}\n')
        result = self.tree.walk()
        finding = self.assertFinding(result, "lex", f"{SERVER}/routes/files.rs", 2)
        self.assertEqual(finding.col, 13)
        self.assertFinding(result, "oracle", f"{SERVER}/routes/files.rs", 2)

    def test_parse_failure_is_a_finding(self) -> None:
        self.tree.write(f"{SERVER}/routes/files.rs", "impl for T {}\n")
        self.assertFinding(self.tree.walk(), "parse", f"{SERVER}/routes/files.rs", 1)

    def test_module_declared_inside_a_body_is_a_finding(self) -> None:
        line = self.tree.append(
            f"{SERVER}/upload_tests.rs", 'fn hidden() {\n    #[path = "routes/files.rs"]\n    mod again;\n}\n'
        )
        self.assertFinding(self.tree.walk(), "hidden-module", f"{SERVER}/upload_tests.rs", line + 2)

    def test_include_macro_is_a_finding(self) -> None:
        line = self.tree.append(f"{SERVER}/upload_tests.rs", 'include!("extra.rs");\n')
        self.assertFinding(self.tree.walk(), "hidden-module", f"{SERVER}/upload_tests.rs", line)

    def test_module_that_loads_its_ancestor_is_a_finding(self) -> None:
        line = self.tree.append(f"{SERVER}/state.rs", '#[path = "state.rs"]\nmod again;\n')
        self.assertFinding(self.tree.walk(), "module", f"{SERVER}/state.rs", line + 1)

    def test_file_mounted_inside_and_outside_path_gate_is_a_finding(self) -> None:
        self.tree.append(f"{SERVER}/lib.rs", '#[path = "path_gate/host.rs"]\nmod host_again;\n')
        self.assertFinding(self.tree.walk(), "class", f"{SERVER}/path_gate/host.rs")


class InventoryTests(FixtureCase):
    def test_fixture_inventory_passes(self) -> None:
        result = self.tree.walk(walk.MODE_INVENTORY)
        self.assertClean(result)
        self.assertEqual(sorted(m.name for m in result.inventory), sorted(FIXTURE_INVENTORY))

    def test_new_pub_fn_in_each_impl_workspace_file_is_unlisted(self) -> None:
        for rel, anchor in (
            (f"{WORKSPACE}/workspace.rs", "    pub(crate) fn open() {}\n"),
            (f"{WORKSPACE}/workspace_search.rs", "    pub fn search(&self) {}\n"),
        ):
            with self.subTest(file=rel):
                tree = FixtureTree()
                self.addCleanup(tree.cleanup)
                tree.replace(rel, anchor, anchor + "    pub fn sneak_write(&self) {}\n")
                result = tree.walk(walk.MODE_INVENTORY)
                line = line_of(tree.read(rel), "sneak_write")
                finding = self.assertFinding(result, "inventory-unlisted", rel, line)
                self.assertIn("sneak_write", finding.message)
                self.assertOnly(result, {("inventory-unlisted", rel)})

    def test_stale_inventory_entry_is_a_finding(self) -> None:
        policy = dataclasses.replace(FIXTURE_POLICY, inventory={**FIXTURE_INVENTORY, "gone_writer": "content"})
        result = self.tree.walk(walk.MODE_INVENTORY, policy)
        finding = self.assertFinding(result, "inventory-stale", WORKSPACE)
        self.assertIn("gone_writer", finding.message)
        self.assertOnly(result, {("inventory-stale", WORKSPACE)})

    def test_restricted_private_and_trait_methods_are_not_counted(self) -> None:
        self.tree.replace(
            f"{WORKSPACE}/workspace_search.rs",
            "    pub fn search(&self) {}\n",
            "    pub fn search(&self) {}\n    pub(super) fn narrow(&self) {}\n    fn hidden(&self) {}\n",
        )
        self.tree.append(f"{WORKSPACE}/workspace_search.rs", "impl Clone for Workspace {\n    fn clone(&self) -> Self {\n        todo!()\n    }\n}\n")
        result = self.tree.walk(walk.MODE_INVENTORY)
        self.assertClean(result)
        self.assertEqual(len(result.inventory), len(FIXTURE_INVENTORY))

    def test_duplicate_name_across_impl_blocks_is_a_finding(self) -> None:
        self.tree.replace(
            f"{WORKSPACE}/workspace_search.rs", "    pub fn search(&self) {}\n", "    pub fn search(&self) {}\n    pub fn root(&self) {}\n"
        )
        self.assertFinding(self.tree.walk(walk.MODE_INVENTORY), "inventory-duplicate", f"{WORKSPACE}/workspace_search.rs")

    def test_macro_inside_impl_workspace_is_a_finding(self) -> None:
        self.tree.replace(f"{WORKSPACE}/workspace_search.rs", "    pub fn search(&self) {}\n", "    pub fn search(&self) {}\n    writers!();\n")
        self.assertFinding(self.tree.walk(walk.MODE_INVENTORY), "inventory-macro", f"{WORKSPACE}/workspace_search.rs")

    def test_impl_workspace_inside_an_inline_module_is_counted(self) -> None:
        self.tree.append(f"{WORKSPACE}/workspace_search.rs", "mod more {\n    impl super::Workspace {\n        pub fn hidden_writer(&self) {}\n    }\n}\n")
        self.assertFinding(self.tree.walk(walk.MODE_INVENTORY), "inventory-unlisted", f"{WORKSPACE}/workspace_search.rs")

    def test_op_name_equal_to_an_inventory_name_is_a_finding(self) -> None:
        self.tree.replace(f"{WORKSPACE}/workspace_search.rs", "    pub fn search(&self) {}\n", "    pub fn search(&self) {}\n    pub fn op_write_file(&self) {}\n")
        self.tree.replace(f"{SERVER}/state.rs", "    pub(crate) fn op_promote_draft(&self) {}\n", "    pub(crate) fn op_promote_draft(&self) {}\n    pub(crate) fn op_write_file(&self) {}\n")
        policy = dataclasses.replace(FIXTURE_POLICY, inventory={**FIXTURE_INVENTORY, "op_write_file": "content"})
        result = self.tree.walk(walk.MODE_INVENTORY, policy)
        line = line_of(self.tree.read(f"{SERVER}/state.rs"), "op_write_file")
        self.assertFinding(result, "op-name", f"{SERVER}/state.rs", line)
        self.assertOnly(result, {("op-name", f"{SERVER}/state.rs")})

    def test_op_name_beside_its_writer_name_passes(self) -> None:
        # The fixture holds `op_promote_draft` beside the writer `promote_draft`.
        self.assertEqual(FIXTURE_INVENTORY["promote_draft"], "content")
        self.assertIn("    pub fn promote_draft(&self) {}\n", self.tree.read(f"{WORKSPACE}/workspace.rs"))
        self.assertIn("fn op_promote_draft(", self.tree.read(f"{SERVER}/state.rs"))
        self.assertClean(self.tree.walk(walk.MODE_INVENTORY))

    def test_op_name_in_a_test_only_file_is_not_checked(self) -> None:
        self.tree.append(f"{SERVER}/only_tests.rs", "struct T;\nimpl T {\n    fn op_write_text(&self) {}\n}\n")
        policy = dataclasses.replace(FIXTURE_POLICY, inventory={**FIXTURE_INVENTORY, "op_write_text": "content"})
        result = self.tree.walk(walk.MODE_INVENTORY, policy)
        self.assertOnly(result, {("inventory-stale", WORKSPACE)})

    def test_default_inventory_class_counts(self) -> None:
        counts: dict[str, int] = {}
        for klass in walk.DEFAULT_POLICY.inventory.values():
            counts[klass] = counts.get(klass, 0) + 1
        self.assertEqual(counts, {
            "content": 33, "sidecar": 7, "settings": 10, "derived": 13, "recovery": 9,
            "handles": 10, "raw-paths": 8, "maintenance": 11, "reads": 85,
        })
        self.assertEqual(len(walk.DEFAULT_POLICY.inventory), 186)


class PolicyAndCliTests(FixtureCase):
    def cli(self, *args: str) -> subprocess.CompletedProcess[str]:
        return subprocess.run(
            [sys.executable, str(CHECKER), "--root", str(self.tree.root), *args],
            capture_output=True,
            text=True,
            env=clean_env(),
            check=False,
        )

    def policy_file(self, data: dict) -> str:
        path = self.tree.root / "policy.json"
        path.write_text(json.dumps(data), encoding="utf-8")
        return str(path)

    def test_policy_file_overrides_fields(self) -> None:
        path = Path(self.policy_file({"inventory": FIXTURE_INVENTORY, "target_oses": ["linux"], "denied_names": ["x"]}))
        policy = walk.load_policy(path)
        self.assertEqual(policy.inventory, FIXTURE_INVENTORY)
        self.assertEqual(policy.target_oses, ["linux"])
        self.assertEqual(policy.denied_names, ["x"])
        self.assertEqual(policy.crate_root, walk.DEFAULT_POLICY.crate_root)
        site = {"file": "a.rs", "fn": "f", "receiver": "headers", "name": "remove", "output": "a header"}
        policy = walk.load_policy(Path(self.policy_file({"collision_sites": [site]})))
        self.assertEqual(policy.collision_sites, [walk.CollisionSite(**site)])

    def test_policy_file_with_bad_fields_is_refused(self) -> None:
        for data in (
            {"no_such_field": 1},
            {"inventory": {"a": "not-a-class"}},
            {"target_oses": "linux"},
            {"wrappers": [{"file": "a.rs"}]},
        ):
            with self.subTest(data=data):
                with self.assertRaises(walk.PolicyError):
                    walk.load_policy(Path(self.policy_file(data)))

    def test_cli_exits_zero_on_the_fixture(self) -> None:
        result = self.cli("--policy", self.policy_file({"inventory": FIXTURE_INVENTORY}), "-v")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("PASS (full)", result.stdout)
        counts = {klass: list(FIXTURE_CLASSES.values()).count(klass) for klass in walk.CLASSES}
        total = len(FIXTURE_CLASSES)
        self.assertIn(f"files: {total} enumerated", result.stderr)
        self.assertIn(", ".join(f"{klass} {counts[klass]}" for klass in walk.CLASSES), result.stderr)
        self.assertIn(f"{total} of {total} files fed", result.stderr)
        self.assertIn(f"inventory: {len(FIXTURE_INVENTORY)} pub methods", result.stderr)
        self.assertIn(f"names: {counts[walk.CLASS_WALKED]} walked files", result.stderr)

    def test_cli_exits_one_with_a_line_per_finding(self) -> None:
        self.tree.write(f"{SERVER}/stray.rs", "pub fn stray() {}\n")
        self.tree.write(f"{SERVER}/other_stray.rs", "pub fn stray() {}\n")
        result = self.cli("--check-structure-only")
        self.assertEqual(result.returncode, 1, result.stderr)
        lines = [line for line in result.stderr.splitlines() if line.startswith("error: ")]
        self.assertEqual(lines, [
            f"error: {SERVER}/other_stray.rs:0:0: unreached: no `mod` declaration reaches this file in any configuration",
            f"error: {SERVER}/stray.rs:0:0: unreached: no `mod` declaration reaches this file in any configuration",
        ])

    def test_cli_inventory_only_skips_structure(self) -> None:
        self.tree.write(f"{SERVER}/stray.rs", "pub fn stray() {}\n")
        result = self.cli("--check-inventory-only", "--policy", self.policy_file({"inventory": FIXTURE_INVENTORY}))
        self.assertEqual(result.returncode, 0, result.stderr)
        stale = {**FIXTURE_INVENTORY, "gone_writer": "content"}
        result = self.cli("--check-inventory-only", "--policy", self.policy_file({"inventory": stale}))
        self.assertEqual(result.returncode, 1)
        self.assertIn("inventory-stale", result.stderr)
        self.assertNotIn("unreached", result.stderr)

    def test_cli_exits_two_when_it_cannot_run(self) -> None:
        self.assertEqual(self.cli("--check-inventory-only", "--check-structure-only").returncode, 2)
        self.assertEqual(self.cli("--policy", self.policy_file({"bogus": 1})).returncode, 2)
        self.assertEqual(self.cli("--rustfmt", str(self.tree.root / "no-such-rustfmt"), "--check-structure-only").returncode, 2)
        self.tree.path(f"{SERVER}/lib.rs").unlink()
        self.assertEqual(self.cli("--check-structure-only").returncode, 2)

    def test_cli_exits_one_on_a_name_rule_finding(self) -> None:
        line = self.tree.inject(FILES_RS, 'let _ = std::fs::write("a", b"x");\n', fn="api_files")
        result = self.cli()
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn(f"error: {FILES_RS}:{line}:22: denied-path: `std::fs::write` is a denied filesystem write", result.stderr)
        self.assertEqual(self.cli("--check-structure-only").returncode, 0)

    def test_cli_exits_two_on_a_malformed_constructor_pattern(self) -> None:
        result = self.cli("--check-structure-only", "--policy", self.policy_file({"denied_constructors": ["open"]}))
        self.assertEqual(result.returncode, 2, result.stderr)
        self.assertIn("denied constructor", result.stderr)

    def test_cli_exits_two_when_rustfmt_fails_without_a_diagnostic(self) -> None:
        fake = self.tree.root / "fake-rustfmt"
        fake.write_text('#!/bin/sh\nif [ "$1" = --version ]; then echo fake; exit 0; fi\necho oops >&2\nexit 3\n')
        fake.chmod(0o755)
        result = self.cli("--rustfmt", str(fake), "--check-structure-only")
        self.assertEqual(result.returncode, 2, result.stderr)
        self.assertIn("rustfmt cannot be trusted", result.stderr)


class RealTreeTests(FixtureCase):
    def test_inventory_of_this_tree_matches_the_policy(self) -> None:
        result = walk.run_walk(ROOT, walk.DEFAULT_POLICY, walk.MODE_INVENTORY)
        self.assertEqual([finding.render() for finding in result.findings], [])
        self.assertEqual(len(result.inventory), len(walk.DEFAULT_POLICY.inventory))
        self.assertEqual({method.name for method in result.inventory}, set(walk.DEFAULT_POLICY.inventory))

    def test_new_pub_fn_in_a_copy_of_each_real_impl_workspace_file_is_unlisted(self) -> None:
        real = [
            path
            for path in sorted((ROOT / WORKSPACE).rglob("*.rs"))
            if any(walk.inherent_workspace_impls(walk.parse_file_text(path.read_text(encoding="utf-8"))[3]))
        ]
        self.assertTrue(real)
        shutil.rmtree(self.tree.path(WORKSPACE))
        for path in real:
            self.tree.write(path.relative_to(ROOT).as_posix(), path.read_text(encoding="utf-8"))
        result = self.tree.walk(walk.MODE_INVENTORY, walk.DEFAULT_POLICY)
        self.assertClean(result)
        self.assertEqual(len(result.inventory), len(walk.DEFAULT_POLICY.inventory))
        for path in real:
            rel = path.relative_to(ROOT).as_posix()
            with self.subTest(file=rel):
                original = self.tree.read(rel)
                anchor = next(line for line in original.splitlines() if line.startswith("impl Workspace {"))
                self.tree.replace(rel, anchor + "\n", anchor + "\n    pub fn sneak_write(&self) {}\n")
                try:
                    result = self.tree.walk(walk.MODE_INVENTORY, walk.DEFAULT_POLICY)
                finally:
                    self.tree.write(rel, original)
                self.assertFinding(result, "inventory-unlisted", rel, line_of(original, anchor) + 1)
                self.assertOnly(result, {("inventory-unlisted", rel)})


# ---------------------------------------------------------------------------
# Name rules
# ---------------------------------------------------------------------------

EXPECT = "// expect"
_REAL_RUN_ORACLE = walk.run_oracle
_ORACLE_VERDICTS: dict = {}


def cached_run_oracle(inputs: dict, rustfmt: str, cwd: Path, drop: frozenset = frozenset()):
    """run_oracle that feeds the real rustfmt each distinct file once and
    reuses its verdict for identical bytes; the fed set is what a full run
    would feed."""
    pending = {rel: data for rel, data in inputs.items() if rel not in drop and (data, rustfmt) not in _ORACLE_VERDICTS}
    if pending:
        outcomes, _fed = _REAL_RUN_ORACLE(pending, rustfmt, cwd)
        for outcome in outcomes:
            _ORACLE_VERDICTS[(pending[outcome.rel], rustfmt)] = outcome
    outcomes = []
    fed = set()
    for rel, data in inputs.items():
        if rel in drop:
            continue
        fed.add(rel)
        outcomes.append(dataclasses.replace(_ORACLE_VERDICTS[(data, rustfmt)], rel=rel))
    return outcomes, fed


@dataclass(frozen=True)
class Edit:
    """Text placed into one fixture file; see insert_text."""

    rel: str
    text: str
    fn: Optional[str] = None
    after: Optional[str] = None
    at_end: bool = False


def run_seed(edits: list, policy=FIXTURE_POLICY) -> tuple[set, walk.WalkResult]:
    """Apply `edits` to a fresh copy of the fixture and run the full walk;
    returns the (file, line) of every line marked `// expect` in the edited
    files, and the result."""
    tree = FixtureTree()
    try:
        for edit in edits:
            tree.inject(edit.rel, edit.text, edit.fn, edit.after, edit.at_end)
        expected = {
            (rel, number)
            for rel in {edit.rel for edit in edits}
            for number, line in enumerate(tree.read(rel).splitlines(), 1)
            if EXPECT in line
        }
        return expected, tree.walk(walk.MODE_FULL, policy)
    finally:
        tree.cleanup()


def _indent(text: str, width: int) -> str:
    return "".join((" " * width + line if line.strip() else line) + "\n" for line in text.splitlines())


# Where a seed's statements go: (file, fn, the line the fn follows, wrapper).
CONTEXTS = {
    "plain": (FILES_RS, "api_files", None, lambda body: body),
    "tokio::select!": (
        FILES_RS,
        "api_files",
        None,
        lambda body: "tokio::select! {\n    _ = std::future::ready(()) => {\n" + _indent(body, 8) + "    }\n}\n",
    ),
    "format!": (FILES_RS, "api_files", None, lambda body: 'let _ = format!("{:?}", {\n' + _indent(body, 4) + "});\n"),
    "macro_rules!": (
        FILES_RS,
        "api_files",
        None,
        lambda body: "macro_rules! seeded {\n    () => {{\n" + _indent(body, 8) + "    }};\n}\nseeded!();\n",
    ),
    "cfg(windows)": (FILES_RS, "platform_note", "#[cfg(windows)]", lambda body: body),
    "cfg(unix)": (FILES_RS, "platform_note", "#[cfg(unix)]", lambda body: body),
}


@dataclass(frozen=True)
class Spelling:
    """One way to reach a denied thing: module-level lines of the walked
    file (`top`), statements in a walked fn (`body`) and `pub use` lines
    placed at the top of trusted files (`trusted`)."""

    name: str
    rule: str
    body: str
    top: str = ""
    trusted: tuple = ()

    def edits(self, context: str) -> list:
        rel, fn, after, wrap = CONTEXTS[context]
        edits = [Edit(trusted_rel, text) for trusted_rel, text in self.trusted]
        if self.top:
            edits.append(Edit(rel, self.top))
        edits.append(Edit(rel, wrap(self.body), fn=fn, after=after))
        return edits


def _forms(subject: str, rule: str, use_path: str, alias: str, usage: str, *, group: str, reexport: tuple, chain: tuple) -> list:
    """The import spellings of one subject. `usage` holds `{}` where the
    imported name goes; `group` is a group `use` naming the subject and the
    name it binds follows from `use_path`."""
    bound = use_path.rsplit("::", 1)[1]
    return [
        Spelling(f"{subject}/use-as", rule, usage.format(alias) + f" {EXPECT}\n", top=f"use {use_path} as {alias}; {{mark}}\n"),
        Spelling(f"{subject}/group", rule, usage.format(bound) + f" {EXPECT}\n", top=f"{group} {{mark}}\n"),
        Spelling(
            f"{subject}/block-use",
            rule,
            "{\n" + f"    use {use_path} as {alias}; {{mark}}\n    " + usage.format(alias) + f" {EXPECT}\n" + "}\n",
        ),
        Spelling(f"{subject}/re-export", rule, usage.format(reexport[1]) + f" {EXPECT}\n", trusted=reexport[0]),
        Spelling(f"{subject}/re-export-chain", rule, usage.format(chain[1]) + f" {EXPECT}\n", trusted=chain[0]),
    ]


def _marked(spellings: list, marks_use: bool) -> list:
    """Fill each `{mark}`: a `use` line is marked when it must fire itself."""
    mark = EXPECT if marks_use else ""
    return [
        dataclasses.replace(spelling, top=spelling.top.replace("{mark}", mark).replace(" \n", "\n"),
                            body=spelling.body.replace("{mark}", mark).replace(" \n", "\n"))
        for spelling in spellings
    ]


SPELLINGS = (
    # A denied free fn of the trusted host.
    [
        Spelling("name/method", "denied-name", f"let _ = state.live_workspace(); {EXPECT}\n"),
        Spelling("name/qualified", "denied-name", f"let _ = crate::path_gate::host::live_workspace(state); {EXPECT}\n"),
    ]
    + _marked(
        _forms(
            "name",
            "denied-name",
            "crate::path_gate::host::live_workspace",
            "current",
            "let _ = {}(state);",
            group="use crate::path_gate::host::{self, live_workspace};",
            reexport=(((GATE_MOD_RS, "pub(crate) use host::live_workspace as current_workspace;"),), "crate::path_gate::current_workspace"),
            chain=(
                (
                    (READ_RS, "pub(crate) use super::host::live_workspace as current;"),
                    (GATE_MOD_RS, "pub(crate) use read::current as current_workspace;"),
                ),
                "crate::path_gate::current_workspace",
            ),
        ),
        True,
    )
    # A writer inventory method.
    + [
        Spelling("inventory/method", "denied-name", f"let _ = state.workspace.trash_list(); {EXPECT}\n"),
        Spelling(
            "inventory/qualified",
            "denied-name",
            f"let _ = crate::state::TenantWorkspace::trash_list(&state.workspace); {EXPECT}\n",
        ),
    ]
    # A denied field.
    + [Spelling("field/access", "denied-field", f"let _ = &state.workspace_root; {EXPECT}\n")]
    # A type denied as an identifier.
    + [Spelling("type/qualified", "denied-type", f"let _ = crate::path_gate::host::Indexer::spawn(); {EXPECT}\n")]
    + _marked(
        _forms(
            "type",
            "denied-type",
            "crate::path_gate::host::Indexer",
            "Spawner",
            "let _ = {}::spawn();",
            group="use crate::path_gate::host::{host, Indexer};",
            reexport=(((GATE_MOD_RS, "pub(crate) use host::Indexer as Spawner;"),), "crate::path_gate::Spawner"),
            chain=(
                (
                    (READ_RS, "pub(crate) use super::host::Indexer as Spawner;"),
                    (GATE_MOD_RS, "pub(crate) use read::Spawner as GateSpawner;"),
                ),
                "crate::path_gate::GateSpawner",
            ),
        ),
        True,
    )
    # The workspace type, denied by resolved path only.
    + [Spelling("workspace/qualified", "denied-type", f"let _held: Option<&chan_workspace::Workspace> = None; {EXPECT}\n")]
    + _marked(
        _forms(
            "workspace",
            "denied-type",
            "chan_workspace::Workspace",
            "Tenant",
            "let _held: Option<&{}> = None;",
            group="use chan_workspace::{MiniWorkspace, Workspace};",
            reexport=(((GATE_MOD_RS, "pub(crate) use chan_workspace::Workspace as GateWorkspace;"),), "crate::path_gate::GateWorkspace"),
            # Through the host's own `pub use chan_workspace::Workspace`.
            chain=(((GATE_MOD_RS, "pub(crate) use host::Workspace as GateWorkspace;"),), "crate::path_gate::GateWorkspace"),
        ),
        True,
    )
    # A filesystem write.
    + [
        Spelling("fs/qualified", "denied-path", f'let _ = std::fs::write("a.md", b"x"); {EXPECT}\n'),
        Spelling("fs/module-alias", "denied-path", f'let _ = tfs::write("a.md", b"x"); {EXPECT}\n', top="use tokio::fs as tfs;\n"),
        Spelling(
            "fs/group-self",
            "denied-path",
            f'let _ = fs::write("a.md", b"x"); {EXPECT}\n',
            top=f"use std::fs::{{self, write}}; {EXPECT}\n",
        ),
    ]
    + _marked(
        _forms(
            "fs",
            "denied-path",
            "std::fs::write",
            "put",
            'let _ = {}("a.md", b"x");',
            group="use std::fs::{self, write};",
            reexport=(((GATE_MOD_RS, "pub(crate) use std::fs::write as write_file;"),), "crate::path_gate::write_file"),
            chain=(
                (
                    (READ_RS, "pub(crate) use std::fs::write as write_file;"),
                    (GATE_MOD_RS, "pub(crate) use read::write_file as publish_file;"),
                ),
                "crate::path_gate::publish_file",
            ),
        ),
        True,
    )
    # A denied constructor: the imports alone name nothing denied.
    + [Spelling("constructor/qualified", "denied-constructor", f"let _ = chan_workspace::Library::open(); {EXPECT}\n")]
    + _marked(
        _forms(
            "constructor",
            "denied-constructor",
            "chan_workspace::Library",
            "Lib",
            "let _ = {}::open_at(path);",
            group="use chan_workspace::{Library, MiniWorkspace};",
            reexport=(((GATE_MOD_RS, "pub(crate) use chan_workspace::Library as GateLibrary;"),), "crate::path_gate::GateLibrary"),
            chain=(
                (
                    (READ_RS, "pub(crate) use chan_workspace::Library as Lib;"),
                    (GATE_MOD_RS, "pub(crate) use read::Lib as GateLibrary;"),
                ),
                "crate::path_gate::GateLibrary",
            ),
        ),
        False,
    )
    # A denied method.
    + [Spelling("method/call", "denied-method", f'let _ = tmp.persist("a.md"); {EXPECT}\n')]
)


class NameRuleCase(unittest.TestCase):
    def setUp(self) -> None:
        patcher = mock.patch.object(walk, "run_oracle", cached_run_oracle)
        patcher.start()
        self.addCleanup(patcher.stop)

    def assertSeed(self, expected: set, result: walk.WalkResult, rule: str, also: frozenset = frozenset()) -> None:
        """The walk fails with `rule` at every marked line, and with nothing
        else: no other rule (beyond `also`) and no unmarked line."""
        rendered = "\n".join(finding.render() for finding in result.findings) or "(no findings)"
        self.assertEqual(result.oracle_errors, [])
        self.assertTrue(expected, "the seed marks no line")
        self.assertEqual({(finding.file, finding.line) for finding in result.findings}, expected, rendered)
        self.assertEqual({finding.rule for finding in result.findings} - {rule} - set(also), set(), rendered)
        for rel, line in sorted(expected):
            self.assertTrue(
                any(finding.rule == rule and (finding.file, finding.line) == (rel, line) for finding in result.findings),
                f"no {rule} at {rel}:{line}:\n{rendered}",
            )

    def assertPasses(self, result: walk.WalkResult) -> None:
        self.assertEqual(result.oracle_errors, [])
        self.assertEqual([finding.render() for finding in result.findings], [])


def resolver_of(modules: dict) -> walk.NameResolver:
    """A resolver over in-memory modules, keyed by module path."""
    sources = []
    for module, text in modules.items():
        source = walk.SourceFile(module.replace("::", "/") + ".rs", Path(module))
        source.tokens, source.trees, source.inner_attrs, source.items = walk.parse_file_text(text)
        source.parsed = True
        source.module_paths = {module}
        sources.append(source)
    return walk.NameResolver(sources)


def paths_of(resolutions: list) -> list:
    return sorted("::".join(resolution.path) for resolution in resolutions)


class NameResolutionTests(unittest.TestCase):
    def test_alias_group_self_and_nested_groups(self) -> None:
        resolver = resolver_of({"crate": "use std::{fs::{self, write as put}, io};\nuse ::tokio::fs as tfs;\n"})
        self.assertEqual(paths_of(resolver.resolve(("put",), "crate")), ["std::fs::write"])
        self.assertEqual(paths_of(resolver.resolve(("fs", "write"), "crate")), ["std::fs::write"])
        self.assertEqual(paths_of(resolver.resolve(("io",), "crate")), ["std::io"])
        self.assertEqual(paths_of(resolver.resolve(("tfs", "write"), "crate")), ["tokio::fs::write"])
        found = resolver.resolve(("put",), "crate")[0]
        self.assertTrue(found.imported)
        self.assertEqual([link.text for link in found.chain], ["use std::fs::write as put"])

    def test_unbound_names_are_extern_roots_and_not_imported(self) -> None:
        resolver = resolver_of({"crate": "use std::fs::write as _;\n"})
        found = resolver.resolve(("write",), "crate")
        self.assertEqual(paths_of(found), ["write"])
        self.assertFalse(found[0].imported)
        self.assertEqual(paths_of(resolver.resolve(("std", "fs", "write"), "crate")), ["std::fs::write"])

    def test_crate_self_and_super_paths(self) -> None:
        resolver = resolver_of({
            "crate": "mod a;\n",
            "crate::a": "mod b;\nmod c;\n",
            "crate::a::c": "pub(crate) fn x() {}\n",
            "crate::a::b": "use super::c::x as y;\nuse self::z as w;\nfn z() {}\n",
        })
        self.assertEqual(paths_of(resolver.resolve(("y",), "crate::a::b")), ["crate::a::c::x"])
        self.assertEqual(paths_of(resolver.resolve(("w",), "crate::a::b")), ["crate::a::b::z"])
        self.assertEqual(paths_of(resolver.resolve(("crate", "a", "c", "x"), "crate::a::b")), ["crate::a::c::x"])
        self.assertEqual(paths_of(resolver.resolve(("super", "super", "super", "q"), "crate::a::b")), ["super::super::super::q"])

    def test_re_export_chain_is_followed_and_recorded(self) -> None:
        resolver = resolver_of({
            "crate": "mod gate;\nmod route;\n",
            "crate::gate": "mod host;\nmod read;\npub(crate) use read::current as current_workspace;\n",
            "crate::gate::read": "pub(crate) use super::host::live as current;\n",
            "crate::gate::host": "pub(crate) fn live() {}\n",
            "crate::route": "use crate::gate::current_workspace as cw;\n",
        })
        (found,) = resolver.resolve(("cw",), "crate::route")
        self.assertEqual("::".join(found.path), "crate::gate::host::live")
        self.assertEqual(
            [link.text for link in found.chain],
            [
                "use crate::gate::current_workspace as cw",
                "use read::current as current_workspace",
                "use super::host::live as current",
            ],
        )

    def test_import_cycle_terminates(self) -> None:
        resolver = resolver_of({
            "crate": "mod a;\nmod b;\n",
            "crate::a": "pub use super::b::x;\n",
            "crate::b": "pub use super::a::x;\n",
        })
        found = resolver.resolve(("crate", "a", "x"), "crate")
        self.assertTrue(found)
        self.assertTrue(all(resolution.path[-1] == "x" for resolution in found))

    def test_crate_glob_resolves_only_names_its_target_holds(self) -> None:
        resolver = resolver_of({
            "crate": "mod m;\nmod n;\n",
            "crate::m": "pub(crate) fn f() {}\npub(crate) use std::fs::write;\n",
            "crate::n": "use super::m::*;\nenum E {\n    A,\n}\nuse E::*;\n",
        })
        self.assertEqual(paths_of(r for r in resolver.resolve(("f",), "crate::n") if r.imported), ["crate::m::f"])
        self.assertEqual(paths_of(r for r in resolver.resolve(("write",), "crate::n") if r.imported), ["std::fs::write"])
        self.assertEqual(paths_of(r for r in resolver.resolve(("A",), "crate::n") if r.imported), ["crate::n::E::A"])
        self.assertEqual([r for r in resolver.resolve(("g",), "crate::n") if r.imported], [])

    def test_extern_glob_adds_a_candidate(self) -> None:
        resolver = resolver_of({"crate": "use std::os::unix::fs::*;\n"})
        self.assertEqual(paths_of(resolver.resolve(("symlink",), "crate")), ["std::os::unix::fs::symlink", "symlink"])

    def test_block_scope_shadows_the_module(self) -> None:
        resolver = resolver_of({"crate": "use std::io::stdout as put;\n"})
        block = walk.Scope()
        leaves = walk.parse_file_text("use std::fs::write as put;\n")[3][0].use_leaves
        walk.bind_leaves(block, leaves, "x.rs", "crate", (block,))
        self.assertEqual(paths_of(resolver.resolve(("put",), "crate", (block,))), ["std::fs::write"])
        self.assertEqual(paths_of(resolver.resolve(("put",), "crate")), ["std::io::stdout"])

    def test_extern_crate_rename_and_type_alias(self) -> None:
        resolver = resolver_of({"crate": "extern crate std as stdlib;\ntype Opts = std::fs::OpenOptions;\n"})
        self.assertEqual(paths_of(resolver.resolve(("stdlib", "fs", "write"), "crate")), ["std::fs::write"])
        self.assertEqual(paths_of(resolver.resolve(("Opts", "new"), "crate")), ["std::fs::OpenOptions::new"])


class NameRuleSpellingTests(NameRuleCase):
    def test_every_spelling_in_every_context_fails(self) -> None:
        count = 0
        for spelling in SPELLINGS:
            for context in CONTEXTS:
                with self.subTest(spelling=spelling.name, context=context):
                    count += 1
                    expected, result = run_seed(spelling.edits(context))
                    self.assertSeed(expected, result, spelling.rule)
        self.assertEqual(count, len(SPELLINGS) * len(CONTEXTS))

    def test_spellings_cover_each_rule_and_import_form(self) -> None:
        names = {spelling.name for spelling in SPELLINGS}
        self.assertEqual(len(names), len(SPELLINGS))
        for subject in ("name", "type", "workspace", "fs", "constructor"):
            for form in ("qualified", "use-as", "group", "block-use", "re-export", "re-export-chain"):
                self.assertIn(f"{subject}/{form}", names)
        for name in ("name/method", "inventory/method", "inventory/qualified", "field/access", "method/call"):
            self.assertIn(name, names)

    def test_a_finding_names_the_chain_it_resolved_through(self) -> None:
        spelling = next(spelling for spelling in SPELLINGS if spelling.name == "fs/re-export-chain")
        _expected, result = run_seed(spelling.edits("plain"))
        (finding,) = result.findings
        self.assertIn("resolves to `std::fs::write`", finding.message)
        self.assertIn("use read::write_file as publish_file", finding.message)
        self.assertIn("use std::fs::write as write_file", finding.message)
        self.assertIn(READ_RS, finding.message)


def _member_seeds() -> list:
    """One seed per entry of every name table, in its plainest spelling:
    (label, rule, other rules allowed, edits)."""
    policy = walk.DEFAULT_POLICY
    tables = walk.name_tables(policy)
    seeds = []
    for name in policy.denied_names:
        seeds.append((f"name {name}", "denied-name", (), [Edit(FILES_RS, f"let _ = crate::path_gate::host::{name}(state); {EXPECT}\n", fn="api_files")]))
    for name, klass in sorted(policy.inventory.items()):
        if klass != "reads":
            seeds.append((f"inventory {name}", "denied-name", (), [Edit(FILES_RS, f"let _ = state.workspace.{name}(); {EXPECT}\n", fn="api_files")]))
    for name in policy.denied_fields:
        seeds.append((f"field {name}", "denied-field", (), [Edit(FILES_RS, f"let _ = &state.{name}; {EXPECT}\n", fn="api_files")]))
    for name in policy.denied_types:
        seeds.append((f"type {name}", "denied-type", (), [Edit(FILES_RS, f"let _held: Option<&{name}> = None; {EXPECT}\n", fn="api_files")]))
    for path in policy.denied_type_paths:
        seeds.append((f"type path {path}", "denied-type", (), [Edit(FILES_RS, f"let _held: Option<&{path}> = None; {EXPECT}\n", fn="api_files")]))
    for path in policy.denied_paths:
        last = path.rsplit("::", 1)[1]
        also = ("denied-name",) if last in tables.names else ()
        seeds.append((f"path {path}", "denied-path", also, [Edit(FILES_RS, f"let _ = {path}; {EXPECT}\n", fn="api_files")]))
    for pattern in policy.denied_constructors:
        call = pattern.replace("*", "existing")
        seeds.append((f"constructor {pattern}", "denied-constructor", (), [Edit(FILES_RS, f"let _ = chan_workspace::{call}(); {EXPECT}\n", fn="api_files")]))
    for name in policy.denied_methods:
        seeds.append((f"method {name}", "denied-method", (), [Edit(FILES_RS, f"let _ = tmp.{name}(); {EXPECT}\n", fn="api_files")]))
    for prefix in policy.denied_globs:
        seeds.append((f"glob {prefix}", "denied-glob", (), [Edit(FILES_RS, f"use {prefix}::*; {EXPECT}\n")]))
    return seeds


GATE_FORMS = {
    "field": Edit(FILES_RS, "struct Held {\n    ticket: Option<{}>, // expect\n}\n", at_end=True),
    "static": Edit(FILES_RS, "static HELD: std::sync::Mutex<Option<{}>> = std::sync::Mutex::new(None); // expect\n", at_end=True),
    "const": Edit(FILES_RS, "const HELD: Option<{}> = None; // expect\n", at_end=True),
    "collection element": Edit(FILES_RS, "let _held: Vec<{}> = Vec::new(); // expect\n", fn="api_files"),
}
# More places a gate type is stored, for one gate type.
GATE_SHAPES = {
    "tuple struct field": Edit(FILES_RS, "struct Held(GateTicket); // expect\n", at_end=True),
    "union field": Edit(FILES_RS, "union Held {\n    ticket: std::mem::ManuallyDrop<GateTicket>, // expect\n}\n", at_end=True),
    "enum tuple variant": Edit(FILES_RS, "enum Held {\n    Ticket(GateTicket), // expect\n}\n", at_end=True),
    "enum struct variant": Edit(FILES_RS, "enum Held {\n    Ticket { ticket: GateTicket }, // expect\n}\n", at_end=True),
    "associated const": Edit(FILES_RS, "struct Holder;\n\nimpl Holder {\n    const HELD: Option<GateTicket> = None; // expect\n}\n", at_end=True),
    "thread_local static": Edit(
        FILES_RS,
        "thread_local! {\n    static HELD: std::cell::RefCell<Option<GateTicket>> = const { std::cell::RefCell::new(None) }; // expect\n}\n",
        at_end=True,
    ),
    "lazy_static static ref": Edit(
        FILES_RS,
        "lazy_static::lazy_static! {\n    static ref HELD: std::sync::Mutex<Option<GateTicket>> = std::sync::Mutex::new(None); // expect\n}\n",
        at_end=True,
    ),
    "struct inside a body": Edit(FILES_RS, "struct Held {\n    ticket: GateTicket, // expect\n}\n", fn="api_files"),
    "nested collection": Edit(FILES_RS, "let _held: Vec<Option<Box<GateTicket>>> = Vec::new(); // expect\n", fn="api_files"),
    "map value": Edit(FILES_RS, "let _held: std::collections::HashMap<String, GateTicket> = todo!(); // expect\n", fn="api_files"),
    "map key": Edit(FILES_RS, "let _held: BTreeMap<GateTicket, u8> = todo!(); // expect\n", fn="api_files"),
    "array": Edit(FILES_RS, "let _held: [GateTicket; 2] = todo!(); // expect\n", fn="api_files"),
    "slice parameter": Edit(FILES_RS, "fn hold(_tickets: &[GateTicket]) {} // expect\n", at_end=True),
    "turbofish": Edit(FILES_RS, "let _held = Vec::<GateTicket>::new(); // expect\n", fn="api_files"),
    "return type": Edit(FILES_RS, "fn hold() -> Vec<GateTicket> { // expect\n    Vec::new()\n}\n", at_end=True),
    "vec! literal": Edit(FILES_RS, "let _held = vec![GateTicket::default()]; // expect\n", fn="api_files"),
}
GATE_SHAPES.update(
    {
        f"{name} element": Edit(FILES_RS, f"let _held: {name}<GateTicket> = todo!(); // expect\n", fn="api_files")
        for name in ("VecDeque", "HashSet", "BTreeSet", "BinaryHeap", "LinkedList", "SmallVec")
    }
)


class NameRuleSeedTests(NameRuleCase):
    def test_every_table_entry_fails_in_its_plainest_spelling(self) -> None:
        seeds = _member_seeds()
        policy = walk.DEFAULT_POLICY
        non_reads = sum(1 for klass in policy.inventory.values() if klass != "reads")
        self.assertEqual(
            len(seeds),
            len(policy.denied_names) + non_reads + len(policy.denied_fields) + len(policy.denied_types)
            + len(policy.denied_type_paths) + len(policy.denied_paths) + len(policy.denied_constructors)
            + len(policy.denied_methods) + len(policy.denied_globs),
        )
        for label, rule, also, edits in seeds:
            with self.subTest(entry=label):
                expected, result = run_seed(edits)
                self.assertSeed(expected, result, rule, frozenset(also))

    def test_denied_globs(self) -> None:
        for path in ("std::fs", "tokio::fs", "chan_workspace", "chan_workspace::fs_ops", "crate::path_gate", "crate::path_gate::host"):
            with self.subTest(glob=path):
                expected, result = run_seed([Edit(FILES_RS, f"use {path}::*; {EXPECT}\n")])
                self.assertSeed(expected, result, "denied-glob")

    def test_glob_through_an_alias_is_denied(self) -> None:
        expected, result = run_seed([Edit(FILES_RS, f"use std::fs as filesystem;\nuse filesystem::*; {EXPECT}\n")])
        self.assertSeed(expected, result, "denied-glob")

    def test_forbidden_call_in_a_walked_tests_named_module(self) -> None:
        expected, result = run_seed([Edit(UPLOAD_TESTS_RS, f"let _ = crate::path_gate::host::live_workspace(state); {EXPECT}\n", fn="helper")])
        self.assertSeed(expected, result, "denied-name")

    def test_file_create_new_and_options_from_std_and_tokio(self) -> None:
        count = 0
        for root in ("std::fs", "tokio::fs"):
            for name, args in (("create_new", '"a.md"'), ("options", "")):
                spellings = {
                    "call": [Edit(FILES_RS, f"let _ = {root}::File::{name}({args}); {EXPECT}\n", fn="api_files")],
                    "qualified path": [Edit(FILES_RS, f"let _open = {root}::File::{name}; {EXPECT}\n", fn="api_files")],
                    "use import": [
                        Edit(FILES_RS, f"use {root}::File;\n"),
                        Edit(FILES_RS, f"let _ = File::{name}({args}); {EXPECT}\n", fn="api_files"),
                    ],
                }
                for spelling, edits in spellings.items():
                    with self.subTest(root=root, fn=name, spelling=spelling):
                        count += 1
                        expected, result = run_seed(edits)
                        self.assertSeed(expected, result, "denied-path")
        self.assertEqual(count, 12)

    def test_trash_list_on_a_workspace_receiver_in_a_route(self) -> None:
        expected, result = run_seed([Edit(DRAFTS_RS, f"let _ = state.workspace.trash_list(); {EXPECT}\n", fn="promote")])
        self.assertSeed(expected, result, "denied-name")

    def test_permission_link_tempfile_and_directory_builder_writes(self) -> None:
        seeds = {
            "std set_permissions": ("denied-path", 'let _ = std::fs::set_permissions("a.md", perms);'),
            "tokio set_permissions": ("denied-path", 'let _ = tokio::fs::set_permissions("a.md", perms);'),
            "file set_permissions": ("denied-method", "let _ = file.set_permissions(perms);"),
            "unix symlink": ("denied-path", 'let _ = std::os::unix::fs::symlink("a", "b");'),
            "tokio symlink": ("denied-path", 'let _ = tokio::fs::symlink("a", "b");'),
            "soft_link": ("denied-path", 'let _ = std::fs::soft_link("a", "b");'),
            "NamedTempFile::new_in": ("denied-path", "let _ = tempfile::NamedTempFile::new_in(dir);"),
            "tempdir_in": ("denied-path", "let _ = tempfile::tempdir_in(dir);"),
            "DirBuilder create": ("denied-path", "let _ = std::fs::DirBuilder::new().recursive(true).create(dir);"),
        }
        for label, (rule, statement) in seeds.items():
            with self.subTest(seed=label):
                expected, result = run_seed([Edit(FILES_RS, f"{statement} {EXPECT}\n", fn="api_files")])
                self.assertSeed(expected, result, rule)

    def test_each_gate_type_stored_as_a_field_static_const_and_element(self) -> None:
        count = 0
        for gate in walk.DEFAULT_POLICY.gate_types:
            for form, edit in GATE_FORMS.items():
                with self.subTest(gate=gate, form=form):
                    count += 1
                    expected, result = run_seed([dataclasses.replace(edit, text=edit.text.replace("{}", gate))])
                    self.assertSeed(expected, result, "stored-gate-type")
        self.assertEqual(count, 20)

    def test_gate_type_storage_shapes(self) -> None:
        for shape, edit in GATE_SHAPES.items():
            with self.subTest(shape=shape):
                expected, result = run_seed([edit])
                self.assertSeed(expected, result, "stored-gate-type")

    def test_crate_glob_fallback_reaches_a_re_export(self) -> None:
        expected, result = run_seed([
            Edit(ROUTES_RS, f"pub(crate) use crate::path_gate::host::live_workspace as current; {EXPECT}\n"),
            Edit(FILES_RS, "use super::*;\n"),
            Edit(FILES_RS, f"let _ = current(state); {EXPECT}\n", fn="api_files"),
        ])
        self.assertSeed(expected, result, "denied-name")
        self.assertEqual({finding.file for finding in result.findings}, {ROUTES_RS, FILES_RS})

    def test_extern_glob_fallback_reaches_a_denied_path(self) -> None:
        expected, result = run_seed([
            Edit(FILES_RS, "use std::os::unix::fs::*;\n"),
            Edit(FILES_RS, f'let _ = symlink("a", "b"); {EXPECT}\n', fn="api_files"),
        ])
        self.assertSeed(expected, result, "denied-path")

    def test_type_alias_of_a_denied_path(self) -> None:
        expected, result = run_seed([
            Edit(FILES_RS, f"type Opener = std::fs::File;\ntype Options = std::fs::OpenOptions; {EXPECT}\n"),
            Edit(FILES_RS, f'let _ = Opener::create("a.md"); {EXPECT}\nlet _ = Options::new(); {EXPECT}\n', fn="api_files"),
        ])
        self.assertSeed(expected, result, "denied-path")

    def test_dollar_crate_paths_in_a_macro_body(self) -> None:
        expected, result = run_seed([
            Edit(
                FILES_RS,
                "macro_rules! current {\n    () => {{\n"
                f"        use $crate::path_gate::host::live_workspace as current; {EXPECT}\n"
                f"        let _ = $crate::path_gate::host::live_workspace(state); {EXPECT}\n"
                "    }};\n}\n",
                at_end=True,
            ),
        ])
        self.assertSeed(expected, result, "denied-name")

    def test_qualified_self_type_path(self) -> None:
        expected, result = run_seed([Edit(FILES_RS, f"let _ = <Holder as Sweep>::trash_list(&holder); {EXPECT}\n", fn="api_files")])
        self.assertSeed(expected, result, "denied-name")

    def test_type_inside_a_turbofish(self) -> None:
        expected, result = run_seed([Edit(FILES_RS, f"let _ = Vec::<Indexer>::new(); {EXPECT}\n", fn="api_files")])
        self.assertSeed(expected, result, "denied-type")

    def test_impl_header_and_trait_default_body(self) -> None:
        expected, result = run_seed([
            Edit(FILES_RS, f"struct Holder;\n\nimpl From<Indexer> for Holder {{ {EXPECT}\n    fn from(_: Indexer) -> Self {{ {EXPECT}\n        Holder\n    }}\n}}\n", at_end=True),
        ])
        self.assertSeed(expected, result, "denied-type")
        expected, result = run_seed([
            Edit(FILES_RS, f"trait Sweep {{\n    fn sweep(&self) {{\n        let _ = std::fs::remove_file(\"a\"); {EXPECT}\n    }}\n}}\n", at_end=True),
        ])
        self.assertSeed(expected, result, "denied-path")

    def test_inline_module_has_its_own_scope(self) -> None:
        expected, result = run_seed([
            Edit(
                FILES_RS,
                f"mod inner {{\n    use std::fs::write as put; {EXPECT}\n\n    pub(crate) fn store() {{\n"
                f'        let _ = put("a", b"x"); {EXPECT}\n    }}\n}}\n',
                at_end=True,
            ),
        ])
        self.assertSeed(expected, result, "denied-path")

    def test_statement_cfg_is_not_evaluated(self) -> None:
        expected, result = run_seed([Edit(FILES_RS, f'#[cfg(test)]\nlet _ = std::fs::write("a", b"x"); {EXPECT}\n', fn="api_files")])
        self.assertSeed(expected, result, "denied-path")

    def test_unreadable_body_use_is_a_finding(self) -> None:
        expected, result = run_seed([
            Edit(FILES_RS, f"macro_rules! imports {{\n    ($p:path) => {{\n        use $p; {EXPECT}\n    }};\n}}\n", at_end=True),
        ])
        self.assertSeed(expected, result, "name-scope")


PASSING_SEEDS = {
    "a read through the view": [Edit(FILES_RS, 'let _ = view.read_text("b.md");\n', fn="read_note")],
    "op_promote_draft on the tenant workspace": [Edit(DRAFTS_RS, "state.workspace.op_promote_draft();\n", fn="promote")],
    "op_import_contacts": [Edit(DRAFTS_RS, "op_import_contacts(state);\n", fn="import")],
    "every read-class name as a method": [
        Edit(FILES_RS, "".join(f"let _ = view.{name}();\n" for name, klass in sorted(FIXTURE_INVENTORY.items()) if klass == "reads"), fn="read_note")
    ],
    "the probe-only module": [
        Edit(PROBE_RS, 'let _ = state.workspace.trash_list();\nlet _ = std::fs::write("a", b"x");\nlet _ = &state.workspace_root;\n', fn="getter")
    ],
    "a cfg(all(test, unix)) module": [
        Edit(BACKSLASH_RS, 'let _ = crate::path_gate::host::live_workspace(state);\nlet _ = std::fs::write("a", b"x");\n', fn="names")
    ],
    "an inline cfg(test) module": [
        Edit(
            FILES_RS,
            "#[cfg(test)]\nmod tests {\n    use std::fs::*;\n\n    #[test]\n    fn writes() {\n"
            '        let _ = write("a", b"x");\n        let _ = crate::path_gate::host::Indexer::spawn();\n'
            "        let _held: Vec<crate::path_gate::GateTicket> = Vec::new();\n    }\n}\n",
            at_end=True,
        )
    ],
    "comments and literals": [
        Edit(
            FILES_RS,
            '/* outer /* inner std::fs::write("a", b"x") */ state.workspace_root */\n'
            'let _ = r##"live_workspace(state); Indexer::spawn(); use std::fs::*;"##;\n'
            "let _ = b\"trash_list\";\nlet _ = 'x';\n// std::fs::remove_file(\"a\"); GateTicket\n",
            fn="api_files",
        )
    ],
    "the trusted subtree": [
        Edit(HOST_RS, "let _ = std::fs::remove_file(dir);\nlet _ = Indexer::spawn();\nlet _ = &state.workspace_cell;\n", fn="publish"),
        Edit(HOST_RS, "use std::fs::*;\n"),
    ],
    "a borrowed gate ticket": [
        Edit(
            FILES_RS,
            "fn borrow(ticket: &GateTicket) -> Option<&GateTicket> {\n    let held: Option<&GateTicket> = Some(ticket);\n    held\n}\n",
            at_end=True,
        )
    ],
    "a local helper named like a writer": [
        Edit(FILES_RS, "fn trash_list() -> u8 {\n    0\n}\n", at_end=True),
        Edit(FILES_RS, "let _ = trash_list();\n", fn="api_files"),
    ],
    "a local type named Workspace": [Edit(FILES_RS, "struct Workspace;\n\nfn local() -> Option<Workspace> {\n    None\n}\n", at_end=True)],
    "a precise-capture bound": [
        Edit(FILES_RS, "fn capture<'a>(value: &'a u8) -> impl Sized + use<'a> {\n    value\n}\n", at_end=True)
    ],
    "a glob over another module": [
        Edit(FILES_RS, "use std::collections::*;\n"),
        Edit(FILES_RS, "fn trash_list() -> u8 {\n    0\n}\n", at_end=True),
        Edit(FILES_RS, "let _ = HashMap::<u8, u8>::new();\nlet _ = trash_list();\n", fn="api_files"),
    ],
}


class NameRulePassingTests(NameRuleCase):
    def test_green_control(self) -> None:
        result = run_seed([])[1]
        self.assertPasses(result)
        self.assertEqual({source.rel: source.klass for source in result.sources.values()}, FIXTURE_CLASSES)

    def test_passing_seeds(self) -> None:
        for label, edits in PASSING_SEEDS.items():
            with self.subTest(seed=label):
                expected, result = run_seed(edits)
                self.assertEqual(expected, set())
                self.assertPasses(result)

    def test_collision_names_leave_the_outright_denial(self) -> None:
        policy = dataclasses.replace(FIXTURE_POLICY, collision_names=["trash_list"])
        _expected, result = run_seed([Edit(FILES_RS, "let _ = state.workspace.trash_list();\n", fn="api_files")], policy)
        self.assertPasses(result)

    def test_name_rules_run_only_in_the_full_walk(self) -> None:
        tree = FixtureTree()
        self.addCleanup(tree.cleanup)
        tree.inject(FILES_RS, 'let _ = std::fs::write("a", b"x");\n', fn="api_files")
        for mode in (walk.MODE_STRUCTURE, walk.MODE_INVENTORY):
            with self.subTest(mode=mode):
                self.assertPasses(tree.walk(mode))
        self.assertEqual({finding.rule for finding in tree.walk(walk.MODE_FULL).findings}, {"denied-path"})


if __name__ == "__main__":
    unittest.main()
