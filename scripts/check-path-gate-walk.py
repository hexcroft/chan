#!/usr/bin/env python3
"""Walk the chan-server sources and check the path gate's structural and name
rules.

The walk reads every Rust file of the server crate without compiling it:

- A Rust token lexer and an item parser read each file. An unterminated
  literal or comment, an unknown character, an unbalanced delimiter, invalid
  item syntax or an item form the parser does not know is a finding: the
  walk fails closed rather than skip text it cannot read.
- Item bodies stay token trees, so the toolchain's `rustfmt` parses every
  file the walk enumerates as its own input: the file's bytes go to
  `rustfmt --edition 2021 --emit stdout` on stdin with no path argument, so
  no attribute can drop a child module from the parse and nothing is
  written. Exit 0 with a stderr that is exactly empty (not even a newline)
  passes and stdout is discarded, so a formatting difference never counts.
  Exit 1 with a parse diagnostic is a finding at the diagnostic's line and
  column. rustfmt exits 101 after the lexer's fatal diagnostics (E0748,
  E0758, E0762, E0763, E0765, E0766, E0767: an unterminated string, char,
  byte or block comment), so that status with one of those codes and no
  panic text is a finding too: rustfmt's parser rejected the input and
  located the error, as on exit 1, and nothing malfunctioned. Any
  other status, an exit 1 without a parse diagnostic, stderr on exit 0 or a
  missing rustfmt cannot be trusted and exits 2. The set of files fed must
  equal the set of files read; a file that cannot be read is its own
  finding and is not fed.
- `cfg` and `cfg_attr` predicates are evaluated over the production
  configurations: linux, macos and windows, each with no default features,
  with `embeddings` and with `embeddings` plus `embed-model`, with `test`
  false, `panic = "unwind"` and `chan_gate_probe` unset. `debug_assertions`
  is a profile, not a configuration: each configuration is evaluated under
  both profiles and reachability is the union (no `cfg` in the tree reads
  it today). An unknown key anywhere in a file, statements and `cfg!`
  included, is a finding, in every spelling rustc accepts and whether or
  not a traversal reaches the item: a raw `r#cfg`, `r#cfg_attr` or key, an
  attribute inside `unsafe(..)`, each attribute a `cfg_attr` yields at any
  depth, `cfg!` behind any path with `(..)`, `[..]` or `{..}`, and in
  walked files a `cfg!` renamed by an import. A path to either attribute
  (`core::cfg`) is not the built-in one and is a finding; a module whose
  `cfg` cannot be evaluated is taken as reached, so its file is still
  read.
- Reachability follows `mod` declarations from the crate root in two
  traversals, production and test (the same configurations with `test`
  true), honouring `cfg`, `cfg_attr` (which may produce `cfg` and `path`)
  and a file-head `#![cfg]`. Out-of-line modules resolve as rustc resolves
  them: `mod c;` in a crate root, a `mod.rs` or a `#[path]` file means
  `<dir>/c.rs` or `<dir>/c/mod.rs`, in any other `a/b.rs` it means
  `a/b/c.rs` or `a/b/c/mod.rs`; an inline `mod x` adds `x/`; `#[path]` is
  relative to the declaring file's directory, and inside an inline module
  to that module's directory (the file's directory, the file's own module
  name when it is not a `mod.rs`, then each inline module's name), while a
  `#[path]` on an inline module names that module's directory. Both
  candidates existing, or neither, is a finding, as is source the walk
  cannot follow inside a body, a macro invocation, a `macro_rules!` body or
  any item that is not a module: `mod name;`, a `#[path]` (also one a
  `cfg_attr` yields), a `mod` keyword that opens no inline module (a macro
  can splice it into `mod name;`) and `include!`, raw or behind any path;
  in walked files an `include!` renamed by an import is one too.
- Each file gets a class: probe-only when the one recognized probe-only
  declaration names it (`mod gate_probe;` in `routes/mod.rs` under exactly
  `#[cfg(any(chan_gate_probe = ".."))]` over the seven probe values);
  trusted when its module path is under `crate::path_gate`; walked when the
  production traversal reaches it; test-only when only the test traversal
  does. A file no traversal reaches, another module gated on
  `chan_gate_probe` and a near miss of the probe-only declaration are
  findings, as is a `use` or `mod` item anywhere in the probe-only file.
- The writer inventory: every bare `pub fn` at depth one of an inherent
  `impl Workspace` block in the workspace crate must be listed in the
  policy's inventory table with its class, every listed name must exist,
  and no `op_*` fn in a walked or trusted server file, free or of an impl
  or trait, may share a name with the inventory. `pub(crate)` and narrower
  are not part of the public surface and are not counted. A block counts
  wherever it sits: at module level, in an inline module, or nested in a
  fn body, a `const` or `static` initializer (`const _: () = { .. };`), a
  block or a macro's tokens; a nested block that cannot be parsed is a
  finding. A `use .. as` rename or a `type` alias of `Workspace` in the
  workspace crate is a finding, since an `impl` through it would not name
  `Workspace` and its methods would go uncounted.
- The name rules read every walked item: an item of a walked file compiled
  in at least one production configuration, after its own `cfg` and those
  of the modules around it (so `#[cfg(test)] mod tests` is not read, while
  `#[cfg(windows)]` and `#[cfg(unix)]` items are), under the production
  configurations it is compiled in. Each item's whole token stream is
  read: signature, body, every macro invocation's tokens and local
  `macro_rules!` bodies. A `use`, `type`, `extern crate` or inline `mod`
  item inside a body is an item too and is read under its own `cfg`; any
  other statement-level `cfg` is not evaluated, so every statement is read,
  which only widens the check. String, char and comment text is never a
  name. Trusted, test-only and probe-only files are not read, but their
  `use` items still resolve names.
- Name resolution: each module (file or inline `mod`) and each delimited
  group holding a `use`, `type`, `extern crate` or inline `mod` item (a
  block scope, covering the group and the groups inside it) binds names
  through its `use` leaves (groups, `self`, `super`, `crate`, `::`, `as`
  aliases; `as _` binds nothing), extern crate renames (`extern crate self
  as me` names the crate root) and type aliases of a path (generic arguments
  on either side dropped), and defines its own items. A `fn`, `const` or
  `static` lives in the value namespace only: it names a one-segment path
  but never the first segment of a longer one, so a `fn std` does not hide
  `std::fs`. A block-level `mod` is a module of its own whose `super` is the
  module around the block; the `type` items of an impl, a trait or an extern
  block bind nothing. Every binding and definition holds under the
  configurations its own `cfg` and those of its module or block leave it in,
  both traversals counted, and a path resolves separately in each
  configuration its site is read under: its first segment resolves in the
  innermost block, then the module, that binds or defines it in that
  configuration, else as an extern crate root, and the candidates of all
  those configurations are unioned. A crate-internal path descends child
  modules in the configurations they exist in and follows each module's
  bindings, `pub use` re-exports included, transitively and with a cycle
  guard. A glob adds a candidate for a name its scope does not bind (a crate
  module or enum only when it holds the name); a path may so have several
  candidates, and a rule fires when any candidate is denied. A finding
  through an import names the chain it resolved through.
- Qualified paths: `<T>::m` is the path `T::m` (the generic arguments and
  a leading reference of `T` dropped) and is checked as that path is;
  `<T as Trait>::m` dispatches through `Trait::m`, with `T` read as
  written; a self type that is no path (`[u8]`, `dyn Any`) leaves `m`
  without an owner. A `<..>` the checker cannot classify (nested
  qualification, a macro metavariable, a self type or trait it cannot
  read), and a `::` after a `>` that closes neither a qualified self type
  nor an `impl` or `for<'a>` parameter list, are findings
  (`qualified-path`); the latter is also read from the crate root.
- Denied in walked items, each from a policy table: a denied name (the
  policy's list plus every writer inventory name not classed `reads` and
  not a collision name) as a method call, as the last segment of a
  multi-segment path or `use` leaf, or as a one-segment call that resolves
  through an import (`denied-name`); a denied field as `.name` not followed
  by `(` or `::` (`denied-field`); a denied type as any identifier, and
  `chan_workspace::Workspace` by resolved path (`denied-type`); a
  filesystem write by resolved path, an entry covering the paths under it
  (`denied-path`); `Library::open*`, any `Library` fn whose name starts with
  `open` (`denied-constructor`); the methods `.persist`,
  `.persist_noclobber`, `.set_permissions` and the tempfile builder's
  `.tempfile_in`, `.tempdir_in` and `.make_in` (`denied-method`); a glob
  over `std::fs`, `tokio::fs`, `chan_workspace` or `crate::path_gate`
  (`denied-glob`); a gate type in a field of a struct, union or enum, in the
  type of a `static` or `const`, in a collection type's generic arguments at
  any depth or inside `[..]` (`stored-gate-type`), each type path there
  named as written or resolved in its own module and block (an import, a
  re-export, a type alias, whose whole aliased type is read through), and a
  collection likewise; and a body `use`, `type`, `extern crate` or `mod`
  item that cannot be read (`name-scope`).
- Each occurrence the pin tables govern is keyed by the innermost named fn
  around it, spelled `Type::fn` inside an impl (`impl Trait for Type`
  included) or a trait and `fn` otherwise; closures are transparent and a
  fn declared inside a body is its own fn. Text in an entry (a receiver, a
  call, a destination) is the expression's tokens joined without
  whitespace; a call is the path as written or `.name` for a method.
- Collision rule: the collision names are the inventory names not classed
  `reads` that the checked-in method list holds (names other types have,
  each with a note of one). They leave the outright denial, and each
  method call must match a collision site (file, fn, receiver, name,
  output) or fail (`collision-site`). In path form (a path, a qualified
  path, a `use` leaf or a one-segment path through an import, its last
  segment a collision name as written or as resolved) one passes when each
  meaning is a listed external path (`collision_paths`, such as
  `HashMap::remove`) or is denied by another rule (a denied path, whose
  output exceptions govern it, or a denied type such as
  `chan_workspace::Workspace`), or when it is a call whose first argument,
  without a leading `&`, matches a collision site as the receiver; trait
  dispatch and a self type that is no path always need the site; anything
  else fails (`collision-path`). A collision call fails whether listed or
  not when its receiver's root is a parameter whose type, or a `let`,
  `if let`, `while let`, `let .. else` or `match` binding whose
  initializer, holds anything the name rules deny, followed through
  further bindings (`collision-receiver`).
- Output exceptions: a write the name rules deny (`denied-path`,
  `denied-method`) passes when an exception (file, fn, call, destination,
  output, and for a two-operand write its source) lists its occurrence;
  the destination is a call's first argument, a method's receiver, a
  two-operand write's output (the second argument of a rename, copy, link
  or persist called by path, whose first is the source; the argument of a
  `.persist(..)`, `.persist_noclobber(..)` or a tempfile builder's
  `.tempfile_in(..)`, whose receiver is the source), or for `OpenOptions`,
  `File::options` and `DirBuilder` the argument of the chain's
  `.open(..)` or `.create(..)`, also through a `let` that stores the
  builder and through each local
  bound to exactly that name, `&name` or `&mut name`, transitively
  (several such calls are joined with `;`). A stored builder used any
  other way than such a rebinding, a chain reaching the terminal call or
  an option chain that is a statement of its own (passed as an argument,
  returned, captured into a struct, bound to an option chain's result, or
  used inside a closure, which may take its destination as a parameter) is
  a finding where it escapes (`builder-escape`). An
  occurrence that is not a call (an import) has the empty destination.
  The same call on another destination keeps its finding.
- Path-taking wrappers: a pinned write (a matched exception or a matched
  wrapper call) whose destination names a path parameter of its fn, other
  than `self` (declared `&Path`, `PathBuf`, `&PathBuf`, `&WorkspacePaths`,
  `FilesystemUpload`, `&FilesystemUpload`, `impl AsRef<Path>` or a generic
  bounded by `AsRef<Path>`), directly or through those bindings followed
  transitively, makes the fn a wrapper.
  Parameter types and bounds are read where the fn is declared, so an
  import or type alias of a path type counts as one. A call of a wrapper is
  a path call whose callee resolves to it, however it is spelled (a
  `use .. as` rename, a re-export, a parenthesized `(path)(..)`; `Self`
  read as the caller's impl type) or, for a method, a method call with its
  name and argument count, since receivers are not typed; its destination
  is the argument in the parameter's position, and it must match a
  wrapper-call entry (file, fn, call as written, destination)
  (`wrapper-call`). A path naming a wrapper without calling it (a fn value,
  an argument) is a finding (`wrapper-value`). The wrappers are the least
  fixed point from the pinned writes, which a listed wrapper or call never
  seeds, and must equal the wrapper table: a derived one missing is
  `wrapper-unlisted`, a listed one not derived is `wrapper-not-derived`
  (once per group of listed wrappers that wait on each other's
  derivation).
- A pin table entry that matches no occurrence is stale
  (`collision-stale`, `exception-stale`, `wrapper-call-stale`).

Usage:

  check-path-gate-walk.py [--root DIR] [--policy FILE] [--rustfmt CMD]
                          [--check-inventory-only | --check-structure-only]
                          [-v]

  --root DIR       repository root to walk (default: this script's repo)
  --policy FILE    JSON object overriding fields of the default policy
  --rustfmt CMD    rustfmt command (default `rustfmt`), run with the root as
                   its working directory when the root holds
                   rust-toolchain.toml, else this script's repository, so
                   the pinned toolchain parses fixture trees too;
                   RUSTUP_TOOLCHAIN is removed from its environment so the
                   toolchain file decides
  --check-structure-only   lexer, parser, rustfmt, cfg, reachability and
                   classes only
  --check-inventory-only   the writer inventory only (the server crate is
                   still parsed for its `op_*` names)
  -v               per-pass counts and timings on stderr

With neither flag the walk runs the structural checks, the writer
inventory and the name rules.

The policy file is one JSON object; each key replaces the default field of
the same name and any other key is refused:

  server_src, crate_root, workspace_src, trusted_module, probe_file,
  probe_parent_module, probe_module: strings (paths are
      repository-relative with `/`)
  target_oses: list of strings; feature_sets: list of lists of strings
  probe_values, denied_names, denied_fields, denied_types,
      denied_type_paths, denied_paths, denied_constructors, denied_methods,
      denied_globs, gate_types, collection_types, collision_names,
      collision_paths: lists of strings (paths spelled `a::b`,
      constructors `Type::name` or `Type::name*`)
  inventory: object mapping a method name to its class, one of content,
      sidecar, settings, derived, recovery, handles, raw-paths,
      maintenance, plans, reads
  collision_sites: list of {file, fn, receiver, name, output}
  output_exceptions: list of {file, fn, call, destination, output} and an
      optional source, the other operand of a two-operand write
  wrappers: list of {file, fn, parameter}
  wrapper_calls: list of {file, fn, call, destination}
      (an entry listed twice, or a site or exception with an empty output,
      is refused)

Exits 0 when everything passes, 1 with one line per finding otherwise, and 2
when it cannot run (bad arguments or policy, a missing crate root, rustfmt
missing or failing in a way that is not a parse diagnostic).
"""

from __future__ import annotations

import argparse
import concurrent.futures
import dataclasses
import gc
import itertools
import json
import os
import re
import shlex
import subprocess
import sys
import time
from dataclasses import dataclass, field
from pathlib import Path
from typing import Iterable, Iterator, Optional, Union

SCRIPT_ROOT = Path(__file__).resolve().parents[1]


# ---------------------------------------------------------------------------
# Findings
# ---------------------------------------------------------------------------


@dataclass(frozen=True)
class Finding:
    rule: str
    file: str
    line: int
    col: int
    message: str

    def sort_key(self) -> tuple[str, int, int, str, str]:
        return (self.file, self.line, self.col, self.rule, self.message)

    def render(self) -> str:
        return f"{self.file}:{self.line}:{self.col}: {self.rule}: {self.message}"


class CannotRun(Exception):
    """The walk cannot run: the exit-2 case."""


def print_findings(findings: Iterable[Finding], stream=None) -> None:
    out = stream if stream is not None else sys.stderr
    for finding in sorted(findings, key=Finding.sort_key):
        print(f"error: {finding.render()}", file=out)


# ---------------------------------------------------------------------------
# Lexer
# ---------------------------------------------------------------------------

IDENT = "ident"
RAW_IDENT = "raw_ident"
LIFETIME = "lifetime"
CHAR = "char"
BYTE = "byte"
STR = "str"
BYTE_STR = "byte_str"
C_STR = "c_str"
RAW_STR = "raw_str"
RAW_BYTE_STR = "raw_byte_str"
RAW_C_STR = "raw_c_str"
INT = "int"
FLOAT = "float"
PUNCT = "punct"
OPEN = "open"
CLOSE = "close"
DOC_OUTER = "doc_outer"
DOC_INNER = "doc_inner"

STRING_KINDS = frozenset({STR, BYTE_STR, C_STR, RAW_STR, RAW_BYTE_STR, RAW_C_STR})
LITERAL_KINDS = STRING_KINDS | {CHAR, BYTE, INT, FLOAT}


@dataclass(slots=True)
class Token:
    kind: str
    text: str
    line: int
    col: int
    offset: int


class LexError(Exception):
    def __init__(self, message: str, line: int, col: int) -> None:
        super().__init__(f"{line}:{col}: {message}")
        self.message = message
        self.line = line
        self.col = col


class DelimiterError(LexError):
    """Unbalanced or mismatched delimiters."""


# One alternation tried at every position. The literal forms with a prefix
# come before identifiers so `b"x"` is not read as `b` then a string, char
# literals come before lifetimes so `'a'` is a char, and each unterminated
# form has its own alternative so it fails by name instead of falling
# through to punctuation.
_LEXER = re.compile(
    r"""
    (?P<ws>[ \t\n\r\x0b\x0c\x85\u200e\u200f\u2028\u2029]+)
  | (?P<lc>//[^\n]*)
  | (?P<bc>/\*)
  | (?P<rawstr>(?:br|cr|r)(?P<hashes>\#*)"(?s:.*?)"(?P=hashes))
  | (?P<rawbad>(?:br|cr|r)\#*")
  | (?P<str>[bc]?"[^"\\]*(?:\\(?s:.)[^"\\]*)*")
  | (?P<strbad>[bc]?")
  | (?P<byte>b'(?:[^'\\\n\r\t]|\\(?:x[0-9a-fA-F]{2}|[^\n]))')
  | (?P<bytebad>b')
  | (?P<char>'(?:[^'\\\n\r\t]|\\(?:x[0-9a-fA-F]{2}|u\{[0-9a-fA-F_]*\}|[^\n]))')
  | (?P<lifetime>'(?:r\#)?[^\W\d]\w*)
  | (?P<charbad>')
  | (?P<rawident>r\#[^\W\d]\w*)
  | (?P<ident>[^\W\d]\w*)
  | (?P<num>(?:0b[0-9_]*|0o[0-9_]*|0x[0-9a-fA-F_]*|[0-9][0-9_]*)
        (?P<frac>\.(?![.]|[^\W\d])(?:[0-9][0-9_]*(?:[eE][+-]?[0-9_]*)?)?
               |[eE][+-]?[0-9_]*)?
        (?:[^\W\d]\w*)?)
  | (?P<punct>>>=|<<=|\.\.\.|\.\.=|::|->|=>|==|!=|<=|>=|&&|\|\||\+=|-=|\*=|/=
        |%=|\^=|&=|\|=|<<|>>|\.\.|[-+*/%^!&|=<>@.,;:\#$?~])
  | (?P<open>[(\[{])
  | (?P<close>[)\]}])
  | (?P<bad>(?s:.))
    """,
    re.VERBOSE,
)
_BLOCK_MARK = re.compile(r"/\*|\*/")
_UNTERMINATED = {
    "rawbad": "unterminated raw string",
    "strbad": "unterminated string",
    "bytebad": "unterminated byte literal",
    "charbad": "unterminated or invalid character literal",
}
_STRING_PREFIX = {"b": BYTE_STR, "c": C_STR}
_RAW_PREFIX = {"br": RAW_BYTE_STR, "cr": RAW_C_STR}


def _block_comment_end(text: str, start: int) -> int:
    """The offset just past the block comment opening at `start`, counting
    nested comments, or -1 when it never closes."""
    depth = 0
    pos = start
    while True:
        mark = _BLOCK_MARK.search(text, pos)
        if mark is None:
            return -1
        depth += 1 if mark.group() == "/*" else -1
        pos = mark.end()
        if depth == 0:
            return pos


def lex(text: str) -> list[Token]:
    """Every token of `text` except whitespace and plain comments; doc
    comments stay as tokens since they are attributes."""
    tokens: list[Token] = []
    append = tokens.append
    pos = 1 if text.startswith("\ufeff") else 0
    end_of_text = len(text)
    line = 1
    line_start = pos
    while pos < end_of_text:
        restart = -1
        for match in _LEXER.finditer(text, pos):
            kind = match.lastgroup
            start = match.start()
            if kind == "ws":
                value = match.group()
                newlines = value.count("\n")
                if newlines:
                    line += newlines
                    line_start = start + value.rfind("\n") + 1
                continue
            col = start - line_start + 1
            if kind == "ident":
                append(Token(IDENT, match.group(), line, col, start))
            elif kind == "punct":
                append(Token(PUNCT, match.group(), line, col, start))
            elif kind == "open":
                append(Token(OPEN, match.group(), line, col, start))
            elif kind == "close":
                append(Token(CLOSE, match.group(), line, col, start))
            elif kind == "lc":
                value = match.group()
                if value.startswith("///") and not value.startswith("////"):
                    append(Token(DOC_OUTER, value, line, col, start))
                elif value.startswith("//!"):
                    append(Token(DOC_INNER, value, line, col, start))
            elif kind == "num":
                value = match.group()
                if match.group("frac") is not None:
                    number_kind = FLOAT
                elif value[:2] in ("0x", "0b", "0o"):
                    number_kind = INT
                elif value.endswith(("f32", "f64")):
                    number_kind = FLOAT
                else:
                    number_kind = INT
                append(Token(number_kind, value, line, col, start))
            elif kind == "str" or kind == "rawstr":
                value = match.group()
                if kind == "str":
                    literal_kind = _STRING_PREFIX.get(value[0], STR)
                else:
                    literal_kind = _RAW_PREFIX.get(value[:2], RAW_STR)
                append(Token(literal_kind, value, line, col, start))
                newlines = value.count("\n")
                if newlines:
                    line += newlines
                    line_start = start + value.rfind("\n") + 1
            elif kind == "lifetime":
                append(Token(LIFETIME, match.group(), line, col, start))
            elif kind == "char":
                append(Token(CHAR, match.group(), line, col, start))
            elif kind == "byte":
                append(Token(BYTE, match.group(), line, col, start))
            elif kind == "rawident":
                append(Token(RAW_IDENT, match.group(), line, col, start))
            elif kind == "bc":
                close = _block_comment_end(text, start)
                if close < 0:
                    raise LexError("unterminated block comment", line, col)
                value = text[start:close]
                if value.startswith("/*!"):
                    append(Token(DOC_INNER, value, line, col, start))
                elif value.startswith("/**") and value[3:4] not in ("*", "/"):
                    append(Token(DOC_OUTER, value, line, col, start))
                newlines = value.count("\n")
                if newlines:
                    line += newlines
                    line_start = start + value.rfind("\n") + 1
                restart = close
                break
            elif kind in _UNTERMINATED:
                raise LexError(_UNTERMINATED[kind], line, col)
            else:
                raise LexError(f"unknown character {match.group()!r}", line, col)
        else:
            break
        pos = restart
    return tokens


def ident_name(token: Token) -> str:
    """An identifier's name, without the `r#` of a raw identifier."""
    return token.text[2:] if token.kind == RAW_IDENT else token.text


# ---------------------------------------------------------------------------
# Token trees
# ---------------------------------------------------------------------------

_CLOSER = {"(": ")", "[": "]", "{": "}"}


@dataclass(slots=True)
class Group:
    open: Token
    close: Token
    children: list

    @property
    def delim(self) -> str:
        return self.open.text


Tree = Union[Token, Group]


def build_trees(tokens: list[Token]) -> list[Tree]:
    """Group tokens into delimited groups; unbalanced or mismatched
    delimiters fail."""
    stack: list[list[Tree]] = [[]]
    opens: list[Token] = []
    for token in tokens:
        kind = token.kind
        if kind == OPEN:
            opens.append(token)
            stack.append([])
        elif kind == CLOSE:
            if not opens:
                raise DelimiterError(
                    f"unexpected closing delimiter `{token.text}`", token.line, token.col
                )
            opener = opens.pop()
            if _CLOSER[opener.text] != token.text:
                raise DelimiterError(
                    f"mismatched closing delimiter `{token.text}` for `{opener.text}` "
                    f"opened at {opener.line}:{opener.col}",
                    token.line,
                    token.col,
                )
            children = stack.pop()
            stack[-1].append(Group(opener, token, children))
        else:
            stack[-1].append(token)
    if opens:
        opener = opens[-1]
        raise DelimiterError(f"unclosed delimiter `{opener.text}`", opener.line, opener.col)
    return stack[0]


def tree_position(tree: Tree) -> tuple[int, int]:
    token = tree.open if isinstance(tree, Group) else tree
    return token.line, token.col


def iter_tokens(trees: Iterable[Tree]) -> Iterator[Token]:
    """Every token of `trees` in source sequence, delimiters included."""
    for tree in trees:
        if isinstance(tree, Group):
            yield tree.open
            yield from iter_tokens(tree.children)
            yield tree.close
        else:
            yield tree


def split_top(trees: list[Tree], separator: str = ",", angle: bool = False) -> list[list[Tree]]:
    """Split `trees` on a top-level punctuation token. With `angle`, a
    separator inside `<...>` does not split, for type and parameter lists."""
    parts: list[list[Tree]] = [[]]
    depth = 0
    for tree in trees:
        if isinstance(tree, Token) and tree.kind == PUNCT:
            if angle and tree.text in _ANGLE_DELTA:
                depth = max(0, depth + _ANGLE_DELTA[tree.text])
            elif tree.text == separator and depth == 0:
                parts.append([])
                continue
        parts[-1].append(tree)
    return parts


# The change in angle-bracket depth a punctuation token makes, counting
# each `<` or `>` it holds, so `>>` closes two generic lists.
_ANGLE_DELTA = {"<": 1, "<<": 2, "<=": 1, "<<=": 2, ">": -1, ">>": -2, ">=": -1, ">>=": -2}


# ---------------------------------------------------------------------------
# Item parser
# ---------------------------------------------------------------------------


class ParseError(Exception):
    def __init__(self, message: str, line: int, col: int) -> None:
        super().__init__(f"{line}:{col}: {message}")
        self.message = message
        self.line = line
        self.col = col


@dataclass
class Attribute:
    inner: bool
    path: str
    args: Optional[Group]
    value: list
    line: int
    col: int
    doc: bool = False
    # Parsed `cfg` predicate or `cfg_attr` expansion, filled on first use.
    cache: object = field(default=None, repr=False, compare=False)


@dataclass
class Param:
    attrs: list
    pattern: list
    ty: list
    is_self: bool
    line: int
    col: int


@dataclass
class Field:
    name: str
    vis: str
    attrs: list
    ty: list
    line: int
    col: int


@dataclass
class Variant:
    name: str
    attrs: list
    shape: str
    fields: list
    discriminant: list
    line: int
    col: int


@dataclass
class UseLeaf:
    """One imported path of a `use` tree: its segments (a leading `::`
    segment marks a path from the extern prelude, and a group's `self`
    stays as the last segment, so `use a::{self}` is `a`, `self`), its `as`
    name (`_` for `as _`) and whether it is a glob."""

    path: tuple
    alias: Optional[str]
    glob: bool
    line: int
    col: int


@dataclass
class Item:
    kind: str
    name: str
    vis: str
    attrs: list
    line: int
    col: int
    end_line: int = 0
    # Every tree of the item, its outer attributes included.
    tokens: list = field(default_factory=list, repr=False)
    inner_attrs: list = field(default_factory=list)
    # Children of an inline `mod`, an `impl`, a `trait` or an `extern` block.
    items: list = field(default_factory=list)
    inline: bool = False
    # A fn body, a macro invocation's group or a `macro_rules!` body.
    body: Optional[Group] = field(default=None, repr=False)
    generics: list = field(default_factory=list, repr=False)
    where: list = field(default_factory=list, repr=False)
    params: list = field(default_factory=list, repr=False)
    ret: list = field(default_factory=list, repr=False)
    qualifiers: tuple = ()
    abi: Optional[str] = None
    self_type: list = field(default_factory=list, repr=False)
    trait_ref: list = field(default_factory=list, repr=False)
    negative: bool = False
    shape: str = ""
    fields: list = field(default_factory=list)
    variants: list = field(default_factory=list)
    use_leaves: list = field(default_factory=list)
    ty: list = field(default_factory=list, repr=False)
    value: list = field(default_factory=list, repr=False)
    bounds: list = field(default_factory=list, repr=False)
    macro_path: str = ""
    rename: Optional[str] = None


# Strict and reserved keywords of edition 2021: never a name unless raw.
KEYWORDS = frozenset(
    """as async await break const continue crate dyn else enum extern false fn
    for if impl in let loop match mod move mut pub ref return self Self static
    struct super trait true type unsafe use where while abstract become box do
    final macro override priv try typeof unsized virtual yield""".split()
)

MODULE = "module"
IMPL = "impl"
TRAIT = "trait"
EXTERN = "extern"


def _is_kw(tree: object, word: str) -> bool:
    return isinstance(tree, Token) and tree.kind == IDENT and tree.text == word


def _is_punct(tree: object, text: str) -> bool:
    return isinstance(tree, Token) and tree.kind == PUNCT and tree.text == text


def _is_group(tree: object, delim: str) -> bool:
    return isinstance(tree, Group) and tree.open.text == delim


def _name_of(tree: object) -> Optional[str]:
    """The name a token spells when it can name an item, else None."""
    if isinstance(tree, Token):
        if tree.kind == RAW_IDENT:
            return tree.text[2:]
        if tree.kind == IDENT and tree.text not in KEYWORDS and tree.text != "_":
            return tree.text
    return None


def str_value(token: object) -> Optional[str]:
    """The text of a plain or raw string literal without escapes, else None."""
    if not isinstance(token, Token):
        return None
    if token.kind == STR:
        inner = token.text[1:-1]
        return None if "\\" in inner else inner
    if token.kind == RAW_STR:
        hashes = len(token.text) - len(token.text.lstrip("r#")) - 1
        return token.text[2 + hashes : len(token.text) - 1 - hashes]
    return None


def _attribute(children: list, inner: bool, anchor: Token) -> Attribute:
    """An attribute from the trees inside its brackets: a path, then nothing,
    `= value` or one delimited group. `unsafe(..)` wraps another attribute."""
    if (
        len(children) == 2
        and _is_kw(children[0], "unsafe")
        and _is_group(children[1], "(")
    ):
        children = children[1].children
    index = 0
    segments: list[str] = []
    if children and _is_punct(children[0], "::"):
        segments.append("")
        index = 1
    while True:
        if index >= len(children) or not isinstance(children[index], Token):
            raise ParseError("expected an attribute path", anchor.line, anchor.col)
        token = children[index]
        if token.kind not in (IDENT, RAW_IDENT):
            raise ParseError("expected an attribute path", token.line, token.col)
        segments.append(ident_name(token))
        index += 1
        if index < len(children) and _is_punct(children[index], "::"):
            index += 1
            continue
        break
    path = "::".join(segments)
    args: Optional[Group] = None
    value: list = []
    if index < len(children):
        rest = children[index]
        if _is_punct(rest, "="):
            value = children[index + 1 :]
            if not value:
                raise ParseError(f"attribute `{path}` has `=` and no value", anchor.line, anchor.col)
        elif isinstance(rest, Group) and index == len(children) - 1:
            args = rest
        else:
            line, col = tree_position(rest)
            raise ParseError(f"unexpected token in attribute `{path}`", line, col)
    return Attribute(inner, path, args, value, anchor.line, anchor.col)


def _doc_attribute(token: Token) -> Attribute:
    return Attribute(token.kind == DOC_INNER, "doc", None, [token], token.line, token.col, doc=True)


class _Parser:
    def __init__(self, trees: list, end: Optional[Token]) -> None:
        self.trees = trees
        self.index = 0
        self.end = end

    def peek(self, offset: int = 0) -> Optional[Tree]:
        position = self.index + offset
        return self.trees[position] if position < len(self.trees) else None

    def take(self) -> Tree:
        tree = self.trees[self.index]
        self.index += 1
        return tree

    def at_end(self) -> bool:
        return self.index >= len(self.trees)

    def error(self, message: str, tree: Optional[Tree] = None) -> ParseError:
        if tree is None:
            tree = self.peek()
        if tree is None:
            if self.end is not None:
                return ParseError(message, self.end.line, self.end.col)
            last = self.trees[-1] if self.trees else None
            line, col = tree_position(last) if last is not None else (1, 1)
            return ParseError(message, line, col)
        line, col = tree_position(tree)
        return ParseError(message, line, col)

    def describe(self) -> str:
        tree = self.peek()
        if tree is None:
            return "the end of the block"
        if isinstance(tree, Group):
            return f"`{tree.open.text}`"
        return f"`{tree.text}`"

    def expect_kw(self, word: str) -> Token:
        tree = self.peek()
        if not _is_kw(tree, word):
            raise self.error(f"expected `{word}`, found {self.describe()}")
        self.index += 1
        return tree

    def expect_punct(self, text: str) -> Token:
        tree = self.peek()
        if not _is_punct(tree, text):
            raise self.error(f"expected `{text}`, found {self.describe()}")
        self.index += 1
        return tree

    def expect_name(self, what: str) -> str:
        name = _name_of(self.peek())
        if name is None:
            raise self.error(f"expected {what} name, found {self.describe()}")
        self.index += 1
        return name

    def inner_attributes(self) -> list[Attribute]:
        attrs: list[Attribute] = []
        while True:
            tree = self.peek()
            if isinstance(tree, Token) and tree.kind == DOC_INNER:
                attrs.append(_doc_attribute(tree))
                self.index += 1
            elif (
                _is_punct(tree, "#")
                and _is_punct(self.peek(1), "!")
                and _is_group(self.peek(2), "[")
            ):
                group = self.peek(2)
                attrs.append(_attribute(group.children, True, tree))
                self.index += 3
            else:
                return attrs

    def outer_attributes(self) -> list[Attribute]:
        attrs: list[Attribute] = []
        while True:
            tree = self.peek()
            if isinstance(tree, Token) and tree.kind == DOC_OUTER:
                attrs.append(_doc_attribute(tree))
                self.index += 1
            elif isinstance(tree, Token) and tree.kind == DOC_INNER:
                raise self.error("an inner doc comment is only allowed at the start of a block")
            elif _is_punct(tree, "#") and _is_group(self.peek(1), "["):
                attrs.append(_attribute(self.peek(1).children, False, tree))
                self.index += 2
            elif _is_punct(tree, "#") and _is_punct(self.peek(1), "!"):
                raise self.error("an inner attribute is only allowed at the start of a block")
            else:
                return attrs

    def visibility(self) -> str:
        if not _is_kw(self.peek(), "pub"):
            return ""
        group = self.peek(1)
        if _is_group(group, "("):
            inner = group.children
            if len(inner) == 1 and isinstance(inner[0], Token) and inner[0].text in (
                "crate",
                "self",
                "super",
            ) and inner[0].kind == IDENT:
                self.index += 2
                return f"pub({inner[0].text})"
            if inner and _is_kw(inner[0], "in"):
                path = _path_text(inner[1:])
                if path is None:
                    raise self.error("expected a module path after `pub(in`", group)
                self.index += 2
                return f"pub(in {path})"
        self.index += 1
        return "pub"

    def take_until(self, stop_words: frozenset, stop_puncts: frozenset, stop_brace: bool) -> list:
        """Trees up to a stop keyword, punctuation or brace group at angle
        depth zero; generics keep their `<...>` together."""
        taken: list = []
        depth = 0
        while not self.at_end():
            tree = self.peek()
            if depth == 0:
                if isinstance(tree, Token) and tree.kind == IDENT and tree.text in stop_words:
                    break
                if isinstance(tree, Token) and tree.kind == PUNCT and tree.text in stop_puncts:
                    break
                if stop_brace and _is_group(tree, "{"):
                    break
            if isinstance(tree, Token) and tree.kind == PUNCT and tree.text in _ANGLE_DELTA:
                depth += _ANGLE_DELTA[tree.text]
                if depth < 0:
                    raise self.error(f"unbalanced `{tree.text}`", tree)
                if depth == 0 and tree.text.endswith("="):
                    raise self.error(
                        f"`{tree.text}` closes a generic list and starts an `=`; "
                        "write the `=` apart",
                        tree,
                    )
            taken.append(tree)
            self.index += 1
        if depth != 0:
            raise self.error("unclosed `<`")
        return taken

    def generics(self) -> list:
        if not _is_punct(self.peek(), "<"):
            return []
        taken: list = []
        depth = 0
        while not self.at_end():
            tree = self.take()
            taken.append(tree)
            if isinstance(tree, Token) and tree.kind == PUNCT and tree.text in _ANGLE_DELTA:
                depth += _ANGLE_DELTA[tree.text]
                if depth < 0:
                    raise self.error(f"unbalanced `{tree.text}` in generics", tree)
                if depth == 0:
                    if tree.text.endswith("="):
                        raise self.error(
                            f"`{tree.text}` closes generics and starts an `=`; write the `=` apart",
                            tree,
                        )
                    return taken
        raise self.error("unclosed generic parameter list")

    def where_clause(self, stop_puncts: frozenset = frozenset({";"})) -> list:
        if not _is_kw(self.peek(), "where"):
            return []
        self.index += 1
        return self.take_until(frozenset(), stop_puncts | {"="}, True)

    def semicolon(self, what: str) -> None:
        if not _is_punct(self.peek(), ";"):
            raise self.error(f"expected `;` after {what}, found {self.describe()}")
        self.index += 1

    # Items.

    def item(self, context: str) -> Item:
        start = self.index
        attrs = self.outer_attributes()
        if self.at_end():
            raise self.error("expected an item after its attributes or doc comment")
        first = self.peek()
        line, col = tree_position(first)
        vis = self.visibility()
        item = Item(kind="", name="", vis=vis, attrs=attrs, line=line, col=col)
        self._dispatch(item, context)
        if vis and item.kind in ("impl", "macro_call", "macro_rules", "extern_block"):
            raise ParseError(f"`{vis}` is not allowed on {item.kind.replace('_', ' ')}", line, col)
        if vis and context == TRAIT:
            raise ParseError("trait items take no visibility", line, col)
        item.tokens = self.trees[start : self.index]
        last = self.trees[self.index - 1]
        item.end_line = (last.close if isinstance(last, Group) else last).line
        return item

    def _dispatch(self, item: Item, context: str) -> None:
        tree = self.peek()
        word = tree.text if isinstance(tree, Token) and tree.kind == IDENT else None
        nxt = self.peek(1)
        module = context == MODULE
        if word == "use" and module:
            self.parse_use(item)
        elif word == "mod" and module:
            self.parse_mod(item)
        elif word == "extern" and _is_kw(nxt, "crate") and module:
            self.parse_extern_crate(item)
        elif word == "extern" and module and (
            _is_group(nxt, "{")
            or (isinstance(nxt, Token) and nxt.kind in (STR, RAW_STR) and _is_group(self.peek(2), "{"))
        ):
            self.parse_extern_block(item)
        elif word == "unsafe" and module and _is_kw(nxt, "extern") and (
            _is_group(self.peek(2), "{")
            or (
                isinstance(self.peek(2), Token)
                and self.peek(2).kind in (STR, RAW_STR)
                and _is_group(self.peek(3), "{")
            )
        ):
            self.parse_extern_block(item)
        elif word == "impl" and module:
            self.parse_impl(item)
        elif word == "unsafe" and _is_kw(nxt, "impl") and module:
            self.parse_impl(item)
        elif module and (
            word == "trait"
            or (word in ("unsafe", "auto") and _is_kw(nxt, "trait"))
            or (word == "unsafe" and _is_kw(nxt, "auto") and _is_kw(self.peek(2), "trait"))
        ):
            self.parse_trait(item)
        elif word == "struct" and module:
            self.parse_struct(item)
        elif word == "enum" and module:
            self.parse_enum(item)
        elif word == "union" and module and _name_of(nxt) is not None:
            self.parse_union(item)
        elif word == "type" and context != EXTERN:
            self.parse_type_alias(item, context)
        elif word == "const" and (_name_of(nxt) is not None or _is_kw(nxt, "_")) and context != EXTERN:
            self.parse_const(item, context)
        elif word == "static" and context in (MODULE, EXTERN):
            self.parse_static(item, context)
        elif word in ("safe", "unsafe") and context == EXTERN and _is_kw(nxt, "static"):
            self.index += 1
            item.qualifiers = (word,)
            self.parse_static(item, context)
        elif word in ("const", "async", "unsafe", "extern", "fn") or (
            word == "safe" and context == EXTERN
        ):
            self.parse_fn(item, context)
        elif word == "macro_rules" and _is_punct(nxt, "!") and module and _name_of(self.peek(2)):
            self.parse_macro_rules(item)
        elif self._looks_like_macro_call():
            self.parse_macro_call(item)
        else:
            raise self.error(f"expected an item, found {self.describe()}")

    def _looks_like_macro_call(self) -> bool:
        offset = 0
        if _is_punct(self.peek(), "::"):
            offset = 1
        while True:
            tree = self.peek(offset)
            if not (isinstance(tree, Token) and tree.kind in (IDENT, RAW_IDENT)):
                return False
            offset += 1
            if _is_punct(self.peek(offset), "::"):
                offset += 1
                continue
            return _is_punct(self.peek(offset), "!") and isinstance(self.peek(offset + 1), Group)

    def parse_use(self, item: Item) -> None:
        self.expect_kw("use")
        tree: list = []
        while not self.at_end() and not _is_punct(self.peek(), ";"):
            tree.append(self.take())
        self.semicolon("a `use` tree")
        if not tree:
            raise self.error("empty `use`", self.trees[self.index - 1])
        item.kind = "use"
        item.value = tree
        item.use_leaves = _UseTree(tree, self.trees[self.index - 1]).parse()

    def parse_mod(self, item: Item) -> None:
        self.expect_kw("mod")
        item.kind = "mod"
        item.name = self.expect_name("a module")
        tree = self.peek()
        if _is_punct(tree, ";"):
            self.index += 1
            return
        if not _is_group(tree, "{"):
            raise self.error(f"expected `;` or `{{` after `mod {item.name}`, found {self.describe()}")
        self.index += 1
        item.inline = True
        item.body = tree
        item.inner_attrs, item.items = parse_items(tree.children, MODULE, tree.close)

    def parse_extern_crate(self, item: Item) -> None:
        self.expect_kw("extern")
        self.expect_kw("crate")
        item.kind = "extern_crate"
        if _is_kw(self.peek(), "self"):
            self.index += 1
            item.name = "self"
        else:
            item.name = self.expect_name("a crate")
        if _is_kw(self.peek(), "as"):
            self.index += 1
            if _is_kw(self.peek(), "_"):
                self.index += 1
                item.rename = "_"
            else:
                item.rename = self.expect_name("an `as`")
        self.semicolon("`extern crate`")

    def parse_extern_block(self, item: Item) -> None:
        qualifiers = []
        if _is_kw(self.peek(), "unsafe"):
            self.index += 1
            qualifiers.append("unsafe")
        self.expect_kw("extern")
        tree = self.peek()
        if isinstance(tree, Token) and tree.kind in (STR, RAW_STR):
            item.abi = tree.text
            self.index += 1
        body = self.take()
        item.kind = "extern_block"
        item.qualifiers = tuple(qualifiers)
        item.body = body
        item.inner_attrs, item.items = parse_items(body.children, EXTERN, body.close)

    def parse_impl(self, item: Item) -> None:
        qualifiers = []
        if _is_kw(self.peek(), "unsafe"):
            self.index += 1
            qualifiers.append("unsafe")
        self.expect_kw("impl")
        item.kind = "impl"
        item.qualifiers = tuple(qualifiers)
        if self._impl_generics_follow():
            item.generics = self.generics()
        if _is_punct(self.peek(), "!"):
            self.index += 1
            item.negative = True
        head = self.take_until(frozenset({"where"}), frozenset({";"}), True)
        if not head:
            raise self.error(f"expected a type after `impl`, found {self.describe()}")
        if _is_kw(head[0], "const"):
            raise self.error("`impl const` is not supported", head[0])
        if _is_kw(head[0], "for"):
            raise self.error("expected a trait before `for` in `impl`", head[0])
        split = None
        depth = 0
        for position, tree in enumerate(head):
            if isinstance(tree, Token) and tree.kind == PUNCT and tree.text in _ANGLE_DELTA:
                depth += _ANGLE_DELTA[tree.text]
            elif depth == 0 and _is_kw(tree, "for"):
                split = position
                break
        if split is None:
            if item.negative:
                raise self.error("a negative `impl` needs a trait", head[0])
            item.self_type = head
        else:
            item.trait_ref = head[:split]
            item.self_type = head[split + 1 :]
            if not item.self_type:
                raise self.error("expected a type after `for` in `impl`", head[split])
        item.where = self.where_clause()
        body = self.peek()
        if not _is_group(body, "{"):
            raise self.error(f"expected the `impl` body, found {self.describe()}")
        self.index += 1
        item.body = body
        item.inner_attrs, item.items = parse_items(body.children, IMPL, body.close)

    def _impl_generics_follow(self) -> bool:
        """rustc's test for `impl<` opening generics rather than a qualified
        self type such as `impl <T as Trait>::Out`."""
        if not _is_punct(self.peek(), "<"):
            return False
        nxt = self.peek(1)
        if _is_punct(nxt, ">") or _is_punct(nxt, "#") or _is_kw(nxt, "const"):
            return True
        if isinstance(nxt, Token) and nxt.kind == LIFETIME:
            return True
        if isinstance(nxt, Token) and nxt.kind in (IDENT, RAW_IDENT):
            after = self.peek(2)
            return any(_is_punct(after, text) for text in (">", ",", ":", "=", ">>"))
        return False

    def parse_trait(self, item: Item) -> None:
        qualifiers = []
        for word in ("unsafe", "auto"):
            if _is_kw(self.peek(), word):
                self.index += 1
                qualifiers.append(word)
        self.expect_kw("trait")
        item.kind = "trait"
        item.qualifiers = tuple(qualifiers)
        item.name = self.expect_name("a trait")
        item.generics = self.generics()
        if _is_punct(self.peek(), ":"):
            self.index += 1
            item.bounds = self.take_until(frozenset({"where"}), frozenset({";", "="}), True)
        if _is_punct(self.peek(), "="):
            raise self.error("trait aliases are not supported")
        item.where = self.where_clause()
        body = self.peek()
        if not _is_group(body, "{"):
            raise self.error(f"expected the trait body, found {self.describe()}")
        self.index += 1
        item.body = body
        item.inner_attrs, item.items = parse_items(body.children, TRAIT, body.close)

    def parse_struct(self, item: Item) -> None:
        self.expect_kw("struct")
        item.kind = "struct"
        item.name = self.expect_name("a struct")
        item.generics = self.generics()
        item.where = self.where_clause()
        tree = self.peek()
        if _is_punct(tree, ";"):
            self.index += 1
            item.shape = "unit"
        elif _is_group(tree, "{"):
            self.index += 1
            item.shape = "named"
            item.body = tree
            item.fields = _named_fields(tree)
        elif _is_group(tree, "(") and not item.where:
            self.index += 1
            item.shape = "tuple"
            item.body = tree
            item.fields = _tuple_fields(tree)
            item.where = self.where_clause()
            self.semicolon(f"tuple struct `{item.name}`")
        else:
            raise self.error(f"expected `;`, `{{` or `(` after struct `{item.name}`, found {self.describe()}")

    def parse_union(self, item: Item) -> None:
        self.expect_kw("union")
        item.kind = "union"
        item.name = self.expect_name("a union")
        item.generics = self.generics()
        item.where = self.where_clause()
        tree = self.peek()
        if not _is_group(tree, "{"):
            raise self.error(f"expected the fields of union `{item.name}`, found {self.describe()}")
        self.index += 1
        item.shape = "named"
        item.body = tree
        item.fields = _named_fields(tree)

    def parse_enum(self, item: Item) -> None:
        self.expect_kw("enum")
        item.kind = "enum"
        item.name = self.expect_name("an enum")
        item.generics = self.generics()
        item.where = self.where_clause()
        tree = self.peek()
        if not _is_group(tree, "{"):
            raise self.error(f"expected the variants of enum `{item.name}`, found {self.describe()}")
        self.index += 1
        item.body = tree
        item.variants = _variants(tree)

    def parse_type_alias(self, item: Item, context: str) -> None:
        self.expect_kw("type")
        item.kind = "type"
        item.name = self.expect_name("a type")
        item.generics = self.generics()
        if _is_punct(self.peek(), ":"):
            if context != TRAIT:
                raise self.error("bounds on a type alias are only allowed in a trait")
            self.index += 1
            item.bounds = self.take_until(frozenset({"where"}), frozenset({";", "="}), False)
        item.where = self.where_clause()
        if _is_punct(self.peek(), "="):
            self.index += 1
            item.ty = self.take_until(frozenset({"where"}), frozenset({";"}), False)
            if not item.ty:
                raise self.error(f"expected a type after `type {item.name} =`")
            item.where = item.where + self.where_clause()
        elif context != TRAIT:
            raise self.error(f"type alias `{item.name}` has no type")
        self.semicolon(f"type `{item.name}`")

    def parse_const(self, item: Item, context: str) -> None:
        self.expect_kw("const")
        item.kind = "const"
        if _is_kw(self.peek(), "_"):
            self.index += 1
            item.name = "_"
        else:
            item.name = self.expect_name("a const")
        self._typed_value(item, context == TRAIT, f"const `{item.name}`")

    def parse_static(self, item: Item, context: str) -> None:
        self.expect_kw("static")
        item.kind = "static"
        if _is_kw(self.peek(), "mut"):
            self.index += 1
            item.qualifiers = item.qualifiers + ("mut",)
        item.name = self.expect_name("a static")
        self._typed_value(item, context == EXTERN, f"static `{item.name}`")
        if context == EXTERN and item.value:
            raise ParseError(f"static `{item.name}` in an extern block has a value", item.line, item.col)

    def _typed_value(self, item: Item, value_optional: bool, what: str) -> None:
        self.expect_punct(":")
        item.ty = self.take_until(frozenset(), frozenset({"=", ";"}), False)
        if not item.ty:
            raise self.error(f"expected a type for {what}")
        if _is_punct(self.peek(), "="):
            self.index += 1
            value: list = []
            while not self.at_end() and not _is_punct(self.peek(), ";"):
                value.append(self.take())
            if not value:
                raise self.error(f"expected a value for {what}")
            item.value = value
        elif not value_optional:
            raise self.error(f"{what} has no value")
        self.semicolon(what)

    def parse_fn(self, item: Item, context: str) -> None:
        qualifiers = []
        for word in ("const", "async"):
            if _is_kw(self.peek(), word):
                self.index += 1
                qualifiers.append(word)
        if _is_kw(self.peek(), "unsafe") or (context == EXTERN and _is_kw(self.peek(), "safe")):
            qualifiers.append(self.take().text)
        if _is_kw(self.peek(), "extern"):
            self.index += 1
            qualifiers.append("extern")
            tree = self.peek()
            if isinstance(tree, Token) and tree.kind in (STR, RAW_STR):
                item.abi = tree.text
                self.index += 1
        self.expect_kw("fn")
        item.kind = "fn"
        item.qualifiers = tuple(qualifiers)
        item.name = self.expect_name("a fn")
        item.generics = self.generics()
        params = self.peek()
        if not _is_group(params, "("):
            raise self.error(f"expected the parameters of fn `{item.name}`, found {self.describe()}")
        self.index += 1
        item.params = _params(params, context)
        if _is_punct(self.peek(), "->"):
            arrow = self.take()
            item.ret = self.take_until(frozenset({"where"}), frozenset({";"}), True)
            if not item.ret:
                raise self.error(f"expected a return type for fn `{item.name}`", arrow)
        item.where = self.where_clause()
        tree = self.peek()
        if _is_group(tree, "{"):
            if context == EXTERN:
                raise self.error(f"fn `{item.name}` in an extern block has a body")
            self.index += 1
            item.body = tree
        elif _is_punct(tree, ";"):
            if context in (MODULE, IMPL):
                raise self.error(f"fn `{item.name}` has no body")
            self.index += 1
        else:
            raise self.error(f"expected the body of fn `{item.name}`, found {self.describe()}")

    def parse_macro_rules(self, item: Item) -> None:
        self.index += 2
        item.kind = "macro_rules"
        item.macro_path = "macro_rules"
        item.name = self.expect_name("a macro")
        body = self.peek()
        if not isinstance(body, Group):
            raise self.error(f"expected the rules of macro `{item.name}`, found {self.describe()}")
        self.index += 1
        item.body = body
        if body.delim != "{":
            self.semicolon(f"macro `{item.name}`")

    def parse_macro_call(self, item: Item) -> None:
        segments = []
        if _is_punct(self.peek(), "::"):
            self.index += 1
            segments.append("")
        while True:
            segments.append(ident_name(self.take()))
            if _is_punct(self.peek(), "::"):
                self.index += 1
                continue
            break
        self.expect_punct("!")
        body = self.take()
        item.kind = "macro_call"
        item.macro_path = "::".join(segments)
        item.name = item.macro_path
        item.body = body
        if body.delim != "{":
            self.semicolon(f"macro `{item.macro_path}!`")


def _path_text(trees: list) -> Optional[str]:
    """`a::b::c` as text when `trees` is exactly a simple path, else None."""
    if not trees:
        return None
    parts: list[str] = []
    expect_segment = True
    for tree in trees:
        if expect_segment:
            if not (isinstance(tree, Token) and tree.kind in (IDENT, RAW_IDENT)):
                return None
            parts.append(ident_name(tree))
        elif not _is_punct(tree, "::"):
            return None
        expect_segment = not expect_segment
    return "::".join(parts) if not expect_segment else None


def _leading_attributes(trees: list, anchor: Token) -> tuple[list[Attribute], int]:
    attrs: list[Attribute] = []
    index = 0
    while index < len(trees):
        tree = trees[index]
        if isinstance(tree, Token) and tree.kind == DOC_OUTER:
            attrs.append(_doc_attribute(tree))
            index += 1
        elif _is_punct(tree, "#") and index + 1 < len(trees) and _is_group(trees[index + 1], "["):
            attrs.append(_attribute(trees[index + 1].children, False, tree))
            index += 2
        else:
            break
    return attrs, index


def _chunks(group: Group, angle: bool, what: str) -> list[list]:
    """The comma-separated entries of `group`; one trailing comma is allowed,
    an empty entry anywhere else is not."""
    if not group.children:
        return []
    parts = split_top(group.children, ",", angle)
    if parts and not parts[-1]:
        parts.pop()
        if not parts:
            raise ParseError(f"stray `,` in {what}", group.open.line, group.open.col)
    for part in parts:
        if not part:
            raise ParseError(f"empty entry in {what}", group.open.line, group.open.col)
    return parts


def _visibility_in(trees: list, index: int) -> tuple[str, int]:
    parser = _Parser(trees, None)
    parser.index = index
    vis = parser.visibility()
    return vis, parser.index


def _named_fields(group: Group) -> list[Field]:
    fields: list[Field] = []
    for part in _chunks(group, True, "field list"):
        attrs, index = _leading_attributes(part, group.open)
        vis, index = _visibility_in(part, index)
        if index >= len(part):
            raise ParseError("expected a field after its attributes", group.open.line, group.open.col)
        name_token = part[index]
        name = _name_of(name_token)
        line, col = tree_position(name_token)
        if name is None:
            raise ParseError("expected a field name", line, col)
        if index + 1 >= len(part) or not _is_punct(part[index + 1], ":"):
            raise ParseError(f"expected `:` after field `{name}`", line, col)
        ty = part[index + 2 :]
        if not ty:
            raise ParseError(f"field `{name}` has no type", line, col)
        if len(split_top(ty, "=", angle=True)) > 1:
            raise ParseError(f"field `{name}` has a default value", line, col)
        fields.append(Field(name, vis, attrs, ty, line, col))
    return fields


def _tuple_fields(group: Group) -> list[Field]:
    fields: list[Field] = []
    for position, part in enumerate(_chunks(group, True, "tuple field list")):
        attrs, index = _leading_attributes(part, group.open)
        vis, index = _visibility_in(part, index)
        ty = part[index:]
        if not ty:
            raise ParseError("tuple field has no type", group.open.line, group.open.col)
        line, col = tree_position(ty[0])
        fields.append(Field(str(position), vis, attrs, ty, line, col))
    return fields


def _variants(group: Group) -> list[Variant]:
    variants: list[Variant] = []
    for part in _chunks(group, False, "variant list"):
        attrs, index = _leading_attributes(part, group.open)
        _vis, index = _visibility_in(part, index)
        if index >= len(part):
            raise ParseError("expected a variant after its attributes", group.open.line, group.open.col)
        name_token = part[index]
        name = _name_of(name_token)
        line, col = tree_position(name_token)
        if name is None:
            raise ParseError("expected a variant name", line, col)
        index += 1
        shape = "unit"
        fields: list[Field] = []
        if index < len(part) and _is_group(part[index], "("):
            shape = "tuple"
            fields = _tuple_fields(part[index])
            index += 1
        elif index < len(part) and _is_group(part[index], "{"):
            shape = "named"
            fields = _named_fields(part[index])
            index += 1
        discriminant: list = []
        if index < len(part):
            if not _is_punct(part[index], "="):
                line, col = tree_position(part[index])
                raise ParseError(f"unexpected token after variant `{name}`", line, col)
            discriminant = part[index + 1 :]
            if not discriminant:
                raise ParseError(f"variant `{name}` has `=` and no value", line, col)
        variants.append(Variant(name, attrs, shape, fields, discriminant, line, col))
    return variants


def _params(group: Group, context: str) -> list[Param]:
    params: list[Param] = []
    for position, part in enumerate(_chunks(group, True, "parameter list")):
        attrs, index = _leading_attributes(part, group.open)
        rest = part[index:]
        if not rest:
            raise ParseError("expected a parameter after its attributes", group.open.line, group.open.col)
        line, col = tree_position(rest[0])
        colon = next(
            (k for k, tree in enumerate(rest) if _is_punct(tree, ":")),
            None,
        )
        head = rest if colon is None else rest[:colon]
        self_index = _self_param(head)
        if self_index:
            if position != 0:
                raise ParseError("`self` must be the first parameter", line, col)
            ty = [] if colon is None else rest[colon + 1 :]
            if colon is not None and not ty:
                raise ParseError("expected a type for `self`", line, col)
            params.append(Param(attrs, head, ty, True, line, col))
            continue
        if context == EXTERN and len(rest) == 1 and _is_punct(rest[0], "..."):
            params.append(Param(attrs, [], rest, False, line, col))
            continue
        if colon is None:
            raise ParseError("expected `:` and a type in parameter", line, col)
        pattern, ty = rest[:colon], rest[colon + 1 :]
        if not pattern:
            raise ParseError("parameter has no pattern", line, col)
        if not ty:
            raise ParseError("parameter has no type", line, col)
        params.append(Param(attrs, pattern, ty, False, line, col))
    return params


def _self_param(head: list) -> bool:
    """`self`, `mut self`, `&self`, `&mut self`, `&'a self` or `&'a mut self`."""
    if not head or not _is_kw(head[-1], "self"):
        return False
    before = head[:-1]
    if not before:
        return True
    if len(before) == 1 and _is_kw(before[0], "mut"):
        return True
    if not _is_punct(before[0], "&"):
        return False
    rest = before[1:]
    if rest and isinstance(rest[0], Token) and rest[0].kind == LIFETIME:
        rest = rest[1:]
    return not rest or (len(rest) == 1 and _is_kw(rest[0], "mut"))


class _UseTree:
    def __init__(self, trees: list, anchor: Token) -> None:
        self.trees = trees
        self.anchor = anchor
        self.leaves: list[UseLeaf] = []

    def parse(self) -> list[UseLeaf]:
        end = self.tree(self.trees, 0, (), True)
        if end != len(self.trees):
            line, col = tree_position(self.trees[end])
            raise ParseError("unexpected token in `use` tree", line, col)
        return self.leaves

    def fail(self, trees: list, index: int, message: str) -> ParseError:
        if index < len(trees):
            line, col = tree_position(trees[index])
        else:
            line, col = (self.anchor.line, self.anchor.col)
        return ParseError(message, line, col)

    def segment(self, tree: object, path: tuple, lone_in_group: bool) -> Optional[str]:
        if not isinstance(tree, Token):
            return None
        if tree.kind == RAW_IDENT:
            return tree.text[2:]
        if tree.kind != IDENT or tree.text == "_":
            return None
        word = tree.text
        if word not in KEYWORDS:
            return word
        real = [segment for segment in path if segment != "::"]
        if word == "crate" and not path:
            return word
        if word == "self" and (not path or lone_in_group):
            return word
        if word == "super" and all(segment in ("self", "super") for segment in real) and (
            not path or path[-1] != "::"
        ):
            return word
        return None

    def tree(self, trees: list, index: int, prefix: tuple, top: bool) -> int:
        path = prefix
        if index < len(trees) and _is_punct(trees[index], "::"):
            if prefix:
                raise self.fail(trees, index, "`::` inside a `use` group")
            path = ("::",)
            index += 1
        if index < len(trees) and _is_group(trees[index], "{"):
            self.group(trees[index], path)
            return index + 1
        if index < len(trees) and _is_punct(trees[index], "*"):
            if not path or path == ("::",):
                raise self.fail(trees, index, "a glob `use` needs a path")
            token = trees[index]
            self.leaves.append(UseLeaf(path, None, True, token.line, token.col))
            return index + 1
        first = True
        last_token: Optional[Token] = None
        while True:
            if index >= len(trees):
                raise self.fail(trees, index, "expected a path segment in `use`")
            lone = (
                not top
                and first
                and path == prefix
                and _is_kw(trees[index], "self")
                and (index + 1 == len(trees) or _is_kw(trees[index + 1], "as"))
            )
            segment = self.segment(trees[index], path, lone)
            if segment is None:
                raise self.fail(trees, index, "expected a path segment in `use`")
            last_token = trees[index]
            path = path + (segment,)
            index += 1
            first = False
            if index < len(trees) and _is_punct(trees[index], "::"):
                index += 1
                if index < len(trees) and _is_group(trees[index], "{"):
                    self.group(trees[index], path)
                    return index + 1
                if index < len(trees) and _is_punct(trees[index], "*"):
                    token = trees[index]
                    self.leaves.append(UseLeaf(path, None, True, token.line, token.col))
                    return index + 1
                continue
            break
        alias: Optional[str] = None
        if index < len(trees) and _is_kw(trees[index], "as"):
            index += 1
            if index < len(trees) and _is_kw(trees[index], "_"):
                alias = "_"
            else:
                alias = _name_of(trees[index]) if index < len(trees) else None
                if alias is None:
                    raise self.fail(trees, index, "expected a name after `as`")
            index += 1
        assert last_token is not None
        self.leaves.append(UseLeaf(path, alias, False, last_token.line, last_token.col))
        return index

    def group(self, group: Group, path: tuple) -> None:
        parts = split_top(group.children, ",")
        if parts and not parts[-1]:
            parts.pop()
            if not parts and group.children:
                raise ParseError("stray `,` in `use` group", group.open.line, group.open.col)
        for part in parts:
            if not part:
                raise ParseError("empty entry in `use` group", group.open.line, group.open.col)
            end = self.tree(part, 0, path, False)
            if end != len(part):
                line, col = tree_position(part[end])
                raise ParseError("unexpected token in `use` group", line, col)


def parse_items(trees: list, context: str, end: Optional[Token] = None) -> tuple[list[Attribute], list[Item]]:
    """The inner attributes and items of a file or a block of items."""
    parser = _Parser(trees, end)
    inner = parser.inner_attributes()
    items: list[Item] = []
    while not parser.at_end():
        items.append(parser.item(context))
    return inner, items


def parse_file_text(text: str) -> tuple[list[Token], list[Tree], list[Attribute], list[Item]]:
    """Lex, group and parse one file; raises LexError or ParseError."""
    tokens = lex(text)
    trees = build_trees(tokens)
    inner, items = parse_items(trees, MODULE)
    return tokens, trees, inner, items


def walk_items(items: Iterable[Item]) -> Iterator[Item]:
    """Every item, and the items inside inline modules, impls, traits and
    extern blocks, depth first."""
    for item in items:
        yield item
        if item.items:
            yield from walk_items(item.items)


INCLUDE_MESSAGE = "`include!` pulls in source the module walk cannot see"
# std's and core's macros the structural pass checks by their own name in
# every file: `include!` loads hidden source, `cfg!` holds a predicate. A
# path spelled otherwise that resolves to one is the name rules' to check.
_CHECKED_MACROS = frozenset({"include", "cfg"})


def _yields_path(attr: Attribute) -> bool:
    """Whether `attr` is `path`, or a `cfg_attr` that can yield one at any
    depth under any predicate."""
    if attr.path == "path":
        return True
    if attr.path != "cfg_attr":
        return False
    expansion = _cfg_attr_of(attr)
    return expansion is not None and any(_yields_path(produced) for produced in expansion[1])


def _hidden_module_findings(items: list[Item], rel: str) -> list[Finding]:
    """Source the module walk cannot see, inside a body, a macro invocation,
    a `macro_rules!` definition or any other item that is not a module:
    `mod name;`, a `#[path]` attribute (also yielded by a `cfg_attr`), a
    `mod` keyword that does not open an inline module (a macro can splice
    it into `mod name;`, so a `#[path]` passed in as a fragment still
    loads a file) and `include!`. The module walk follows `#[path]` only on
    the `mod` items it reads; an `include!` renamed by an import is the
    name rules' to find, since only they resolve paths."""
    found: list[Finding] = []

    def report(token: Token, message: str) -> None:
        found.append(Finding("hidden-module", rel, token.line, token.col, message))

    def scan(trees: list) -> None:
        for position, tree in enumerate(trees):
            if isinstance(tree, Group):
                scan(tree.children)
                continue
            if tree.kind == IDENT and tree.text == "mod":
                rest = trees[position + 1 : position + 4]
                if rest and _is_punct(rest[0], "$") and len(rest) > 1:
                    rest = rest[1:]
                named = len(rest) >= 2 and isinstance(rest[0], Token) and rest[0].kind in (IDENT, RAW_IDENT)
                if named and _is_punct(rest[1], ";"):
                    report(tree, "out-of-line `mod` inside a body or macro; the module walk cannot follow it")
                elif not (named and _is_group(rest[1], "{")):
                    report(
                        tree,
                        "`mod` inside a body or macro that opens no inline module; a macro can make it "
                        "an out-of-line `mod` the module walk cannot follow",
                    )
            elif tree.kind == PUNCT and tree.text == "#":
                nxt = trees[position + 1] if position + 1 < len(trees) else None
                if _is_punct(nxt, "!"):
                    nxt = trees[position + 2] if position + 2 < len(trees) else None
                if not _is_group(nxt, "["):
                    continue
                try:
                    attr = _attribute(nxt.children, False, tree)
                except ParseError:
                    continue
                if _yields_path(attr):
                    report(
                        tree,
                        "`#[path]` outside a module item the walk reads; the module walk cannot follow it",
                    )
            elif tree.kind in (IDENT, RAW_IDENT) and ident_name(tree) == "include":
                nxt = trees[position + 1] if position + 1 < len(trees) else None
                if _is_punct(nxt, "!"):
                    report(tree, INCLUDE_MESSAGE)

    def visit(item: Item) -> None:
        if item.kind in ("mod", "impl", "trait", "extern_block") and (item.inline or item.kind != "mod"):
            for child in item.items:
                visit(child)
        elif item.kind != "mod":
            scan(item.tokens)

    for item in items:
        visit(item)
    return found


# ---------------------------------------------------------------------------
# Body syntax oracle
# ---------------------------------------------------------------------------

ORACLE_ARGS = ("--edition", "2021", "--emit", "stdout")
ORACLE_WORKERS = 4
ORACLE_TIMEOUT = 600
# rustfmt exits 101 instead of 1 after these fatal lexer diagnostics.
FATAL_LEX_CODES = frozenset({"E0748", "E0758", "E0762", "E0763", "E0765", "E0766", "E0767"})
_CRASH_MARKERS = ("panicked", "internal compiler error", "RUST_BACKTRACE")
_DIAGNOSTIC = re.compile(r"^error(?:\[(?P<code>E\d{4})\])?: (?P<message>.*)$")
_LOCATION = re.compile(r"^\s*--> <stdin>:(?P<line>\d+):(?P<col>\d+)\s*$")


@dataclass(frozen=True)
class OracleOutcome:
    rel: str
    status: str
    line: int = 0
    col: int = 0
    detail: str = ""


def first_parse_diagnostic(stderr: str) -> Optional[tuple[str, str, int, int]]:
    """The first `error` diagnostic as (code, message, line, col) when rustfmt
    located it in its stdin input, else None."""
    lines = stderr.splitlines()
    for index, text in enumerate(lines):
        match = _DIAGNOSTIC.match(text)
        if match is None:
            continue
        location = _LOCATION.match(lines[index + 1]) if index + 1 < len(lines) else None
        if location is None:
            return None
        return (
            match.group("code") or "",
            match.group("message"),
            int(location.group("line")),
            int(location.group("col")),
        )
    return None


def classify_oracle(rel: str, returncode: int, stderr: str) -> OracleOutcome:
    """One rustfmt run as a pass, a syntax finding (`fail`) or an oracle
    error. Exit 0 passes only when stderr is exactly empty: anything there,
    a lone newline included, is output the oracle does not expect. A located
    fatal lexer code on exit 101 with no panic text is a syntax finding, not
    a malfunction: rustfmt's own parser rejected the input before formatting
    began and reported where, as on exit 1, and only the status differs."""
    if returncode == 0:
        if stderr != "":
            return OracleOutcome(rel, "error", detail=f"rustfmt wrote to stderr on exit 0: {_first_line(stderr)}")
        return OracleOutcome(rel, "pass")
    diagnostic = first_parse_diagnostic(stderr)
    crashed = any(marker in stderr for marker in _CRASH_MARKERS)
    if diagnostic is not None and not crashed:
        code, message, line, col = diagnostic
        if returncode == 1 or (returncode == 101 and code in FATAL_LEX_CODES):
            label = f"error[{code}]" if code else "error"
            return OracleOutcome(rel, "fail", line, col, f"{label}: {message}")
    return OracleOutcome(
        rel, "error", detail=f"rustfmt exited {returncode} without a parse diagnostic: {_first_line(stderr)}"
    )


def _first_line(text: str) -> str:
    for line in text.splitlines():
        if line.strip():
            return line.strip()
    return "(no output)"


def oracle_command(rustfmt: str) -> list[str]:
    return shlex.split(rustfmt) + list(ORACLE_ARGS)


def oracle_cwd(root: Path) -> Path:
    """The root when it pins a toolchain, else this script's repository, so
    the pinned rustfmt parses fixture trees too."""
    return root if (root / "rust-toolchain.toml").is_file() else SCRIPT_ROOT


def _oracle_env() -> dict[str, str]:
    env = dict(os.environ)
    env.pop("RUSTUP_TOOLCHAIN", None)
    return env


def rustfmt_version(rustfmt: str, cwd: Path) -> str:
    """`rustfmt --version`, or CannotRun when it is missing or fails."""
    command = shlex.split(rustfmt) + ["--version"]
    try:
        result = subprocess.run(
            command, cwd=cwd, env=_oracle_env(), capture_output=True, timeout=ORACLE_TIMEOUT, check=False
        )
    except (OSError, subprocess.SubprocessError) as error:
        raise CannotRun(f"cannot run {shlex.join(command)}: {error}") from error
    if result.returncode != 0:
        detail = _first_line(result.stderr.decode("utf-8", "replace"))
        raise CannotRun(f"{shlex.join(command)} exited {result.returncode}: {detail}")
    return result.stdout.decode("utf-8", "replace").strip()


def run_oracle(
    inputs: dict[str, bytes],
    rustfmt: str,
    cwd: Path,
    drop: frozenset = frozenset(),
) -> tuple[list[OracleOutcome], set[str]]:
    """Feed each file's bytes to rustfmt on stdin; returns each file's
    outcome and the set of files fed. `drop` leaves files out, so a test can
    see the coverage check fire."""
    command = oracle_command(rustfmt)
    env = _oracle_env()
    fed: set[str] = set()

    def feed(rel: str) -> OracleOutcome:
        fed.add(rel)
        try:
            result = subprocess.run(
                command,
                input=inputs[rel],
                stdout=subprocess.DEVNULL,
                stderr=subprocess.PIPE,
                cwd=cwd,
                env=env,
                timeout=ORACLE_TIMEOUT,
                check=False,
            )
        except subprocess.TimeoutExpired:
            return OracleOutcome(rel, "error", detail=f"rustfmt took over {ORACLE_TIMEOUT} s")
        except OSError as error:
            return OracleOutcome(rel, "error", detail=f"cannot run {shlex.join(command)}: {error}")
        return classify_oracle(rel, result.returncode, result.stderr.decode("utf-8", "replace"))

    # Largest first, so one big file does not start last and set the wall time.
    names = sorted((rel for rel in inputs if rel not in drop), key=lambda rel: -len(inputs[rel]))
    with concurrent.futures.ThreadPoolExecutor(max_workers=ORACLE_WORKERS) as pool:
        outcomes = list(pool.map(feed, names))
    return outcomes, fed


# ---------------------------------------------------------------------------
# cfg evaluation
# ---------------------------------------------------------------------------

CFG_BARE_KEYS = frozenset({"test", "unix", "windows", "debug_assertions"})
CFG_VALUE_KEYS = frozenset({"feature", "target_os", "target_family", "panic"})
CFG_PROBE_KEY = "chan_gate_probe"
PANIC_STRATEGY = "unwind"


@dataclass(frozen=True)
class Configuration:
    os: str
    features: frozenset
    test: bool
    debug_assertions: bool

    @property
    def family(self) -> str:
        return "windows" if self.os == "windows" else "unix"


@dataclass(frozen=True)
class CfgPredicate:
    op: str
    value: Optional[str]
    args: tuple
    line: int
    col: int


class CfgError(Exception):
    def __init__(self, message: str, line: int, col: int) -> None:
        super().__init__(f"{line}:{col}: {message}")
        self.message = message
        self.line = line
        self.col = col


def configurations(policy: "PolicyConfig", test: bool) -> list[Configuration]:
    """Each target OS with each feature set, under both debug_assertions
    profiles."""
    return [
        Configuration(os_name, frozenset(features), test, debug)
        for os_name in policy.target_oses
        for features in policy.feature_sets
        for debug in (False, True)
    ]


def parse_cfg_predicate(trees: list, anchor: Token) -> CfgPredicate:
    """The one predicate inside `cfg(...)`; raises CfgError."""
    parts = split_top(trees, ",")
    if len(parts) == 2 and not parts[1]:
        parts.pop()
    if len(parts) != 1 or not parts[0]:
        raise CfgError("`cfg` takes exactly one predicate", anchor.line, anchor.col)
    return _cfg_predicate(parts[0], anchor)


def _cfg_predicate(trees: list, anchor: Token) -> CfgPredicate:
    head = trees[0]
    if not (isinstance(head, Token) and head.kind in (IDENT, RAW_IDENT)):
        line, col = tree_position(head)
        raise CfgError("expected a cfg key", line, col)
    # rustc reads `r#unix` as `unix`, so a raw key is checked as its name.
    key = ident_name(head)
    if len(trees) == 1:
        args, value, form = (), None, "bare"
    elif len(trees) == 2 and _is_group(trees[1], "("):
        form = "list"
        value = None
        parts = split_top(trees[1].children, ",")
        if parts and not parts[-1]:
            parts.pop()
        if any(not part for part in parts):
            raise CfgError(f"empty predicate in `{key}(..)`", head.line, head.col)
        args = tuple(_cfg_predicate(part, anchor) for part in parts)
    elif len(trees) == 3 and _is_punct(trees[1], "="):
        form = "value"
        args = ()
        value = str_value(trees[2])
        if value is None:
            line, col = tree_position(trees[2])
            raise CfgError(f"`{key} = ..` needs a plain string literal", line, col)
    else:
        raise CfgError(f"malformed cfg predicate `{key}`", head.line, head.col)
    if key in ("all", "any"):
        if form != "list":
            raise CfgError(f"`{key}` takes a predicate list", head.line, head.col)
    elif key == "not":
        if form != "list" or len(args) != 1:
            raise CfgError("`not` takes exactly one predicate", head.line, head.col)
    elif key in CFG_BARE_KEYS:
        if form != "bare":
            raise CfgError(f"`{key}` takes no value", head.line, head.col)
    elif key in CFG_VALUE_KEYS:
        if form != "value":
            raise CfgError(f"`{key}` needs `= \"..\"`", head.line, head.col)
    elif key == CFG_PROBE_KEY:
        if form == "list":
            raise CfgError(f"`{key}` takes no predicate list", head.line, head.col)
    else:
        raise CfgError(f"unknown cfg key `{key}`", head.line, head.col)
    return CfgPredicate(key, value, args, head.line, head.col)


def cfg_holds(predicate: CfgPredicate, config: Configuration) -> bool:
    op = predicate.op
    if op == "all":
        return all(cfg_holds(arg, config) for arg in predicate.args)
    if op == "any":
        return any(cfg_holds(arg, config) for arg in predicate.args)
    if op == "not":
        return not cfg_holds(predicate.args[0], config)
    if op == "test":
        return config.test
    if op == "unix":
        return config.family == "unix"
    if op == "windows":
        return config.family == "windows"
    if op == "debug_assertions":
        return config.debug_assertions
    if op == "feature":
        return predicate.value in config.features
    if op == "target_os":
        return predicate.value == config.os
    if op == "target_family":
        return predicate.value == config.family
    if op == "panic":
        return predicate.value == PANIC_STRATEGY
    if op == CFG_PROBE_KEY:
        return False
    raise AssertionError(f"unvalidated cfg key {op}")


_INVALID = "invalid"


def _cfg_of(attr: Attribute) -> Optional[CfgPredicate]:
    """The predicate of a `cfg` attribute, or None when it is malformed (the
    cfg scan reports it)."""
    if attr.cache is None:
        try:
            if attr.args is None or attr.args.delim != "(":
                raise CfgError("`cfg` needs `(..)`", attr.line, attr.col)
            attr.cache = parse_cfg_predicate(attr.args.children, attr.args.open)
        except CfgError:
            attr.cache = _INVALID
    return None if attr.cache is _INVALID else attr.cache


def _cfg_attr_of(attr: Attribute) -> Optional[tuple[Optional[CfgPredicate], list[Attribute]]]:
    """A `cfg_attr`'s predicate (None when malformed) and the attributes it
    yields, or None when the attribute list itself cannot be read."""
    if attr.cache is None:
        attr.cache = _read_cfg_attr(attr)
    return None if attr.cache is _INVALID else attr.cache


def _read_cfg_attr(attr: Attribute) -> object:
    if attr.args is None or attr.args.delim != "(":
        return _INVALID
    parts = split_top(attr.args.children, ",")
    if len(parts) < 2 or not parts[0]:
        return _INVALID
    if not parts[-1]:
        parts.pop()
    try:
        predicate: Optional[CfgPredicate] = _cfg_predicate(parts[0], attr.args.open)
    except CfgError:
        predicate = None
    produced: list[Attribute] = []
    for part in parts[1:]:
        if not part:
            return _INVALID
        anchor = part[0] if isinstance(part[0], Token) else part[0].open
        try:
            produced.append(_attribute(part, attr.inner, anchor))
        except ParseError:
            return _INVALID
    return (predicate, produced)


def effective_attrs(attrs: list[Attribute], config: Configuration) -> list[Attribute]:
    """`attrs` with each `cfg_attr` replaced by what it yields under
    `config`, nested ones included. A malformed predicate yields its
    attributes, so the module it guards is still walked."""
    out: list[Attribute] = []
    for attr in attrs:
        if attr.path != "cfg_attr":
            out.append(attr)
            continue
        expansion = _cfg_attr_of(attr)
        if expansion is None:
            continue
        predicate, produced = expansion
        if predicate is None or cfg_holds(predicate, config):
            out.extend(effective_attrs(produced, config))
    return out


def attrs_active(attrs: list[Attribute], config: Configuration) -> bool:
    """Whether every `cfg` among `attrs`, after `cfg_attr` expansion, holds
    under `config`; a malformed `cfg` counts as holding."""
    for attr in effective_attrs(attrs, config):
        if attr.path == "cfg":
            predicate = _cfg_of(attr)
            if predicate is not None and not cfg_holds(predicate, config):
                return False
    return True


def item_active(attrs: list[Attribute], configs: Iterable[Configuration]) -> bool:
    """Whether an item with `attrs` is compiled in at least one of `configs`."""
    return any(attrs_active(attrs, config) for config in configs)


# The attributes rustc reads as conditional compilation, by their plain name
# only: a path to either (`core::cfg`) names the `cfg!` macro or nothing, and
# is no `cfg` attribute.
_CFG_ATTRIBUTES = ("cfg", "cfg_attr")


def _attribute_name(children: list) -> str:
    """The path the trees inside an attribute's brackets start with, read as
    `_attribute` reads it (`unsafe(..)` unwrapped, `r#` dropped), for an
    attribute it refuses; "" when they start with no path."""
    if len(children) == 2 and _is_kw(children[0], "unsafe") and _is_group(children[1], "("):
        children = children[1].children
    prefix = ""
    if children and _is_punct(children[0], "::"):
        prefix, children = "::", children[1:]
    segments: list[str] = []
    expect_name = True
    for tree in children:
        if expect_name:
            if not (isinstance(tree, Token) and tree.kind in (IDENT, RAW_IDENT)):
                break
            segments.append(ident_name(tree))
        elif not _is_punct(tree, "::"):
            break
        expect_name = not expect_name
    return prefix + "::".join(segments) if segments else ""


def cfg_findings(trees: list, rel: str) -> list[Finding]:
    """Validate every `cfg` and `cfg_attr` attribute and `cfg!` in a file,
    wherever it sits: items, fields, statements and macro bodies, whether or
    not a traversal reaches the item. Each spelling rustc accepts is read
    as rustc reads it: a raw `r#cfg` or raw key, an attribute inside
    `unsafe(..)`, every attribute a `cfg_attr` yields at any depth whatever
    its predicate, and `cfg!` behind any path (`core::cfg!`) with any of
    its three delimiters. A path to either attribute (`core::cfg`) is not
    the built-in one and is a finding."""
    found: list[Finding] = []

    def check_attribute(children: list, anchor: Token) -> None:
        try:
            attr = _attribute(children, False, anchor)
        except ParseError:
            name = _attribute_name(children)
            if name.rsplit("::", 1)[-1] in _CFG_ATTRIBUTES:
                found.append(Finding("cfg", rel, anchor.line, anchor.col, f"malformed `{name}` attribute"))
            return
        check_parsed(attr, anchor)

    def check_parsed(attr: Attribute, anchor: Token) -> None:
        name = attr.path
        last = name.rsplit("::", 1)[-1]
        if last not in _CFG_ATTRIBUTES:
            return
        if name != last:
            found.append(
                Finding(
                    "cfg",
                    rel,
                    anchor.line,
                    anchor.col,
                    f"`{name}` is not the built-in `{last}` attribute; only the plain name gates code",
                )
            )
            return
        if attr.args is None or attr.args.delim != "(":
            found.append(Finding("cfg", rel, anchor.line, anchor.col, f"malformed `{name}` attribute"))
            return
        group = attr.args
        if name == "cfg":
            check_predicate(group.children, group.open)
            return
        parts = split_top(group.children, ",")
        if len(parts) < 2 or not parts[0]:
            found.append(
                Finding("cfg", rel, anchor.line, anchor.col, "`cfg_attr` needs a predicate and an attribute list")
            )
            return
        if not parts[-1]:
            parts.pop()
        try:
            _cfg_predicate(parts[0], group.open)
        except CfgError as error:
            found.append(Finding("cfg", rel, error.line, error.col, error.message))
        for part in parts[1:]:
            if not part:
                found.append(Finding("cfg", rel, group.open.line, group.open.col, "empty attribute in `cfg_attr`"))
                continue
            sub_anchor = part[0] if isinstance(part[0], Token) else part[0].open
            try:
                produced = _attribute(part, False, sub_anchor)
            except ParseError as error:
                found.append(Finding("cfg", rel, error.line, error.col, f"malformed attribute in `cfg_attr`: {error.message}"))
                continue
            check_parsed(produced, sub_anchor)

    def check_predicate(children: list, anchor: Token) -> None:
        try:
            parse_cfg_predicate(children, anchor)
        except CfgError as error:
            found.append(Finding("cfg", rel, error.line, error.col, error.message))

    def scan(children: list) -> None:
        count = len(children)
        for position, tree in enumerate(children):
            if isinstance(tree, Group):
                scan(tree.children)
                continue
            if tree.kind == PUNCT and tree.text == "#":
                nxt = children[position + 1] if position + 1 < count else None
                if _is_punct(nxt, "!"):
                    nxt = children[position + 2] if position + 2 < count else None
                if _is_group(nxt, "["):
                    check_attribute(nxt.children, tree)
            elif tree.kind in (IDENT, RAW_IDENT) and ident_name(tree) == "cfg" and position + 2 < count:
                group = children[position + 2]
                if _is_punct(children[position + 1], "!") and isinstance(group, Group):
                    check_predicate(group.children, group.open)

    scan(trees)
    return found


# ---------------------------------------------------------------------------
# Reachability and classes
# ---------------------------------------------------------------------------

CLASS_TRUSTED = "trusted"
CLASS_PROBE = "probe-only"
CLASS_WALKED = "walked"
CLASS_TEST = "test-only"
CLASS_UNREACHED = "unreached"
CLASSES = (CLASS_WALKED, CLASS_TEST, CLASS_TRUSTED, CLASS_PROBE, CLASS_UNREACHED)


@dataclass
class SourceFile:
    """One Rust file the walk enumerated: its bytes, parse and reach."""

    rel: str
    path: Path
    data: Optional[bytes] = field(default=None, repr=False)
    text: Optional[str] = field(default=None, repr=False)
    tokens: Optional[list] = field(default=None, repr=False)
    trees: Optional[list] = field(default=None, repr=False)
    inner_attrs: list = field(default_factory=list, repr=False)
    items: list = field(default_factory=list, repr=False)
    readable: bool = False
    parsed: bool = False
    module_paths: set = field(default_factory=set)
    # The configurations each module path is reached under, both traversals.
    module_configs: dict = field(default_factory=dict, repr=False)
    prod_configs: set = field(default_factory=set, repr=False)
    test_configs: set = field(default_factory=set, repr=False)
    klass: str = CLASS_UNREACHED

    @property
    def prod(self) -> bool:
        return bool(self.prod_configs)

    @property
    def test(self) -> bool:
        return bool(self.test_configs)


def relative_name(root: Path, path: Path) -> str:
    try:
        return path.relative_to(root).as_posix()
    except ValueError:
        return Path(os.path.relpath(path, root)).as_posix()


def load_source(root: Path, path: Path, findings: list[Finding]) -> SourceFile:
    """Read, lex and parse one file, recording a finding for each failure."""
    rel = relative_name(root, path)
    source = SourceFile(rel, path)
    try:
        source.data = path.read_bytes()
        source.text = source.data.decode("utf-8")
    except OSError as error:
        findings.append(Finding("unreadable", rel, 0, 0, f"cannot read: {error.strerror or error}"))
        source.data = None
        return source
    except UnicodeDecodeError as error:
        findings.append(Finding("unreadable", rel, 0, 0, f"not UTF-8: {error.reason} at byte {error.start}"))
        source.data = None
        return source
    source.readable = True
    try:
        source.tokens, source.trees, source.inner_attrs, source.items = parse_file_text(source.text)
    except DelimiterError as error:
        findings.append(Finding("delimiter", rel, error.line, error.col, error.message))
        return source
    except LexError as error:
        findings.append(Finding("lex", rel, error.line, error.col, error.message))
        return source
    except ParseError as error:
        findings.append(Finding("parse", rel, error.line, error.col, error.message))
        return source
    source.parsed = True
    return source


class ModuleWalk:
    """The module tree from the crate root under each configuration."""

    def __init__(self, root: Path, policy: "PolicyConfig", sources: dict[Path, SourceFile], findings: list[Finding]) -> None:
        self.root = root
        self.policy = policy
        self.sources = sources
        self.findings = findings
        self.reported: set[Finding] = set()
        self.exists: dict[Path, bool] = {}

    def source(self, path: Path) -> SourceFile:
        if path not in self.sources:
            self.sources[path] = load_source(self.root, path, self.findings)
        return self.sources[path]

    def is_file(self, path: Path) -> bool:
        if path not in self.exists:
            self.exists[path] = path.is_file()
        return self.exists[path]

    def report(self, finding: Finding) -> None:
        if finding not in self.reported:
            self.reported.add(finding)
            self.findings.append(finding)

    def traverse(self, config: Configuration) -> None:
        crate_root = Path(os.path.normpath(self.root / self.policy.crate_root))
        stack: list[tuple[Path, str, Path, Optional[str], tuple]] = [
            (crate_root, "crate", crate_root.parent, None, ())
        ]
        while stack:
            path, module, directory, relative, ancestors = stack.pop()
            source = self.source(path)
            if source.parsed and not attrs_active(source.inner_attrs, config):
                continue
            source.module_paths.add(module)
            source.module_configs.setdefault(module, set()).add(config)
            (source.test_configs if config.test else source.prod_configs).add(config)
            if source.parsed:
                self.visit(source, source.items, module, directory, relative, ancestors + (path,), config, stack)

    def visit(
        self,
        source: SourceFile,
        items: list[Item],
        module: str,
        directory: Path,
        relative: Optional[str],
        ancestors: tuple,
        config: Configuration,
        stack: list,
    ) -> None:
        for item in items:
            if item.kind != "mod" or not attrs_active(item.attrs, config):
                continue
            attrs = effective_attrs(item.attrs, config)
            path_attr = next((attr for attr in attrs if attr.path == "path"), None)
            child = f"{module}::{item.name}"
            location = None
            if path_attr is not None:
                location = str_value(path_attr.value[0]) if len(path_attr.value) == 1 else None
                if not location:
                    self.report(
                        Finding("module", source.rel, path_attr.line, path_attr.col, "`#[path]` needs a plain string")
                    )
                    continue
            if item.inline:
                if not attrs_active(item.inner_attrs, config):
                    continue
                if location is not None:
                    inner_dir = directory / location
                else:
                    inner_dir = (directory / relative if relative else directory) / item.name
                self.visit(source, item.items, child, inner_dir, None, ancestors, config, stack)
                continue
            if location is not None:
                target = Path(os.path.normpath(directory / location))
                if not self.is_file(target):
                    self.report(
                        Finding(
                            "module",
                            source.rel,
                            item.line,
                            item.col,
                            f"`#[path]` of `mod {item.name}` names no file: {relative_name(self.root, target)}",
                        )
                    )
                    continue
                child_relative = None
            else:
                base = directory / relative if relative else directory
                flat = Path(os.path.normpath(base / f"{item.name}.rs"))
                nested = Path(os.path.normpath(base / item.name / "mod.rs"))
                flat_exists, nested_exists = self.is_file(flat), self.is_file(nested)
                if flat_exists == nested_exists:
                    state = "both" if flat_exists else "neither of"
                    self.report(
                        Finding(
                            "module",
                            source.rel,
                            item.line,
                            item.col,
                            f"`mod {item.name};` resolves to {state} "
                            f"{relative_name(self.root, flat)} and {relative_name(self.root, nested)}",
                        )
                    )
                    continue
                target = flat if flat_exists else nested
                child_relative = item.name if flat_exists else None
            if target in ancestors:
                self.report(
                    Finding("module", source.rel, item.line, item.col, f"`mod {item.name}` loads its own ancestor")
                )
                continue
            stack.append((target, child, target.parent, child_relative, ancestors))


def _mentions_probe_key(attrs: list[Attribute], key: str) -> bool:
    for attr in attrs:
        if attr.path not in ("cfg", "cfg_attr") or attr.args is None:
            continue
        if any(
            token.kind in (IDENT, RAW_IDENT) and ident_name(token) == key for token in iter_tokens(attr.args.children)
        ):
            return True
    return False


def _probe_declaration_problem(source: SourceFile, item: Item, top_level: bool, policy: "PolicyConfig") -> Optional[str]:
    """Why `item` is not the one probe-only declaration, or None when it is."""
    if source.rel != policy.probe_file or not top_level:
        return f"only `mod {policy.probe_module};` at the top of {policy.probe_file} may be gated on `{CFG_PROBE_KEY}`"
    if policy.probe_parent_module not in source.module_paths:
        return f"{policy.probe_file} is not module `{policy.probe_parent_module}`"
    if item.name != policy.probe_module or item.inline:
        return f"only `mod {policy.probe_module};` may be gated on `{CFG_PROBE_KEY}`"
    if item.vis:
        return f"`mod {policy.probe_module};` takes no visibility"
    cfgs = [attr for attr in item.attrs if attr.path == "cfg"]
    if any(attr.path in ("cfg_attr", "path") for attr in item.attrs) or len(cfgs) != 1:
        return f"`mod {policy.probe_module};` needs exactly one `cfg` and no `cfg_attr` or `path`"
    predicate = _cfg_of(cfgs[0])
    expected = sorted(policy.probe_values)
    if predicate is None or predicate.op != "any":
        return f"the `cfg` of `mod {policy.probe_module};` must be `any(..)` over {CFG_PROBE_KEY} values"
    values = []
    for arg in predicate.args:
        if arg.op != CFG_PROBE_KEY or arg.value is None:
            return f"the `any(..)` of `mod {policy.probe_module};` holds `{arg.op}`; only `{CFG_PROBE_KEY} = \"..\"` is allowed"
        values.append(arg.value)
    if len(values) != len(set(values)):
        return f"the `any(..)` of `mod {policy.probe_module};` repeats a value"
    if sorted(values) != expected:
        return (
            f"the `any(..)` of `mod {policy.probe_module};` must hold exactly "
            f"{', '.join(expected)}; it holds {', '.join(sorted(values)) or 'nothing'}"
        )
    return None


def probe_only_file(
    root: Path, policy: "PolicyConfig", sources: dict[Path, SourceFile], findings: list[Finding]
) -> Optional[Path]:
    """The file the one probe-only declaration names; every other module
    gated on the probe key is a finding."""
    probe: Optional[Path] = None
    for source in list(sources.values()):
        if not source.parsed:
            continue
        stack: list[tuple[Item, bool]] = [(item, True) for item in source.items]
        while stack:
            item, top_level = stack.pop()
            if item.kind == "mod" and item.inline:
                stack.extend((child, False) for child in item.items)
            if item.kind != "mod" or not (
                _mentions_probe_key(item.attrs, CFG_PROBE_KEY)
                or _mentions_probe_key(item.inner_attrs, CFG_PROBE_KEY)
            ):
                continue
            problem = _probe_declaration_problem(source, item, top_level, policy)
            if problem is None and probe is not None:
                problem = "a second probe-only declaration"
            if problem is not None:
                findings.append(Finding("probe-module", source.rel, item.line, item.col, problem))
                continue
            directory = source.path.parent
            flat = Path(os.path.normpath(directory / f"{item.name}.rs"))
            nested = Path(os.path.normpath(directory / item.name / "mod.rs"))
            if flat.is_file() == nested.is_file():
                state = "both" if flat.is_file() else "neither of"
                findings.append(
                    Finding(
                        "module",
                        source.rel,
                        item.line,
                        item.col,
                        f"`mod {item.name};` resolves to {state} "
                        f"{relative_name(root, flat)} and {relative_name(root, nested)}",
                    )
                )
                continue
            probe = flat if flat.is_file() else nested
    return probe


def probe_item_findings(source: SourceFile) -> list[Finding]:
    """Every `use` and `mod` item of the probe-only file, at any depth. Each
    probe names its subjects by path and rests on module privacy: an import
    could rename what a probe names, and a child module would load source
    that no traversal and no name rule reads. `use<..>` is a precise-capture
    bound, not an item."""
    found: list[Finding] = []
    tokens = source.tokens if source.parsed and source.tokens else []
    for index, token in enumerate(tokens):
        if token.kind != IDENT or token.text not in ("use", "mod"):
            continue
        if token.text == "use" and index + 1 < len(tokens) and _is_punct(tokens[index + 1], "<"):
            continue
        found.append(
            Finding(
                "probe-item",
                source.rel,
                token.line,
                token.col,
                f"`{token.text}` item in the probe-only file; it imports nothing and declares no module",
            )
        )
    return found


def _under(module: str, prefix: str) -> bool:
    return module == prefix or module.startswith(prefix + "::")


def assign_classes(
    sources: dict[Path, SourceFile], probe: Optional[Path], policy: "PolicyConfig", findings: list[Finding]
) -> None:
    for path, source in sources.items():
        reached = source.prod or source.test
        if probe is not None and path == probe:
            source.klass = CLASS_PROBE
            if reached:
                findings.append(
                    Finding("class", source.rel, 0, 0, "the probe-only file is also reached by a module traversal")
                )
            findings.extend(probe_item_findings(source))
            continue
        if not reached:
            source.klass = CLASS_UNREACHED
            findings.append(
                Finding("unreached", source.rel, 0, 0, "no `mod` declaration reaches this file in any configuration")
            )
            continue
        trusted = [module for module in source.module_paths if _under(module, policy.trusted_module)]
        if trusted and len(trusted) == len(source.module_paths):
            source.klass = CLASS_TRUSTED
            continue
        if trusted:
            findings.append(
                Finding(
                    "class",
                    source.rel,
                    0,
                    0,
                    f"mounted both inside and outside {policy.trusted_module}: "
                    + ", ".join(sorted(source.module_paths)),
                )
            )
        source.klass = CLASS_WALKED if source.prod else CLASS_TEST


# ---------------------------------------------------------------------------
# Writer inventory
# ---------------------------------------------------------------------------


@dataclass(frozen=True)
class InventoryMethod:
    name: str
    rel: str
    line: int
    col: int


def is_workspace_self_type(trees: list, name: str = "Workspace") -> bool:
    """`Workspace`, a path ending in it, or either with generic arguments or
    in parentheses."""
    trees = _unparenthesized(trees)
    if not trees:
        return False
    end = len(trees)
    for position, tree in enumerate(trees):
        if _is_punct(tree, "<"):
            end = position
            break
    path = _path_text(trees[:end])
    return path is not None and path.split("::")[-1] == name


def inherent_workspace_impls(items: list[Item]) -> Iterator[Item]:
    for item in walk_items(items):
        if item.kind == "impl" and not item.trait_ref and not item.negative and is_workspace_self_type(item.self_type):
            yield item


# Items the parser reads whole: a container's children are items the walk
# yields itself, and a `use` or `type` item is read as its leaves or its
# type, so only the groups inside them are left as token trees.
_ITEMS_READ_WHOLE = frozenset({"mod", "impl", "trait", "extern_block", "use", "type"})


def _body_levels(items: list[Item]) -> Iterator[tuple[list, Optional[Token]]]:
    """Each run of sibling trees the item parser leaves as token trees, with
    the token closing it: every tree of any other item (a fn with its
    body, a `const` or `static` with its initializer, a macro invocation or
    a `macro_rules!` body), the groups in an item it reads whole other
    than a container's body, and every group inside those, at any depth."""

    def descend(trees: list, end: Optional[Token]) -> Iterator[tuple[list, Optional[Token]]]:
        yield trees, end
        for tree in trees:
            if isinstance(tree, Group):
                yield from descend(tree.children, tree.close)

    for item in walk_items(items):
        if item.kind in _ITEMS_READ_WHOLE:
            for tree in item.tokens:
                if isinstance(tree, Group) and tree is not item.body:
                    yield from descend(tree.children, tree.close)
        else:
            yield from descend(item.tokens, None)


def _inherent_impl_head(trees: list, position: int) -> Optional[list]:
    """The self type when the `impl` keyword at `trees[position]` heads an
    inherent impl block, else None (a trait or negative impl, or `impl
    Trait` in a type ending at `,`, `>` or `)`). `impl Trait` in a return
    type is followed by the fn body and comes back too, naming a trait,
    which the caller's `Workspace` test rejects."""
    parser = _Parser(trees, None)
    parser.index = position + 1
    try:
        if parser._impl_generics_follow():
            parser.generics()
        if _is_punct(parser.peek(), "!"):
            return None
        head = parser.take_until(frozenset({"where"}), frozenset({";"}), True)
    except ParseError:
        return None
    if not head or not (_is_kw(parser.peek(), "where") or _is_group(parser.peek(), "{")):
        return None
    depth = 0
    for tree in head:
        if isinstance(tree, Token) and tree.kind == PUNCT and tree.text in _ANGLE_DELTA:
            depth += _ANGLE_DELTA[tree.text]
        elif depth == 0 and _is_kw(tree, "for"):
            return None
    return head


def _crate_rooted(trees: list) -> list:
    """`trees` with each `$` before `crate` dropped: in a `macro_rules!`
    body `$crate` is the crate root, so `$crate::Workspace` names it."""
    return [
        tree
        for index, tree in enumerate(trees)
        if not (_is_punct(tree, "$") and index + 1 < len(trees) and _is_kw(trees[index + 1], "crate"))
    ]


def nested_workspace_impls(items: list[Item], rel: str, findings: list[Finding]) -> list[Item]:
    """The inherent `impl Workspace` blocks the item walk does not reach:
    inside fn bodies, `const` and `static` initializers (`const _: () = {
    .. };` included), nested blocks, closures and macro token trees, at any
    depth. Each is parsed as an impl item, so its methods count at depth
    one of their own block like any other; one that cannot be parsed is a
    finding, since its methods cannot be counted."""
    impls: list[Item] = []
    for trees, end in _body_levels(items):
        for position, tree in enumerate(trees):
            if not _is_kw(tree, "impl"):
                continue
            head = _inherent_impl_head(trees, position)
            if head is None or not is_workspace_self_type(_crate_rooted(head)):
                continue
            parser = _Parser(trees, end)
            parser.index = position
            impl = Item(kind="", name="", vis="", attrs=[], line=tree.line, col=tree.col)
            try:
                parser.parse_impl(impl)
            except ParseError as error:
                findings.append(
                    Finding(
                        "inventory-nested",
                        rel,
                        error.line,
                        error.col,
                        f"cannot read the `impl Workspace` block at {tree.line}:{tree.col} ({error.message}); "
                        "the inventory cannot count its methods",
                    )
                )
                continue
            impls.append(impl)
    return impls


def _module_items(items: list[Item]) -> Iterator[Item]:
    """The items of a file and of its inline modules, where a `type` is an
    alias rather than an associated type."""
    for item in items:
        yield item
        if item.kind == "mod" and item.inline:
            yield from _module_items(item.items)


def _names_workspace(trees: list) -> bool:
    return any(token.kind in (IDENT, RAW_IDENT) and ident_name(token) == "Workspace" for token in iter_tokens(trees))


def _renames_workspace(leaf: UseLeaf) -> bool:
    path = leaf.path[:-1] if leaf.path and leaf.path[-1] == "self" else leaf.path
    return bool(path) and path[-1] == "Workspace" and leaf.alias not in (None, "_", "Workspace")


def _alias_finding(rel: str, line: int, col: int, spelling: str) -> Finding:
    return Finding(
        "inventory-alias",
        rel,
        line,
        col,
        f"{spelling} names `Workspace` another way; an `impl` block through it would hide its methods "
        "from the inventory",
    )


def workspace_alias_findings(items: list[Item], rel: str) -> list[Finding]:
    """`use .. as` renames of `Workspace` and `type` aliases of it, in
    modules and in bodies. The inventory knows an `impl` block by the
    literal `Workspace` it names, so a second name for the type would let
    an `impl` through it add public methods unseen. An associated `type` of
    an impl or trait at module level is no alias and is not read; one inside
    a body is read as an alias, which only widens the check. A `use` or
    `type` in a body that cannot be read and names `Workspace` is a finding
    too."""
    found: list[Finding] = []
    for item in _module_items(items):
        if item.kind == "use":
            for leaf in item.use_leaves:
                if _renames_workspace(leaf):
                    found.append(_alias_finding(rel, leaf.line, leaf.col, f"`use .. as {leaf.alias}`"))
        elif item.kind == "type" and item.name != "Workspace" and is_workspace_self_type(item.ty):
            found.append(_alias_finding(rel, item.line, item.col, f"`type {item.name}`"))
    for trees, end in _body_levels(items):
        for start, stop, leaves, error in _use_declarations(trees):
            if error is not None and _names_workspace(trees[start:stop]):
                found.append(_alias_finding(rel, error.line, error.col, "a `use` that cannot be read"))
            for leaf in leaves or ():
                if _renames_workspace(leaf):
                    found.append(_alias_finding(rel, leaf.line, leaf.col, f"`use .. as {leaf.alias}`"))
        for position, tree in enumerate(trees):
            if not _is_kw(tree, "type"):
                continue
            parser = _Parser(trees, end)
            parser.index = position
            alias = Item(kind="", name="", vis="", attrs=[], line=tree.line, col=tree.col)
            try:
                parser.parse_type_alias(alias, TRAIT)
            except ParseError as error:
                stop = position
                while stop < len(trees) and not _is_punct(trees[stop], ";"):
                    stop += 1
                if _names_workspace(trees[position:stop]):
                    found.append(_alias_finding(rel, error.line, error.col, "a `type` that cannot be read"))
                continue
            if alias.name != "Workspace" and is_workspace_self_type(_crate_rooted(alias.ty)):
                found.append(_alias_finding(rel, tree.line, tree.col, f"`type {alias.name}`"))
    return found


def workspace_inventory(root: Path, policy: "PolicyConfig", findings: list[Finding]) -> tuple[list[InventoryMethod], int]:
    """The bare `pub fn`s at depth one of every inherent `impl Workspace`
    block, at module level, in inline modules and nested in bodies and
    initializers, and the number of files read. A second name for
    `Workspace` is a finding, since an `impl` through it would go uncounted."""
    methods: list[InventoryMethod] = []
    directory = root / policy.workspace_src
    files = sorted(directory.rglob("*.rs"))
    for path in files:
        source = load_source(root, path, findings)
        if not source.parsed:
            continue
        findings.extend(workspace_alias_findings(source.items, source.rel))
        impls = list(inherent_workspace_impls(source.items))
        impls += nested_workspace_impls(source.items, source.rel, findings)
        for impl in impls:
            for item in impl.items:
                if item.kind == "macro_call":
                    findings.append(
                        Finding(
                            "inventory-macro",
                            source.rel,
                            item.line,
                            item.col,
                            f"macro `{item.macro_path}!` inside `impl Workspace` may define methods the inventory cannot see",
                        )
                    )
                elif item.kind == "fn" and item.vis == "pub":
                    methods.append(InventoryMethod(item.name, source.rel, item.line, item.col))
    return methods, len(files)


def inventory_findings(methods: list[InventoryMethod], policy: "PolicyConfig") -> list[Finding]:
    found: list[Finding] = []
    seen: dict[str, InventoryMethod] = {}
    for method in methods:
        first = seen.get(method.name)
        if first is not None:
            found.append(
                Finding(
                    "inventory-duplicate",
                    method.rel,
                    method.line,
                    method.col,
                    f"`pub fn {method.name}` is also defined at {first.rel}:{first.line}",
                )
            )
            continue
        seen[method.name] = method
        if method.name not in policy.inventory:
            found.append(
                Finding(
                    "inventory-unlisted",
                    method.rel,
                    method.line,
                    method.col,
                    f"`pub fn {method.name}` of `impl Workspace` is not in the inventory table; class it",
                )
            )
    for name, klass in sorted(policy.inventory.items()):
        if name not in seen:
            found.append(
                Finding(
                    "inventory-stale",
                    policy.workspace_src,
                    0,
                    0,
                    f"inventory entry `{name}` ({klass}) names no `pub fn` of an `impl Workspace` block",
                )
            )
    return found


def op_name_findings(
    sources: Iterable[SourceFile], inventory_names: set[str]
) -> list[Finding]:
    """`op_*` fns in walked or trusted files whose name is also an inventory
    name, free fns at module level and in inline modules as well as the fns
    of impls and traits: the gated operations and the writers stay
    disjoint."""
    found: list[Finding] = []
    for source in sources:
        if source.klass not in (CLASS_WALKED, CLASS_TRUSTED) or not source.parsed:
            continue
        for item in walk_items(source.items):
            if item.kind == "fn" and item.name.startswith("op_") and item.name in inventory_names:
                found.append(
                    Finding(
                        "op-name",
                        source.rel,
                        item.line,
                        item.col,
                        f"`{item.name}` is both a gated operation and a writer inventory name",
                    )
                )
    return found


# ---------------------------------------------------------------------------
# Name rules
# ---------------------------------------------------------------------------

# Keywords that can be path segments.
_PATH_KEYWORDS = frozenset({"self", "super", "crate", "Self"})
# The head of a path that follows `<T as Trait>`: it names no module.
_QUALIFIED = "<qualified>"
_SCOPE_SERIAL = itertools.count()


@dataclass(frozen=True)
class ImportLink:
    """One `use` leaf, extern crate rename or type alias a path went
    through."""

    rel: str
    line: int
    text: str

    def render(self) -> str:
        return f"`{self.text}` ({self.rel}:{self.line})"


# A configuration mask has bit i set for the resolver's i-th configuration;
# this one holds under every configuration.
EVERY_CONFIG = -1


@dataclass(frozen=True)
class Resolution:
    """One candidate meaning of a path. Crate-internal paths start with
    `crate`, extern ones with the crate's name; `chain` holds the links it
    went through, `imported` whether an import or a glob named it and
    `configs` the mask of configurations under which it is the meaning."""

    path: tuple
    chain: tuple = ()
    imported: bool = False
    configs: int = EVERY_CONFIG


@dataclass(frozen=True)
class Reference:
    """A path as written at one site with every meaning it has there: the
    resolved form each name pass asks the resolver for. `written` holds the
    segments as spelled (a leading `::` and the `<qualified>` head kept),
    `configs` the mask of configurations the site is compiled in, and
    `meanings` its candidate resolutions, each under a nonzero part of
    `configs`. Meanings may overlap (a glob adds a candidate beside a
    binding); a rule fires when any meaning is denied."""

    written: tuple
    rel: str
    line: int
    col: int
    configs: int
    meanings: tuple

    @property
    def text(self) -> str:
        return _path_display(self.written)

    @property
    def paths(self) -> tuple:
        return tuple(meaning.path for meaning in self.meanings)


@dataclass(eq=False)
class Binding:
    """A name one `use` leaf (or alias) brings into a scope: the path it
    names as written, resolved where the `use` sits, under the
    configurations of `configs`."""

    target: tuple
    link: ImportLink
    module: str
    blocks: tuple
    configs: int = EVERY_CONFIG


@dataclass(eq=False)
class Scope:
    """The names of one module or block: bindings by name, globs and the
    names of its own items, each with the mask of configurations it is
    defined in. `items` holds the items that can name a path's prefix
    (modules, types, traits); `values` the `fn`, `const` and `static` items,
    which live in the value namespace only. `key` is a module's path; a
    block's is its module's path plus an anonymous `{line:col}` segment,
    under which its block-level modules nest."""

    names: dict = field(default_factory=dict)
    globs: list = field(default_factory=list)
    items: dict = field(default_factory=dict)
    values: dict = field(default_factory=dict)
    key: str = ""
    serial: int = field(default_factory=lambda: next(_SCOPE_SERIAL))


# Item kinds in the value namespace only: a `fn`, `const` or `static` named
# `std` does not hide the crate `std` in `std::fs::write`.
_VALUE_ITEMS = frozenset({"fn", "const", "static"})


def _defined(scope: Scope, name: str, last: bool) -> int:
    """The configurations `scope` defines `name` in, as a path's last
    segment (any item) or as a segment followed by `::` (an item that can
    name a path prefix)."""
    found = scope.items.get(name, 0)
    return found | scope.values.get(name, 0) if last else found


@dataclass(eq=False)
class AliasType:
    """A `type` alias's whole aliased type, read in the module and blocks it
    is written in under its configurations: what an alias of a non-path
    type, or of a path with generic arguments, holds."""

    ty: tuple
    module: str
    blocks: tuple
    configs: int


def _path_display(path: tuple) -> str:
    if path and path[0] == "::":
        return "::" + "::".join(path[1:])
    return "::".join(path)


def use_target(leaf: UseLeaf) -> tuple:
    """The path a `use` leaf names: a group's trailing `self` names its
    parent."""
    path = leaf.path
    if not leaf.glob and len(path) > 1 and path[-1] == "self":
        path = path[:-1]
    return path


def bind_leaves(
    scope: Scope, leaves: Iterable[UseLeaf], rel: str, module: str, blocks: tuple, configs: int = EVERY_CONFIG
) -> None:
    for leaf in leaves:
        target = use_target(leaf)
        text = _path_display(leaf.path) + ("::*" if leaf.glob else "")
        if leaf.alias is not None:
            text += f" as {leaf.alias}"
        binding = Binding(target, ImportLink(rel, leaf.line, f"use {text}"), module, blocks, configs)
        if leaf.glob:
            scope.globs.append(binding)
            continue
        name = leaf.alias if leaf.alias is not None else target[-1]
        # `as _` imports nothing nameable.
        if name in ("_", "::", "self", "super", "crate"):
            continue
        scope.names.setdefault(name, []).append(binding)


def _unique(resolutions: Iterable[Resolution]) -> list[Resolution]:
    """Each (path, chain) once, under the union of its configurations."""
    merged: dict = {}
    for resolution in resolutions:
        key = (resolution.path, resolution.chain)
        found = merged.get(key)
        if found is None:
            merged[key] = resolution
        else:
            merged[key] = dataclasses.replace(
                found, imported=found.imported or resolution.imported, configs=found.configs | resolution.configs
            )
    return list(merged.values())


def _config_order(config: Configuration) -> tuple:
    return (config.test, config.os, tuple(sorted(config.features)), config.debug_assertions)


class NameResolver:
    """Resolves paths through the `use` items, extern crate renames, path
    type aliases and inline modules of every reached module, whatever its
    class, so a re-export in a trusted or test-only module is followed too,
    and through the same items a scan declares in a block.

    Every binding and item definition holds under a mask of configurations:
    its own `cfg` and `cfg_attr` over those of the module or block around
    it, a file module's being the configurations the traversals reach it
    under. A path resolves separately in each configuration of its site: the
    innermost scope that binds or defines its first segment in that
    configuration wins there, and the meanings of all its configurations are
    unioned. A `fn`, `const` or `static` defines only a one-segment path's
    name: it never stands for a longer path's first segment. A name no
    scope binds is an extern crate root; a glob adds its target as a
    further candidate, so a path may have several meanings."""

    def __init__(self, sources: Iterable[SourceFile], universe: Optional[Iterable[Configuration]] = None) -> None:
        sources = list(sources)
        if universe is None:
            universe = {config for source in sources for config in (*source.prod_configs, *source.test_configs)}
        self.universe: tuple = tuple(sorted(universe, key=_config_order))
        self.bits: dict = {config: 1 << index for index, config in enumerate(self.universe)}
        # Modules read without a traversal hold under one configuration that
        # stands for all.
        self.all = (1 << len(self.universe)) - 1 if self.universe else 1
        self.modules: dict[str, Scope] = {}
        self.module_configs: dict[str, int] = {}
        self.variants: dict[str, frozenset] = {}
        # Type aliases by the link an alias of a path adds to a chain and by
        # the path an alias of anything else resolves to, each keyed again
        # by its item's place so a block read twice records it once.
        self.aliases: dict[object, dict] = {}
        self._memo: dict = {}
        self._masks: dict = {}
        self._blocks: set = set()
        for source in sources:
            if source.parsed:
                for module in sorted(source.module_paths):
                    reached = source.module_configs.get(module) or source.prod_configs | source.test_configs
                    self._add_module(source.rel, module, source.items, self.mask(reached) if reached else self.all)

    def mask(self, configs: Iterable[Configuration]) -> int:
        """The mask of `configs`."""
        if not self.universe:
            return self.all
        key = configs if isinstance(configs, frozenset) else frozenset(configs)
        found = self._masks.get(key)
        if found is None:
            found = 0
            for config in key:
                found |= self.bits.get(config, 0)
            self._masks[key] = found
        return found

    def configs_of(self, configs: int) -> frozenset:
        """The configurations of the mask `configs`."""
        return frozenset(config for config, bit in self.bits.items() if configs & bit)

    def holds(self, attrs: list[Attribute], configs: int) -> int:
        """The part of `configs` under which `attrs` hold: every `cfg`
        among them after `cfg_attr` expansion (a malformed one holds; the
        cfg scan reports it)."""
        if not self.universe or not any(attr.path in ("cfg", "cfg_attr") for attr in attrs):
            return configs
        held = 0
        for config, bit in self.bits.items():
            if configs & bit and attrs_active(attrs, config):
                held |= bit
        return held

    def _add_module(self, rel: str, module: str, items: list[Item], configs: int) -> None:
        scope = self.modules.setdefault(module, Scope(key=module))
        self.module_configs[module] = self.module_configs.get(module, 0) | configs
        for item in items:
            active = self.holds(item.attrs, configs)
            if active:
                self.declare(scope, rel, module, (), item, active)

    def declare(self, scope: Scope, rel: str, module: str, blocks: tuple, item: Item, configs: int) -> None:
        """Record what `item` binds or defines in `scope`, a module's or a
        block's (then the last of `blocks`), under `configs`: the
        configurations its own attributes and the scope leave it in."""
        kind = item.kind
        if kind == "use":
            bind_leaves(scope, item.use_leaves, rel, module, blocks, configs)
            return
        if kind == "extern_crate":
            name = item.rename or item.name
            if name not in ("_", "self"):
                text = f"extern crate {item.name}" + (f" as {item.rename}" if item.rename else "")
                # `extern crate self as me;` names this crate's root.
                target = ("crate",) if item.name == "self" else ("::", item.name)
                scope.names.setdefault(name, []).append(
                    Binding(target, ImportLink(rel, item.line, text), module, blocks, configs)
                )
            return
        if kind == "extern_block":
            for child in item.items:
                if child.name:
                    self._define(scope, child.name, self.holds(child.attrs, configs), child.kind not in _VALUE_ITEMS)
            return
        if kind in ("impl", "macro_call", "macro_rules"):
            return
        if item.name:
            self._define(scope, item.name, configs, kind not in _VALUE_ITEMS)
        if kind == "type":
            alias = AliasType(tuple(item.ty), module, blocks, configs)
            place = (rel, item.line, item.col)
            self.aliases.setdefault(tuple(scope.key.split("::")) + (item.name,), {})[place] = alias
            # An alias of a path renames like `use .. as`, whatever generics
            # the alias or its target carries.
            target = _alias_target(item.ty)
            if target is not None:
                link = ImportLink(rel, item.line, f"type {item.name} = {_path_display(target)}")
                scope.names.setdefault(item.name, []).append(Binding(target, link, module, blocks, configs))
                self.aliases.setdefault(link, {})[place] = alias
        elif kind == "enum":
            self.variants[f"{scope.key}::{item.name}"] = frozenset(variant.name for variant in item.variants)
        elif kind == "mod" and item.inline:
            inner = self.holds(item.inner_attrs, configs)
            if not inner:
                return
            if blocks:
                # A block-level module nests under its block's anonymous
                # module; a block read twice declares it once.
                if (scope.key, item.line, item.col) in self._blocks:
                    return
                self._blocks.add((scope.key, item.line, item.col))
                self.modules.setdefault(scope.key, scope)
                self.module_configs[scope.key] = self.module_configs.get(scope.key, 0) | configs
            self._add_module(rel, f"{scope.key}::{item.name}", item.items, inner)

    @staticmethod
    def _define(scope: Scope, name: str, configs: int, prefix: bool) -> None:
        table = scope.items if prefix else scope.values
        table[name] = table.get(name, 0) | configs

    def aliases_of(self, resolution: Resolution) -> list[AliasType]:
        """The type aliases a meaning went through or is: an alias of a path
        is a link of its chain, an alias of anything else its path."""
        found: list[AliasType] = []
        for key in (*resolution.chain, resolution.path):
            found.extend(self.aliases.get(key, {}).values())
        return found

    def maybe_imported(self, name: str, module: str, blocks: tuple) -> bool:
        """Whether some scope could resolve a one-segment `name` through an
        import or a glob, in some configuration."""
        for scope in blocks:
            if scope.globs or name in scope.names:
                return True
        scope = self.modules.get(module)
        return scope is not None and (bool(scope.globs) or name in scope.names)

    def resolve(self, segments: tuple, module: str, blocks: tuple = (), configs: Optional[int] = None) -> list[Resolution]:
        """The meanings of `segments` written in `module` inside `blocks`,
        under `configs` (every configuration when None)."""
        if configs is None:
            configs = self.all
        key = (segments, module, tuple(scope.serial for scope in blocks), configs)
        found = self._memo.get(key)
        if found is None:
            found = _unique(self._resolve(segments, module, blocks, configs, frozenset()))
            self._memo[key] = found
        return found

    def reference(
        self,
        segments: tuple,
        rel: str,
        line: int,
        col: int,
        module: str,
        blocks: tuple = (),
        configs: Optional[int] = None,
    ) -> Reference:
        """The path `segments` written at `rel:line:col`, in `module` inside
        `blocks`, at a site compiled in `configs` (every configuration when
        None), with its meanings."""
        if configs is None:
            configs = self.all
        return Reference(segments, rel, line, col, configs, tuple(self.resolve(segments, module, blocks, configs)))

    def _resolve(self, segments: tuple, module: str, blocks: tuple, configs: int, visiting: frozenset) -> list[Resolution]:
        head = segments[0]
        if head == "::":
            return [Resolution(segments[1:], configs=configs)] if len(segments) > 1 else []
        if head in ("crate", "self", "super"):
            base, rest = _anchored(segments, module)
            if base is None:
                return [Resolution(segments, configs=configs)]
            return self._in_crate(base, rest, configs, visiting)
        if head == _QUALIFIED or head == "Self" or head.startswith("$"):
            return [Resolution(segments, configs=configs)]
        results: list[Resolution] = []
        remaining = configs
        for scope in reversed(blocks):
            remaining = self._lookup(scope, segments, remaining, visiting, results)
            if not remaining:
                return results
        scope = self.modules.get(module)
        if scope is not None:
            remaining = self._lookup(scope, segments, remaining, visiting, results)
            if not remaining:
                return results
        results.append(Resolution(segments, configs=remaining))
        return results

    def _lookup(self, scope: Scope, segments: tuple, configs: int, visiting: frozenset, out: list) -> int:
        """Look the first of `segments` up in one scope under `configs`: its
        bindings, then its own items, each shadowing the scopes outside in
        the configurations it is present in, then its globs, which shadow
        nothing. Appends the meanings found to `out` and returns the
        configurations the scope leaves unbound."""
        found, bound = self._named(scope, segments[0], segments[1:], configs, visiting)
        out.extend(found)
        remaining = configs & ~bound
        defined = _defined(scope, segments[0], len(segments) == 1) & remaining
        if defined and scope.key:
            out.extend(self._in_crate(tuple(scope.key.split("::")), segments, defined, visiting))
            remaining &= ~defined
        if remaining:
            out.extend(self._through_globs(scope, segments, remaining, visiting))
        return remaining

    def _named(
        self, scope: Scope, head: str, rest: tuple, configs: int, visiting: frozenset
    ) -> tuple[list[Resolution], int]:
        """What `head` means through the bindings of `scope` present in
        `configs` (bindings already being followed excepted), and the
        configurations those bindings cover."""
        out: list[Resolution] = []
        bound = 0
        for binding in scope.names.get(head, ()):
            active = binding.configs & configs
            if not active or binding in visiting:
                continue
            bound |= active
            inner = visiting | {binding}
            for found in self._resolve(binding.target + rest, binding.module, binding.blocks, active, inner):
                out.append(Resolution(found.path, (binding.link,) + found.chain, True, found.configs))
        return out, bound

    def _in_crate(self, base: tuple, rest: tuple, configs: int, visiting: frozenset) -> list[Resolution]:
        """A crate-internal path: descend through child modules in the
        configurations they exist in, then look the next segment up among
        the module's bindings, items and globs. A segment no module defines
        stays as written, so its text still counts."""
        out: list[Resolution] = []
        current = base
        for index, segment in enumerate(rest):
            key = "::".join(current)
            scope = self.modules.get(key)
            if scope is None:
                out.append(Resolution(current + rest[index:], configs=configs))
                return out
            inside = configs & self.module_configs.get(f"{key}::{segment}", 0)
            if not inside:
                out.extend(self._member(scope, current, rest[index:], configs, visiting, strict=False))
                return out
            if configs & ~inside:
                out.extend(self._member(scope, current, rest[index:], configs & ~inside, visiting, strict=False))
            configs = inside
            current = current + (segment,)
        out.append(Resolution(current, configs=configs))
        return out

    def _member(
        self, scope: Scope, base: tuple, rest: tuple, configs: int, visiting: frozenset, strict: bool
    ) -> list[Resolution]:
        found, bound = self._named(scope, rest[0], rest[1:], configs, visiting)
        out = list(found)
        remaining = configs & ~bound
        defined = _defined(scope, rest[0], len(rest) == 1) & remaining
        if defined:
            out.append(Resolution(base + rest, configs=defined))
            remaining &= ~defined
        if not remaining:
            return out
        globbed = self._through_globs(scope, rest, remaining, visiting)
        out.extend(globbed)
        if not strict:
            for resolution in globbed:
                remaining &= ~resolution.configs
            if remaining:
                out.append(Resolution(base + rest, configs=remaining))
        return out

    def _through_globs(self, scope: Scope, segments: tuple, configs: int, visiting: frozenset) -> list[Resolution]:
        out: list[Resolution] = []
        for glob in scope.globs:
            active = glob.configs & configs
            if not active or glob in visiting:
                continue
            inner = visiting | {glob}
            for target in self._resolve(glob.target, glob.module, glob.blocks, active, inner):
                for found in self._glob_member(target.path, segments, target.configs, inner):
                    out.append(Resolution(found.path, (glob.link,) + target.chain + found.chain, True, found.configs))
        return out

    def _glob_member(self, target: tuple, segments: tuple, configs: int, visiting: frozenset) -> list[Resolution]:
        """`segments` looked up in a glob's target. A crate module or enum
        that does not hold the name yields nothing, so a glob does not give
        every unbound name a meaning; an extern target's contents are
        unknown, so the name is taken to be there."""
        if not target or target[0] != "crate":
            return [Resolution(target + segments, configs=configs)]
        key = "::".join(target)
        scope = self.modules.get(key)
        if scope is not None:
            if f"{key}::{segments[0]}" in self.modules:
                return self._in_crate(target, segments, configs, visiting)
            return self._member(scope, target, segments, configs, visiting, strict=True)
        if segments[0] in self.variants.get(key, ()):
            return [Resolution(target + segments, configs=configs)]
        return []


def _anchored(segments: tuple, module: str) -> tuple[Optional[tuple], tuple]:
    """The module a `crate`, `self` or `super` path starts from and the
    segments after it; None when `super` climbs above the crate root.
    `super` skips a block's anonymous module, so in a block-level module it
    names the module around the block."""
    if segments[0] == "crate":
        return ("crate",), segments[1:]
    base = tuple(module.split("::"))
    index = 1 if segments[0] == "self" else 0
    while index < len(segments) and segments[index] == "super":
        if len(base) == 1:
            return None, segments
        base = base[:-1]
        while len(base) > 1 and base[-1].startswith("{"):
            base = base[:-1]
        index += 1
    return base, segments[index:]


def _unparenthesized(trees: list) -> list:
    """`trees` with each pair of parentheses around all of it taken off
    while they hold one type: `((T))` is `T`. A tuple `(A, B)`, a one-tuple
    `(A,)` and the unit type `()` keep theirs, as they are types of their
    own."""
    while (
        len(trees) == 1
        and _is_group(trees[0], "(")
        and trees[0].children
        and len(split_top(trees[0].children, ",", angle=True)) == 1
    ):
        trees = trees[0].children
    return trees


def _bare_type(trees: list) -> tuple[bool, list]:
    """Whether a type is a reference, and the type under its references and
    the parentheses around them: `&(T)`, `(&T)` and `&(&T)` reach `T`."""
    reference = False
    while True:
        stripped, trees = _strip_reference(_unparenthesized(trees))
        if not stripped:
            return reference, trees
        reference = True


# Keywords that start a type that is no path: a trait object, an `impl`
# type, and a fn pointer with its qualifiers and lifetime binder.
_NON_PATH_TYPE_WORDS = frozenset({"dyn", "impl", "fn", "unsafe", "extern", "for"})


def _non_path_type(trees: list) -> bool:
    """Whether a type, its references and parentheses taken off, starts as
    a type that is no path: a slice or array, a tuple or the unit type, a
    raw pointer, the never type, a trait object, an `impl` type or a fn
    pointer."""
    head = trees[0]
    return (
        _is_group(head, "[")
        or _is_group(head, "(")
        or _is_punct(head, "*")
        or _is_punct(head, "!")
        or (isinstance(head, Token) and head.kind == IDENT and head.text in _NON_PATH_TYPE_WORDS)
    )


def _alias_target(trees: list) -> Optional[tuple]:
    """The path a type alias names with its generic arguments dropped
    (`tempfile::NamedTempFile<F>` names `tempfile::NamedTempFile`), a
    leading `::` kept, `$crate` read as `crate` and parentheses around the
    whole type taken off; None when the type is not a path."""
    trees = _unparenthesized(trees)
    segments: list[str] = []
    index = 0
    count = len(trees)
    if count > 1 and _is_punct(trees[0], "$") and _is_kw(trees[1], "crate"):
        index = 1
    elif trees and _is_punct(trees[0], "::"):
        segments.append("::")
        index = 1
    while True:
        tree = trees[index] if index < count else None
        if not (isinstance(tree, Token) and tree.kind in (IDENT, RAW_IDENT)):
            return None
        segments.append(ident_name(tree))
        index += 1
        if index + 1 < count and _is_punct(trees[index], "::") and _is_punct(trees[index + 1], "<"):
            index += 1
        if index < count and _is_punct(trees[index], "<"):
            index = _angle_end(trees, index)
        if index >= count:
            return tuple(segments)
        if not _is_punct(trees[index], "::"):
            return None
        index += 1


def _plain_path(trees: list) -> Optional[tuple]:
    """The segments of `trees` when it is exactly a path, a leading `::`
    allowed."""
    if trees and _is_punct(trees[0], "::"):
        text = _path_text(trees[1:])
        return None if text is None else ("::",) + tuple(text.split("::"))
    text = _path_text(trees)
    return None if text is None else tuple(text.split("::"))


def _segment_name(tree: object) -> Optional[str]:
    """The name a token gives as a path segment, else None."""
    if isinstance(tree, Token):
        if tree.kind == RAW_IDENT:
            return tree.text[2:]
        if tree.kind == IDENT and (tree.text in _PATH_KEYWORDS or (tree.text not in KEYWORDS and tree.text != "_")):
            return tree.text
    return None


def _angle_end(trees: list, start: int) -> int:
    """The index just past the `>` closing the `<` at `start`, or the end of
    `trees` when it never closes at this level."""
    depth = 0
    for position in range(start, len(trees)):
        tree = trees[position]
        if isinstance(tree, Token) and tree.kind == PUNCT and tree.text in _ANGLE_DELTA:
            depth += _ANGLE_DELTA[tree.text]
            if depth <= 0:
                return position + 1
    return len(trees)


def _angle_run(trees: list, start: int) -> tuple[list, int]:
    """The trees inside the `<` at `start` and the index just past its
    closing `>`; a run that never closes at this level (its `>` merged into
    a `>>` outside `trees`) runs to the end."""
    depth = 0
    for position in range(start, len(trees)):
        tree = trees[position]
        if isinstance(tree, Token) and tree.kind == PUNCT and tree.text in _ANGLE_DELTA:
            depth += _ANGLE_DELTA[tree.text]
            if depth <= 0:
                return trees[start + 1 : position], position + 1
    return trees[start + 1 :], len(trees)


def _split_shifts(trees: list) -> list:
    """`trees` with each `<<` read as two `<`: `Vec<<T as Trait>::Out>` and
    `<<A as B>::C as D>::E` open two angles there. A shift is never inside
    the angles that matter, and angle depth counts it as two anyway."""
    if not any(isinstance(tree, Token) and tree.kind == PUNCT and tree.text == "<<" for tree in trees):
        return trees
    split: list = []
    for tree in trees:
        if isinstance(tree, Token) and tree.kind == PUNCT and tree.text == "<<":
            split.append(Token(PUNCT, "<", tree.line, tree.col, tree.offset))
            split.append(Token(PUNCT, "<", tree.line, tree.col + 1, tree.offset + 1))
        else:
            split.append(tree)
    return split


def _parameter_list(trees: list, index: int) -> bool:
    """Whether the `<` at `index` opens an `impl`'s generic parameters or a
    `for<'a>` lifetime binder (a `for` before a type is an impl's)."""
    if index == 0:
        return False
    previous = trees[index - 1]
    if _is_kw(previous, "impl"):
        return True
    following = trees[index + 1] if index + 1 < len(trees) else None
    return _is_kw(previous, "for") and (
        (isinstance(following, Token) and following.kind == LIFETIME) or _is_punct(following, ">")
    )


def _qualified_start(trees: list, index: int) -> bool:
    """Whether the `<` at `index` may open a qualified self type: not the
    generic arguments of a path segment or a turbofish, nor a parameter
    list."""
    previous = trees[index - 1] if index else None
    if previous is None or isinstance(previous, Group):
        return True
    return _segment_name(previous) is None and not _is_punct(previous, "::") and not _parameter_list(trees, index)


def _angle_opener(trees: list, close: int) -> Optional[int]:
    """The index of the `<` that the `>` at `close` brings back to depth zero,
    read backwards, or None when it opens before `trees`."""
    depth = 0
    for position in range(close, -1, -1):
        tree = trees[position]
        if isinstance(tree, Token) and tree.kind == PUNCT and tree.text in _ANGLE_DELTA:
            depth -= _ANGLE_DELTA[tree.text]
            if depth <= 0:
                return position
    return None


def _read_type_path(trees: list, index: int) -> tuple[Optional[tuple], int, list]:
    """The type path starting at `index`: its segments with generic
    arguments dropped (a leading `::` kept, `$crate` read as `crate`), the
    index after it and the generic argument runs it dropped, a `Fn(..) -> T`
    sugar's parameters and return type included; None segments when no
    path starts there."""
    segments: list[str] = []
    runs: list[list] = []
    count = len(trees)
    if index + 1 < count and _is_punct(trees[index], "$") and _is_kw(trees[index + 1], "crate"):
        index += 1
    elif index < count and _is_punct(trees[index], "::"):
        segments.append("::")
        index += 1
    while True:
        name = _segment_name(trees[index]) if index < count else None
        if name is None:
            return None, index, runs
        segments.append(name)
        index += 1
        if index + 1 < count and _is_punct(trees[index], "::") and _is_punct(trees[index + 1], "<"):
            index += 1
        if index < count and _is_punct(trees[index], "<"):
            run, index = _angle_run(trees, index)
            runs.append(run)
        if index + 1 < count and _is_punct(trees[index], "::") and _segment_name(trees[index + 1]) is not None:
            index += 1
            continue
        if index < count and _is_group(trees[index], "("):
            runs.append([trees[index]])
            index += 1
            if index < count and _is_punct(trees[index], "->"):
                runs.append(trees[index + 1 :])
                index = count
        return tuple(segments), index, runs


@dataclass(frozen=True)
class QualifiedSelf:
    """What a `<..>` before `::` holds. `kind` is `inherent` (a path self
    type: the member is that type's), `trait` (`<T as Trait>`: the member is
    the trait's), `other` (a self type that is no path, as `[u8]` or
    `dyn Any`) or `unread` (a form the checker cannot classify, `reason`
    says why). `owner` is the path the member joins: the self type's or the
    trait's. `written` holds the trees read as written paths, `text` the
    form for messages."""

    kind: str
    owner: tuple
    written: tuple
    text: str
    reason: str = ""


def _qualified_self(inner: list) -> QualifiedSelf:
    """Classify the trees between a qualified path's `<` and its `>`."""
    depth = 0
    split = None
    for position, tree in enumerate(inner):
        if isinstance(tree, Token) and tree.kind == PUNCT and tree.text in _ANGLE_DELTA:
            depth += _ANGLE_DELTA[tree.text]
        elif depth == 0 and _is_kw(tree, "as"):
            split = position
            break
    self_trees = inner if split is None else inner[:split]
    trait_trees = [] if split is None else inner[split + 1 :]
    _reference, bare = _bare_type(self_trees)

    def unread(reason: str) -> QualifiedSelf:
        return QualifiedSelf("unread", (_QUALIFIED,), (inner,), "<..>", reason)

    if not bare:
        return unread("an empty self type")
    if _is_punct(bare[0], "<"):
        return unread("a nested qualified path")
    if _is_punct(bare[0], "$") and not (len(bare) > 1 and _is_kw(bare[1], "crate")):
        return unread("a macro metavariable as the self type")
    self_path, end, self_runs = _read_type_path(bare, 0)
    if self_path is not None and end != len(bare):
        return unread("a self type it cannot read")
    self_text = _path_display(self_path) if self_path is not None else ".."
    if split is None:
        if self_path is None:
            if not _non_path_type(bare):
                return unread("a self type that is neither a path nor another type form it knows")
            return QualifiedSelf("other", (_QUALIFIED,), (inner,), "<..>")
        return QualifiedSelf("inherent", self_path, tuple(self_runs), f"<{self_text}>")
    trait_path, end, trait_runs = _read_type_path(trait_trees, 0)
    if trait_path is None or end != len(trait_trees):
        return unread("a trait it cannot read")
    return QualifiedSelf("trait", trait_path, (self_trees, *trait_runs), f"<{self_text} as {_path_display(trait_path)}>")


def _type_paths(trees: list) -> Iterator[tuple]:
    """The paths written in a type, at any depth, each with its generic
    arguments left out (the paths inside them come on their own)."""
    tokens = list(iter_tokens(trees))
    count = len(tokens)
    index = 0
    while index < count:
        segments: list[str] = []
        if index + 1 < count and _is_punct(tokens[index], "$") and _is_kw(tokens[index + 1], "crate"):
            index += 1
        elif index + 1 < count and _is_punct(tokens[index], "::") and _segment_name(tokens[index + 1]) is not None:
            segments.append("::")
            index += 1
        name = _segment_name(tokens[index])
        if name is None:
            index += 1
            continue
        segments.append(name)
        index += 1
        while index + 1 < count and _is_punct(tokens[index], "::") and _segment_name(tokens[index + 1]) is not None:
            segments.append(_segment_name(tokens[index + 1]))
            index += 2
        yield tuple(segments)


def _storage_contexts(trees: list) -> tuple[dict, list]:
    """Where a gate type in `trees`, at this level, is stored: by group
    index, a struct, union or enum's fields and a `[..]` group (an array or
    slice element; an attribute's brackets count too, which only widens the
    check); and as (start, end, context) spans, a `static` or `const`'s
    declared type."""
    groups: dict[int, str] = {}
    spans: list = []
    for index, tree in enumerate(trees):
        if isinstance(tree, Group):
            if tree.delim == "[":
                groups[index] = "as an array or slice element"
            continue
        if tree.kind != IDENT:
            continue
        if tree.text in ("struct", "enum", "union"):
            fields = _item_fields(trees, index)
            if fields is not None:
                position = next(position for position in range(index + 1, len(trees)) if trees[position] is fields[1])
                groups[position] = f"in a field of `{fields[0]}`"
        elif tree.text in ("static", "const"):
            declared = _declared_type(trees, index)
            if declared is not None and declared[1]:
                start = next(position for position in range(index + 1, len(trees)) if trees[position] is declared[1][0])
                spans.append((start, start + len(declared[1]), f"in the type of {tree.text} `{declared[0]}`"))
    return groups, spans


def _context_at(spans: list, index: int) -> Optional[str]:
    """The outermost storage span holding `index`."""
    found = None
    for start, end, context in spans:
        if start <= index < end and (found is None or start < found[0]):
            found = (start, context)
    return found[1] if found is not None else None


def _use_declarations(trees: list) -> list[tuple[int, int, Optional[list], Optional[ParseError]]]:
    """Each `use` declaration among `trees` as (start, end, leaves, error):
    the trees from `use` through its `;`, and its leaves or why they cannot
    be read. `use<..>` is a precise-capture bound, not a declaration."""
    found: list[tuple[int, int, Optional[list], Optional[ParseError]]] = []
    count = len(trees)
    index = 0
    while index < count:
        tree = trees[index]
        if not _is_kw(tree, "use") or (index + 1 < count and _is_punct(trees[index + 1], "<")):
            index += 1
            continue
        end = index + 1
        while end < count and not _is_punct(trees[end], ";"):
            end += 1
        raw = trees[index + 1 : end]
        # `$crate` in a macro body is the crate root.
        body = [
            part
            for position, part in enumerate(raw)
            if not (_is_punct(part, "$") and position + 1 < len(raw) and _is_kw(raw[position + 1], "crate"))
        ]
        leaves: Optional[list] = None
        error: Optional[ParseError] = None
        try:
            if not body:
                raise ParseError("empty `use`", tree.line, tree.col)
            leaves = _UseTree(body, tree).parse()
        except ParseError as caught:
            error = caught
        found.append((index, min(end + 1, count), leaves, error))
        index = end + 1
    return found


@dataclass
class BlockDeclaration:
    """A `use`, `type`, `extern crate` or inline `mod` item among the
    statements of a block: the trees it spans from its first outer
    attribute, the item read from them, or why it cannot be read."""

    kind: str
    start: int
    end: int
    item: Optional[Item]
    error: Optional[ParseError]


def _item_start(trees: list, index: int) -> int:
    """The index of the first outer attribute, doc comment or visibility
    before the item keyword at `index`."""
    start = index
    if start >= 2 and _is_group(trees[start - 1], "(") and _is_kw(trees[start - 2], "pub"):
        start -= 2
    elif start >= 1 and _is_kw(trees[start - 1], "pub"):
        start -= 1
    while True:
        previous = trees[start - 1] if start >= 1 else None
        if isinstance(previous, Token) and previous.kind == DOC_OUTER:
            start -= 1
        elif start >= 2 and _is_group(previous, "[") and _is_punct(trees[start - 2], "#"):
            start -= 2
        else:
            return start


def _block_declarations(trees: list) -> list[BlockDeclaration]:
    """The `use`, `type`, `extern crate` and inline `mod` items among the
    statements of `trees`, as they appear, each read by the item parser (a
    `use` by its tree reader, which takes `$crate`). An out-of-line `mod` inside
    a body is a hidden module, reported apart."""
    uses = {start: (end, leaves, error) for start, end, leaves, error in _use_declarations(trees)}
    found: list[BlockDeclaration] = []
    count = len(trees)
    index = 0
    while index < count:
        tree = trees[index]
        if index in uses:
            kind = "use"
        elif _is_kw(tree, "type"):
            kind = "type"
        elif _is_kw(tree, "extern") and index + 1 < count and _is_kw(trees[index + 1], "crate"):
            kind = "extern_crate"
        elif _is_kw(tree, "mod") and not (index + 2 < count and _is_punct(trees[index + 2], ";")):
            kind = "mod"
        else:
            index += 1
            continue
        start = _item_start(trees, index)
        parser = _Parser(trees, None)
        parser.index = start
        try:
            if kind == "use":
                end, leaves, use_error = uses[index]
                attrs = parser.outer_attributes()
                if use_error is not None:
                    raise use_error
                item = Item("use", "", "", attrs, tree.line, tree.col, use_leaves=leaves)
            else:
                item = parser.item(MODULE)
                end = parser.index
        except ParseError as error:
            # An unreadable `use` is still left out of the scan, as before;
            # the trees of another unreadable item are scanned as a body.
            end = uses[index][0] if kind == "use" else start
            found.append(BlockDeclaration(kind, start, end, None, error))
            index = max(end, index + 1)
            continue
        found.append(BlockDeclaration(kind, start, end, item, None))
        index = end
    return found


def _item_bodies(trees: list) -> set[int]:
    """The indices of the groups among the statements of `trees` that hold
    an impl's, a trait's or an extern block's items, which are associated or
    foreign items, not block items."""
    bodies: set[int] = set()
    count = len(trees)
    head = True
    index = 0
    while index < count:
        tree = trees[index]
        if isinstance(tree, Token) and tree.kind == DOC_OUTER:
            index += 1
            continue
        if _is_punct(tree, "#") and index + 1 < count and _is_group(trees[index + 1], "["):
            index += 2
            continue
        if head and isinstance(tree, Token) and tree.kind == IDENT:
            word = tree.text
            if word in ("impl", "trait"):
                depth = 0
                position = index + 1
                while position < count:
                    candidate = trees[position]
                    if isinstance(candidate, Token) and candidate.kind == PUNCT:
                        if candidate.text in _ANGLE_DELTA:
                            depth = max(0, depth + _ANGLE_DELTA[candidate.text])
                        elif candidate.text == ";" and depth == 0:
                            break
                    elif depth == 0 and _is_group(candidate, "{"):
                        bodies.add(position)
                        break
                    position += 1
                index = position + 1
                continue
            if word == "extern":
                position = index + 1
                if position < count and isinstance(trees[position], Token) and trees[position].kind in (STR, RAW_STR):
                    position += 1
                if position < count and _is_group(trees[position], "{"):
                    bodies.add(position)
                    index = position + 1
                    continue
            if word == "pub" and index + 1 < count and _is_group(trees[index + 1], "("):
                index += 2
                continue
            if word in ("pub", "unsafe", "auto", "default", "safe"):
                index += 1
                continue
        head = _is_punct(tree, ";") or _is_group(tree, "{")
        index += 1
    return bodies


def _item_fields(trees: list, index: int) -> Optional[tuple[str, Group]]:
    """For `struct`, `enum` or `union` at `index`, its name and the group
    holding its fields or variants; None when no such item starts there."""
    position = index + 1
    if position < len(trees) and _is_punct(trees[position], "$"):
        position += 1
    name = _name_of(trees[position]) if position < len(trees) else None
    if name is None:
        return None
    depth = 0
    after_where = False
    for tree in trees[position + 1 :]:
        if isinstance(tree, Group):
            if depth == 0 and (tree.delim == "{" or (tree.delim == "(" and not after_where)):
                return name, tree
        elif tree.kind == PUNCT:
            if tree.text in _ANGLE_DELTA:
                depth = max(0, depth + _ANGLE_DELTA[tree.text])
            elif tree.text == ";" and depth == 0:
                return None
        elif _is_kw(tree, "where") and depth == 0:
            after_where = True
    return None


def _declared_type(trees: list, index: int) -> Optional[tuple[str, list]]:
    """For `static` or `const` at `index`, the declared name and type trees;
    None for `const fn`, `*const T` and the like. `static ref` is the
    lazily initialized static of the `lazy_static!` macro."""
    position = index + 1
    if position < len(trees) and (_is_kw(trees[position], "mut") or _is_kw(trees[position], "ref")):
        position += 1
    if position + 1 >= len(trees) or not _is_punct(trees[position + 1], ":"):
        return None
    name = "_" if _is_kw(trees[position], "_") else _name_of(trees[position])
    if name is None:
        return None
    ty: list = []
    depth = 0
    for tree in trees[position + 2 :]:
        if isinstance(tree, Token) and tree.kind == PUNCT:
            if tree.text in _ANGLE_DELTA:
                depth += _ANGLE_DELTA[tree.text]
                if depth < 0:
                    break
            elif depth == 0 and tree.text in ("=", ";", ","):
                break
        ty.append(tree)
    return name, ty


@dataclass(frozen=True)
class NameTables:
    """The policy's name tables in the shapes the scan reads."""

    names: dict
    fields: frozenset
    types: frozenset
    type_paths: tuple
    paths: tuple
    constructors: tuple
    methods: frozenset
    globs: tuple
    gate_types: frozenset
    collections: frozenset


_CONSTRUCTOR_PATTERN = re.compile(r"^(?P<owner>[A-Za-z_]\w*)::(?P<name>[A-Za-z_]\w*)(?P<prefix>\*?)$")


def check_pin_entries(policy: "PolicyConfig") -> None:
    """Raises PolicyError for a pin table entry listed twice or a collision
    site or output exception without an output."""
    tables = (
        ("collision_sites", policy.collision_sites, lambda entry: (entry.file, entry.fn, entry.receiver, entry.name)),
        ("output_exceptions", policy.output_exceptions, lambda entry: (entry.file, entry.fn, entry.call, entry.source, entry.destination)),
        ("wrappers", policy.wrappers, lambda entry: (entry.file, entry.fn, entry.parameter)),
        ("wrapper_calls", policy.wrapper_calls, lambda entry: (entry.file, entry.fn, entry.call, entry.destination)),
    )
    for name, entries, key in tables:
        seen: set = set()
        for entry in entries:
            if key(entry) in seen:
                raise PolicyError(f"policy field {name} lists {key(entry)} twice")
            seen.add(key(entry))
            if not getattr(entry, "output", "x").strip():
                raise PolicyError(f"policy field {name} entry {key(entry)} has no output")


def name_tables(policy: "PolicyConfig") -> NameTables:
    """Raises PolicyError for a constructor pattern that is not `Type::name`
    or `Type::name*`, and for a malformed pin table entry."""
    check_pin_entries(policy)
    names: dict[str, str] = {name: "is denied in walked code" for name in policy.denied_names}
    collisions = set(policy.collision_names)
    for name, klass in sorted(policy.inventory.items()):
        if klass != "reads" and name not in collisions:
            names.setdefault(name, f"is a writer inventory name ({klass}) and is denied in walked code")
    constructors = []
    for pattern in policy.denied_constructors:
        match = _CONSTRUCTOR_PATTERN.match(pattern)
        if match is None:
            raise PolicyError(f"denied constructor {pattern!r} is not `Type::name` or `Type::name*`")
        constructors.append((match.group("owner"), match.group("name"), bool(match.group("prefix"))))

    def paths(entries: Iterable[str]) -> tuple:
        return tuple(tuple(entry.split("::")) for entry in entries)

    return NameTables(
        names=names,
        fields=frozenset(policy.denied_fields),
        types=frozenset(policy.denied_types),
        type_paths=paths(policy.denied_type_paths),
        paths=paths(policy.denied_paths),
        constructors=tuple(constructors),
        methods=frozenset(policy.denied_methods),
        globs=paths(policy.denied_globs),
        gate_types=frozenset(policy.gate_types),
        collections=frozenset(policy.collection_types),
    )


def _prefix_in(path: tuple, prefixes: tuple) -> Optional[tuple]:
    for prefix in prefixes:
        if path[: len(prefix)] == prefix:
            return prefix
    return None


def _constructor_in(path: tuple, constructors: tuple) -> Optional[str]:
    if len(path) < 2:
        return None
    owner, name = path[-2], path[-1]
    for type_name, fn_name, prefix in constructors:
        if owner == type_name and (name.startswith(fn_name) if prefix else name == fn_name):
            return f"{type_name}::{fn_name}{'*' if prefix else ''}"
    return None


class NameScan:
    """The name rules over the walked items of one file. With `pins`, it also
    records what the collision, output exception and wrapper tables govern:
    each collision method call, each write the name rules deny (held back
    until an output exception is looked up) and every call, with the
    innermost named fn around it."""

    def __init__(
        self,
        tables: NameTables,
        resolver: NameResolver,
        rel: str,
        findings: list[Finding],
        pins: Optional["Pins"] = None,
    ) -> None:
        self.tables = tables
        self.resolver = resolver
        self.rel = rel
        self.findings = findings
        self.pins = pins
        self.reported: set = set()
        self.items = 0
        self.paths = 0
        self.fn: Optional[FnContext] = None
        # The local names in scope where the scan is, and whether it reads
        # bindings there: not inside a macro's input (see _macro_input).
        self.locals: frozenset = frozenset()
        self.binding = True
        # The configurations of the item being read, as a resolver mask.
        self.configs = resolver.all
        # Write findings of the occurrence being checked, held for the
        # output exception lookup.
        self.pending: Optional[list] = None

    def report(self, rule: str, line: int, col: int, message: str) -> None:
        if self.pending is not None and rule in WRITE_RULES:
            self.pending.append((rule, line, col, message))
            return
        key = (rule, line, col)
        if key not in self.reported:
            self.reported.add(key)
            self.findings.append(Finding(rule, self.rel, line, col, message))

    def denies(self, trees: list, module: str, blocks: tuple) -> bool:
        """Whether the name rules deny anything in `trees`."""
        probe = NameScan(self.tables, self.resolver, self.rel, [])
        probe.configs = self.configs
        probe.scan_trees(trees, module, blocks)
        return bool(probe.findings)

    def scan_items(self, items: list[Item], module: str, configs: frozenset, owner: tuple = ()) -> None:
        """Every item compiled in at least one of `configs`, which already
        hold only the configurations its enclosing modules are in. `owner`
        is the impl's self type or the trait the items belong to."""
        outer_configs = self.configs
        for item in items:
            active = _active_in(item.attrs, configs)
            if not active:
                continue
            self.configs = self.resolver.mask(active)
            kind = item.kind
            if kind == "mod":
                if item.inline:
                    inner = _active_in(item.inner_attrs, active)
                    if inner:
                        self.scan_items(item.items, f"{module}::{item.name}", inner)
                continue
            self.items += 1
            if kind in ("impl", "trait", "extern_block"):
                header = [tree for tree in item.tokens if tree is not item.body]
                self.scan_trees(header, module, (), items=False)
                inner = _active_in(item.inner_attrs, active)
                if inner:
                    if kind == "impl":
                        children_owner = (impl_type_name(item.self_type),)
                    elif kind == "trait":
                        children_owner = (item.name,)
                    else:
                        children_owner = ()
                    self.scan_items(item.items, module, inner, children_owner)
            elif kind == "use":
                self.check_use(item.use_leaves, item.tokens, module, ())
            elif kind == "fn" and self.pins is not None:
                outer = self.fn
                self.fn = self._fn_context(
                    item.name, owner, module, (), item.params, item.generics, item.where, item.line, item.col, item.body
                )
                try:
                    self.scan_trees(item.tokens, module, (), items=False, bound=self._params_bound(self.fn))
                finally:
                    self.fn = outer
            else:
                self.scan_trees(item.tokens, module, (), items=False)
        self.configs = outer_configs

    def _fn_context(
        self,
        name: str,
        owner: tuple,
        module: str,
        blocks: tuple,
        params: list,
        generics: list,
        where: list,
        line: int,
        col: int,
        body: Optional[Group],
    ) -> FnContext:
        """The context of a fn declared in `module` inside `blocks`, where
        its parameter types and bounds are resolved. A parameter under a
        `cfg` or `cfg_attr` binds no local (see _conditional)."""
        scope = TypeScope(self.resolver, module, blocks, self.configs)
        generic_paths = path_generics(generics, where, scope)
        declared = []
        bound: set[str] = set()
        for param in params:
            if param.is_self:
                continue
            names = pattern_names(param.pattern)
            if not _conditional(param.attrs):
                bound |= names
            single = next(iter(names)) if len(names) == 1 else ""
            declared.append((single, param.ty, bool(single) and is_path_type(param.ty, generic_paths, scope)))
        ctx = FnContext(
            self.rel,
            "::".join(owner + (name,)),
            module,
            owner,
            any(param.is_self for param in params),
            declared,
            line,
            col,
            [body] if body is not None else [],
            param_names=frozenset(bound),
        )
        self.pins.add_fn(ctx)
        return ctx

    def _params_bound(self, ctx: FnContext) -> frozenset:
        """The locals a fn's parameters bind for its whole body, none in a
        macro's input."""
        return ctx.param_names if self.binding else frozenset()

    def _nested_fn(self, trees: list, index: int, module: str, blocks: tuple) -> Optional[tuple[int, int, FnContext]]:
        """A fn item inside a body or macro at `index` (its `fn`): the
        indices of its parameter group and its body group, and its
        context."""
        count = len(trees)
        name = _name_of(trees[index + 1])
        position = index + 2
        generics: list = []
        if position < count and _is_punct(trees[position], "<"):
            end = _angle_end(trees, position)
            generics = trees[position:end]
            position = end
        if position >= count or not _is_group(trees[position], "("):
            return None
        group = trees[position]
        where: list = []
        body = position + 1
        while body < count and not _is_group(trees[body], "{"):
            if _is_punct(trees[body], ";"):
                return None
            if _is_kw(trees[body], "where"):
                where = []
                cursor = body + 1
                while cursor < count and not _is_group(trees[cursor], "{"):
                    where.append(trees[cursor])
                    cursor += 1
            body += 1
        # The fn whose own tokens are being read is already the context.
        if body >= count or (self.fn is not None and self.fn.body and trees[body] is self.fn.body[0]):
            return None
        try:
            params = _params(group, MODULE)
        except ParseError:
            return None
        token = trees[index + 1]
        ctx = self._fn_context(name, (), module, blocks, params, generics, where, token.line, token.col, trees[body])
        return position, body, ctx

    # Names.

    def _macro_call(self, trees: list, start: int, end: int, module: str, blocks: tuple) -> None:
        """The macro invocation whose path is `trees[start:end]`, when it is
        spelled other than `include` or `cfg` and resolves to std's or core's
        macro of that name (`use std::include as inc;`, then `inc!(..)`):
        the hidden-source finding a plain `include!` is, or the predicate
        check a plain `cfg!` gets. The structural pass reads the plain
        spellings in every file."""
        path = _plain_path(trees[start:end])
        if path is None or path[-1] in _CHECKED_MACROS:
            return
        if len(path) == 1 and not self.resolver.maybe_imported(path[0], module, blocks):
            return
        token = trees[end - 1]
        reference = self.resolver.reference(path, self.rel, token.line, token.col, module, blocks, self.configs)
        for meaning in reference.meanings:
            resolved = meaning.path
            if len(resolved) < 2 or resolved[0] not in ("std", "core") or resolved[-1] not in _CHECKED_MACROS:
                continue
            via = self._via(reference.text, meaning)
            if resolved[-1] == "include":
                self.report("hidden-module", token.line, token.col, f"`{reference.text}!`{via}: {INCLUDE_MESSAGE}")
                continue
            group = trees[end + 1]
            try:
                parse_cfg_predicate(group.children, group.open)
            except CfgError as error:
                self.report("cfg", error.line, error.col, f"{error.message} in `{reference.text}!`{via}")

    def _local_runs(self, trees: list, items: bool, declarations: list, branches: bool) -> tuple[list, frozenset]:
        """Where the locals in scope change along `trees` (see _scope_runs)
        and the `match` bodies among them. None outside a fn, whose values
        are never a local's. A block's items hide the locals of their names
        from around it (see _block_items), in a macro's input too, where no
        binding is read."""
        if self.pins is None or self.fn is None:
            return [], frozenset()
        enclosing = self.locals
        if items:
            hidden = _block_items(trees, declarations)
            enclosing = frozenset() if hidden is None else enclosing - hidden
        spans, bodies = _local_spans(trees, branches) if self.binding else ([], frozenset())
        return _scope_runs(spans, enclosing, self.locals), bodies

    def scan_trees(
        self,
        trees: list,
        module: str,
        blocks: tuple,
        items: bool = True,
        storage: Optional[str] = None,
        callee: Optional[Group] = None,
        branches: bool = False,
        bound: Optional[frozenset] = None,
    ) -> None:
        """Every path, member access and block-level item among `trees`,
        recursing into groups. Each group holding a `use`, `type`,
        `extern crate` or inline `mod` item opens a block scope that covers
        the whole group and the groups inside it. Such an item binds there
        under its own `cfg` within the configurations being read, and is
        read itself only under those, as a module-level item is. `items` is
        false for an item's own trees and for an impl, trait or extern block
        body, whose items are not block items. `storage` names the storage
        context `trees` sit in, if any: every path in one is checked for a
        gate type in the scope it is written in, as are the storage contexts
        this level opens. `callee` is the arguments of a call whose callee is
        the parenthesized group `trees` fill (`(path)(..)`), so a path that
        is the whole group is called like a plain one. The local names in
        scope are followed as the source reads (see _local_spans):
        `branches` is true for a `match` body's trees, and `bound`, when
        given, is every local the trees see instead of those in scope around
        them (a fn's parameters). The names `trees` bind end with them."""
        trees = _split_shifts(trees)
        entry = self.locals
        if bound is not None:
            self.locals = bound
        enclosing = self.locals
        declarations = _block_declarations(trees) if items else []
        skip: dict[int, int] = {}
        if declarations:
            line, col = tree_position(trees[0])
            scope = Scope(key=f"{module}::{{{line}:{col}}}")
            blocks = blocks + (scope,)
            held: list[int] = []
            for declaration in declarations:
                if declaration.end > declaration.start:
                    skip[declaration.start] = declaration.end
                configs = 0
                if declaration.error is not None:
                    error = declaration.error
                    what = "`use`" if declaration.kind == "use" else f"block-level `{declaration.kind.replace('_', ' ')}`"
                    self.report("name-scope", error.line, error.col, f"cannot read this {what}: {error.message}")
                else:
                    configs = self.resolver.holds(declaration.item.attrs, self.configs)
                    if configs:
                        self.resolver.declare(scope, self.rel, module, blocks, declaration.item, configs)
                held.append(configs)
            outer_configs = self.configs
            # A block-level item sees none of the body's locals.
            self.locals = frozenset()
            for declaration, configs in zip(declarations, held):
                if not configs:
                    continue
                self.configs = configs
                item = declaration.item
                if item.kind == "use":
                    self.check_use(item.use_leaves, trees[declaration.start : declaration.end], module, blocks)
                elif item.kind == "mod":
                    inner = self.resolver.holds(item.inner_attrs, configs)
                    if inner:
                        self.scan_items(item.items, f"{scope.key}::{item.name}", self.resolver.configs_of(inner))
                else:
                    self.scan_trees(trees[declaration.start : declaration.end], module, blocks, False, storage)
            self.configs = outer_configs
            self.locals = enclosing
        bodies = _item_bodies(trees)
        groups, spans = _storage_contexts(trees)
        nested: dict[int, FnContext] = {}
        # The parameter group and body of each nested fn, and the locals they
        # see: its parameters alone.
        signatures: dict[int, frozenset] = {}
        runs, match_bodies = self._local_runs(trees, items, declarations, branches)
        run = 0
        count = len(trees)
        index = 0
        while index < count:
            end = skip.get(index)
            if end is not None:
                index = end
                continue
            while run < len(runs) and runs[run][0] <= index:
                self.locals = runs[run][1]
                run += 1
            tree = trees[index]
            context = storage or _context_at(spans, index)
            if isinstance(tree, Group):
                context = context or groups.get(index)
                inner = nested.get(index)
                called = None
                if tree.delim == "(":
                    following = trees[index + 1] if index + 1 < count else None
                    if _is_group(following, "(") and _starts_operand(trees[index - 1] if index else None):
                        called = following
                    elif callee is not None and count == 1:
                        # `((path))(..)`: the outer group holds only this one.
                        called = callee
                outer, binding = self.fn, self.binding
                if inner is not None:
                    self.fn = inner
                if _macro_input(trees, index):
                    self.binding = False
                try:
                    self.scan_trees(
                        tree.children, module, blocks, index not in bodies, context, called,
                        index in match_bodies, signatures.get(index),
                    )
                finally:
                    self.fn, self.binding = outer, binding
                index += 1
            elif tree.kind in (IDENT, RAW_IDENT) or (tree.kind == PUNCT and tree.text in ("::", "$")):
                if (
                    self.pins is not None
                    and tree.kind == IDENT
                    and tree.text == "fn"
                    and index + 1 < count
                    and _name_of(trees[index + 1]) is not None
                ):
                    found = self._nested_fn(trees, index, module, blocks)
                    if found is not None:
                        params, body, ctx = found
                        nested[body] = ctx
                        signatures[params] = signatures[body] = self._params_bound(ctx)
                start = index
                index = self._path_at(trees, index, module, blocks, context, spans, callee=callee)
                if index + 1 < count and _is_punct(trees[index], "!") and isinstance(trees[index + 1], Group):
                    self._macro_call(trees, start, index, module, blocks)
            elif _is_punct(tree, "<") and _qualified_start(trees, index):
                index = self._qualified_at(trees, index, module, blocks, context, spans, callee)
            else:
                index += 1
        self.locals = entry

    def _path_at(
        self,
        trees: list,
        index: int,
        module: str,
        blocks: tuple,
        storage: Optional[str] = None,
        spans: Optional[list] = None,
        qualified: Optional[tuple[int, QualifiedSelf]] = None,
        callee: Optional[Group] = None,
    ) -> int:
        """Check the member access or path starting at `index`; returns the
        index after it. `storage` is the storage context the path sits in,
        if any, and a collection's generic arguments after it add a context
        to `spans`. `qualified` is the start and the classified `<..>` of a
        qualified path whose `::` is at `index`: the member joins its owner,
        and the joined path is checked as the plain form would be. `callee`
        is the arguments of the call when `trees` is a parenthesized callee
        (see scan_trees)."""
        tables = self.tables
        pins = self.pins
        count = len(trees)
        tree = trees[index]
        previous = trees[index - 1] if index else None
        following = trees[index + 1] if index + 1 < count else None
        if tree.kind != PUNCT and _is_punct(previous, "."):
            name = ident_name(tree)
            self._type_ident(tree)
            if storage is not None and name in tables.gate_types:
                self.report("stored-gate-type", tree.line, tree.col, f"gate type `{name}` is stored {storage}; it may only be borrowed")
            if _is_group(following, "(") or _is_punct(following, "::"):
                if name in tables.names:
                    self.report("denied-name", tree.line, tree.col, f"method call `.{name}(..)`: `{name}` {tables.names[name]}")
                if pins is not None and name in pins.collision_names:
                    pins.collision(self, trees, index, module, blocks)
                if name in tables.methods:
                    message = f"method call `.{name}(..)` is denied in walked code"
                    if pins is None:
                        self.report("denied-method", tree.line, tree.col, message)
                    else:
                        receiver = receiver_trees(trees, index - 1)
                        destination, source = [receiver], None
                        if name in ARGUMENT_OUTPUT_METHODS:
                            args = _method_arguments(trees, index)
                            arguments = call_arguments(args) if args is not None else []
                            destination, source = [arguments[0] if arguments else []], receiver
                        pins.write(
                            self, tree.line, tree.col, f".{name}", destination,
                            [("denied-method", tree.line, tree.col, message)], source,
                        )
                if pins is not None:
                    args = _method_arguments(trees, index)
                    if args is not None:
                        pins.method_call(self, name, args, tree)
            elif name in tables.fields:
                self.report("denied-field", tree.line, tree.col, f"field `.{name}` is denied in walked code")
            return index + 1
        segments: list[str] = []
        tokens: list[Token] = []
        start = index
        owner: tuple = ()
        form: Optional[QualifiedSelf] = None
        if tree.kind == PUNCT:
            name = _segment_name(following)
            if name is None:
                return index + 1
            if tree.text == "$":
                segments.append("crate" if name == "crate" else f"${name}")
            elif qualified is not None:
                start, form = qualified
                owner = form.owner
                segments.extend((*owner, name))
            else:
                if isinstance(previous, Token) and previous.kind == PUNCT and previous.text in (">", ">>"):
                    # Only a parameter list may sit right before a rooted
                    # path; after any other `>` the path may continue a type's
                    # generic arguments or follow a comparison.
                    opener = _angle_opener(trees, index - 1)
                    if opener is None or not _parameter_list(trees, opener):
                        self.report(
                            "qualified-path", following.line, following.col,
                            f"`::{name}` follows a `>` that closes no qualified self type, so the checker cannot "
                            "tell what it names; it is also read from the crate root",
                        )
                segments.extend(("::", name))
            tokens.append(following)
            position = index + 2
        else:
            name = _segment_name(tree)
            if name is None:
                return index + 1
            segments.append(name)
            tokens.append(tree)
            position = index + 1
        while position < count and _is_punct(trees[position], "::"):
            nxt = trees[position + 1] if position + 1 < count else None
            if _is_punct(nxt, "<"):
                end = _angle_end(trees, position + 1)
                held = storage or self._collection(tuple(segments), module, blocks)
                self.scan_trees(trees[position + 2 : end], module, blocks, True, held)
                position = end
                continue
            name = _segment_name(nxt)
            if name is None:
                break
            segments.append(name)
            tokens.append(nxt)
            position += 2
        for token in tokens:
            self._type_ident(token)
        # A fn's own name before its parameters is a definition, not a call.
        args: Optional[Group] = None
        if not _is_kw(previous, "fn"):
            if position < count and _is_group(trees[position], "("):
                args = trees[position]
            elif callee is not None and start == 0 and position == count:
                args = callee
        call = args is not None
        last = tokens[-1]
        path = tuple(segments)
        text = _path_display(path) if form is None else form.text + "::" + "::".join(segments[len(owner) :])
        if storage is not None:
            self.gate_storage(path, tokens, module, blocks, storage)
        if spans is not None and position < count and _is_punct(trees[position], "<"):
            collection = self._collection(path, module, blocks)
            if collection is not None:
                spans.append((position, _angle_end(trees, position), f"as an element of {collection}"))
        if pins is None:
            self.check_path(path, last.line, last.col, call, module, blocks, len(segments) > 1, text)
            return position
        self.pending = []
        try:
            reference = self.check_path(path, last.line, last.col, call, module, blocks, len(segments) > 1, text)
        finally:
            pending, self.pending = self.pending, None
        if pending:
            if reference is None:
                reference = self.resolver.reference(path, self.rel, last.line, last.col, module, blocks, self.configs)
            destination, source = self._destination(trees, start, position, reference, args)
            pins.write(self, last.line, last.col, _path_display(path), destination, pending, source)
        resolved = reference or self.resolver.reference(path, self.rel, last.line, last.col, module, blocks, self.configs)
        if args is not None:
            pins.path_call(self, path, args, last, resolved)
        elif _names_a_value(previous, trees[position] if position < count else None):
            pins.path_value(self, path, text, last, resolved)
        pins.collision_path(
            self, path, text, reference, args, last.line, last.col, module, blocks,
            form is not None and form.kind == "trait",
        )
        return position

    def _qualified_at(
        self,
        trees: list,
        index: int,
        module: str,
        blocks: tuple,
        storage: Optional[str],
        spans: list,
        callee: Optional[Group] = None,
    ) -> int:
        """The qualified path whose `<` is at `index`: its `<..>` is
        classified, the trees in it that are no owner are read as written,
        and its member is checked joined to the owner. A `<..>` the checker
        cannot classify is a finding. Returns the index after the path, or
        after the `<` when no `::` member follows its `>`."""
        count = len(trees)
        inner, end = _angle_run(trees, index)
        depth = sum(_ANGLE_DELTA.get(tree.text, 0) for tree in trees[index:end] if isinstance(tree, Token) and tree.kind == PUNCT)
        if depth != 0 or end + 1 >= count or not _is_punct(trees[end], "::") or _segment_name(trees[end + 1]) is None:
            return index + 1
        form = _qualified_self(inner)
        for token in iter_tokens(inner):
            if token.kind in (IDENT, RAW_IDENT):
                self._type_ident(token)
        if form.kind == "unread":
            member = trees[end + 1]
            self.report(
                "qualified-path", member.line, member.col,
                f"`{form.text}::{_segment_name(member)}`: the checker cannot read {form.reason}, so it cannot tell "
                f"whose `{_segment_name(member)}` this is",
            )
        held = storage
        if form.kind == "inherent" and form.written:
            # The self type's generic arguments are elements of the
            # collection it names, as a turbofish's are.
            held = storage or self._collection(form.owner, module, blocks)
        for written in form.written:
            self.scan_trees(list(written), module, blocks, False, held)
        return self._path_at(trees, end, module, blocks, storage, spans, (index, form), callee)

    def _destination(
        self, trees: list, start: int, position: int, reference: Reference, args: Optional[Group]
    ) -> tuple[Optional[list], Optional[list]]:
        """The written destination of a denied path occurrence and its
        source. The destination is the argument of a builder chain's
        terminal call, a two-operand write's second argument (its first is
        the source) or a call's first argument; None when the occurrence is
        no call. `args` is the call's arguments, None when it is no call."""
        for resolution in reference.meanings:
            for prefix, terminal in CHAIN_TERMINALS:
                if resolution.path[: len(prefix)] == prefix:
                    destination, escapes = _chain_destination(trees, start, position, terminal)
                    for token in escapes:
                        self.report(
                            "builder-escape",
                            token.line,
                            token.col,
                            f"`{ident_name(token)}` holds the `{reference.text}` builder of line {reference.line} "
                            f"and leaves its option and `.{terminal}(..)` chains here (an argument, a return, "
                            "a capture, a bound result or a macro's arguments), so its destination cannot be pinned",
                        )
                    return destination, None
        if args is None:
            return None, None
        arguments = call_arguments(args)
        if any(resolution.path in TWO_OPERAND_WRITES for resolution in reference.meanings):
            return [arguments[1] if len(arguments) > 1 else []], (arguments[0] if arguments else [])
        return [arguments[0] if arguments else []], None

    def _type_ident(self, token: Token) -> None:
        name = ident_name(token)
        if name in self.tables.types:
            self.report("denied-type", token.line, token.col, f"type `{name}` is denied in walked code")

    def check_use(self, leaves: list[UseLeaf], tokens: list, module: str, blocks: tuple) -> None:
        for token in iter_tokens(tokens):
            if token.kind in (IDENT, RAW_IDENT):
                self._type_ident(token)
        for leaf in leaves:
            target = use_target(leaf)
            if not leaf.glob:
                if self.pins is None:
                    self.check_path(target, leaf.line, leaf.col, True, module, blocks, True)
                    continue
                self.pending = []
                try:
                    reference = self.check_path(target, leaf.line, leaf.col, True, module, blocks, True)
                finally:
                    pending, self.pending = self.pending, None
                if pending:
                    self.pins.write(self, leaf.line, leaf.col, _path_display(target), None, pending)
                text = _path_display(target)
                self.pins.collision_path(self, target, text, reference, None, leaf.line, leaf.col, module, blocks, False)
                continue
            text = _path_display(target)
            reference = self.resolver.reference(target, self.rel, leaf.line, leaf.col, module, blocks, self.configs)
            for resolution in reference.meanings:
                prefix = _prefix_in(resolution.path, self.tables.globs)
                if prefix is not None:
                    self.report(
                        "denied-glob",
                        leaf.line,
                        leaf.col,
                        f"glob import of `{text}`{self._via(text, resolution)}: a glob over "
                        f"`{'::'.join(prefix)}` or anything under it is denied in walked code",
                    )

    def check_path(
        self,
        segments: tuple,
        line: int,
        col: int,
        call: bool,
        module: str,
        blocks: tuple,
        multi: bool,
        text: Optional[str] = None,
    ) -> Optional[Reference]:
        """The literal checks of a path, then its resolved candidates under
        the configurations being read; returns the reference it resolved,
        None when it stopped before resolving. A one-segment path counts
        only through an import, and as a denied name only when it is
        called. `text` is the path as written when it is not `segments`
        (a qualified path's member joined to its owner)."""
        tables = self.tables
        self.paths += 1
        real = tuple(segment for segment in segments if segment not in ("::", _QUALIFIED))
        if text is None:
            text = _path_display(segments)
        if multi:
            if real[-1] in tables.names:
                self.report("denied-name", line, col, f"`{text}`: `{real[-1]}` {tables.names[real[-1]]}")
            literal_constructor = _constructor_in(real, tables.constructors)
            if literal_constructor is not None:
                self.report("denied-constructor", line, col, f"`{text}` calls the denied constructor `{literal_constructor}`")
        elif not self.resolver.maybe_imported(segments[0], module, blocks):
            return None
        if segments[0] == _QUALIFIED:
            return None
        literal_type = any(segment in tables.types for segment in real)
        reference = self.resolver.reference(segments, self.rel, line, col, module, blocks, self.configs)
        for resolution in reference.meanings:
            if not multi and not resolution.imported:
                continue
            path = resolution.path
            if not path:
                continue
            via = self._via(text, resolution)
            prefix = _prefix_in(path, tables.paths)
            if prefix is not None:
                self.report("denied-path", line, col, _denial(text, via, path, prefix, "filesystem write"))
            prefix = _prefix_in(path, tables.type_paths)
            if prefix is not None:
                self.report("denied-type", line, col, _denial(text, via, path, prefix, "type"))
            if not literal_type:
                named = next((segment for segment in path if segment in tables.types), None)
                if named is not None:
                    self.report("denied-type", line, col, f"`{text}`{via}, which names the denied type `{named}`")
            if (multi or call) and path[-1] in tables.names:
                self.report("denied-name", line, col, f"`{text}`{via}; `{path[-1]}` {tables.names[path[-1]]}")
            constructor = _constructor_in(path, tables.constructors)
            if constructor is not None:
                self.report("denied-constructor", line, col, f"`{text}`{via}, a call of the denied constructor `{constructor}`")
        return reference

    @staticmethod
    def _via(text: str, resolution: Resolution) -> str:
        resolved = _path_display(resolution.path)
        if not resolution.chain and resolved == text:
            return ""
        links = ", then ".join(link.render() for link in resolution.chain)
        return f" resolves to `{resolved}`" + (f" through {links}" if links else "")

    # Gate types.

    def gate_storage(self, segments: tuple, tokens: list, module: str, blocks: tuple, context: str) -> None:
        """A path written in the storage context `context`: it stores a gate
        type when it names one as written, or when one of its meanings in
        the module and blocks it is written in, under the configurations
        being read, names one or goes through a type alias whose aliased
        type holds one."""
        gate_types = self.tables.gate_types
        token = next((token for token in tokens if ident_name(token) in gate_types), None)
        gate = ident_name(token) if token is not None else None
        if token is None:
            token = tokens[-1]
            if segments[0] != _QUALIFIED:
                reference = self.resolver.reference(segments, self.rel, token.line, token.col, module, blocks, self.configs)
                gate = self._gate_in(reference.meanings, frozenset())
        if gate is not None:
            text = _path_display(segments)
            written = "" if text == gate else f" (written `{text}`)"
            self.report(
                "stored-gate-type", token.line, token.col,
                f"gate type `{gate}`{written} is stored {context}; it may only be borrowed",
            )

    def _alias_paths(self, alias: AliasType, configs: int) -> Iterator[tuple[tuple, list]]:
        """Each path written in an alias's type with its meanings where the
        alias is written, under the configurations both hold in; none for
        an alias present in none of the configurations of its use."""
        held = alias.configs & configs
        if not held:
            return
        for segments in _type_paths(list(alias.ty)):
            yield segments, self.resolver.resolve(segments, alias.module, alias.blocks, held)

    def _gate_in(self, meanings: Iterable[Resolution], seen: frozenset) -> Optional[str]:
        """The gate type a meaning names, or that a type alias it goes
        through holds anywhere in its aliased type."""
        gate_types = self.tables.gate_types
        for meaning in meanings:
            named = next((segment for segment in meaning.path if segment in gate_types), None)
            if named is not None:
                return named
            for alias in self.resolver.aliases_of(meaning):
                if id(alias) in seen:
                    continue
                for segments, inner in self._alias_paths(alias, meaning.configs):
                    named = next((segment for segment in segments if segment in gate_types), None)
                    named = named or self._gate_in(inner, seen | {id(alias)})
                    if named is not None:
                        return named
        return None

    def _collection(self, segments: tuple, module: str, blocks: tuple) -> Optional[str]:
        """How a path that takes generic arguments names a collection, for a
        message, or None: by its last segment as written or as resolved, or
        through a type alias whose aliased type holds a collection anywhere
        (the alias's arguments may land in it)."""
        collections = self.tables.collections
        text = _path_display(segments)
        if segments[-1] in collections:
            return f"`{text}`"
        if segments[0] == _QUALIFIED:
            return None
        found = self._collection_in(self.resolver.resolve(segments, module, blocks, self.configs), frozenset())
        return None if found is None else f"`{text}` (`{found}`)"

    def _collection_in(self, meanings: Iterable[Resolution], seen: frozenset) -> Optional[str]:
        collections = self.tables.collections
        for meaning in meanings:
            if meaning.path and meaning.path[-1] in collections:
                return _path_display(meaning.path)
            for alias in self.resolver.aliases_of(meaning):
                if id(alias) in seen:
                    continue
                for segments, inner in self._alias_paths(alias, meaning.configs):
                    if segments[-1] in collections:
                        return _path_display(segments)
                    found = self._collection_in(inner, seen | {id(alias)})
                    if found is not None:
                        return found
        return None


def _denial(text: str, via: str, path: tuple, prefix: tuple, what: str) -> str:
    """The message for a path that is, or lies under, a denied entry."""
    entry = "::".join(prefix)
    if not via:
        return f"`{text}` is a denied {what}" if text == entry else f"`{text}` is under the denied {what} `{entry}`"
    if path == prefix:
        return f"`{text}`{via}, a denied {what}"
    return f"`{text}`{via}, under the denied {what} `{entry}`"


def _active_in(attrs: list[Attribute], configs: frozenset) -> frozenset:
    """The configurations among `configs` under which `attrs` hold."""
    if not any(attr.path in ("cfg", "cfg_attr") for attr in attrs):
        return configs
    return frozenset(config for config in configs if attrs_active(attrs, config))


@dataclass
class NameRuleResult:
    findings: list
    occurrences: list
    wrappers: dict
    summary: str


def name_rule_findings(sources: Iterable[SourceFile], policy: "PolicyConfig") -> NameRuleResult:
    """The name rules and the pin tables over every walked file, with a
    one-line summary."""
    sources = list(sources)
    tables = name_tables(policy)
    resolver = NameResolver(sources)
    pins = Pins(policy, tables, resolver)
    findings: list[Finding] = []
    files = items = paths = 0
    for source in sorted(sources, key=lambda source: source.rel):
        if source.klass != CLASS_WALKED or not source.parsed:
            continue
        files += 1
        scan = NameScan(tables, resolver, source.rel, findings, pins)
        for module in sorted(source.module_paths):
            # The production configurations this module path is reached
            # under; a path only the test traversal reaches is not walked.
            reached = source.module_configs.get(module, source.prod_configs)
            configs = frozenset(config for config in reached if not config.test)
            if configs:
                scan.scan_items(source.items, module, configs)
        items += scan.items
        paths += scan.paths
    pins.finish()
    findings.extend(pins.findings)
    counts: dict[str, int] = {}
    for occurrence in pins.occurrences:
        counts[occurrence.kind] = counts.get(occurrence.kind, 0) + 1
    summary = (
        f"{files} walked files, {items} items, {paths} paths, {len(resolver.modules)} module scopes; "
        + ", ".join(f"{counts.get(kind, 0)} {kind} occurrences" for kind in ("collision", "exception", "wrapper-call"))
        + f", {len(pins.derived)} wrappers derived"
    )
    return NameRuleResult(findings, pins.occurrences, pins.derived, summary)


# ---------------------------------------------------------------------------
# Output pins: collision sites, output exceptions and path-taking wrappers
# ---------------------------------------------------------------------------

# The rules an output exception covers at its occurrence.
WRITE_RULES = frozenset({"denied-path", "denied-method"})
# Builders whose written path is the argument of a later call in the chain
# (or on the binding the builder is stored in): the resolved prefix and that
# call's method name.
CHAIN_TERMINALS = (
    (("std", "fs", "OpenOptions"), "open"),
    (("tokio", "fs", "OpenOptions"), "open"),
    (("std", "fs", "File", "options"), "open"),
    (("tokio", "fs", "File", "options"), "open"),
    (("std", "fs", "DirBuilder"), "create"),
    (("tokio", "fs", "DirBuilder"), "create"),
)
# Path writes with two operands, by resolved path: each moves, copies or
# links its first argument (the source) to its second (the destination, the
# output an exception pins and wrapper derivation follows). Every other path
# write's output is its first argument.
_TWO_OPERAND_FS_FNS = ("rename", "copy", "hard_link", "symlink", "symlink_dir", "symlink_file", "soft_link")
TWO_OPERAND_WRITES = frozenset(
    tuple(root) + (name,) for root in (("std", "fs"), ("tokio", "fs")) for name in _TWO_OPERAND_FS_FNS
) | frozenset({
    ("std", "os", "unix", "fs", "symlink"),
    ("std", "os", "windows", "fs", "symlink_file"),
    ("std", "os", "windows", "fs", "symlink_dir"),
    ("chan_workspace", "fs_ops", "persist_tempfile"),
    # A persist called by path takes its temporary first.
    *(("tempfile", owner, name) for owner in ("NamedTempFile", "TempPath") for name in ("persist", "persist_noclobber")),
    # A tempfile builder called by path takes itself first and the
    # directory it creates in second.
    *(("tempfile", "Builder", name) for name in ("tempfile_in", "tempdir_in", "make_in")),
})
# Methods whose output is their first argument rather than the receiver: a
# persist moves its receiver, a temporary, into place, and a tempfile
# builder creates in the directory it is given. The receiver is the source.
ARGUMENT_OUTPUT_METHODS = frozenset({"persist", "persist_noclobber", "tempfile_in", "tempdir_in", "make_in"})
# Keywords that may sit in a receiver chain.
_RECEIVER_KEYWORDS = frozenset({"self", "Self", "super", "crate", "await"})
# Expressions that end at their block, so a `match` branch holding one needs
# no comma before the next branch.
_BLOCK_EXPRESSIONS = frozenset({"if", "match", "loop", "while", "for", "unsafe", "async"})
# Path-bearing parameter types by last segment. True requires a reference.
_PATH_TYPES = {"Path": True, "PathBuf": False, "WorkspacePaths": True, "FilesystemUpload": False}


def joined_text(trees: list) -> str:
    """The tokens of `trees` joined without whitespace."""
    return "".join(token.text for token in iter_tokens(trees))


def call_arguments(group: Group) -> list[list]:
    """The top-level arguments of a call's `(..)` group. A closure's `|..|`
    parameters and a turbofish's `::<..>` do not split."""
    children = group.children
    count = len(children)
    args: list[list] = []
    current: list = []
    index = 0
    while index < count:
        tree = children[index]
        if isinstance(tree, Token) and tree.kind == PUNCT:
            if tree.text == ",":
                args.append(current)
                current = []
                index += 1
                continue
            if tree.text == "|" and all(_is_kw(part, "move") or _is_kw(part, "async") for part in current):
                end = index + 1
                while end < count and not _is_punct(children[end], "|"):
                    end += 1
                current.extend(children[index : end + 1])
                index = end + 1
                continue
            if tree.text == "::" and index + 1 < count and _is_punct(children[index + 1], "<"):
                end = _angle_end(children, index + 1)
                current.extend(children[index:end])
                index = end
                continue
        current.append(tree)
        index += 1
    if current:
        args.append(current)
    return args


def receiver_trees(trees: list, dot: int) -> list:
    """The receiver expression ending just before the `.` at `dot`: a
    postfix chain of path segments, fields, calls, indexing, macro calls,
    turbofish, `?` and `.await`. A prefix operator, a keyword or a block
    ends it."""
    position = dot - 1
    right = ""
    while position >= 0:
        tree = trees[position]
        if isinstance(tree, Group):
            if tree.delim == "{" or right not in ("", "group", "try", "."):
                break
            right = "group"
        elif tree.kind in (IDENT, RAW_IDENT) or tree.kind in LITERAL_KINDS:
            if tree.kind == IDENT and tree.text in KEYWORDS and tree.text not in _RECEIVER_KEYWORDS:
                break
            if right not in ("", ".", "::", "group", "try"):
                break
            right = "atom"
        elif tree.kind == PUNCT:
            text = tree.text
            if text == "." and right == "atom":
                right = "."
            elif text == "::" and right in ("atom", "angle"):
                right = "::"
            elif text == "?" and right in ("", "."):
                right = "try"
            elif text in (">", ">>") and right == "group":
                depth = 0
                start = position
                while start >= 0:
                    token = trees[start]
                    if isinstance(token, Token) and token.kind == PUNCT and token.text in _ANGLE_DELTA:
                        depth += _ANGLE_DELTA[token.text]
                        if depth >= 0:
                            break
                    start -= 1
                if start <= 0 or depth != 0 or not _is_punct(trees[start - 1], "::"):
                    break
                position = start
                right = "angle"
            elif text == "!" and right == "group" and position > 0 and _name_of(trees[position - 1]) is not None:
                position -= 1
                right = "atom"
            elif text == "$" and right == "atom":
                position -= 1
                break
            else:
                break
        else:
            break
        position -= 1
    return trees[position + 1 : dot]


def _method_arguments(trees: list, index: int) -> Optional[Group]:
    """The `(..)` group of the method call whose name is at `index`, past a
    turbofish; None when the name is not called."""
    count = len(trees)
    position = index + 1
    if position + 1 < count and _is_punct(trees[position], "::") and _is_punct(trees[position + 1], "<"):
        position = _angle_end(trees, position + 1)
    if position < count and _is_group(trees[position], "("):
        return trees[position]
    return None


def _starts_operand(previous: object) -> bool:
    """Whether a group after `previous` starts an operand, as `(path)` in
    `(path)(..)` does, rather than holding a call's arguments or a macro's
    input: after nothing, an operator or a keyword that opens an
    expression. After a `>`, which may close a turbofish, it does not."""
    if previous is None:
        return True
    if isinstance(previous, Group):
        return False
    if previous.kind == PUNCT:
        return previous.text not in (">", ">>", "?", "!", "$")
    return previous.kind == IDENT and previous.text in KEYWORDS and previous.text not in _RECEIVER_KEYWORDS


# Keywords after which a path is a name being defined or bound, or a type.
_DEFINING_KEYWORDS = frozenset(
    {"fn", "struct", "enum", "union", "trait", "type", "mod", "const", "static", "let", "for", "use", "as", "impl", "dyn"}
)


def _names_a_value(previous: object, following: object) -> bool:
    """Whether a path that is not called stands for its value (`let f =
    path;`, `.map(path)`): not a name an item, `let` or `for` defines, a
    type, a macro's path or name, an assignment's target or a field label,
    none of which a fn item can be."""
    if _is_punct(previous, "!") or (
        isinstance(previous, Token) and previous.kind == IDENT and previous.text in _DEFINING_KEYWORDS
    ):
        return False
    return not any(_is_punct(following, text) for text in ("!", "=", ":"))


def _chain_terminal(trees: list, index: int, terminal: str) -> Optional[list]:
    """Follow the method chain from `index` (a call's arguments or the `.`
    after a receiver) through `.name(..)`, `?` and `.await` to
    `.terminal(..)`: its first argument, or None when the chain ends first."""
    count = len(trees)
    if index < count and _is_group(trees[index], "("):
        index += 1
    while index < count:
        tree = trees[index]
        if _is_punct(tree, "?"):
            index += 1
            continue
        if not _is_punct(tree, ".") or index + 1 >= count:
            return None
        member = trees[index + 1]
        name = "await" if _is_kw(member, "await") else _name_of(member)
        if name is None:
            return None
        index += 2
        if index < count and _is_group(trees[index], "("):
            if name == terminal:
                args = call_arguments(trees[index])
                return args[0] if args else []
            index += 1
    return None


def _stored_builder(trees: list, start: int) -> Optional[str]:
    """The name `let NAME = <builder>..;` stores the builder starting at
    `start` in, when the statement is that shape."""
    if start < 1 or not _is_punct(trees[start - 1], "="):
        return None
    position = start - 2
    while position >= 0 and not _is_kw(trees[position], "let"):
        if _is_punct(trees[position], ";") or _is_group(trees[position], "{"):
            return None
        position -= 1
    if position < 0:
        return None
    pattern = trees[position + 1 : start - 1]
    colon = next((index for index, part in enumerate(pattern) if _is_punct(part, ":")), None)
    names = pattern_names(pattern if colon is None else pattern[:colon])
    return next(iter(names)) if len(names) == 1 else None


def _chain_end(trees: list, index: int) -> int:
    """The index after the method chain that starts at `index` (the `.`
    after a receiver): its `.name`, `.name(..)`, `?` and `.await` links."""
    count = len(trees)
    while index < count:
        if _is_punct(trees[index], "?"):
            index += 1
            continue
        if not _is_punct(trees[index], ".") or index + 1 >= count:
            break
        member = trees[index + 1]
        if not _is_kw(member, "await") and _name_of(member) is None:
            break
        index += 2
        if index < count and _is_group(trees[index], "("):
            index += 1
    return index


def _rebound_name(initializer: list) -> Optional[Token]:
    """The name an initializer that is exactly `NAME`, `&NAME` or `&mut NAME`
    moves or borrows, else None."""
    index = 0
    if initializer and _is_punct(initializer[0], "&"):
        index = 2 if len(initializer) > 1 and _is_kw(initializer[1], "mut") else 1
    if index == len(initializer) - 1 and _name_of(initializer[index]) is not None:
        return initializer[index]
    return None


# Keywords after which a `|` or `||` opens a closure rather than or-ing two
# operands.
_CLOSURE_LEADS = frozenset({"move", "async", "return", "in", "break", "yield", "else"})


def _opens_closure(previous: object) -> bool:
    """Whether a `|` or `||` after `previous` opens a closure: where an
    expression starts, not after an operand."""
    return (
        previous is None
        or (isinstance(previous, Token) and previous.kind == PUNCT and previous.text != "?")
        or (isinstance(previous, Token) and previous.kind == IDENT and previous.text in _CLOSURE_LEADS)
    )


# Keywords that open an item inside a body. An item sees none of the body's
# locals: rustc rejects a use of one from inside it.
_BODY_ITEMS = frozenset({"impl", "trait", "struct", "enum", "union", "const", "static"})
# Words that may stand between a statement's start and its item keyword.
_ITEM_MODIFIERS = frozenset({"pub", "unsafe", "auto", "default", "safe", "async", "extern", "const"})
# Keywords an expression may end with, as it may with a name or a literal.
_OPERAND_KEYWORDS = frozenset({"self", "Self", "super", "crate", "true", "false", "await"})
# The punctuation and keywords a pattern may hold at its top level.
_PATTERN_PUNCT = frozenset({"|", "::", "..", "..=", "...", "@", "&", "&&", "-"})
_PATTERN_KEYWORDS = frozenset({"mut", "ref", "box", "true", "false", "crate", "self", "Self", "super"})


def _conditional(attrs: list[Attribute]) -> bool:
    """Whether `attrs` may remove what they sit on in some configuration: a
    `cfg`, or a `cfg_attr`, which may yield one, by any spelling the cfg
    scan reads as either (see cfg_findings). The checker evaluates neither
    on a binding, so a binding under one binds nothing."""
    return any(attr.path.rsplit("::", 1)[-1] in _CFG_ATTRIBUTES for attr in attrs)


def _conditional_brackets(brackets: Group, anchor: Token) -> bool:
    """Whether the attribute inside `brackets`, after the `#` that is
    `anchor`, is conditional (see _conditional) or one the checker cannot
    read."""
    try:
        return _conditional([_attribute(brackets.children, False, anchor)])
    except ParseError:
        return True


def _conditional_statement(trees: list, index: int) -> bool:
    """Whether the statement whose keyword is at `index`, past its loop
    label, has an outer attribute that is conditional or unreadable (see
    _conditional_brackets): the names it binds may not exist."""
    position = index
    label = trees[position - 2] if position >= 2 else None
    if isinstance(label, Token) and label.kind == LIFETIME and _is_punct(trees[position - 1], ":"):
        position -= 2
    while position > 0:
        previous = trees[position - 1]
        if isinstance(previous, Token) and previous.kind in (DOC_OUTER, DOC_INNER):
            position -= 1
            continue
        mark = position - 3 if position >= 3 and _is_punct(trees[position - 2], "!") else position - 2
        if not _is_group(previous, "[") or mark < 0 or not _is_punct(trees[mark], "#"):
            break
        if _conditional_brackets(previous, trees[mark]):
            return True
        position = mark
    return False


def _statement_start(trees: list, index: int) -> bool:
    """Whether the keyword at `index` starts a statement or a block item:
    past its outer attributes, doc comments, visibility and modifiers,
    nothing, a `;` or a block comes before it."""
    position = index
    while position > 0:
        previous = trees[position - 1]
        if isinstance(previous, Token) and previous.kind in (DOC_OUTER, DOC_INNER):
            position -= 1
        elif _is_group(previous, "[") and position >= 2 and _is_punct(trees[position - 2], "#"):
            position -= 2
        elif (
            _is_group(previous, "[") and position >= 3
            and _is_punct(trees[position - 2], "!") and _is_punct(trees[position - 3], "#")
        ):
            position -= 3
        elif _is_group(previous, "(") and position >= 2 and _is_kw(trees[position - 2], "pub"):
            position -= 2
        elif isinstance(previous, Token) and previous.kind == IDENT and previous.text in _ITEM_MODIFIERS:
            position -= 1
        elif (
            isinstance(previous, Token) and previous.kind in (STR, RAW_STR)
            and position >= 2 and _is_kw(trees[position - 2], "extern")
        ):
            position -= 2
        else:
            break
    return position == 0 or _is_punct(trees[position - 1], ";") or _is_group(trees[position - 1], "{")


def _ends_operand(tree: object) -> bool:
    """Whether an expression surely ends with `tree`, so that a block after
    it is not an operand but the block the expression is the head of (`if
    x {`, `match x? {`, `for i in 0.. {`). Not a `>` or `>>`, which may close
    a type (`x as Vec<u8> {`) or compare with a block (`x > { 1 } {`)."""
    if isinstance(tree, Group):
        return True
    if not isinstance(tree, Token):
        return False
    if tree.kind == PUNCT:
        return tree.text in ("?", "..")
    if tree.kind == IDENT:
        return tree.text not in KEYWORDS or tree.text in _OPERAND_KEYWORDS
    return tree.kind == RAW_IDENT or tree.kind in LITERAL_KINDS


# Keywords whose control flow, inside a head, may put a block of its own
# before the head's block (`if c {`, `match x {`, `loop {`) or end an
# operand where the checker cannot see it (`continue {`, `break 'a {`).
_HEAD_CONTROL = frozenset({"if", "while", "match", "for", "loop", "break", "continue", "return"})


def _block_after(trees: list, start: int) -> Optional[int]:
    """The index of the block that ends the expression starting at `start`,
    the head of an `if let`, `while let`, `for` or `match`. rustc admits no
    struct literal there, so in a head of operands, operators, calls and
    casts that block is the first block of the head's level, and it follows
    an operand. None, so that the head binds nothing, wherever another block
    may come first: when the head holds control flow (_HEAD_CONTROL, but
    not a `for<` bound) or a closure, or when its first block follows no
    operand (a block opening the head or after an operator, `unsafe`,
    `async`, `const`, a label or a macro's `!`). A `>` ends an operand only
    where it closes a turbofish (`None::<u8> {`). None too when a `;` or
    `=>` comes first: the checker cannot tell where the expression ends."""
    count = len(trees)
    # The open brackets of a turbofish at the head's level, and where the
    # last one closed: expression `<` and `>` compare or shift.
    angles = 0
    closed = None
    for index in range(start, count):
        tree = trees[index]
        previous = trees[index - 1] if index > start else None
        if _is_group(tree, "{"):
            return index if _ends_operand(previous) or (closed == index - 1 and not angles) else None
        if isinstance(tree, Group):
            continue
        if tree.kind == PUNCT:
            if tree.text in (";", "=>"):
                return None
            if tree.text in ("|", "||") and _opens_closure(previous):
                return None
            delta = _ANGLE_DELTA.get(tree.text, 0)
            if delta > 0 and (angles or _is_punct(previous, "::")):
                angles += delta
            elif delta < 0 and angles + delta >= 0:
                angles += delta
                closed = index
        elif tree.kind == IDENT and tree.text in _HEAD_CONTROL:
            if not (tree.text == "for" and index + 1 < count and _is_punct(trees[index + 1], "<")):
                return None
    return None


def _struct_pattern_fields(group: Group) -> bool:
    """Whether the `{..}` group after a pattern's path holds struct pattern
    fields, each past its outer attributes: a name, after `ref`, `mut` or
    both or alone, a name or a tuple index then `:` and a pattern (see
    _valid_pattern), or `..`."""
    parts = split_top(group.children, ",", angle=True)
    for part in parts if parts[-1] else parts[:-1]:
        try:
            _attrs, start = _leading_attributes(part, group.open)
        except ParseError:
            return False
        field = part[start:]
        words = [piece.text if isinstance(piece, Token) else None for piece in field]
        if len(field) > 2 and _is_punct(field[1], ":"):
            label = field[0]
            if _name_of(label) is None and not (isinstance(label, Token) and label.kind == INT):
                return False
            if not _valid_pattern(field[2:]):
                return False
        elif not field or not (
            (len(field) == 1 and _is_punct(field[0], ".."))
            or (_name_of(field[-1]) is not None and words[:-1] in ([], ["ref"], ["mut"], ["ref", "mut"]))
        ):
            return False
    return True


def _valid_pattern(trees: list) -> bool:
    """Whether `trees` can be one pattern: names, literals and the
    punctuation and keywords a pattern holds (see _pattern_like), `(..)` and
    `[..]` groups of patterns separated by `,`, a `{..}` group of struct
    pattern fields right after a path (a name, or the `>` of a turbofish),
    and the `<..>` of a turbofish or a qualified path, a type that is
    skipped once it closes at this level. Anything else (another keyword, a
    block, `=`, `;`, `=>`, `!`) is an expression's or a statement's."""
    if not trees:
        return False
    count = len(trees)
    after_path = False
    index = 0
    while index < count:
        tree = trees[index]
        previous = trees[index - 1] if index else None
        if _is_group(tree, "{"):
            if not after_path or not _struct_pattern_fields(tree):
                return False
        elif isinstance(tree, Group):
            parts = split_top(tree.children, ",", angle=True)
            # An empty last part is `()`, `[]` or a trailing `,`.
            if not all(_valid_pattern(part) for part in (parts if parts[-1] else parts[:-1])):
                return False
        elif (
            tree.kind == PUNCT
            and tree.text in ("<", "<<")
            and (previous is None or (isinstance(previous, Token) and previous.kind == PUNCT and previous.text in _PATTERN_PUNCT))
        ):
            end = _angle_end(trees, index)
            if sum(_ANGLE_DELTA.get(piece.text, 0) for piece in trees[index:end] if isinstance(piece, Token) and piece.kind == PUNCT) != 0:
                return False
            index, after_path = end, True
            continue
        elif not _pattern_like([tree]):
            return False
        after_path = _segment_name(tree) is not None
        index += 1
    return True


def _closure_spans(trees: list, index: int, heads: list, spans: list) -> None:
    """Add the spans of the closure whose parameter list opens at `index`:
    its parameters' names over the list and over its body, which is the
    block after the list (after a return type, the block that type
    requires) or an expression up to the next `,`, `;`, `=>`, `else` (a
    `let .. else` initializer's end) or block of its level, or up to the
    block of an `if let`, `while let`, `for` or `match` whose head it is in
    (`heads` holds each head's start and block). A list is no closure's
    when it meets a `;`, a `=>`, a `=` outside `<..>` or a `>` that closes
    no `<` before its closing `|`, or when a parameter's pattern (before its
    `:`, past its outer attributes) is not one (see _valid_pattern), cfg'd
    or not, or its attributes cannot be read: a `match` branch's leading
    `|` in a body the checker could not place, or an or-pattern's `|`
    meeting a `|` in a guard or a scrutinee. A parameter under a `cfg` or
    `cfg_attr` binds nothing."""
    count = len(trees)
    close = index + 1
    # A `=` inside `<..>` is a type's (`Item = u8`); any other is no
    # parameter list's.
    depth = 0
    while close < count and not _is_punct(trees[close], "|"):
        if _is_punct(trees[close], ";") or _is_punct(trees[close], "=>"):
            return
        tree = trees[close]
        if isinstance(tree, Token) and tree.kind == PUNCT:
            depth += _ANGLE_DELTA.get(tree.text, 0)
        if depth < 0 or (not depth and _is_punct(tree, "=")):
            return
        close += 1
    if close >= count:
        return
    names: set[str] = set()
    parts = split_top(trees[index + 1 : close], ",", angle=True)
    for number, part in enumerate(parts):
        try:
            attrs, start = _leading_attributes(part, trees[index])
        except ParseError:
            return
        colon = next((position for position in range(start, len(part)) if _is_punct(part[position], ":")), len(part))
        # An empty last part is no parameter, or follows a trailing `,`.
        if (part or number + 1 < len(parts)) and not _valid_pattern(part[start:colon]):
            return
        if _conditional(attrs):
            continue
        part = part[start:]
        names |= pattern_names(part[: colon - start])
    if not names:
        return
    bound = frozenset(names)
    spans.append((index + 1, close, bound, False))
    body = close + 1
    if body < count and _is_punct(trees[body], "->"):
        while body < count and not _is_group(trees[body], "{"):
            if _is_punct(trees[body], ";"):
                return
            body += 1
    if body < count and _is_group(trees[body], "{"):
        spans.append((body, body + 1, bound, False))
        return
    stop = min((block for head, block in heads if head <= index < block), default=count)
    end = next(
        (
            position
            for position in range(body, stop)
            # A block may be the body's or the block of a head the closure
            # sits in, which _block_after does not look for in a head that
            # holds a closure: the names end before the first block.
            if _is_kw(trees[position], "else")
            or _is_group(trees[position], "{")
            or any(_is_punct(trees[position], text) for text in (",", ";", "=>"))
        ),
        stop,
    )
    spans.append((body, end, bound, False))


def _pattern_like(trees: list) -> bool:
    """Whether `trees` can be a pattern: names, literals, groups and the
    punctuation a pattern holds, and nothing only an expression holds."""
    if not trees:
        return False
    for tree in trees:
        if isinstance(tree, Group):
            continue
        if tree.kind == PUNCT:
            if tree.text not in _PATTERN_PUNCT:
                return False
        elif tree.kind == IDENT:
            if tree.text in KEYWORDS and tree.text not in _PATTERN_KEYWORDS:
                return False
        elif tree.kind != RAW_IDENT and tree.kind not in LITERAL_KINDS:
            return False
    return True


def _match_branches(children: list) -> tuple[list[int], list[Optional[int]], list[Optional[int]]]:
    """The bounds of the branches of the `match` body `children`: the index
    of each branch's `=>`, where each starts and where its expression ends.
    A branch ends at the last `,` before the next branch's `=>`, or after
    its block when no `,` comes first, and the next one starts there; None
    where neither is found. A `,` inside a turbofish's `<..>` (a pattern's
    or a guard's) ends no branch, and a turbofish not closed before the
    next `=>` leaves both bounds unsure. No other `<` is read as an angle:
    a guard may compare."""
    count = len(children)
    arrows = [index for index, tree in enumerate(children) if _is_punct(tree, "=>")]
    starts: list[Optional[int]] = [0]
    ends: list[Optional[int]] = []
    for previous, arrow in zip(arrows, arrows[1:]):
        commas: list[int] = []
        position = previous + 1
        while position < arrow:
            tree = children[position]
            if _is_punct(tree, ","):
                commas.append(position)
            elif isinstance(tree, Token) and tree.kind == PUNCT and tree.text in ("<", "<<") and _is_punct(children[position - 1], "::"):
                position = _angle_end(children, position)
                continue
            position += 1
        if position > arrow:
            end = start = None
        elif commas:
            end, start = commas[-1], commas[-1] + 1
        elif previous + 1 < arrow and _is_group(children[previous + 1], "{"):
            end = start = previous + 2
        else:
            end = start = None
        ends.append(end)
        starts.append(start)
    ends.append(count)
    return arrows, starts, ends


def _match_branch_spans(children: list) -> list[tuple[int, int, frozenset]]:
    """The branches of the `match` body `children` that bind their pattern's
    names, each as the span from its pattern to the end of its expression
    (its guard in between) and those names, within the bounds
    _match_branches finds. A branch those bounds leave unsure binds
    nothing: one whose end is not found, or whose own pattern or the next
    one is not pattern-like, as when the last `,` is inside the next
    guard's turbofish. A branch under a `cfg` or `cfg_attr` binds nothing
    either."""
    arrows, starts, ends = _match_branches(children)
    patterns: list[Optional[list]] = []
    for start, arrow in zip(starts, arrows):
        pattern = None
        if start is not None:
            head = start
            gated = False
            while head + 1 < arrow and _is_punct(children[head], "#") and _is_group(children[head + 1], "["):
                gated = gated or _conditional_brackets(children[head + 1], children[head])
                head += 2
            guard = next((position for position in range(head, arrow) if _is_kw(children[position], "if")), arrow)
            if _pattern_like(children[head:guard]):
                # A gated branch's pattern still bounds the branch before it.
                pattern = [] if gated else children[head:guard]
        patterns.append(pattern)
    spans = []
    for number, (start, end, pattern) in enumerate(zip(starts, ends, patterns)):
        if pattern is None or end is None or (number + 1 < len(patterns) and patterns[number + 1] is None):
            continue
        names = frozenset(pattern_names(pattern))
        if names:
            spans.append((start, end, names))
    return spans


def _branch_patterns(children: list) -> frozenset:
    """The indices of the `match` body `children` in a branch's pattern:
    from where the branch starts (see _match_branches) to its guard's `if`
    or its `=>`, or from the `=>` before it (the body's start for the first
    branch) when its start is unsure or what follows the start and its
    outer attributes up to the guard is not pattern-like, as when the `,`
    it was read after is inside a qualified path's `<..>` in the guard. A
    `|` there, leading or between alternatives, opens no closure."""
    arrows, starts, _ends = _match_branches(children)
    held: set[int] = set()
    for number, (start, arrow) in enumerate(zip(starts, arrows)):
        if start is None:
            held.update(range(arrows[number - 1] + 1, arrow))
            continue
        head = start
        while head + 1 < arrow and _is_punct(children[head], "#") and _is_group(children[head + 1], "["):
            head += 2
        guard = next((position for position in range(head, arrow) if _is_kw(children[position], "if")), arrow)
        if not _pattern_like(children[head:guard]):
            held.update(range(arrows[number - 1] + 1 if number else 0, arrow))
            continue
        held.update(range(start, guard))
    return frozenset(held)


def _local_spans(trees: list, branches: bool) -> tuple[list, frozenset]:
    """The local bindings of `trees`, one level of a body, as spans `(start,
    end, names, opaque)`: the indices from `start` to before `end` see
    `names`, and an opaque span (an item) sees no local bound outside it.
    Also the indices of the `match` bodies among `trees`, whose branches
    bind their patterns' names (`branches` is true for the trees of one). Each
    binding site is inside its own span, so a pattern's name is never read
    as a use. A `let` statement's names are in scope from after its `;` to
    the end of the level, its initializer and `else` block reading the
    names around it; an `if let`'s, a `while let`'s and a `for`'s are in
    scope in its block alone, a closure's parameters in its body alone and
    a branch's in its guard and expression alone. A form the checker cannot
    place binds nothing, nor does one under a `cfg` or `cfg_attr` (see
    _conditional). A `|` in a pattern opens no closure: a branch's, a
    `for`'s up to its `in`, or any `let`'s (a statement's, an `if let`'s, a
    `while let`'s or one after `&&`) up to its first `=` or `;`, whether or
    not the checker places the form."""
    spans: list = []
    bodies: set[int] = set()
    heads: list[tuple[int, int]] = []
    count = len(trees)
    patterns: set[int] = set()
    if branches:
        spans.extend((start, end, names, False) for start, end, names in _match_branch_spans(trees))
        patterns.update(_branch_patterns(trees))
    for index, tree in enumerate(trees):
        if isinstance(tree, Group):
            if tree.delim == "{" and index and _is_kw(trees[index - 1], "const"):
                spans.append((index, index + 1, frozenset(), True))
            continue
        previous = trees[index - 1] if index else None
        following = trees[index + 1] if index + 1 < count else None
        if tree.kind == PUNCT:
            if tree.text == "|" and index not in patterns and _opens_closure(previous):
                _closure_spans(trees, index, heads, spans)
            continue
        if tree.kind != IDENT:
            continue
        word = tree.text
        if word == "let":
            equals = next(
                (position for position in range(index + 1, count) if _is_punct(trees[position], "=") or _is_punct(trees[position], ";")),
                count,
            )
            patterns.update(range(index + 1, equals))
        if word == "let" and (_is_kw(previous, "if") or _is_kw(previous, "while")):
            body = _block_after(trees, equals + 1) if equals < count and _is_punct(trees[equals], "=") else None
            if body is not None:
                gated = _conditional_statement(trees, index - 1)
                names = frozenset() if gated else frozenset(pattern_names(trees[index + 1 : equals]))
                spans += [(index + 1, equals, names, False), (body, body + 1, names, False)]
                heads.append((equals + 1, body))
        elif word == "let" and _statement_start(trees, index):
            end = next((position for position in range(index + 1, count) if _is_punct(trees[position], ";")), None)
            if end is not None:
                pattern_end = next(
                    (position for position in range(index + 1, end) if any(_is_punct(trees[position], text) for text in (":", "="))),
                    end,
                )
                gated = _conditional_statement(trees, index)
                names = frozenset() if gated else frozenset(pattern_names(trees[index + 1 : pattern_end]))
                spans += [(index + 1, pattern_end, names, False), (end + 1, count, names, False)]
        elif word == "for" and not _is_punct(following, "<"):
            # The pattern runs to `in`; a block in it is a struct pattern's,
            # which `in` follows, and any other one (an impl's `for`) ends the
            # search.
            cursor = index + 1
            while cursor < count and not _is_kw(trees[cursor], "in"):
                part = trees[cursor]
                after = trees[cursor + 1] if cursor + 1 < count else None
                if _is_punct(part, ";") or (_is_group(part, "{") and not _is_kw(after, "in")):
                    break
                cursor += 1
            body = None
            if cursor < count and _is_kw(trees[cursor], "in"):
                patterns.update(range(index + 1, cursor))
                body = _block_after(trees, cursor + 1)
            if body is not None:
                gated = _conditional_statement(trees, index)
                names = frozenset() if gated else frozenset(pattern_names(trees[index + 1 : cursor]))
                spans += [(index + 1, cursor, names, False), (body, body + 1, names, False)]
                heads.append((cursor + 1, body))
        elif word == "match":
            body = _block_after(trees, index + 1)
            if body is not None:
                bodies.add(body)
                heads.append((index + 1, body))
        elif word in _BODY_ITEMS and _statement_start(trees, index):
            if word in ("const", "static"):
                named = (
                    _name_of(following) is not None
                    or _is_kw(following, "mut")
                    or (isinstance(following, Token) and following.text == "_")
                )
            else:
                named = word == "impl" or _name_of(following) is not None
            if named:
                # A const or static ends at its `;`, any other item at its
                # body or its `;`.
                braced = word not in ("const", "static")
                end = index + 1
                while end < count and not _is_punct(trees[end], ";") and not (braced and _is_group(trees[end], "{")):
                    end += 1
                spans.append((index, end + 1, frozenset(), True))
    return spans, frozenset(bodies)


def _block_items(trees: list, declarations: list) -> Optional[frozenset]:
    """The names the items of the block `trees` declare, `declarations`
    holding its `use`, `type`, `extern crate` and `mod` items. rustc looks a
    name up among a block's items before the scopes around the block, so
    each hides the locals of its name bound outside the block (parameters,
    an enclosing block's `let`s) in the whole block, while a binding inside
    the block still hides it. None when the names may be any: a glob or an
    unreadable declaration, or a macro invoked as a statement, which may
    expand to items."""
    names: set[str] = set()
    for declaration in declarations:
        item = declaration.item
        if item is None:
            return None
        if item.kind != "use":
            names.add(item.rename or item.name)
            continue
        for leaf in item.use_leaves:
            if leaf.glob:
                return None
            names.add(leaf.alias if leaf.alias is not None else use_target(leaf)[-1])
    count = len(trees)
    for index, tree in enumerate(trees):
        if not isinstance(tree, Token) or tree.kind == DOC_OUTER:
            continue
        following = trees[index + 1] if index + 1 < count else None
        if _is_punct(tree, "!") and isinstance(following, Group):
            start = index
            while start > 0 and (_segment_name(trees[start - 1]) is not None or _is_punct(trees[start - 1], "::")):
                start -= 1
            ends = following.delim == "{" or _is_punct(trees[index + 2] if index + 2 < count else None, ";")
            if start < index and ends and _statement_start(trees, start):
                return None
        elif tree.kind == IDENT and (tree.text == "fn" or tree.text in _BODY_ITEMS) and _statement_start(trees, index):
            if _is_kw(following, "mut"):
                following = trees[index + 2] if index + 2 < count else None
            name = _name_of(following)
            if name is not None:
                names.add(name)
    return frozenset(names)


def _scope_runs(spans: list, enclosing: frozenset, current: frozenset) -> list[tuple[int, frozenset]]:
    """The locals in scope along one level of a body, as each index where
    they change from `current`, those in scope on entry, and the names in
    scope from there: those of every span over the index and `enclosing`,
    the names in scope around the level, except that an opaque span over it
    hides every name bound outside it."""
    runs: list[tuple[int, frozenset]] = []
    for point in sorted({0} | {point for start, end, _names, _opaque in spans for point in (start, end)}):
        over = [span for span in spans if span[0] <= point < span[1]]
        hidden = max((start for start, _end, _names, opaque in over if opaque), default=None)
        names = set() if hidden is not None else set(enclosing)
        for start, _end, bound, _opaque in over:
            if hidden is None or start >= hidden:
                names |= bound
        visible = frozenset(names)
        if visible != current:
            runs.append((point, visible))
            current = visible
    return runs


def _macro_input(trees: list, index: int) -> bool:
    """Whether the group at `index` is a macro's input: after a `!` (a `!`
    negating a group is read so too) or after the name a `macro_rules!`
    defines. A macro may rearrange its tokens, so a binding written there is
    not one the checker can place."""
    return (index >= 1 and _is_punct(trees[index - 1], "!")) or (
        index >= 3 and _is_punct(trees[index - 2], "!") and _is_kw(trees[index - 3], "macro_rules")
    )


def _closure_tokens(trees: list, out: set) -> None:
    """Add the id of every token in a closure's parameters and body among
    `trees`, at any depth. A `|` or `||` opens a closure where an
    expression starts (not after an operand); its body runs to the next `,`
    or `;` at its level, or the end of the group."""
    count = len(trees)
    index = 0
    while index < count:
        tree = trees[index]
        if isinstance(tree, Group):
            _closure_tokens(tree.children, out)
            index += 1
            continue
        previous = trees[index - 1] if index else None
        opens = tree.kind == PUNCT and tree.text in ("|", "||") and _opens_closure(previous)
        if not opens:
            index += 1
            continue
        end = index + 1
        if tree.text == "|":
            # Past the parameters, whose patterns may hold commas.
            while end < count and not _is_punct(trees[end], "|"):
                end += 1
            end += 1
        while end < count and not (_is_punct(trees[end], ",") or _is_punct(trees[end], ";")):
            end += 1
        out.update(id(token) for token in iter_tokens(trees[index:end]))
        index = end


def _in_let_pattern(trees: list, index: int) -> bool:
    """Whether the name at `index` is bound by a `let` pattern: a `let`
    comes before it with no `=`, `;` or block between them."""
    for tree in reversed(trees[:index]):
        if _is_kw(tree, "let"):
            return True
        if _is_punct(tree, "=") or _is_punct(tree, ";") or _is_group(tree, "{"):
            return False
    return False


def _builder_uses(trees: list, name: str, terminal: str) -> tuple[list, list[Token]]:
    """What a builder stored in `name` does in `trees`, the statements after
    its `let`. The names that hold it are `name` and every local bound to
    exactly `NAME`, `&NAME` or `&mut NAME` of one of them, through the
    bindings collect_bindings records, followed transitively. Each of their
    occurrences is a rebinding, a method chain that reaches `.terminal(..)`
    (its argument is one destination), an option chain that is a statement
    of its own (`builder.mode(0o700);`), or an escape: passed as an
    argument, returned, captured into a struct, bound to an option chain's
    result, or used inside a closure or a macro invocation's arguments at
    all, its chains included. Escapes are returned so the caller can report
    them; a destination is never guessed."""
    bindings: dict = {}
    collect_bindings(trees, bindings)
    names = {name}
    rebound: set[int] = set()
    grown = True
    while grown:
        grown = False
        for alias, initializers in bindings.items():
            for initializer in initializers:
                token = _rebound_name(initializer)
                if token is not None and ident_name(token) in names:
                    rebound.add(id(token))
                    if alias not in names:
                        names.add(alias)
                        grown = True
    closures: set[int] = set()
    _closure_tokens(trees, closures)
    destinations: list = []
    escapes: list[Token] = []
    _builder_occurrences(trees, frozenset(names), terminal, rebound, closures, destinations, escapes)
    return destinations, escapes


def _builder_occurrences(
    trees: list,
    names: frozenset,
    terminal: str,
    rebound: set,
    closures: set,
    destinations: list,
    escapes: list,
    macro: bool = False,
) -> None:
    """Sort each occurrence of `names` among `trees` (see _builder_uses);
    `macro` is true inside a macro invocation's arguments."""
    count = len(trees)
    for index, tree in enumerate(trees):
        if isinstance(tree, Group):
            invoked = index > 1 and _is_punct(trees[index - 1], "!") and _segment_name(trees[index - 2]) is not None
            _builder_occurrences(
                tree.children, names, terminal, rebound, closures, destinations, escapes, macro or invoked
            )
            continue
        if tree.kind not in (IDENT, RAW_IDENT) or ident_name(tree) not in names:
            continue
        # A macro may expand any token of its arguments into a use of the
        # builder, an option chain written there as a statement of its own
        # included, so no shape inside one is pinned.
        if macro:
            escapes.append(tree)
            continue
        if id(tree) in rebound:
            continue
        previous = trees[index - 1] if index else None
        following = trees[index + 1] if index + 1 < count else None
        # A member or path segment of that name, a macro, a field label, a
        # type annotation, or a new binding of the name.
        if (
            any(_is_punct(previous, text) for text in (".", "::", "$"))
            or any(_is_punct(following, text) for text in ("::", "!", ":"))
            or _in_let_pattern(trees, index)
        ):
            continue
        # A closure may run its chain on a destination it takes as a
        # parameter, which no fn parameter pins.
        if id(tree) in closures:
            escapes.append(tree)
            continue
        found = _chain_terminal(trees, index + 1, terminal)
        if found is not None:
            destinations.append(found)
            continue
        end = _chain_end(trees, index + 1)
        statement = previous is None or _is_punct(previous, ";") or _is_group(previous, "{")
        if statement and index + 1 < end < count and _is_punct(trees[end], ";"):
            continue
        escapes.append(tree)


def _chain_destination(trees: list, start: int, position: int, terminal: str) -> tuple[list, list[Token]]:
    """The destination of a builder, and where a stored one escapes: the
    terminal call's argument in its own chain, or, when `let NAME = ` stores
    the builder, every terminal call it reaches through `NAME` and the locals
    rebound to it after that statement (each an alternative), with each
    escape of those names (see _builder_uses)."""
    found = _chain_terminal(trees, position, terminal)
    if found is not None:
        return [found], []
    name = _stored_builder(trees, start)
    if name is None:
        return [], []
    end = position
    while end < len(trees) and not _is_punct(trees[end], ";"):
        end += 1
    return _builder_uses(trees[end + 1 :], name, terminal)


def value_names(trees: list) -> set[str]:
    """The identifiers `trees` use as values: not a field or method name, not
    a path's inner segment, not a macro name and not a struct field label."""
    names: set[str] = set()
    _collect_names(trees, names, pattern=False)
    return names


def pattern_names(trees: list) -> set[str]:
    """The names a pattern binds: lowercase identifiers that are not a path
    segment, a constructor or a field label, and nothing inside a path's
    `<..>` arguments or an inline `const { .. }`."""
    names: set[str] = set()
    _collect_names(trees, names, pattern=True)
    return names


def _collect_names(trees: list, names: set, pattern: bool) -> None:
    """Add the names `trees` use (`pattern` false) or bind. In a pattern, an
    element under a `cfg` or `cfg_attr` (a struct pattern's field) binds
    nothing up to the `,` that ends it, and no word of an attribute binds,
    nor does a macro's input, which may expand to `_`. Nothing inside a
    turbofish's or qualified path's `<..>` binds, nor inside an inline
    `const { .. }`; a level whose `<` and `>` do not pair binds nothing,
    the groups under it included."""
    count = len(trees)
    gated = False
    # A pattern holds no comparison, so each `<` opens a path's arguments.
    # This level's names wait in `found` until its angles are known to
    # pair.
    found: set = set() if pattern else names
    angles = 0
    for index, tree in enumerate(trees):
        previous = trees[index - 1] if index else None
        following = trees[index + 1] if index + 1 < count else None
        if pattern:
            if isinstance(tree, Token) and tree.kind == PUNCT and tree.text in _ANGLE_DELTA:
                angles += _ANGLE_DELTA[tree.text]
                if angles < 0:
                    return
                continue
            if angles > 0:
                continue
            if _is_punct(tree, ","):
                gated = False
            elif _is_punct(tree, "#") and _is_group(following, "[") and _conditional_brackets(following, tree):
                gated = True
            if gated:
                continue
        if isinstance(tree, Group):
            # After a `!`, a macro's input or an inner attribute's brackets;
            # after a `#`, an outer attribute's; after `const`, an inline
            # const's block, whose `let` binds only inside it.
            if pattern and _is_punct(previous, "!"):
                continue
            if pattern and _is_punct(previous, "#"):
                continue
            if pattern and _is_kw(previous, "const") and tree.open.text == "{":
                continue
            _collect_names(tree.children, found, pattern)
            continue
        if tree.kind not in (IDENT, RAW_IDENT):
            continue
        if tree.kind == IDENT and (tree.text in KEYWORDS or tree.text == "_"):
            continue
        if (
            _is_punct(previous, ".")
            or _is_punct(previous, "::")
            or _is_punct(previous, "$")
            or _is_punct(following, "::")
            or _is_punct(following, "!")
            or _is_punct(following, ":")
        ):
            continue
        name = ident_name(tree)
        if pattern and (isinstance(following, Group) or name[:1].isupper()):
            continue
        found.add(name)
    if pattern and angles == 0:
        names |= found


def collect_bindings(trees: list, out: dict) -> None:
    """Every `let`, `let .. else`, `if let`, `while let` and `match` binding
    among `trees` and the groups inside them: each name a pattern binds maps
    to the initializer or scrutinee trees it came from."""
    count = len(trees)
    for index, tree in enumerate(trees):
        if isinstance(tree, Group):
            collect_bindings(tree.children, out)
        elif _is_kw(tree, "let"):
            _let_binding(trees, index, out)
        elif _is_kw(tree, "match"):
            body = index + 1
            while body < count and not _is_group(trees[body], "{") and not _is_punct(trees[body], ";"):
                body += 1
            if body < count and _is_group(trees[body], "{"):
                scrutinee = trees[index + 1 : body]
                for pattern in _match_patterns(trees[body].children):
                    for name in pattern_names(pattern):
                        out.setdefault(name, []).append(scrutinee)


def _let_binding(trees: list, index: int, out: dict) -> None:
    count = len(trees)
    equals = index + 1
    while equals < count and not _is_punct(trees[equals], "="):
        if _is_punct(trees[equals], ";"):
            return
        equals += 1
    if equals >= count:
        return
    pattern = trees[index + 1 : equals]
    colon = next((position for position, part in enumerate(pattern) if _is_punct(part, ":")), None)
    if colon is not None:
        pattern = pattern[:colon]
    conditional = index > 0 and (_is_kw(trees[index - 1], "if") or _is_kw(trees[index - 1], "while"))
    end = equals + 1
    while end < count:
        part = trees[end]
        if _is_punct(part, ";") or (conditional and _is_group(part, "{")):
            break
        # A `let .. else`, told apart from an `if .. else` inside the
        # initializer by the block that precedes the latter.
        if _is_kw(part, "else") and not _is_group(trees[end - 1], "{"):
            break
        end += 1
    initializer = trees[equals + 1 : end]
    for name in pattern_names(pattern):
        out.setdefault(name, []).append(initializer)


def _match_patterns(children: list) -> list[list]:
    """The pattern of each `match` branch, without its guard."""
    patterns: list[list] = []
    count = len(children)
    start = 0
    index = 0
    while index < count:
        if not _is_punct(children[index], "=>"):
            index += 1
            continue
        pattern = children[start:index]
        guard = next((position for position, part in enumerate(pattern) if _is_kw(part, "if")), len(pattern))
        patterns.append(pattern[:guard])
        index += 1
        if index < count and _is_group(children[index], "{"):
            index += 1
        elif index < count and isinstance(children[index], Token) and children[index].text in _BLOCK_EXPRESSIONS:
            while index < count and not _is_group(children[index], "{"):
                index += 1
            index += 1
            while index < count and _is_kw(children[index], "else"):
                index += 1
                while index < count and not _is_group(children[index], "{"):
                    index += 1
                index += 1
        else:
            while index < count and not _is_punct(children[index], ","):
                index += 1
        if index < count and _is_punct(children[index], ","):
            index += 1
        start = index
    return patterns


def _strip_reference(trees: list) -> tuple[bool, list]:
    """Whether `trees` starts with `&` (any lifetime and `mut` after it), and
    the type after it."""
    reference = False
    while trees and isinstance(trees[0], Token) and trees[0].kind == PUNCT and trees[0].text in ("&", "&&"):
        reference = True
        trees = trees[1:]
        if trees and isinstance(trees[0], Token) and trees[0].kind == LIFETIME:
            trees = trees[1:]
        if trees and _is_kw(trees[0], "mut"):
            trees = trees[1:]
    return reference, trees


@dataclass(frozen=True)
class TypeScope:
    """Where a declared type is written: the resolver, and the module,
    blocks and configurations of its declaration, so a name an import or a
    type alias gives there (`use std::path::Path as FsPath;`) is read as
    what it names."""

    resolver: NameResolver
    module: str
    blocks: tuple = ()
    configs: Optional[int] = None

    def meanings(self, path: tuple) -> list[Resolution]:
        return self.resolver.resolve(path, self.module, self.blocks, self.configs)


def _type_names(path: tuple, scope: Optional[TypeScope]) -> set[str]:
    """The last segment of a type path as written and, in `scope`, of each
    of its meanings."""
    names = {path[-1]}
    if scope is not None:
        names |= {meaning.path[-1] for meaning in scope.meanings(path) if meaning.path}
    return names


def _bounds_as_ref_path(trees: list, scope: Optional[TypeScope] = None) -> bool:
    """Whether a bound list holds `AsRef<Path>`, either name read in
    `scope` when given, the bound or the type in it in parentheses or not."""
    for index, tree in enumerate(trees):
        # A parenthesized bound starts the list or follows a `+`; a group
        # after a name is a `Fn(..)` sugar's parameters.
        if _is_group(tree, "(") and (index == 0 or _is_punct(trees[index - 1], "+")):
            if _bounds_as_ref_path(tree.children, scope):
                return True
            continue
        if (
            isinstance(tree, Token)
            and tree.kind in (IDENT, RAW_IDENT)
            and index + 1 < len(trees)
            and _is_punct(trees[index + 1], "<")
        ):
            start = index
            while start >= 2 and _is_punct(trees[start - 1], "::") and _segment_name(trees[start - 2]) is not None:
                start -= 2
            head = _plain_path(trees[start : index + 1])
            if head is None or "AsRef" not in _type_names(head, scope):
                continue
            end = _angle_end(trees, index + 1)
            # A generic list closed by `>>` leaves this `<` open once its
            # own `>` is stripped.
            inner = trees[index + 2 : end - 1] if end < len(trees) or _is_punct(trees[-1], ">") else trees[index + 2 :]
            inner = _plain_path(_unparenthesized(inner))
            if inner is not None and "Path" in _type_names(inner, scope):
                return True
    return False


def _predicate(part: list) -> list:
    """A generic parameter or `where` predicate past the outer attributes
    on the parameter and a `for<..>` binder before the subject. Attributes
    the parser cannot read are left in place, so the subject keeps them
    and bounds no one parameter."""
    start = 0
    if part and isinstance(part[0], Token):
        try:
            _attrs, start = _leading_attributes(part, part[0])
        except ParseError:
            return part
    if start + 1 < len(part) and _is_kw(part[start], "for") and _is_punct(part[start + 1], "<"):
        start = _angle_end(part, start + 1)
    return part[start:]


def path_generics(generics: list, where: list, scope: Optional[TypeScope] = None) -> frozenset:
    """The generic parameters bounded by `AsRef<Path>`, inline or in the
    `where` clause, a `where` subject in parentheses or not, under outer
    attributes or a `for<..>` binder or not."""
    found: set[str] = set()
    inner = generics[1:-1] if generics else []
    for part in split_top(inner, ",", angle=True) + split_top(where, ",", angle=True):
        part = _predicate(part)
        # The subject runs to the first `:` outside `<..>`. `where (P):`
        # bounds `P` itself, while a tuple `(P, Q)` or `(P,)` is a type of
        # its own and bounds no one parameter.
        left = split_top(part, ":", angle=True)[0]
        if len(left) == len(part):
            continue
        subject = _unparenthesized(left)
        name = _name_of(subject[0]) if len(subject) == 1 else None
        if name is not None and _bounds_as_ref_path(part[len(left) + 1 :], scope):
            found.add(name)
    return frozenset(found)


def is_path_type(ty: list, generic_paths: frozenset, scope: Optional[TypeScope] = None) -> bool:
    """A type in `_PATH_TYPES`, `impl AsRef<Path>` or a generic bounded
    by `AsRef<Path>`, by reference or by value as the type allows. With
    `scope`, a type's names are also read as what they resolve to there,
    and a type alias of anything else as its aliased type where the alias
    is written."""
    return _names_path_type(list(ty), False, generic_paths, scope, frozenset())


def _names_path_type(
    ty: list, borrowed: bool, generic_paths: frozenset, scope: Optional[TypeScope], seen: frozenset
) -> bool:
    reference, trees = _bare_type(ty)
    reference = reference or borrowed
    if trees and _is_kw(trees[0], "impl"):
        return _bounds_as_ref_path(trees[1:], scope)
    path = _plain_path(trees)
    if path is None:
        return False
    if len(path) == 1 and path[0] in generic_paths:
        return True
    for name in _type_names(path, scope):
        needs_reference = _PATH_TYPES.get(name)
        if needs_reference is not None and (reference or not needs_reference):
            return True
    if scope is None:
        return False
    for meaning in scope.meanings(path):
        for alias in scope.resolver.aliases_of(meaning):
            if id(alias) in seen:
                continue
            inner = TypeScope(scope.resolver, alias.module, alias.blocks, alias.configs)
            if _names_path_type(list(alias.ty), reference, frozenset(), inner, seen | {id(alias)}):
                return True
    return False


def impl_type_name(self_type: list) -> str:
    """The last segment of an impl's self type, without generics or `&`."""
    _reference, trees = _strip_reference(list(self_type))
    if trees and _is_kw(trees[0], "dyn"):
        trees = trees[1:]
    end = next((position for position, tree in enumerate(trees) if _is_punct(tree, "<")), len(trees))
    path = _plain_path(trees[:end])
    return path[-1] if path else "?"


@dataclass(eq=False)
class FnContext:
    """One named fn of a walked file: its name as entries spell it (`Type::fn`
    inside an impl or trait), its path, its parameters and its bindings."""

    rel: str
    name: str
    module: str
    owner: tuple
    has_self: bool
    params: list
    line: int
    col: int
    body: list = field(default_factory=list, repr=False)
    _bindings: Optional[dict] = field(default=None, repr=False)
    # Every name the parameter patterns bind, a pattern binding several
    # included.
    param_names: frozenset = field(default=frozenset(), repr=False)

    @property
    def short(self) -> str:
        return self.name.rsplit("::", 1)[-1]

    @property
    def full_path(self) -> tuple:
        return tuple(self.module.split("::")) + self.owner + (self.short,)

    @property
    def path_params(self) -> frozenset:
        return frozenset(name for name, _ty, is_path in self.params if is_path)

    def bindings(self) -> dict:
        if self._bindings is None:
            self._bindings = {}
            collect_bindings(self.body, self._bindings)
        return self._bindings

    def named_params(self, trees: list) -> frozenset:
        """The path parameters `trees` name directly or through bindings,
        followed transitively."""
        found: set[str] = set()
        seen: set[str] = set()
        pending = list(value_names(trees))
        path_params = self.path_params
        bindings = self.bindings()
        while pending:
            name = pending.pop()
            if name in seen:
                continue
            seen.add(name)
            if name in path_params:
                found.add(name)
            for initializer in bindings.get(name, ()):
                pending.extend(value_names(initializer))
        return frozenset(found)

    def source_denied(self, name: str, denied) -> Optional[str]:
        """The first source of `name` (a parameter type or a binding's
        initializer, followed transitively) that `denied` accepts, as text."""
        seen: set[str] = set()
        pending = [name]
        types = {param: ty for param, ty, _is_path in self.params}
        bindings = self.bindings()
        while pending:
            current = pending.pop()
            if current in seen:
                continue
            seen.add(current)
            sources = ([types[current]] if current in types else []) + list(bindings.get(current, ()))
            for source in sources:
                if denied(source):
                    return joined_text(source)
                pending.extend(value_names(source))
        return None


@dataclass(frozen=True)
class PinOccurrence:
    """One occurrence a pin table governs: a collision method call (`call` is
    the name, `target` the receiver), a write an output exception may cover
    or a call of a path-taking wrapper (`target` is the destination)."""

    kind: str
    file: str
    line: int
    col: int
    fn: str
    call: str
    target: str
    entry: object = None


@dataclass(eq=False)
class CallOccurrence:
    """A call a wrapper may govern: `text` is its callee as written (a path,
    or `.name` for a method) and `args` its arguments."""

    rel: str
    line: int
    col: int
    text: str
    args: Group
    ctx: Optional[FnContext]


@dataclass(eq=False)
class ValueOccurrence:
    """A path that names something without calling it, with the callables
    it may name; `name` is its one segment, if it has only one, and
    `locals` the local names in scope where it is written, any of which
    shadows an item of that name."""

    rel: str
    line: int
    col: int
    text: str
    paths: frozenset
    name: str
    locals: frozenset


def _fn_name(ctx: Optional[FnContext]) -> str:
    return ctx.name if ctx is not None else ""


class Pins:
    """The collision, output exception and wrapper tables, matched against
    the occurrences every walked file records, then the wrapper fixed point
    and the stale entries."""

    def __init__(self, policy: "PolicyConfig", tables: NameTables, resolver: NameResolver) -> None:
        self.tables = tables
        self.resolver = resolver
        self.collision_names = collision_names(policy)
        self.collision_paths = frozenset(tuple(path.split("::")) for path in policy.collision_paths)
        self.sites = {(site.file, site.fn, site.receiver, site.name): site for site in policy.collision_sites}
        self.exceptions = {
            (entry.file, entry.fn, entry.call, entry.source, entry.destination): entry for entry in policy.output_exceptions
        }
        self.wrapper_calls = {(entry.file, entry.fn, entry.call, entry.destination): entry for entry in policy.wrapper_calls}
        self.wrappers = {(entry.file, entry.fn, entry.parameter): entry for entry in policy.wrappers}
        self.findings: list[Finding] = []
        self.occurrences: list[PinOccurrence] = []
        self.fns: dict[tuple, list] = {}
        self.pinned: list[tuple] = []
        # Path calls by each callable their callee resolves to, method calls
        # by name, and paths named without a call.
        self.path_calls: dict[tuple, list] = {}
        self.method_calls: dict[str, list] = {}
        self.values: list[ValueOccurrence] = []
        # Each derived wrapper (file, fn, parameter) and where it was pinned.
        self.derived: dict[tuple, str] = {}
        # Occurrences already recorded, so a file reached as two modules
        # counts each once.
        self.seen: set = set()

    def add_fn(self, ctx: FnContext) -> None:
        self.fns.setdefault((ctx.rel, ctx.name), []).append(ctx)

    # Recording, during the scan.

    def _first(self, kind: str, rel: str, token_line: int, token_col: int) -> bool:
        marker = (kind, rel, token_line, token_col)
        if marker in self.seen:
            return False
        self.seen.add(marker)
        return True

    def collision(self, scan: "NameScan", trees: list, index: int, module: str, blocks: tuple) -> None:
        token = trees[index]
        if not self._first("collision", scan.rel, token.line, token.col):
            return
        name = ident_name(token)
        receiver = receiver_trees(trees, index - 1)
        text = joined_text(receiver)
        ctx = scan.fn
        key = (scan.rel, _fn_name(ctx), text, name)
        entry = self.sites.get(key)
        self.occurrences.append(PinOccurrence("collision", scan.rel, token.line, token.col, key[1], name, text, entry))
        self._receiver_source(scan, receiver, f"method call `{text}.{name}(..)`", name, token.line, token.col, module, blocks)
        if entry is None:
            self.findings.append(Finding(
                "collision-site", scan.rel, token.line, token.col,
                f"method call `{text}.{name}(..)`: `{name}` is a writer inventory name other types share; "
                f"no collision site lists (fn `{key[1]}`, receiver `{text}`)",
            ))

    def _receiver_source(
        self, scan: "NameScan", receiver: list, what: str, name: str, line: int, col: int, module: str, blocks: tuple
    ) -> None:
        """A collision call fails, listed or not, when its receiver's root is
        bound from something the name rules deny."""
        ctx = scan.fn
        root = receiver[0] if receiver else None
        if (
            ctx is not None
            and isinstance(root, Token)
            and root.kind in (IDENT, RAW_IDENT)
            and not (len(receiver) > 1 and _is_punct(receiver[1], "::"))
        ):
            source = ctx.source_denied(ident_name(root), lambda trees: scan.denies(trees, module, blocks))
            if source is not None:
                if len(source) > 80:
                    source = source[:77] + "..."
                self.findings.append(Finding(
                    "collision-receiver", scan.rel, line, col,
                    f"{what}: `{name}` is a collision name and the receiver "
                    f"`{ident_name(root)}` is bound from `{source}`, which the name rules deny",
                ))

    def _settled(self, path: tuple) -> bool:
        """Whether a meaning of a path-form collision name needs no site: a
        listed external path, or one another name rule already denies (a
        denied path, whose output exceptions govern it, or a denied type)."""
        tables = self.tables
        return (
            path in self.collision_paths
            or _prefix_in(path, tables.paths) is not None
            or _prefix_in(path, tables.type_paths) is not None
            or any(segment in tables.types for segment in path)
        )

    def collision_path(
        self,
        scan: "NameScan",
        path: tuple,
        text: str,
        reference: Optional[Reference],
        args: Optional[Group],
        line: int,
        col: int,
        module: str,
        blocks: tuple,
        dispatch: bool,
    ) -> None:
        """A path-form occurrence (a path, a qualified path or a `use` leaf)
        whose last segment, as written or as resolved, is a collision name.
        It passes when every meaning is settled (a listed external path, or
        denied by another rule), or when it is a call whose first argument,
        taken as the receiver, matches a collision site; trait dispatch and
        an owner that is no path always need the site. A one-segment path
        not imported names a local item and is not one."""
        names = self.collision_names
        meanings = reference.meanings if reference is not None else ()
        if len(path) == 1:
            # As in the name rules, a one-segment path counts only through
            # an import.
            meanings = tuple(meaning for meaning in meanings if meaning.imported)
            if not meanings:
                return
        resolved = [meaning.path[-1] for meaning in meanings if meaning.path and meaning.path[-1] in names]
        if path[-1] not in names and not resolved:
            return
        if reference is None and path[0] != _QUALIFIED:
            return
        if not self._first("collision-path", scan.rel, line, col):
            return
        if dispatch:
            why = "trait dispatch through `<T as Trait>` names no owner the walk can list"
        elif path[0] == _QUALIFIED:
            why = "its qualified self type is no path"
        else:
            open_paths = sorted({_path_display(meaning.path) for meaning in meanings if not self._settled(meaning.path)})
            if not open_paths:
                return
            why = f"`{open_paths[0]}` is no listed external path"
        name = path[-1] if path[-1] in names else resolved[0]
        arguments = call_arguments(args) if args is not None else []
        receiver = _strip_reference(arguments[0])[1] if arguments and arguments[0] else []
        listed = ""
        if receiver:
            receiver_text = joined_text(receiver)
            key = (scan.rel, _fn_name(scan.fn), receiver_text, name)
            entry = self.sites.get(key)
            self.occurrences.append(PinOccurrence("collision", scan.rel, line, col, key[1], name, receiver_text, entry))
            self._receiver_source(scan, receiver, f"`{text}({receiver_text}, ..)`", name, line, col, module, blocks)
            if entry is not None:
                return
            listed = f"; no collision site lists (fn `{key[1]}`, receiver `{receiver_text}`)"
        self.findings.append(Finding(
            "collision-path", scan.rel, line, col,
            f"`{text}`: `{name}` is a writer inventory name other types share, and in path form it passes only "
            f"through a listed external path or as a collision site with its first argument as the receiver; "
            f"{why}{listed}",
        ))

    def write(
        self,
        scan: "NameScan",
        line: int,
        col: int,
        call: str,
        destination: Optional[list],
        pending: list,
        source: Optional[list] = None,
    ) -> None:
        """A write the name rules deny at one occurrence: covered when an
        output exception lists it, else each pending finding is reported.
        `destination` is a list of alternatives (several when a stored
        builder reaches its terminal call more than once), or None when the
        occurrence is not a call; `source` is a two-operand write's other
        operand, which the entry pins as well. Only the destination can
        make the enclosing fn a wrapper."""
        if not self._first("exception", scan.rel, line, col):
            return
        ctx = scan.fn
        alternatives = destination or []
        text = ";".join(joined_text(part) for part in alternatives)
        source_text = joined_text(source) if source is not None else ""
        key = (scan.rel, _fn_name(ctx), call, source_text, text)
        entry = self.exceptions.get(key)
        self.occurrences.append(PinOccurrence("exception", scan.rel, line, col, key[1], call, text, entry))
        if entry is not None:
            if ctx is not None:
                named: set[str] = set()
                for part in alternatives:
                    named |= ctx.named_params(part)
                self.pinned.append((ctx, frozenset(named), f"{scan.rel}:{line}"))
            return
        for rule, rule_line, rule_col, message in pending:
            scan.report(
                rule, rule_line, rule_col,
                f"{message}; no output exception lists (fn `{key[1]}`, call `{call}`, {_operands(source_text, text)})",
            )

    @staticmethod
    def _identities(ctx: Optional[FnContext], reference: Reference) -> frozenset:
        """The callables a path may name: each of its meanings, `Self` read
        as the type of the impl around it."""
        found = set()
        for meaning in reference.meanings:
            path = meaning.path
            if not path:
                continue
            if path[0] == "Self" and ctx is not None and ctx.owner:
                path = tuple(ctx.module.split("::")) + ctx.owner + path[1:]
            found.add(path)
        return frozenset(found)

    def path_call(self, scan: "NameScan", segments: tuple, args: Group, token: Token, reference: Reference) -> None:
        """A path call, filed under every callable its callee resolves to,
        however the callee is spelled (a `use .. as` rename, a re-export);
        its written spelling is what a wrapper-call entry names."""
        if not self._first("path-call", scan.rel, token.line, token.col):
            return
        occurrence = CallOccurrence(scan.rel, token.line, token.col, _path_display(segments), args, scan.fn)
        for path in self._identities(scan.fn, reference):
            self.path_calls.setdefault(path, []).append(occurrence)

    def path_value(self, scan: "NameScan", segments: tuple, text: str, token: Token, reference: Reference) -> None:
        """A path that names something without calling it, checked against
        the wrappers once they are derived. A one-segment name a local in
        scope where it is written binds is that local, whatever an item of
        the name is."""
        if not self._first("path-value", scan.rel, token.line, token.col):
            return
        paths = self._identities(scan.fn, reference)
        if paths:
            name = segments[0] if len(segments) == 1 else ""
            self.values.append(ValueOccurrence(scan.rel, token.line, token.col, text, paths, name, scan.locals))

    def method_call(self, scan: "NameScan", name: str, args: Group, token: Token) -> None:
        if not self._first("method-call", scan.rel, token.line, token.col):
            return
        occurrence = CallOccurrence(scan.rel, token.line, token.col, f".{name}", args, scan.fn)
        self.method_calls.setdefault(name, []).append(occurrence)

    # After the scan.

    def _definition(self, rel: str, fn: str) -> tuple[int, int]:
        contexts = self.fns.get((rel, fn))
        if not contexts:
            return 0, 0
        first = min(contexts, key=lambda ctx: (ctx.line, ctx.col))
        return first.line, first.col

    def _calls_of(self, key: tuple) -> Iterator[tuple[CallOccurrence, Optional[list], FnContext]]:
        """Every recorded call of the wrapper `key` with the argument in its
        destination parameter's position: a path call filed under the
        wrapper's path, and for a method, a method call with its name and
        argument count."""
        rel, fn, parameter = key
        for ctx in self.fns.get((rel, fn), ()):
            names = [name for name, _ty, _is_path in ctx.params]
            if parameter not in names:
                continue
            position = names.index(parameter)
            offset = position + (1 if ctx.has_self else 0)
            for occurrence in self.path_calls.get(ctx.full_path, ()):
                args = call_arguments(occurrence.args)
                yield occurrence, (args[offset] if offset < len(args) else None), ctx
            if ctx.has_self:
                for occurrence in self.method_calls.get(ctx.short, ()):
                    args = call_arguments(occurrence.args)
                    if len(args) == len(names):
                        yield occurrence, args[position], ctx

    def _matched_calls(self, key: tuple, seen: set) -> Iterator[tuple[CallOccurrence, FnContext, list]]:
        """Each call of the wrapper `key`, matched against the wrapper-call
        entries once per occurrence and destination (an unlisted one is a
        finding); yields each listed call with its caller and destination."""
        for occurrence, destination, wrapper in self._calls_of(key):
            text = joined_text(destination) if destination is not None else ""
            caller = occurrence.ctx
            entry_key = (occurrence.rel, _fn_name(caller), occurrence.text, text)
            entry = self.wrapper_calls.get(entry_key)
            marker = (occurrence.rel, occurrence.line, occurrence.col, text)
            if marker not in seen:
                seen.add(marker)
                self.occurrences.append(PinOccurrence(
                    "wrapper-call", occurrence.rel, occurrence.line, occurrence.col, entry_key[1],
                    occurrence.text, text, entry,
                ))
                if entry is None:
                    self.findings.append(Finding(
                        "wrapper-call", occurrence.rel, occurrence.line, occurrence.col,
                        f"`{occurrence.text}(..)` calls the path-taking wrapper `{wrapper.name}` ({wrapper.rel}, "
                        f"parameter `{key[2]}`) with destination `{text}`; no wrapper-call entry lists "
                        f"(fn `{entry_key[1]}`, call `{occurrence.text}`, destination `{text}`)",
                    ))
            if entry is not None and caller is not None and destination is not None:
                yield occurrence, caller, destination

    def finish(self) -> None:
        """The wrapper fixed point, then the wrapper table against it, the
        value uses of wrappers and the stale entries of every table.

        Derivation is the least fixed point from the pinned writes alone: a
        listed call of a derived wrapper derives the caller's path
        parameters its destination names. A listed wrapper derives nothing
        by being listed. The calls of a listed wrapper the fixed point does
        not reach are still matched against their entries afterwards, so a
        listed call is not stale and an unlisted one is reported, and such
        a wrapper that waits only on another one's derivation is left to
        that one's finding, so one missing pin is one finding."""
        derived = self.derived
        for ctx, named, origin in self.pinned:
            for parameter in sorted(named):
                derived.setdefault((ctx.rel, ctx.name, parameter), origin)
        processed: set[tuple] = set()
        seen: set[tuple] = set()
        while True:
            pending = [key for key in derived if key not in processed]
            if not pending:
                break
            for key in pending:
                processed.add(key)
                for occurrence, caller, destination in self._matched_calls(key, seen):
                    for parameter in sorted(caller.named_params(destination)):
                        derived.setdefault((caller.rel, caller.name, parameter), f"{occurrence.rel}:{occurrence.line}")
        # Each listed wrapper no pinned write reaches, with the ones among
        # them its listed calls reach: it would be derived if they were.
        waits: dict[tuple, set] = {key: set() for key in set(self.wrappers) - set(derived)}
        for key in sorted(waits):
            for _occurrence, caller, destination in self._matched_calls(key, seen):
                for parameter in caller.named_params(destination):
                    waiting = waits.get((caller.rel, caller.name, parameter))
                    if waiting is not None:
                        waiting.add(key)
        reach = {key: _reachable(key, waits) for key in waits}
        for key in sorted(set(derived) - set(self.wrappers)):
            line, col = self._definition(key[0], key[1])
            self.findings.append(Finding(
                "wrapper-unlisted", key[0], line, col,
                f"fn `{key[1]}` passes its path parameter `{key[2]}` to a pinned write ({derived[key]}), "
                "so it is a path-taking wrapper the wrapper table must list",
            ))
        for key in sorted(set(self.wrappers) - set(derived)):
            # A wrapper it waits on that does not wait on it has the finding.
            if any(key not in reach[other] for other in reach[key]):
                continue
            line, col = self._definition(key[0], key[1])
            cycle = ", ".join(f"`{other[1]}`" for other in sorted(reach[key]))
            self.findings.append(Finding(
                "wrapper-not-derived", key[0], line, col,
                f"the wrapper table lists fn `{key[1]}` (parameter `{key[2]}`), but no pinned write in it "
                "reaches that parameter"
                + (f"; its listed calls reach only {cycle}, which no pinned write reaches either" if cycle else ""),
            ))
        self._value_uses()
        matched = {id(occurrence.entry) for occurrence in self.occurrences if occurrence.entry is not None}
        stale = (
            ("collision-stale", self.sites.values(), lambda e: f"collision site (fn `{e.fn}`, receiver `{e.receiver}`, name `{e.name}`)"),
            ("exception-stale", self.exceptions.values(), lambda e: f"output exception (fn `{e.fn}`, call `{e.call}`, {_operands(e.source, e.destination)})"),
            ("wrapper-call-stale", self.wrapper_calls.values(), lambda e: f"wrapper-call entry (fn `{e.fn}`, call `{e.call}`, destination `{e.destination}`)"),
        )
        for rule, entries, describe in stale:
            for entry in entries:
                if id(entry) not in matched:
                    line, col = self._definition(entry.file, entry.fn)
                    self.findings.append(Finding(rule, entry.file, line, col, f"the {describe(entry)} matches no occurrence"))

    def _value_uses(self) -> None:
        """A path naming a derived or listed wrapper without calling it (a
        fn value, an argument such as `.map(wrapper)`) is a finding: no
        wrapper-call entry can pin the destination of the calls it makes
        elsewhere."""
        wrappers: dict[tuple, tuple] = {}
        for key in sorted(set(self.derived) | set(self.wrappers)):
            for ctx in self.fns.get(key[:2], ()):
                wrappers.setdefault(ctx.full_path, key)
        for value in self.values:
            key = next((wrappers[path] for path in sorted(value.paths) if path in wrappers), None)
            if key is not None and value.name not in value.locals:
                self.findings.append(Finding(
                    "wrapper-value", value.rel, value.line, value.col,
                    f"`{value.text}` names the path-taking wrapper `{key[1]}` ({key[0]}, parameter `{key[2]}`) "
                    "without calling it; only a call can match a wrapper-call entry, so the destination it is "
                    "later called with cannot be pinned",
                ))


def _operands(source: str, destination: str) -> str:
    """The operands an output exception pins, as its messages name them."""
    if source:
        return f"source `{source}`, destination `{destination}`"
    return f"destination `{destination}`"


def _reachable(start: tuple, edges: dict) -> set:
    """The keys reachable from `start` in one or more steps of `edges`."""
    found: set = set()
    pending = list(edges.get(start, ()))
    while pending:
        key = pending.pop()
        if key not in found:
            found.add(key)
            pending.extend(edges.get(key, ()))
    return found


def collision_names(policy: "PolicyConfig") -> frozenset:
    """The non-read inventory names in the collision list."""
    return frozenset(name for name in policy.collision_names if policy.inventory.get(name, "reads") != "reads")


# ---------------------------------------------------------------------------
# Policy
# ---------------------------------------------------------------------------

# The classes of the `impl Workspace` public methods.
INVENTORY_CONTENT = (
    "stage_atomic_stream", "commit_staged", "commit_staged_create_only", "stage_create_stream",
    "commit_staged_create_new", "commit_staged_judged", "publish_staged_text_judged",
    "write_atomic_stream", "create_atomic_stream", "write_atomic_stream_judged", "write_text",
    "create_file", "write_text_if_unchanged", "write_text_if_unchanged_reported",
    "write_text_judged_reported", "write_bytes", "create_bytes", "create_dir", "create_dir_new",
    "remove", "remove_if_empty", "trash_restore", "trash_purge", "trash_empty", "import_contacts",
    "import_contacts_with", "rename", "copy", "rename_with_link_rewrite",
    "rename_with_link_rewrite_checked", "rename_with_link_rewrite_with", "promote_draft",
    "create_file_in_existing", "create_file_in_existing_reported", "write_text_reported", "make_folder",
    "remove_owned_folder", "feed_stage", "sync_staged_create", "sync_staged_replace", "sync_staged_judged",
    "rename_planned", "stage_copy", "publish_staged_copy", "discard_removal", "remove_planned",
    "stage_removal", "discard_staged", "remove_staged", "recopy_drifted", "remove_verified",
    "release_leftovers", "stage_promotion", "publish_promotion", "settle_promotion",
    "discard_promotion", "apply_contact", "rewrite_candidate", "publish_move",
    # A write preflight: it creates missing parent folders and an atomic temporary.
    "ensure_writable",
)
INVENTORY_SIDECAR = (
    "create_draft", "keep_recovered_draft", "create_draft_dir", "discard_draft",
    "discard_broken_draft", "put_session", "delete_session",
    "retire_promoted_draft",
    # A recovered original's stage published as a draft, and a kept draft's
    # files synced and proven again.
    "publish_recovered_original", "reprove_recovered_draft",
)
INVENTORY_SETTINGS = (
    "set_semantic_enabled", "set_semantic_model", "clear_semantic_index", "set_reports_enabled",
    "set_excluded_dirs", "set_screensaver_enabled", "set_screensaver_timeout_secs",
    "set_screensaver_theme", "update_screensaver", "set_screensaver_pin_hash",
)
INVENTORY_DERIVED = (
    "reindex", "reindex_with", "reindex_with_aggression", "run_full_rebuild_pass", "index_file",
    "index_file_or_source_error", "forget_file", "forget_subtree", "replay_pending_writes",
    "reconcile", "boot", "refresh_persisted_report_if_owed", "prepare_report",
    "record_renames", "forget_removed",
)
INVENTORY_RECOVERY = (
    "stop_open_recovery", "set_recovery_driver", "clear_recovery_driver", "request_recovery",
    "request_policy_recovery", "begin_recovery", "finish_recovery", "revalidate_root", "watch",
    "replay_moves",
)
INVENTORY_HANDLES = (
    "draft_files", "pin_draft", "begin_draft_lifecycle", "editor_sessions", "graph",
    "listed_files", "scope_policy", "read_bytes_bounded", "read_bytes_bounded_slice",
    "read_cold_text",
    "open_stage_in_existing", "open_create_stage_in_existing", "copy_source", "copy_folder",
    "reserve_removal", "try_begin_draft_lifecycle", "move_store",
    # It writes a recovered original's stage beside the drafts and answers
    # it for its caller to publish or drop.
    "stage_recovered_original",
)
INVENTORY_RAW_PATHS = (
    "root", "canonical_root", "resolve_physical_path", "resolve_write_target",
    "resolve_physical_dir", "paths", "drafts_dir", "report_jsonl_path",
)
INVENTORY_MAINTENANCE = (
    "ensure_root_available", "report", "report_cancelable", "report_if_available",
    "report_for_prefix", "report_for_prefix_cancelable", "report_for_files",
    "report_for_files_cancelable", "report_for_dir", "language_page",
    # It sweeps expired trash entries before it lists.
    "trash_list",
)
# Trusted-only reads that plan a write or check one.
INVENTORY_PLANS = (
    "missing_folders", "plan_rename", "plan_removal", "verify_removal", "rewrite_candidates",
    "plan_promotion", "plan_contacts_import", "verify_promotion_source",
    # A look at one side of a choice; the handles it keeps open are the
    # ones a recovered original's stage copies the side through.
    "classify_side",
    # A move's link rewrite planned; it changes no file, graph row or log.
    "preview_rewrite",
    # A durable move's pre-publication plan; it syncs destination folders and
    # captures source identity without moving user files.
    "plan_move",
)
INVENTORY_READS = (
    "bootstrap", "bootstrap_dir", "classify_workspace_path", "contacts", "contacts_filtered",
    "dashboard_snapshot", "display_name", "draft_id", "draft_preflight", "effective_excluded_dirs",
    "effective_search_mode", "excluded_dirs", "exists", "file_report", "generation", "get_session",
    "global_excluded_dirs", "indexed_paths", "indexed_path_set", "index_reader_generation",
    "index_stats", "inspect_draft", "is_dir", "is_reindexing", "judged_look", "judge_file",
    "link_targets", "list", "list_drafts", "list_sessions", "list_tree",
    "list_tree_filtered_unified", "list_tree_filtered_unified_cancelable", "list_tree_prefix",
    "list_tree_prefix_filtered_unified", "list_tree_prefix_unified",
    "list_tree_prefix_unified_cancelable", "list_tree_unified", "list_tree_unified_cancelable",
    "look", "metadata_key", "needs_rebuild", "needs_replay_writes", "next_untitled_draft_name",
    "num_indexed", "parent_lists_name", "pending_writes", "physical_path_to_virtual",
    "preflight_rename", "read", "readiness", "read_link_contents", "read_staged_text", "read_text",
    "read_text_with_stat", "read_text_with_stat_bounded", "read_text_with_stat_bounded_from",
    "read_text_with_stat_chunked", "ready_report", "recovery_is_unowned", "recovery_status",
    "report_progress", "report_ready", "reports_enabled", "resolve_free_name",
    "resolve_free_name_excluding", "resolve_link", "screensaver_enabled", "screensaver_pin_hash",
    "screensaver_theme", "screensaver_timeout_secs", "search", "semantic_enabled",
    "semantic_model", "semantic_model_note", "sniff_is_text", "staged_folder_is_named", "stat",
    "transfer_max_bytes", "try_exists", "walk_filter", "workspace_search",
    "workspace_search_cancelable", "writable_hint", "writable_target",
)
INVENTORY_TABLE = (
    ("content", INVENTORY_CONTENT),
    ("sidecar", INVENTORY_SIDECAR),
    ("settings", INVENTORY_SETTINGS),
    ("derived", INVENTORY_DERIVED),
    ("recovery", INVENTORY_RECOVERY),
    ("handles", INVENTORY_HANDLES),
    ("raw-paths", INVENTORY_RAW_PATHS),
    ("maintenance", INVENTORY_MAINTENANCE),
    ("plans", INVENTORY_PLANS),
    ("reads", INVENTORY_READS),
)
# Every class an inventory entry may carry.
INVENTORY_CLASSES = tuple(name for name, _ in INVENTORY_TABLE)

TARGET_OSES = ("linux", "macos", "windows")
# chan-server's feature sets: none, the default `embeddings`, and the
# release build's `embed-model`, which implies `embeddings`.
FEATURE_SETS = ((), ("embeddings",), ("embeddings", "embed-model"))
PROBE_VALUES = ("read", "mutator", "getter", "cell", "pin", "capability", "scope")

# Name tables. Walked code may not call or name the host's raw workspace
# getters or the library's workspace openers; every writer inventory name
# not classed `reads` joins this list unless it is a collision name.
DENIED_NAMES = ("live_workspace", "live_workspace_by_key", "open_workspace", "reset_workspace")
# Fields that hold the raw workspace root or cell, the unserve scope, the
# workspace spine and the reports owner.
DENIED_FIELDS = ("workspace_root", "workspace_cell", "unserve", "spine", "reports")
# Types denied as any identifier. `WorkspaceCellHandle::workspace`,
# `Workspace::open`, `Indexer::spawn`, `PathGate::new` and the registry
# constructors are covered by their types.
DENIED_TYPES = (
    "UnserveScope", "StandaloneEditors", "WorkspaceCellHandle", "WorkspaceCell", "WorkspaceCellLock",
    "GraphView", "ListedFiles", "IndexScopePolicy", "BoundedFileReader", "DraftPin", "DraftLifecycle",
    "DraftFiles", "DraftRef", "StagedWrite", "SidecarStore", "Indexer", "DocRegistry", "SceneRegistry",
    "PathGate", "Lease",
)
# Types denied only by resolved path, since other crates' types share the
# bare name; chan-workspace exports it at its root and from its public
# `workspace` module.
DENIED_TYPE_PATHS = ("chan_workspace::Workspace", "chan_workspace::workspace::Workspace")
# `Type::name` or `Type::name*`, matched against a path's last two segments
# as written and as resolved.
DENIED_CONSTRUCTORS = ("Library::open*",)
_FS_WRITE_FNS = (
    "write", "rename", "remove_file", "remove_dir", "remove_dir_all", "create_dir", "create_dir_all",
    "copy", "hard_link", "set_permissions", "soft_link", "symlink", "symlink_file", "symlink_dir",
)
# Filesystem writes by resolved path; an entry also denies every path under
# it, so a type entry denies its associated fns.
DENIED_PATHS = (
    tuple(f"{root}::{name}" for root in ("std::fs", "tokio::fs") for name in _FS_WRITE_FNS)
    + ("std::os::unix::fs::symlink", "std::os::windows::fs::symlink_file", "std::os::windows::fs::symlink_dir")
    + tuple(f"{root}::{name}" for root in ("std::fs", "tokio::fs") for name in ("OpenOptions", "DirBuilder"))
    # The `File` associated fns that open for writing without naming
    # `OpenOptions`, and its permissions setter called by path.
    + tuple(
        f"{root}::File::{name}"
        for root in ("std::fs", "tokio::fs")
        for name in ("create", "create_new", "options", "set_permissions")
    )
    # tempfile's directory-bound creates and its persists called by path.
    + ("tempfile::NamedTempFile::new_in", "tempfile::tempdir_in", "tempfile::TempDir::new_in")
    # tempfile's builder, which creates in a named directory and can keep
    # what it creates; the entry covers `Builder::new` and its other fns.
    + ("tempfile::Builder",)
    + tuple(
        f"tempfile::{owner}::{name}"
        for owner in ("NamedTempFile", "TempPath")
        for name in ("persist", "persist_noclobber")
    )
    # chan-workspace's publication helpers.
    + ("chan_workspace::fs_ops::atomic_write", "chan_workspace::fs_ops::persist_tempfile")
)
# Methods denied by name on any receiver: tempfile's persists, the file
# permissions setter and the tempfile builder's directory-bound creates, so
# a builder that reaches walked code without its path still cannot create.
# The builder's `keep` is not listed: chan-library's `StandaloneEditors`
# has a production `keep`, and a builder chain names its denied path.
DENIED_METHODS = ("persist", "persist_noclobber", "set_permissions") + ("tempfile_in", "tempdir_in", "make_in")
# A glob over any of these, or anything under them, is denied.
DENIED_GLOBS = ("std::fs", "tokio::fs", "chan_workspace", "crate::path_gate")
# Gate types walked code may borrow but never store.
GATE_TYPES = ("GateTicket", "RowContext", "TicketSlot", "Admit", "Assembly")
COLLECTION_TYPES = (
    "Vec", "VecDeque", "HashMap", "HashSet", "BTreeMap", "BTreeSet", "BinaryHeap", "LinkedList", "SmallVec",
)


@dataclass(frozen=True)
class CollisionSite:
    """A legitimate call of a name the inventory shares with another type."""

    file: str
    fn: str
    receiver: str
    name: str
    output: str


@dataclass(frozen=True)
class OutputException:
    """A production call allowed to write one named output. `destination` is
    the operand that output is written through; `source` is the other
    operand of a two-operand write (the path a rename moves, the temporary
    a persist moves, the builder that creates in a directory) and is empty
    for a one-operand write."""

    file: str
    fn: str
    call: str
    destination: str
    output: str
    source: str = ""


@dataclass(frozen=True)
class Wrapper:
    """A fn whose write destination comes from one of its path parameters."""

    file: str
    fn: str
    parameter: str


@dataclass(frozen=True)
class WrapperCall:
    """A walked call of a wrapper with its fixed destination."""

    file: str
    fn: str
    call: str
    destination: str


# Method names walked code legitimately calls on types other than the raw
# workspace, each with a type that has it. The non-read inventory names
# among them are the collision names: they leave the outright denial, a path
# through another type passes, and each method call must match a collision
# site. `reconcile` and `boot` are not listed: at the base no type outside
# chan-workspace's `Workspace` has them, so they stay denied outright, as do
# `read_bytes_bounded` and `read_bytes_bounded_slice`, whose standalone reads
# move behind the trusted body projection.
COLLISION_METHODS = (
    ("remove", "std HashMap::remove and HashSet::remove; http HeaderMap::remove"),
    ("rename", "chan_workspace::WatchEvent::rename; chan-library ClientSessions::rename"),
    ("copy", "tokio::io::copy"),
    ("list", "MiniWorkspace::list (a read, so never denied)"),
    ("watch", "tokio::sync::watch; notify::Watcher::watch"),
    ("root", "MiniWorkspace::root"),
    ("paths", "the doc session lineage's paths(prefixes)"),
    ("create_dir", "MiniWorkspace::create_dir"),
    ("create_file", "MiniWorkspace::create_file"),
    ("ensure_writable", "MiniWorkspace::ensure_writable"),
    ("write_text", "MiniWorkspace::write_text"),
    ("write_text_if_unchanged", "MiniWorkspace::write_text_if_unchanged"),
    ("write_atomic_stream_judged", "MiniWorkspace::write_atomic_stream_judged"),
    ("create_atomic_stream", "MiniWorkspace::create_atomic_stream"),
    ("resolve_write_target", "MiniWorkspace::resolve_write_target"),
    ("create_draft", "DraftStore::create_draft"),
    ("report", "chan_revtunnel::server::ControlAttach::report"),
)
# The path forms of collision names walked code may write without a site:
# each an external owner's fn or module, never the facade, the raw workspace,
# its read view or the standalone stores, each with where it is used. Every
# other owner of a collision name in path form needs a collision site, its
# first argument read as the receiver.
COLLISION_PATHS = (
    ("std::collections::HashMap::remove", "a map entry removed by path, the same-name neighbor the walk keeps clean"),
    ("chan_workspace::WatchEvent::rename", "the watch event a standalone move reports (routes/standalone_fs.rs, standalone_watch.rs)"),
    ("notify::Watcher::watch", "the devserver's registry reload watcher (devserver.rs)"),
    ("tokio::io::copy", "a byte stream copied between two handles (extensions.rs, mcp_bridge.rs)"),
    ("std::io::copy", "a byte stream copied between two handles (chan-workspace drafts.rs, metadata_archive.rs)"),
    ("tokio::sync::watch", "tokio's watch channel module, imported by name across the server"),
)

_SRC = "crates/chan-server/src/"


def _exception(file: str, fn: str, call: str, destination: str, output: str, source: str = "") -> OutputException:
    return OutputException(_SRC + file, fn, call, destination, output, source)


# Production writes outside any workspace, each pinned to its fn, call and
# destination. The destination is the call's first argument, a method's
# receiver, or for a builder (`OpenOptions`, `File::options`, `DirBuilder`)
# the argument of its `.open(..)` or `.create(..)`. A two-operand write
# (TWO_OPERAND_WRITES, ARGUMENT_OUTPUT_METHODS) is pinned to both operands:
# its destination is the second argument, or a method's first argument, and
# its source the first argument or the receiver.
OUTPUT_EXCEPTIONS = (
    # Socket nodes: unlinked at their handle's drop or before a fresh bind.
    _exception("control_socket.rs", "ControlHandle::drop", "std::fs::remove_file", "&self.socket_path",
               "the control socket's node at its handle's drop"),
    _exception("control_socket.rs", "bind", "std::fs::remove_file", "path",
               "a stale control socket node before the bind"),
    _exception("control_socket.rs", "bind", "std::fs::set_permissions", "path",
               "the bound control socket's mode 0600"),
    _exception("control_socket.rs", "take_stable_lock", "std::fs::OpenOptions::new", "PathBuf::from(lock_path)",
               "the stable endpoint's `.lock` file beside its socket"),
    _exception("mcp_bridge.rs", "BridgeHandle::drop", "std::fs::remove_file", "&self.socket_path",
               "the MCP bridge socket's node at its handle's drop"),
    _exception("devserver_handoff.rs", "ListenerHandle::drop", "std::fs::remove_file", "&self.socket_path",
               "the devserver endpoint's node at its listener's drop"),
    _exception("devserver_handoff.rs", "start_listener_with_peer_uid", "std::fs::remove_file", "&socket_path",
               "the stale devserver endpoint node, unlinked under its lock"),
    _exception("devserver_handoff.rs", "start_listener_with_peer_uid", "std::fs::set_permissions", "&socket_path",
               "the bound devserver endpoint's mode 0600"),
    _exception("devserver_handoff.rs", "ensure_unix_discovery_dir", "std::fs::DirBuilder::new", "&dir",
               "the devserver discovery directory, created mode 0700"),
    _exception("devserver_handoff.rs", "ensure_unix_discovery_dir", "std::fs::set_permissions", "&dir",
               "the devserver discovery directory's mode 0700"),
    _exception("handoff.rs", "ListenerHandle::drop", "std::fs::remove_file", "&self.socket_path",
               "the desktop endpoint's node at its listener's drop"),
    _exception("handoff.rs", "start_listener_with_peer_uid_and_cancel", "std::fs::remove_file",
               "&claim.socket_path", "the stale desktop endpoint node, unlinked under its claim"),
    _exception("handoff.rs", "start_listener_with_peer_uid_and_cancel", "std::fs::set_permissions", "&socket_path",
               "the bound desktop endpoint's mode 0600"),
    _exception("handoff.rs", "ensure_owner_dir_at", "std::fs::DirBuilder::new", "dir",
               "an owner-only handoff directory, created mode 0700"),
    _exception("handoff.rs", "ensure_owner_dir_at", "std::fs::set_permissions", "dir",
               "an owner-only handoff directory's mode 0700"),
    _exception("handoff.rs", "claim_endpoint_at", "std::fs::create_dir_all", "&parent",
               "the desktop claim directory"),
    _exception("pty_shim.rs", "UnixEndpointGuard::drop", "std::fs::remove_file", "&self.0",
               "the PTY sidecar Unix socket node at its guard's drop"),
    _exception("pty_shim.rs", "setup_shim_runtime", "std::fs::create_dir_all", "parent",
               "the PTY sidecar runtime socket directory"),
    _exception("pty_shim.rs", "setup_shim_runtime", "std::fs::set_permissions", "&path",
               "the bound PTY sidecar socket's mode 0600"),
    # Server state files and the directories their watches need.
    _exception("devserver.rs", "DevserverStore::load_for_start", "std::fs::rename", "&aside",
               "the unparseable devserver config, set aside beside itself", source="&self.path"),
    _exception("devserver.rs", "start_registry_reload_watcher", "std::fs::create_dir_all", "&dir",
               "the workspace registry's directory, so its watch registers"),
    _exception("config_watch.rs", "start", "std::fs::create_dir_all", "&dir",
               "the chan config directory, so its watch registers"),
    _exception("devserver/fdstore.rs", "ParkerShared::write_entries_locked", "std::fs::remove_file",
               "&self.manifest_path", "the restart manifest of an empty fd store (Linux)"),
    _exception("devserver/fdstore.rs", "StartupRestore::apply", "std::fs::remove_file", "&manifest_path",
               "the restart manifest when nothing was restored (Linux)"),
    _exception("devserver/sidecar.rs", "SidecarOwnerLock::acquire", "std::fs::create_dir_all", "parent",
               "the sidecar owner lock's devserver state directory"),
    _exception("devserver/sidecar.rs", "SidecarOwnerLock::acquire", "std::fs::OpenOptions::new", "lock_path",
               "the sidecar owner lock file"),
    _exception("devserver/sidecar.rs", "SidecarOwnerLock::try_acquire_existing", "std::fs::OpenOptions::new",
               "lock_path", "the existing sidecar owner lock file during stop sweep"),
    _exception("devserver/sidecar.rs", "ParkerShared::write_entries_locked", "std::fs::remove_file",
               "&self.manifest_path", "the sidecar restart manifest when no sessions remain"),
    _exception("devserver/sidecar.rs", "SidecarParker::clear_manifest_and_stop", "std::fs::remove_file",
               "&self.shared.manifest_path", "the sidecar restart manifest on destructive shutdown"),
    _exception("devserver/sidecar.rs", "StartupRestore::take", "std::fs::remove_file", "&endpoint",
               "a stale unreachable sidecar Unix socket node recorded in the manifest"),
    _exception("devserver/sidecar.rs", "StartupRestore::apply", "std::fs::remove_file", "&self.manifest_path",
               "the sidecar restart manifest when nothing was restored or after reboot"),
    _exception("devserver/sidecar.rs", "sweep_orphaned_sidecars_for_stop", "std::fs::remove_file", "&manifest_path",
               "the sidecar restart manifest after a stop sweep"),
    _exception("devserver_gateway.rs", "write_preshared_key_file", "std::fs::remove_file", "&psk_path",
               "the WireGuard `.psk` companion when no preshared key is set"),
    _exception("terminal_blob.rs", "delete", "std::fs::remove_file", "&path", "a terminal session blob"),
    # Embedding model caches.
    _exception("routes/index.rs", "create_model_cache", "std::fs::create_dir_all", "cache_dir",
               "the embedding model cache directory"),
    _exception("routes/preflight.rs", "model_decision", "std::fs::create_dir_all", "&cache_dir",
               "the embedding model cache directory, before a download"),
    _exception("embed_seed.rs", "seed_models_from_bundle", "std::fs::create_dir_all", "&target",
               "the bundled embedding model's cache directory (embed-model)"),
    # Tokens.
    _exception("auth.rs", "ensure_tokens_dir", "std::fs::create_dir_all", "dir", "the tokens directory"),
    _exception("auth.rs", "ensure_tokens_dir", "std::fs::remove_file", "dir",
               "a stray file at the tokens directory's path"),
    _exception("auth.rs", "write_token_atomic", "chan_workspace::fs_ops::atomic_write", "token_path",
               "a bearer token file"),
    _exception("auth.rs", "write_token_atomic", "std::fs::set_permissions", "token_path",
               "a bearer token file's mode 0600"),
    # The config files.
    _exception("store.rs", "save_toml", "std::fs::create_dir_all", "parent", "a TOML config file's directory"),
    _exception("store.rs", "save_toml", "chan_workspace::fs_ops::atomic_write", "path", "a TOML config file"),
    # The publication helper for files outside a workspace.
    _exception("atomic_file.rs", "write_inner_with_byte_producer", "std::fs::create_dir_all", "dir",
               "a published file's directory"),
    _exception("atomic_file.rs", "write_inner_with_byte_producer", "tempfile::NamedTempFile::new_in", "dir",
               "a published file's temporary, beside it"),
    _exception("atomic_file.rs", "write_inner_with_byte_producer", "chan_workspace::fs_ops::persist_tempfile",
               "path", "a published file, renamed into place", source="tmp"),
    _exception("atomic_file.rs", "set_unix_mode", ".set_permissions", "file",
               "a published file's temporary, its unix mode"),
    # The external no-clobber upload writer, shared by the terminal tenant's
    # `cs upload` lane and a workspace tenant's upload to a directory in no
    # registered workspace (the `Outside` arm, whose caller is trusted); the
    # wrapper calls below pin both. Its downloads write nothing.
    _exception("routes/transfer.rs", "write_filesystem_upload", "tempfile::NamedTempFile::new_in", "abs_dir",
               "a filesystem upload's temporary in its destination directory"),
    _exception("routes/transfer.rs", "write_filesystem_upload", ".persist_noclobber", "&publication",
               "a filesystem upload, renamed into place without clobbering", source="temp"),
)


def _site(file: str, fn: str, receiver: str, name: str, output: str) -> CollisionSite:
    return CollisionSite(_SRC + file, fn, receiver, name, output)


# Collision method calls walked code makes on receivers that are not the raw
# workspace. The standalone ones are calls on the `MiniWorkspace` bound from
# `StandaloneFilesState.fs` and the `DraftStore` bound from
# `StandaloneDrafts.store` inside the standalone handlers or the helpers they
# run (`standalone_write_sync` for write, `standalone_upload_stream_sync` for
# upload, `attach_once` for attachment). The standalone binary reads
# (`read_bytes_bounded`, `read_bytes_bounded_slice`) move behind the trusted
# body projection and the standalone store's construction moves into
# `path_gate::host`, so neither has an entry. The rest remove entries from
# std maps, sets, queues and strings, strip http headers, register notify
# watches, and call the chan-library client, devserver and gateway
# registries, the systemd fd store and a tunnel's control attach.
COLLISION_SITES = (
    _site("routes/extensions.rs", "strip_request_headers", "headers", "remove",
          "a private header stripped from a request before it is proxied"),
    _site("routes/extensions.rs", "strip_hop_by_hop", "headers", "remove",
          "a hop-by-hop header stripped from a proxied response"),
    _site("routes/standalone_fs.rs", "api_standalone_fs_context", "files.fs", "root",
          "the standalone capability root, answered as the context's root (a read)"),
    _site("routes/standalone_fs.rs", "api_standalone_create_file", "task_files.fs", "create_dir",
          "a folder the standalone create makes"),
    _site("routes/standalone_fs.rs", "api_standalone_create_file", "task_files.fs", "create_file",
          "a file the standalone create makes"),
    _site("routes/standalone_fs.rs", "standalone_read_sync", "fs", "ensure_writable",
          "the standalone read's writable answer (a write preflight)"),
    _site("routes/standalone_fs.rs", "standalone_stream_read_sync", "fs", "ensure_writable",
          "the standalone streamed read's writable answer (a write preflight)"),
    _site("routes/standalone_fs.rs", "standalone_write_sync", "fs", "ensure_writable",
          "the standalone write's preflight"),
    _site("routes/standalone_fs.rs", "standalone_write_sync", "fs", "write_text_if_unchanged",
          "a standalone file's text, written over the version the editor loaded"),
    _site("routes/standalone_fs.rs", "standalone_write_sync", "fs", "write_text",
          "a standalone file's text, written without a loaded version"),
    _site("routes/standalone_fs.rs", "standalone_upload_stream_sync", "fs", "write_atomic_stream_judged",
          "a standalone upload replacing an existing file"),
    _site("routes/standalone_fs.rs", "standalone_upload_stream_sync", "fs", "create_atomic_stream",
          "a standalone upload creating a file"),
    _site("routes/standalone_fs.rs", "attach_once", "files.fs", "create_atomic_stream",
          "a standalone attachment beside the edited file"),
    _site("routes/standalone_drafts.rs", "create_with_retry", "store.store", "create_draft",
          "a standalone draft created in the draft store"),
    _site("routes/standalone_drafts.rs", "api_standalone_promote_draft", "files.fs", "resolve_write_target",
          "the standalone promote's target, resolved in the capability root"),
    _site("control_socket.rs", "standalone_open_target", "fs", "create_file",
          "the empty file a standalone window opens on a missing path"),
    _site("bulk_transfer.rs", "SharedLane::cancel", "inner.queue", "remove",
          "a cancelled job, taken out of its bulk transfer lane's queue"),
    _site("bulk_transfer.rs", "SharedLane::withdraw_queued", "inner.queue", "remove",
          "a queued job, withdrawn from its bulk transfer lane's queue"),
    _site("bus.rs", "ScopeRegistry::unsubscribe", "sub.dirs", "remove",
          "a directory a subscriber stops watching"),
    _site("bus.rs", "ScopeRegistry::unregister", "inner.subscribers", "remove",
          "a disconnected subscriber of the scope registry"),
    _site("bus.rs", "ScopeRegistry::drop_scope_member", "set", "remove",
          "a subscriber leaving one directory's scope"),
    _site("bus.rs", "ScopeRegistry::drop_scope_member", "inner.scopes", "remove",
          "a directory scope whose last member left"),
    _site("config_watch.rs", "start", "watcher", "watch",
          "the chan config directory's notify watch"),
    _site("control_client_sessions.rs", "handle_client_self", "registry", "rename",
          "a client's name in the chan-library client sessions"),
    _site("devserver.rs", "StartupCoordinator::open_tenant",
          "self.inner.lock().unwrap_or_else(|e|e.into_inner()).closed", "remove",
          "a tenant prefix the startup coordinator stops refusing"),
    _site("devserver.rs", "StartupCoordinator::settle", "inner.pending", "remove",
          "a settled mount attempt of the startup coordinator"),
    _site("devserver.rs", "DevserverState::remove_finished_tombstone", "workspaces", "remove",
          "a forgotten workspace's finished tombstone among the devserver's mounts"),
    _site("devserver.rs", "DevserverState::forget_workspace", "workspaces", "remove",
          "a forgotten workspace's record among the devserver's mounts"),
    _site("devserver/fdstore.rs", "ParkerHook::remove_all", "self.store", "remove",
          "a parked session's fds, taken out of the systemd fd store by name"),
    _site("devserver/fdstore.rs", "StartupRestore::from_inherited", "ring_fd_by_name", "remove",
          "an inherited ring fd, claimed for its session"),
    _site("devserver/fdstore.rs", "StartupRestore::from_inherited", "fd_by_name", "remove",
          "an inherited PTY master fd, claimed for its session or cleaned up"),
    _site("devserver/sidecar.rs", "StartupRestore::take", "manifest_by_endpoint", "remove",
          "a manifest session record, claimed by its sidecar endpoint"),
    _site("devserver/sidecar.rs", "StartupRestore::attach_and_restore", "endpoint_by_incarnation", "remove",
          "a skipped sidecar incarnation's endpoint, queued for cleanup"),
    _site("path_locks.rs", "PathGuard::drop", "locks", "remove",
          "a path lock with no holder or waiter left"),
    _site("round_trip_bus.rs", "RoundTripBus::cancel",
          'self.pending.lock().expect("round-trip bus poisoned")', "remove",
          "an abandoned round trip's reply sender"),
    _site("round_trip_bus.rs", "RoundTripBus::complete",
          'self.pending.lock().expect("round-trip bus poisoned")', "remove",
          "a round trip's reply sender, taken to answer it"),
    _site("routes/extensions.rs", "rewrite_location", "headers", "remove",
          "a redirect's loopback `Location` header, stripped from a proxied response"),
    _site("routes/extensions.rs", "apply_extension_response_policy", "headers", "remove",
          "the cookie and credentials headers, stripped from an extension's response"),
    _site("routes/library.rs", "resolve_command_capability", "capabilities", "remove",
          "a library command capability whose invoking window is gone"),
    _site("routes/library.rs", "handle_remove_devserver", "reg", "remove",
          "a devserver entry of the devserver registry"),
    _site("routes/library.rs", "handle_remove_gateway", "reg", "remove",
          "a gateway entry of the gateway registry"),
    _site("routes/mod.rs", "at_editor_socket_end",
          "TEST_EDITOR_SOCKET_END_HOLDS.lock().unwrap_or_else(|error|error.into_inner())", "remove",
          "a test's hold on a document socket's end, in a `cfg(test)` block"),
    _site("routes/sessions.rs", "api_delete_session", "ephemeral_map_lock(&state,app)", "remove",
          "a deleted session's blob in the tenant's in-memory session map"),
    _site("routes/transfer.rs", "TransferRegistration::drop",
          "self.registry.entries.lock().unwrap_or_else(|e|e.into_inner())", "remove",
          "a finished transfer's cancel registration"),
    _site("routes/tunnel.rs", "serve_tunnel_control", "attach", "report",
          "a tunnel's ready or failed answer, reported to the waiting `cs tunnel`"),
    _site("standalone_mutations.rs", "MutationTicket::drop", "inner.tickets", "remove",
          "a dropped mutation ticket still in flight"),
    _site("standalone_mutations.rs", "StandaloneMutationBus::cancel", "self.lock().tickets", "remove",
          "a failed mutation's echo suppression"),
    _site("standalone_watch.rs", "ActorState::try_attach", "self.pending", "remove",
          "a standalone directory, out of the pending set once attached"),
    _site("standalone_watch.rs", "ActorState::try_attach", "self.watcher", "watch",
          "a standalone directory's notify watch"),
    _site("standalone_watch.rs", "ActorState::release_scope", "self.scopes", "remove",
          "a released standalone directory scope"),
    _site("standalone_watch.rs", "ActorState::release_scope", "self.watches", "remove",
          "a standalone directory's watch with no scope left"),
    _site("standalone_watch.rs", "ActorState::detach", "self.desired", "remove",
          "a detached standalone directory, out of the desired set"),
    _site("standalone_watch.rs", "ActorState::detach", "self.pending", "remove",
          "a detached standalone directory, out of the pending set"),
    _site("survey.rs", "SurveyBus::finish_turn", "queue", "remove",
          "a finished turn of a survey queue"),
    _site("survey.rs", "SurveyBus::finish_turn", "queues", "remove",
          "an emptied survey queue"),
    _site("util.rs", "slugify_for_filename", "out", "remove",
          "a leading `-` of a filename slug"),
    _site("window_bus.rs", "WindowBus::retire_identification", "self.lock_identifications()", "remove",
          "a retired window identification"),
    _site("window_bus.rs", "WindowBus::retire_export", "self.lock_exports()", "remove",
          "an export job retired with its upload awaited"),
    _site("window_bus.rs", "WindowBus::retire_export_now", "self.lock_exports()", "remove",
          "an export job retired as its handler is dropped"),
    _site("window_bus.rs", "WindowBus::retire_export_if_quiet_elapsed", "self.lock_exports()", "remove",
          "an export job retired once its quiet period elapsed"),
    _site("window_bus.rs", "WindowBus::complete", "self.lock_exports()", "remove",
          "an export job its window answered"),
)


def _wrapper(file: str, fn: str, parameter: str) -> Wrapper:
    return Wrapper(_SRC + file, fn, parameter)


def _wrapper_call(file: str, fn: str, call: str, destination: str) -> WrapperCall:
    return WrapperCall(_SRC + file, fn, call, destination)


# Fns whose pinned write reaches one of their path parameters. The walk
# derives the same set from the output exceptions and the wrapper calls
# below; each listed fn and each derived one must agree.
WRAPPERS = (
    # The config files.
    _wrapper("store.rs", "save_toml", "path"),
    _wrapper("config.rs", "ServerConfig::save_to", "path"),
    _wrapper("preferences.rs", "EditorPrefs::save_to", "path"),
    _wrapper("config.rs", "ServerConfig::store_terminal_background_opacity_warning_once", "path"),
    # No walked caller: the desktop and mobile shells call it
    # (desktop/src-tauri/src/terminal_opacity.rs:49,
    # mobile/common/src/terminal_opacity.rs:49), so a new walked call fails.
    _wrapper("config.rs", "ServerConfig::store_terminal_background_opacity", "path"),
    # The tokens.
    _wrapper("auth.rs", "write_token_atomic", "token_path"),
    _wrapper("auth.rs", "replace_token_at", "token_path"),
    _wrapper("auth.rs", "load_or_create_token_at", "token_path"),
    _wrapper("auth.rs", "ensure_tokens_dir", "dir"),
    _wrapper("auth.rs", "load_or_create_token", "paths"),
    # The publication helper and the files it publishes.
    _wrapper("atomic_file.rs", "write_inner_with_byte_producer", "path"),
    _wrapper("atomic_file.rs", "write_inner", "path"),
    _wrapper("atomic_file.rs", "write", "path"),
    _wrapper("terminal_blob.rs", "put", "dir"),
    _wrapper("terminal_blob.rs", "delete", "dir"),
    _wrapper("devserver/fdstore.rs", "write_manifest", "path"),
    _wrapper("devserver/sidecar.rs", "SidecarOwnerLock::acquire", "lock_path"),
    _wrapper("devserver/sidecar.rs", "SidecarOwnerLock::try_acquire_existing", "lock_path"),
    _wrapper("devserver/sidecar.rs", "write_json_atomic", "path"),
    _wrapper("devserver/sidecar.rs", "bump_controller_epoch", "state_path"),
    # No walked caller: `crates/chan` calls this from CLI `devserver stop`.
    _wrapper("devserver/sidecar.rs", "sweep_orphaned_sidecars_for_stop", "chan_home"),
    _wrapper("devserver_gateway.rs", "PersistedGatewayEnrollment::save", "path"),
    # No walked caller outside tests.
    _wrapper("devserver_gateway.rs", "write_preshared_key_file", "key_path"),
    # Socket endpoints, their locks and their directories.
    _wrapper("control_socket.rs", "bind", "path"),
    _wrapper("control_socket.rs", "take_stable_lock", "socket_path"),
    _wrapper("control_socket.rs", "start", "socket_path"),
    _wrapper("control_socket.rs", "start_stable", "socket_path"),
    _wrapper("mcp_bridge.rs", "start", "socket_path"),
    _wrapper("devserver_handoff.rs", "start_listener_with_peer_uid", "socket_path"),
    _wrapper("devserver_handoff.rs", "start_listener", "socket_path"),
    _wrapper("handoff.rs", "ensure_owner_dir_at", "dir"),
    _wrapper("handoff.rs", "claim_endpoint_at", "socket_path"),
    # No walked caller: the desktop shell starts the desktop listener.
    _wrapper("handoff.rs", "start_listener", "socket_path"),
    _wrapper("devserver.rs", "start_registry_reload_watcher", "registry_path"),
    # Model caches and the external upload writer.
    _wrapper("routes/index.rs", "create_model_cache", "cache_dir"),
    _wrapper("routes/transfer.rs", "write_filesystem_upload", "requested_dir"),
    _wrapper("routes/transfer.rs", "terminal_upload_stream_sync", "abs_dir"),
    _wrapper("routes/transfer.rs", "stream_terminal_upload", "abs_dir"),
    # Only the trusted upload resolver calls this, on its Outside arm.
    _wrapper("routes/transfer.rs", "stream_resolved_upload", "upload"),
)

# Walked calls of the wrappers, each with its destination. A free fn is
# matched by its resolved path, a method by its name and argument count, so
# a method of another type with the same name and arity is listed as well.
# The token loads (`load_or_create_token(workspace.paths())`,
# `load_or_create_token_at(path)`), the MCP bridge start and the session
# blob deletes of a discarded window sit in `build_tenant_app`
# (path_gate/host/tenant.rs), which the walk trusts, so they have no entry.
# The control socket's two starts stay in lib.rs's `start_control_socket`.
WRAPPER_CALLS = (
    _wrapper_call("config.rs", "ServerConfig::save", ".save_to", "&default_path()"),
    _wrapper_call("config.rs", "ServerConfig::save_to", "crate::store::save_toml", "path"),
    _wrapper_call("config.rs", "ServerConfig::store_terminal_background_opacity",
                  "Self::store_terminal_background_opacity_warning_once", "path"),
    _wrapper_call("config.rs", "ServerConfig::store_terminal_background_opacity_warning_once", ".save_to", "path"),
    _wrapper_call("preferences.rs", "EditorPrefs::save", ".save_to", "&default_path()"),
    _wrapper_call("preferences.rs", "EditorPrefs::save_to", "crate::store::save_toml", "path"),
    _wrapper_call("auth.rs", "load_or_create_token", "ensure_tokens_dir", "&paths.tokens"),
    _wrapper_call("auth.rs", "load_or_create_token", "load_or_create_token_at", '&paths.tokens.join("token")'),
    _wrapper_call("auth.rs", "load_or_create_token_at", "replace_token_at", "token_path"),
    _wrapper_call("auth.rs", "replace_token_at", "write_token_atomic", "token_path"),
    # The shared terminal tenant's token, beside the devserver config.
    _wrapper_call("devserver.rs", "DevserverStore::replace_terminal_token", "crate::auth::replace_token_at",
                  "&self.terminal_token_path()"),
    _wrapper_call("atomic_file.rs", "write", "write_inner", "path"),
    _wrapper_call("atomic_file.rs", "write_inner", "write_inner_with_byte_producer", "path"),
    _wrapper_call("devserver.rs", "DevserverStore::save", "crate::atomic_file::write", "&self.path"),
    _wrapper_call("devserver/fdstore.rs", "write_manifest", "crate::atomic_file::write", "path"),
    _wrapper_call("devserver/fdstore.rs", "ParkerShared::write_entries_locked", "write_manifest",
                  "&self.manifest_path"),
    _wrapper_call("devserver/sidecar.rs", "write_json_atomic", "crate::atomic_file::write", "path"),
    _wrapper_call("devserver/sidecar.rs", "bump_controller_epoch", "write_json_atomic", "state_path"),
    _wrapper_call("devserver/sidecar.rs", "ParkerShared::write_entries_locked", "write_json_atomic",
                  "&self.manifest_path"),
    _wrapper_call("devserver/sidecar.rs", "SidecarParker::install", "SidecarOwnerLock::acquire", "&lock_path"),
    _wrapper_call("devserver/sidecar.rs", "SidecarParker::install", "bump_controller_epoch", "&state_path"),
    _wrapper_call("devserver/sidecar.rs", "sweep_orphaned_sidecars_for_stop",
                  "SidecarOwnerLock::try_acquire_existing", "&lock_path"),
    _wrapper_call("devserver_gateway.rs", "write_preshared_key_file", "crate::atomic_file::write", "&psk_path"),
    _wrapper_call("devserver_gateway.rs", "PersistedGatewayEnrollment::save", "crate::atomic_file::write", "path"),
    _wrapper_call("wireguard_connector.rs", "EnrolledWireguardConnector::maybe_refresh_discovery", ".save",
                  "&state_path"),
    # `DevserverStore::save(&self, cfg)` has the name and arity of
    # `PersistedGatewayEnrollment::save`.
    _wrapper_call("devserver.rs", "rotate_persisted_devserver_token_in", ".save", "&cfg"),
    _wrapper_call("devserver.rs", "DevserverState::persist_config_locked", ".save", "&cfg"),
    _wrapper_call("terminal_blob.rs", "put", "crate::atomic_file::write", "&path"),
    _wrapper_call("routes/sessions.rs", "api_put_session", "crate::terminal_blob::put", "&dir"),
    _wrapper_call("routes/sessions.rs", "api_delete_session", "crate::terminal_blob::delete", "&dir"),
    _wrapper_call("control_socket.rs", "start", "transport::bind", "&socket_path"),
    _wrapper_call("control_socket.rs", "start_stable", "take_stable_lock", "&socket_path"),
    _wrapper_call("control_socket.rs", "start_stable", "transport::bind", "&socket_path"),
    _wrapper_call("control_socket.rs", "start_stable", "start", "socket_path"),
    _wrapper_call("mcp_bridge.rs", "start", "transport::bind", "&socket_path"),
    _wrapper_call("lib.rs", "start_control_socket", "control_socket::start_stable", "path.clone()"),
    _wrapper_call("lib.rs", "start_control_socket", "control_socket::start", "path.clone()"),
    _wrapper_call("devserver_handoff.rs", "start_listener", "start_listener_with_peer_uid", "socket_path"),
    _wrapper_call("devserver_handoff.rs", "start_listener_with_peer_uid", "crate::control_socket::take_stable_lock",
                  "&socket_path"),
    _wrapper_call("devserver.rs", "start_discovery_listener", "crate::devserver_handoff::start_listener",
                  "socket_path.clone()"),
    _wrapper_call("handoff.rs", "ensure_well_known_socket_path", "ensure_owner_dir_at", "&unix_no_xdg_desktop_dir()"),
    _wrapper_call("handoff.rs", "claim_endpoint_at", "crate::control_socket::take_stable_lock", "socket_path"),
    _wrapper_call("handoff.rs", "start_listener", "claim_endpoint_at", "&socket_path"),
    _wrapper_call("devserver.rs", "run_devserver_body", "start_registry_reload_watcher",
                  "host.library().config_path()"),
    _wrapper_call("routes/index.rs", "api_semantic_download", "create_model_cache", "&cache_dir"),
    # The external upload writer: the terminal tenant's `cs upload` lane,
    # from the directory its request names, and a workspace tenant's upload
    # classed in no registered workspace, through the directory the request
    # named (the writer publishes where it resolved and refuses a change).
    _wrapper_call("routes/transfer.rs", "terminal_upload_stream_sync", "write_filesystem_upload", "abs_dir"),
    _wrapper_call("routes/transfer.rs", "stream_terminal_upload", "terminal_upload_stream_sync", "&abs_dir"),
    _wrapper_call("routes/transfer.rs", "filesystem_upload_response", "stream_terminal_upload",
                  "abs_from_terminal_path(&destination.dir)"),
    _wrapper_call("routes/transfer.rs", "stream_resolved_upload", "write_filesystem_upload",
                  "upload.requested_dir()"),
)


def _default_inventory() -> dict[str, str]:
    table: dict[str, str] = {}
    for klass, names in INVENTORY_TABLE:
        for name in names:
            if name in table:
                raise AssertionError(f"inventory name {name} listed under {table[name]} and {klass}")
            table[name] = klass
    return table


@dataclass(frozen=True)
class PolicyConfig:
    server_src: str = "crates/chan-server/src"
    crate_root: str = "crates/chan-server/src/lib.rs"
    workspace_src: str = "crates/chan-workspace/src"
    target_oses: list = field(default_factory=lambda: list(TARGET_OSES))
    feature_sets: list = field(default_factory=lambda: [list(features) for features in FEATURE_SETS])
    trusted_module: str = "crate::path_gate"
    probe_file: str = "crates/chan-server/src/routes/mod.rs"
    probe_parent_module: str = "crate::routes"
    probe_module: str = "gate_probe"
    probe_values: list = field(default_factory=lambda: list(PROBE_VALUES))
    inventory: dict = field(default_factory=_default_inventory)
    denied_names: list = field(default_factory=lambda: list(DENIED_NAMES))
    denied_fields: list = field(default_factory=lambda: list(DENIED_FIELDS))
    denied_types: list = field(default_factory=lambda: list(DENIED_TYPES))
    denied_type_paths: list = field(default_factory=lambda: list(DENIED_TYPE_PATHS))
    denied_paths: list = field(default_factory=lambda: list(DENIED_PATHS))
    denied_constructors: list = field(default_factory=lambda: list(DENIED_CONSTRUCTORS))
    denied_methods: list = field(default_factory=lambda: list(DENIED_METHODS))
    denied_globs: list = field(default_factory=lambda: list(DENIED_GLOBS))
    gate_types: list = field(default_factory=lambda: list(GATE_TYPES))
    collection_types: list = field(default_factory=lambda: list(COLLECTION_TYPES))
    # Method names other types share; the non-read inventory names among
    # them leave the outright denial.
    collision_names: list = field(default_factory=lambda: [name for name, _note in COLLISION_METHODS])
    # External paths a collision name may take in path form without a site.
    collision_paths: list = field(default_factory=lambda: [path for path, _note in COLLISION_PATHS])
    collision_sites: list = field(default_factory=lambda: list(COLLISION_SITES))
    output_exceptions: list = field(default_factory=lambda: list(OUTPUT_EXCEPTIONS))
    wrappers: list = field(default_factory=lambda: list(WRAPPERS))
    wrapper_calls: list = field(default_factory=lambda: list(WRAPPER_CALLS))


DEFAULT_POLICY = PolicyConfig()

# How a policy file's value for each field is read: a scalar kind or the
# dataclass each list entry becomes.
_POLICY_FIELD_KINDS: dict[str, object] = {
    "server_src": "str",
    "crate_root": "str",
    "workspace_src": "str",
    "target_oses": "list[str]",
    "feature_sets": "list[list[str]]",
    "trusted_module": "str",
    "probe_file": "str",
    "probe_parent_module": "str",
    "probe_module": "str",
    "probe_values": "list[str]",
    "inventory": "dict[str,str]",
    "denied_names": "list[str]",
    "denied_fields": "list[str]",
    "denied_types": "list[str]",
    "denied_type_paths": "list[str]",
    "denied_paths": "list[str]",
    "denied_constructors": "list[str]",
    "denied_methods": "list[str]",
    "denied_globs": "list[str]",
    "gate_types": "list[str]",
    "collection_types": "list[str]",
    "collision_names": "list[str]",
    "collision_paths": "list[str]",
    "collision_sites": CollisionSite,
    "output_exceptions": OutputException,
    "wrappers": Wrapper,
    "wrapper_calls": WrapperCall,
}


class PolicyError(Exception):
    """A policy file that cannot be used: the exit-2 case."""


def _is_str_list(value: object) -> bool:
    return isinstance(value, list) and all(isinstance(entry, str) for entry in value)


def _policy_value(name: str, value: object) -> object:
    kind = _POLICY_FIELD_KINDS[name]
    if kind == "str":
        if not isinstance(value, str):
            raise PolicyError(f"policy field {name} must be a string")
        return value
    if kind == "list[str]":
        if not _is_str_list(value):
            raise PolicyError(f"policy field {name} must be a list of strings")
        return list(value)
    if kind == "list[list[str]]":
        if not isinstance(value, list) or not all(_is_str_list(entry) for entry in value):
            raise PolicyError(f"policy field {name} must be a list of lists of strings")
        return [list(entry) for entry in value]
    if kind == "dict[str,str]":
        if not isinstance(value, dict) or not all(
            isinstance(key, str) and isinstance(entry, str) for key, entry in value.items()
        ):
            raise PolicyError(f"policy field {name} must map strings to strings")
        unknown = sorted({entry for entry in value.values() if entry not in INVENTORY_CLASSES})
        if unknown:
            raise PolicyError(
                f"policy field {name} has unknown classes {', '.join(unknown)}; "
                f"known: {', '.join(INVENTORY_CLASSES)}"
            )
        return dict(value)
    assert isinstance(kind, type)
    fields = dataclasses.fields(kind)
    names = [entry.name for entry in fields]
    # A field with a default may be left out.
    required = {entry.name for entry in fields if entry.default is dataclasses.MISSING}
    if not isinstance(value, list):
        raise PolicyError(f"policy field {name} must be a list of objects")
    entries = []
    for entry in value:
        if not isinstance(entry, dict) or not required <= set(entry) <= set(names) or not all(
            isinstance(entry[key], str) for key in entry
        ):
            raise PolicyError(f"each entry of policy field {name} must be an object with string fields {', '.join(names)}")
        entries.append(kind(**entry))
    return entries


def load_policy(path: Path, base: PolicyConfig = DEFAULT_POLICY) -> PolicyConfig:
    try:
        data = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, UnicodeDecodeError, json.JSONDecodeError) as error:
        raise PolicyError(f"cannot read policy {path}: {error}") from error
    if not isinstance(data, dict):
        raise PolicyError(f"policy {path} must be a JSON object")
    unknown = sorted(set(data) - set(_POLICY_FIELD_KINDS))
    if unknown:
        raise PolicyError(f"policy {path} has unknown fields: {', '.join(unknown)}")
    return dataclasses.replace(base, **{name: _policy_value(name, value) for name, value in data.items()})


# ---------------------------------------------------------------------------
# The walk and its command line
# ---------------------------------------------------------------------------

MODE_FULL = "full"
MODE_STRUCTURE = "structure"
MODE_INVENTORY = "inventory"


@dataclass
class WalkResult:
    findings: list
    oracle_errors: list
    sources: dict
    inventory: list
    stats: list
    fed: set
    # The occurrences the pin tables govern and the wrappers the walk
    # derived, each with where it was first pinned; full mode only.
    occurrences: list = field(default_factory=list)
    wrappers: dict = field(default_factory=dict)

    def by_rel(self) -> dict[str, SourceFile]:
        return {source.rel: source for source in self.sources.values()}


def run_walk(
    root: Path,
    policy: PolicyConfig = DEFAULT_POLICY,
    mode: str = MODE_FULL,
    rustfmt: str = "rustfmt",
    oracle_drop: frozenset = frozenset(),
) -> WalkResult:
    """Run the walk over the repository at `root`. Raises CannotRun when the
    crate root is missing or rustfmt cannot be used. `oracle_drop` names
    files to leave out of the rustfmt pass, so a test can see the coverage
    check fire."""
    # The walk keeps millions of token objects alive and builds no reference
    # cycles, so the cyclic collector would only rescan them, at about a
    # third of the run's time.
    collecting = gc.isenabled()
    gc.disable()
    try:
        return _walk(root, policy, mode, rustfmt, oracle_drop)
    finally:
        if collecting:
            gc.enable()


def _walk(root: Path, policy: PolicyConfig, mode: str, rustfmt: str, oracle_drop: frozenset) -> WalkResult:
    root = Path(os.path.normpath(root.resolve()))
    findings: list[Finding] = []
    stats: list[tuple[str, str]] = []
    oracle_errors: list[str] = []
    fed: set[str] = set()
    inventory: list[InventoryMethod] = []
    structure = mode in (MODE_FULL, MODE_STRUCTURE)
    crate_root = root / policy.crate_root
    if not crate_root.is_file():
        raise CannotRun(f"no crate root at {crate_root}")
    if mode != MODE_STRUCTURE and not (root / policy.workspace_src).is_dir():
        raise CannotRun(f"no workspace sources at {root / policy.workspace_src}")

    clock = time.perf_counter()
    server_findings: list[Finding] = []
    src = root / policy.server_src
    sources: dict[Path, SourceFile] = {}
    for path in sorted(src.rglob("*.rs")):
        path = Path(os.path.normpath(path))
        sources[path] = load_source(root, path, server_findings)
    walk = ModuleWalk(root, policy, sources, server_findings)
    for test in (False, True):
        for config in configurations(policy, test):
            walk.traverse(config)
    probe = probe_only_file(root, policy, sources, server_findings)
    if probe is not None and probe not in sources:
        sources[probe] = load_source(root, probe, server_findings)
    assign_classes(sources, probe, policy, server_findings)
    for source in sources.values():
        if source.parsed:
            server_findings.extend(cfg_findings(source.trees, source.rel))
            server_findings.extend(_hidden_module_findings(source.items, source.rel))
    elapsed = time.perf_counter() - clock
    counts = {klass: 0 for klass in CLASSES}
    for source in sources.values():
        counts[source.klass] += 1
    tokens = sum(len(source.tokens or ()) for source in sources.values())
    stats.append(
        (
            "files",
            f"{len(sources)} enumerated, {tokens} tokens, "
            + ", ".join(f"{klass} {counts[klass]}" for klass in CLASSES)
            + f" ({elapsed:.2f} s for read, lex, parse, cfg and module walk)",
        )
    )
    if structure:
        findings.extend(server_findings)
    else:
        # The `op_*` check needs the classes; a server file that cannot be
        # read or parsed hides its fns, so those failures still count.
        findings.extend(
            finding for finding in server_findings if finding.rule in ("unreadable", "lex", "delimiter", "parse")
        )

    if structure:
        clock = time.perf_counter()
        cwd = oracle_cwd(root)
        version = rustfmt_version(rustfmt, cwd)
        inputs = {source.rel: source.data for source in sources.values() if source.readable and source.data is not None}
        outcomes, fed = run_oracle(inputs, rustfmt, cwd, oracle_drop)
        for outcome in outcomes:
            if outcome.status == "fail":
                findings.append(Finding("oracle", outcome.rel, outcome.line, outcome.col, f"rustfmt: {outcome.detail}"))
            elif outcome.status == "error":
                oracle_errors.append(f"{outcome.rel}: {outcome.detail}")
        for rel in sorted(set(inputs) - fed):
            findings.append(Finding("oracle-coverage", rel, 0, 0, "enumerated but not fed to rustfmt"))
        for rel in sorted(fed - set(inputs)):
            findings.append(Finding("oracle-coverage", rel, 0, 0, "fed to rustfmt but not enumerated"))
        stats.append(
            (
                "oracle",
                f"{len(fed)} of {len(inputs)} files fed to {version} in {cwd} "
                f"({time.perf_counter() - clock:.2f} s, {ORACLE_WORKERS} workers)",
            )
        )

    if mode in (MODE_FULL, MODE_INVENTORY):
        clock = time.perf_counter()
        inventory, read = workspace_inventory(root, policy, findings)
        findings.extend(inventory_findings(inventory, policy))
        names = set(policy.inventory) | {method.name for method in inventory}
        findings.extend(op_name_findings(sources.values(), names))
        stats.append(
            (
                "inventory",
                f"{len(inventory)} pub methods in {read} files, {len(policy.inventory)} listed "
                f"({time.perf_counter() - clock:.2f} s)",
            )
        )

    occurrences: list = []
    wrappers: dict = {}
    if mode == MODE_FULL:
        clock = time.perf_counter()
        names = name_rule_findings(sources.values(), policy)
        findings.extend(names.findings)
        occurrences, wrappers = names.occurrences, names.wrappers
        stats.append(("names", f"{names.summary} ({time.perf_counter() - clock:.2f} s)"))

    unique = sorted(set(findings), key=Finding.sort_key)
    return WalkResult(unique, oracle_errors, sources, inventory, stats, fed, occurrences, wrappers)


def main(argv: Optional[list[str]] = None) -> int:
    parser = argparse.ArgumentParser(
        prog="check-path-gate-walk.py",
        description="Walk the chan-server sources and check the path gate's structural and name rules.",
    )
    parser.add_argument("--root", type=Path, default=SCRIPT_ROOT, help="repository root to walk")
    parser.add_argument("--policy", type=Path, help="JSON object overriding default policy fields")
    parser.add_argument("--rustfmt", default="rustfmt", help="rustfmt command (default: rustfmt)")
    only = parser.add_mutually_exclusive_group()
    only.add_argument("--check-inventory-only", action="store_true", help="run only the writer inventory")
    only.add_argument("--check-structure-only", action="store_true", help="run only the structural checks")
    parser.add_argument("-v", "--verbose", action="store_true", help="per-pass counts and timings on stderr")
    args = parser.parse_args(argv)
    if args.check_inventory_only:
        mode = MODE_INVENTORY
    elif args.check_structure_only:
        mode = MODE_STRUCTURE
    else:
        mode = MODE_FULL
    try:
        policy = load_policy(args.policy) if args.policy else DEFAULT_POLICY
        name_tables(policy)
        result = run_walk(args.root, policy, mode, args.rustfmt)
    except (PolicyError, CannotRun) as error:
        print(f"error: {error}", file=sys.stderr)
        return 2
    if args.verbose:
        for label, value in result.stats:
            print(f"path-gate walk: {label}: {value}", file=sys.stderr)
    print_findings(result.findings)
    if result.oracle_errors:
        for error in result.oracle_errors:
            print(f"error: rustfmt cannot be trusted: {error}", file=sys.stderr)
        return 2
    if result.findings:
        print(f"path-gate walk: FAIL: {len(result.findings)} findings", file=sys.stderr)
        return 1
    print(f"path-gate walk: PASS ({mode})")
    return 0


if __name__ == "__main__":
    sys.exit(main())
