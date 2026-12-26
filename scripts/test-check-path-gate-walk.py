#!/usr/bin/env python3
"""Exercise check-path-gate-walk.py: its lexer, item parser, rustfmt syntax
oracle, cfg evaluator, module reachability, file classes and writer
inventory.

The structural cases build a small fixture repository in a temporary
directory (a server crate with a crate root, `routes/mod.rs` and its
probe-only declaration, a `path_gate/` subtree, walked and test-only
modules, and a workspace crate with two `impl Workspace` blocks), break it
one way, and expect the finding that names the break. Every oracle case
runs the real `rustfmt` of the pinned toolchain: each fixture carries a copy
of this repository's rust-toolchain.toml. The last cases read this
repository's own tree.

CHECK_PATH_GATE_WALK names the checker file to load (default: the sibling
script), so a modified copy can run against these cases.
"""

from __future__ import annotations

import dataclasses
import importlib.util
import json
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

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

FIXTURE = {
    f"{SERVER}/lib.rs": """\
//! Fixture crate root.
#![forbid(unsafe_code)]

mod embed_seed;
mod path_gate;
pub(crate) mod routes;
mod state;
mod upload_tests;
#[cfg(test)]
mod only_tests;

pub fn serve() {}
""",
    f"{SERVER}/path_gate/mod.rs": "mod host;\npub(crate) mod read;\n",
    f"{SERVER}/path_gate/host.rs": "pub(crate) fn host() {}\n",
    f"{SERVER}/path_gate/read.rs": "pub(crate) fn read() {}\n",
    f"{SERVER}/routes/mod.rs": f"""\
mod files;
#[cfg(all(test, unix))]
mod backslash_name_tests;
{PROBE_CFG}
mod gate_probe;
""",
    f"{SERVER}/routes/files.rs": "pub(crate) async fn api_files() -> u8 {\n    0\n}\n",
    f"{SERVER}/routes/backslash_name_tests.rs": "#[test]\nfn names() {}\n",
    f"{SERVER}/routes/gate_probe.rs": """\
#![allow(dead_code)]

#[cfg(chan_gate_probe = "read")]
fn read(state: &crate::state::AppState) {
    let _ = &state.name; // gate-probe: read
}
""",
    f"{SERVER}/state.rs": """\
pub(crate) struct AppState {
    pub(crate) name: String,
}

impl AppState {
    pub(crate) fn op_promote_draft(&self) {}
}
""",
    f"{SERVER}/upload_tests.rs": "pub(crate) fn helper() {}\n",
    f"{SERVER}/only_tests.rs": "#[test]\nfn only() {}\n",
    f"{SERVER}/embed_seed.rs": '#![cfg(feature = "embed-model")]\n\npub(crate) fn seed() {}\n',
    f"{WORKSPACE}/lib.rs": "mod workspace;\nmod workspace_search;\n\npub use workspace::Workspace;\n",
    f"{WORKSPACE}/workspace.rs": """\
use std::path::{Path, PathBuf};

pub struct Workspace {
    root: PathBuf,
}

impl Workspace {
    pub fn write_text(&self, _rel: &str, _text: &str) {}

    pub fn read_text(&self, _rel: &str) -> String {
        String::new()
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub(crate) fn open() {}

    fn private(&self) {}
}

impl Default for Workspace {
    fn default() -> Self {
        Self { root: PathBuf::new() }
    }
}
""",
    f"{WORKSPACE}/workspace_search.rs": """\
use crate::workspace::Workspace;

impl Workspace {
    pub fn search(&self) {}
}
""",
}
FIXTURE_INVENTORY = {"write_text": "content", "read_text": "reads", "root": "raw-paths", "search": "reads"}
FIXTURE_POLICY = dataclasses.replace(walk.DEFAULT_POLICY, inventory=dict(FIXTURE_INVENTORY))


def line_of(text: str, needle: str) -> int:
    """The 1-based line of the first line holding `needle`."""
    for number, line in enumerate(text.splitlines(), 1):
        if needle in line:
            return number
    raise AssertionError(f"{needle!r} not in text")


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
        self.assertEqual(len(enumerated), 12)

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
        self.assertEqual(classes, {
            f"{SERVER}/lib.rs": walk.CLASS_WALKED,
            f"{SERVER}/embed_seed.rs": walk.CLASS_WALKED,
            f"{SERVER}/path_gate/mod.rs": walk.CLASS_TRUSTED,
            f"{SERVER}/path_gate/host.rs": walk.CLASS_TRUSTED,
            f"{SERVER}/path_gate/read.rs": walk.CLASS_TRUSTED,
            f"{SERVER}/routes/mod.rs": walk.CLASS_WALKED,
            f"{SERVER}/routes/files.rs": walk.CLASS_WALKED,
            f"{SERVER}/routes/backslash_name_tests.rs": walk.CLASS_TEST,
            f"{SERVER}/routes/gate_probe.rs": walk.CLASS_PROBE,
            f"{SERVER}/state.rs": walk.CLASS_WALKED,
            f"{SERVER}/upload_tests.rs": walk.CLASS_WALKED,
            f"{SERVER}/only_tests.rs": walk.CLASS_TEST,
        })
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
        self.assertEqual(len(result.inventory), 4)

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
        policy = dataclasses.replace(FIXTURE_POLICY, inventory={**FIXTURE_INVENTORY, "promote_draft": "content"})
        self.tree.replace(f"{WORKSPACE}/workspace_search.rs", "    pub fn search(&self) {}\n", "    pub fn search(&self) {}\n    pub fn promote_draft(&self) {}\n")
        self.assertClean(self.tree.walk(walk.MODE_INVENTORY, policy))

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
        self.assertIn("PASS", result.stdout)
        self.assertIn("files: 12 enumerated", result.stderr)
        self.assertIn("walked 6, test-only 2, trusted 3, probe-only 1, unreached 0", result.stderr)
        self.assertIn("12 of 12 files fed", result.stderr)
        self.assertIn("inventory: 4 pub methods", result.stderr)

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
        result = self.cli("--check-inventory-only")
        self.assertEqual(result.returncode, 1)
        self.assertIn("inventory-stale", result.stderr)
        self.assertNotIn("unreached", result.stderr)

    def test_cli_exits_two_when_it_cannot_run(self) -> None:
        self.assertEqual(self.cli("--check-inventory-only", "--check-structure-only").returncode, 2)
        self.assertEqual(self.cli("--policy", self.policy_file({"bogus": 1})).returncode, 2)
        self.assertEqual(self.cli("--rustfmt", str(self.tree.root / "no-such-rustfmt"), "--check-structure-only").returncode, 2)
        self.tree.path(f"{SERVER}/lib.rs").unlink()
        self.assertEqual(self.cli("--check-structure-only").returncode, 2)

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


if __name__ == "__main__":
    unittest.main()
