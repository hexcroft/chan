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
    "mod atomic_file;",
    "mod auth;",
    "mod bulk_transfer;",
    "mod bus;",
    "mod config;",
    "mod config_watch;",
    "mod control_client_sessions;",
    "pub(crate) mod control_socket;",
    "mod devserver;",
    "mod devserver_gateway;",
    "mod devserver_handoff;",
    "mod embed_seed;",
    "mod handoff;",
    "mod mcp_bridge;",
    "mod path_gate;",
    "mod path_locks;",
    "mod preferences;",
    "pub mod pty_shim;",
    "mod round_trip_bus;",
    "pub(crate) mod routes;",
    "mod standalone_mutations;",
    "mod standalone_watch;",
    "mod state;",
    "mod store;",
    "mod survey;",
    "mod terminal_blob;",
    "mod upload_tests;",
    "mod util;",
    "mod window_bus;",
    "mod wireguard_connector;",
    "#[cfg(test)]\nmod only_tests;",
)
ROUTE_DECLARATIONS = (
    "mod drafts;",
    "mod extensions;",
    "mod files;",
    "mod index;",
    "mod library;",
    "mod preflight;",
    "mod sessions;",
    "mod standalone_drafts;",
    "mod standalone_fs;",
    "mod transfer;",
    "mod tunnel;",
    "#[cfg(all(test, unix))]\nmod backslash_name_tests;",
    f"{PROBE_CFG}\nmod gate_probe;",
)

# The crate root's own fn: the control socket start, whose two calls pin the
# control socket wrappers' destinations.
CRATE_ROOT_BODY = """\
pub fn serve() {}

fn start_control_socket(
    control_identity: Option<&str>,
    prefix: &str,
    ctx: control_socket::ControlSocketCtx,
) -> (std::path::PathBuf, std::io::Result<control_socket::ControlHandle>) {
    match control_identity {
        Some(identity) => {
            let path = control_socket::stable_socket_path(identity, prefix);
            let bound = control_socket::start_stable(path.clone(), ctx);
            (path, bound)
        }
        None => {
            let path = control_socket::pick_socket_path();
            let bound = control_socket::start(path.clone(), ctx);
            (path, bound)
        }
    }
}
"""


# The routes module's own fn: a test's hold on a document socket's end, whose
# map entry a `cfg(test)` block inside the walked fn removes.
ROUTES_BODY = """\
#[cfg(test)]
static TEST_EDITOR_SOCKET_END_HOLDS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

pub(super) async fn at_editor_socket_end(state: &crate::state::AppState) {
    #[cfg(test)]
    {
        let root = state.name.clone();
        let gate = TEST_EDITOR_SOCKET_END_HOLDS.lock().unwrap_or_else(|error|error.into_inner()).remove(&root);
        let _ = gate;
    }
    #[cfg(not(test))]
    let _ = state;
}
"""


def crate_root(declarations: tuple = ROOT_DECLARATIONS) -> str:
    return "//! Fixture crate root.\n#![forbid(unsafe_code)]\n\n" + "\n".join(declarations) + "\n\n" + CRATE_ROOT_BODY


STORE_RS = f"{SERVER}/store.rs"
CONFIG_RS = f"{SERVER}/config.rs"
PREFERENCES_RS = f"{SERVER}/preferences.rs"
AUTH_RS = f"{SERVER}/auth.rs"
ATOMIC_FILE_RS = f"{SERVER}/atomic_file.rs"
TERMINAL_BLOB_RS = f"{SERVER}/terminal_blob.rs"
GATEWAY_RS = f"{SERVER}/devserver_gateway.rs"
WIREGUARD_RS = f"{SERVER}/wireguard_connector.rs"
DEVSERVER_RS = f"{SERVER}/devserver.rs"
FDSTORE_RS = f"{SERVER}/devserver/fdstore.rs"
SIDECAR_RS = f"{SERVER}/devserver/sidecar.rs"
PTY_SHIM_RS = f"{SERVER}/pty_shim.rs"
DEVSERVER_HANDOFF_RS = f"{SERVER}/devserver_handoff.rs"
HANDOFF_RS = f"{SERVER}/handoff.rs"
CONTROL_SOCKET_RS = f"{SERVER}/control_socket.rs"
MCP_BRIDGE_RS = f"{SERVER}/mcp_bridge.rs"
CONFIG_WATCH_RS = f"{SERVER}/config_watch.rs"
EMBED_SEED_RS = f"{SERVER}/embed_seed.rs"
INDEX_RS = f"{SERVER}/routes/index.rs"
PREFLIGHT_RS = f"{SERVER}/routes/preflight.rs"
EXTENSIONS_RS = f"{SERVER}/routes/extensions.rs"
SESSIONS_RS = f"{SERVER}/routes/sessions.rs"
STANDALONE_FS_RS = f"{SERVER}/routes/standalone_fs.rs"
STANDALONE_DRAFTS_RS = f"{SERVER}/routes/standalone_drafts.rs"
TRANSFER_RS = f"{SERVER}/routes/transfer.rs"
LIBRARY_RS = f"{SERVER}/routes/library.rs"
TUNNEL_RS = f"{SERVER}/routes/tunnel.rs"
BULK_TRANSFER_RS = f"{SERVER}/bulk_transfer.rs"
BUS_RS = f"{SERVER}/bus.rs"
CONTROL_CLIENT_SESSIONS_RS = f"{SERVER}/control_client_sessions.rs"
PATH_LOCKS_RS = f"{SERVER}/path_locks.rs"
ROUND_TRIP_BUS_RS = f"{SERVER}/round_trip_bus.rs"
STANDALONE_MUTATIONS_RS = f"{SERVER}/standalone_mutations.rs"
STANDALONE_WATCH_RS = f"{SERVER}/standalone_watch.rs"
SURVEY_RS = f"{SERVER}/survey.rs"
UTIL_RS = f"{SERVER}/util.rs"
WINDOW_BUS_RS = f"{SERVER}/window_bus.rs"

# Small models of the files the default collision, output exception and
# wrapper tables name: the same fn and type names, parameters, calls and
# destination text as the real code, with the bodies cut down. The full walk
# must match every default entry here exactly and leave none stale.
OUTPUT_FILES = (
    FixtureFile(
        STORE_RS,
        walk.CLASS_WALKED,
        """\
use std::path::Path;

pub fn load_toml(path: &Path) -> Result<String, String> {
    std::fs::read_to_string(path).map_err(|e| e.to_string())
}

pub fn save_toml<T>(path: &Path, value: &T) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let _ = value;
    chan_workspace::fs_ops::atomic_write(path, b"")
        .map_err(|e| e.to_string())?;
    Ok(())
}
""",
    ),
    FixtureFile(
        CONFIG_RS,
        walk.CLASS_WALKED,
        """\
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

static RETIRED_TERMINAL_GHOSTTY_WARNED: AtomicBool = AtomicBool::new(false);

pub struct ServerConfig {
    pub background_opacity: u32,
}

impl ServerConfig {
    pub fn save(&self) -> Result<(), String> {
        self.save_to(&default_path())
    }

    pub fn save_to(&self, path: &Path) -> Result<(), String> {
        crate::store::save_toml(path, self)
    }

    pub fn store_terminal_background_opacity(path: &Path, percent: u32) -> Result<u32, String> {
        Self::store_terminal_background_opacity_warning_once(
            path,
            percent,
            &RETIRED_TERMINAL_GHOSTTY_WARNED,
        )
    }

    fn store_terminal_background_opacity_warning_once(
        path: &Path,
        percent: u32,
        ghostty_warned: &AtomicBool,
    ) -> Result<u32, String> {
        let _ = ghostty_warned;
        let config = ServerConfig {
            background_opacity: percent,
        };
        config
            .save_to(path)
            .map_err(|e| format!("saving {}: {e}", path.display()))?;
        Ok(percent)
    }
}

pub fn default_path() -> PathBuf {
    chan_workspace::paths::config_dir().join("server.toml")
}
""",
    ),
    FixtureFile(
        PREFERENCES_RS,
        walk.CLASS_WALKED,
        """\
use std::path::{Path, PathBuf};

pub struct EditorPrefs {
    pub theme: String,
}

impl EditorPrefs {
    pub fn save(&self) -> Result<(), String> {
        self.save_to(&default_path())
    }

    pub fn save_to(&self, path: &Path) -> Result<(), String> {
        crate::store::save_toml(path, self)
    }
}

pub fn default_path() -> PathBuf {
    chan_workspace::paths::config_dir().join("preferences.toml")
}
""",
    ),
    FixtureFile(
        AUTH_RS,
        walk.CLASS_WALKED,
        """\
use std::path::Path;

use chan_workspace::paths::WorkspacePaths;

pub fn random_token() -> String {
    String::from("token")
}

pub fn load_or_create_token(paths: &WorkspacePaths) -> std::io::Result<String> {
    ensure_tokens_dir(&paths.tokens)?;
    load_or_create_token_at(&paths.tokens.join("token"))
}

pub(crate) fn load_or_create_token_at(token_path: &Path) -> std::io::Result<String> {
    if let Ok(s) = std::fs::read_to_string(token_path) {
        return Ok(s);
    }
    replace_token_at(token_path)
}

pub(crate) fn replace_token_at(token_path: &Path) -> std::io::Result<String> {
    let token = random_token();
    write_token_atomic(token_path, &token)?;
    Ok(token)
}

fn ensure_tokens_dir(dir: &Path) -> std::io::Result<()> {
    match std::fs::create_dir_all(dir) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            std::fs::remove_file(dir)?;
            std::fs::create_dir_all(dir)
        }
        Err(e) => Err(e),
    }
}

fn write_token_atomic(token_path: &Path, token: &str) -> std::io::Result<()> {
    chan_workspace::fs_ops::atomic_write(token_path, token.as_bytes())
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(token_path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}
""",
    ),
    FixtureFile(
        ATOMIC_FILE_RS,
        walk.CLASS_WALKED,
        """\
use std::io::Write;
use std::path::Path;

pub(crate) fn write(path: &Path, bytes: &[u8], unix_mode: Option<u32>) -> std::io::Result<()> {
    write_inner(path, bytes, unix_mode, |_| Ok(()))
}

#[cfg(test)]
pub(crate) fn write_with_pre_persist_hook(
    path: &Path,
    bytes: &[u8],
    unix_mode: Option<u32>,
    pre_persist: impl FnOnce(&Path) -> std::io::Result<()>,
) -> std::io::Result<()> {
    write_inner(path, bytes, unix_mode, pre_persist)
}

fn write_inner(
    path: &Path,
    bytes: &[u8],
    unix_mode: Option<u32>,
    pre_persist: impl FnOnce(&Path) -> std::io::Result<()>,
) -> std::io::Result<()> {
    write_inner_with_byte_producer(path, unix_mode, |tmp| tmp.write_all(bytes), pre_persist)
}

fn write_inner_with_byte_producer(
    path: &Path,
    unix_mode: Option<u32>,
    byte_producer: impl FnOnce(&mut tempfile::NamedTempFile) -> std::io::Result<()>,
    pre_persist: impl FnOnce(&Path) -> std::io::Result<()>,
) -> std::io::Result<()> {
    let dir = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(dir)?;

    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    set_unix_mode(tmp.as_file(), unix_mode)?;
    byte_producer(&mut tmp)?;
    pre_persist(tmp.path())?;
    chan_workspace::fs_ops::persist_tempfile(tmp, path)?;
    Ok(())
}

#[cfg(unix)]
fn set_unix_mode(file: &std::fs::File, unix_mode: Option<u32>) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    if let Some(mode) = unix_mode {
        file.set_permissions(std::fs::Permissions::from_mode(mode))?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn set_unix_mode(_file: &std::fs::File, _unix_mode: Option<u32>) -> std::io::Result<()> {
    Ok(())
}
""",
    ),
    FixtureFile(
        TERMINAL_BLOB_RS,
        walk.CLASS_WALKED,
        """\
use std::path::{Path, PathBuf};

fn key_path(dir: &Path, key: &str) -> Option<PathBuf> {
    Some(dir.join(key))
}

pub fn put(dir: &Path, key: &str, content: &[u8]) -> std::io::Result<()> {
    let Some(path) = key_path(dir, key) else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "invalid session key",
        ));
    };
    crate::atomic_file::write(&path, content, None)
}

pub fn delete(dir: &Path, key: &str) -> std::io::Result<()> {
    let Some(path) = key_path(dir, key) else {
        return Ok(());
    };
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(e) => Err(e),
    }
}
""",
    ),
    FixtureFile(
        GATEWAY_RS,
        walk.CLASS_WALKED,
        """\
use std::path::{Path, PathBuf};

fn psk_path_for_key(key_path: &Path) -> PathBuf {
    key_path.with_extension("psk")
}

pub fn write_preshared_key_file(key_path: &Path, preshared_key: Option<&[u8; 32]>) -> std::io::Result<()> {
    let psk_path = psk_path_for_key(key_path);
    match preshared_key {
        Some(psk) => {
            let res = crate::atomic_file::write(&psk_path, psk, Some(0o600));
            res
        }
        None => match std::fs::remove_file(&psk_path) {
            Ok(()) => Ok(()),
            Err(err) => Err(err),
        },
    }
}

pub struct PersistedGatewayEnrollment {
    pub tunnel_url: String,
}

impl PersistedGatewayEnrollment {
    pub fn load(path: &Path) -> std::io::Result<Option<Self>> {
        let _ = std::fs::read(path)?;
        Ok(None)
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        crate::atomic_file::write(path, self.tunnel_url.as_bytes(), Some(0o600))
    }
}
""",
    ),
    FixtureFile(
        WIREGUARD_RS,
        walk.CLASS_WALKED,
        """\
use std::path::PathBuf;

use crate::devserver_gateway::PersistedGatewayEnrollment;

pub struct EnrolledWireguardConnector {
    state_path: Option<PathBuf>,
}

impl EnrolledWireguardConnector {
    async fn maybe_refresh_discovery(&self) {
        if let Some(state_path) = self.state_path.clone() {
            if let Ok(Some(persisted)) = PersistedGatewayEnrollment::load(&state_path) {
                if let Err(error) = persisted.save(&state_path) {
                    let _ = error;
                }
            }
        }
    }
}
""",
    ),
    FixtureFile(
        DEVSERVER_RS,
        walk.CLASS_WALKED,
        """\
mod fdstore;
mod sidecar;

use std::path::{Path, PathBuf};
use std::sync::Arc;

pub struct WorkspaceHost {
    config_path: PathBuf,
}

impl WorkspaceHost {
    fn library(&self) -> &Self {
        self
    }

    fn config_path(&self) -> PathBuf {
        self.config_path.clone()
    }
}

#[derive(Default)]
struct PersistedConfig {
    devserver_token: String,
}

struct DevserverStore {
    path: PathBuf,
}

impl DevserverStore {
    fn load(&self) -> PersistedConfig {
        PersistedConfig::default()
    }

    fn load_for_start(&self) -> PersistedConfig {
        let mut aside = self.path.clone().into_os_string();
        aside.push(".unreadable");
        let aside = PathBuf::from(aside);
        match std::fs::rename(&self.path, &aside) {
            Ok(()) => {}
            Err(rename_error) => drop(rename_error),
        }
        PersistedConfig::default()
    }

    fn save(&self, cfg: &PersistedConfig) -> std::io::Result<()> {
        crate::atomic_file::write(&self.path, cfg.devserver_token.as_bytes(), Some(0o600))
    }

    fn terminal_token_path(&self) -> PathBuf {
        self.path.with_file_name("terminal-token")
    }

    fn replace_terminal_token(&self) -> std::io::Result<()> {
        crate::auth::replace_token_at(&self.terminal_token_path()).map(drop)
    }
}

fn rotate_persisted_devserver_token_in(store: &DevserverStore) -> std::io::Result<Option<String>> {
    let mut cfg = store.load();
    store.replace_terminal_token()?;
    cfg.devserver_token = crate::auth::random_token();
    store.save(&cfg)?;
    Ok(Some(cfg.devserver_token))
}

struct CoordinatorInner {
    closed: std::collections::HashSet<String>,
    pending: std::collections::HashSet<u64>,
}

struct StartupCoordinator {
    inner: std::sync::Mutex<CoordinatorInner>,
}

impl StartupCoordinator {
    fn open_tenant(&self, prefix: &str) {
        self.inner.lock().unwrap_or_else(|e|e.into_inner()).closed.remove(prefix);
    }

    fn settle(&self, attempt: &u64) -> bool {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.pending.remove(attempt)
    }
}

struct MountRecord {
    forgotten: bool,
}

struct DevserverState {
    store: DevserverStore,
    workspaces: std::sync::Mutex<std::collections::HashMap<String, MountRecord>>,
}

impl DevserverState {
    fn persist_config_locked(&self) {
        let cfg = PersistedConfig::default();
        if let Err(e) = self.store.save(&cfg) {
            drop(e);
        }
    }

    fn remove_finished_tombstone(&self, prefix: &str) {
        let mut workspaces = self.workspaces.lock().unwrap_or_else(|e| e.into_inner());
        if workspaces.get(prefix).is_some_and(|record| record.forgotten) {
            workspaces.remove(prefix);
        }
    }

    fn forget_workspace(&self, prefix: &str, starting: bool) {
        if !starting {
            let mut workspaces = self.workspaces.lock().unwrap_or_else(|e| e.into_inner());
            if workspaces.get(prefix).is_some() {
                workspaces.remove(prefix);
            }
        } else {
            let mut workspaces = self.workspaces.lock().unwrap_or_else(|e| e.into_inner());
            if workspaces.get(prefix).is_some_and(|record| !record.forgotten) {
                workspaces.remove(prefix);
            }
        }
    }
}

async fn run_devserver_body(host: WorkspaceHost) {
    match start_registry_reload_watcher(&host, host.library().config_path()) {
        Ok(watcher) => drop(watcher),
        Err(e) => drop(e),
    }
}

fn start_discovery_listener(state: Arc<DevserverState>) -> Option<crate::devserver_handoff::ListenerHandle> {
    let Some(socket_path) = crate::devserver_handoff::devserver_socket_path() else {
        return None;
    };
    let _ = state;
    let result = crate::devserver_handoff::start_listener(socket_path.clone(), |_request| {
        crate::devserver_handoff::Response
    });
    result.ok()
}

fn start_registry_reload_watcher(host: &WorkspaceHost, registry_path: PathBuf) -> std::io::Result<()> {
    let dir = registry_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| Path::new(".").to_path_buf());
    let _ = std::fs::create_dir_all(&dir);
    let _ = host;
    Ok(())
}
""",
    ),
    FixtureFile(
        FDSTORE_RS,
        walk.CLASS_WALKED,
        """\
#[cfg(target_os = "linux")]
mod linux {
    use std::path::{Path, PathBuf};

    struct RestartManifest {
        entries: Vec<String>,
    }

    struct ParkerShared {
        manifest_path: PathBuf,
    }

    impl ParkerShared {
        fn write_entries_locked(&self, entries: Vec<String>) -> Result<(), String> {
            if entries.is_empty() {
                let _ = std::fs::remove_file(&self.manifest_path);
                return Ok(());
            }
            let manifest = RestartManifest { entries };
            write_manifest(&self.manifest_path, &manifest)?;
            Ok(())
        }
    }

    trait StoreOps: Send + Sync {
        fn remove(&self, name: &str);
    }

    struct ParkerHook {
        store: std::sync::Arc<dyn StoreOps>,
    }

    impl ParkerHook {
        fn remove_all(&self, fd_names: &[&str]) {
            for name in fd_names {
                self.store.remove(name);
            }
        }
    }

    pub(crate) struct StartupRestore {
        manifest_path: PathBuf,
        restored: usize,
    }

    impl StartupRestore {
        pub(crate) fn from_inherited(
            mut fd_by_name: std::collections::HashMap<String, i32>,
            mut ring_fd_by_name: std::collections::HashMap<String, i32>,
            sessions: Vec<(String, Option<String>, bool)>,
        ) -> Vec<(i32, Option<i32>)> {
            let mut restored = Vec::new();
            for (fd_name, ring_fd_name, matches) in sessions {
                let ring_fd = ring_fd_name.and_then(|name| ring_fd_by_name.remove(&name));
                if !matches {
                    if fd_by_name.remove(&fd_name).is_some() {
                        continue;
                    }
                    continue;
                }
                let Some(master_fd) = fd_by_name.remove(&fd_name) else {
                    continue;
                };
                restored.push((master_fd, ring_fd));
            }
            restored
        }

        pub(crate) fn apply(self, state: &crate::devserver::DevserverState) {
            let _ = state;
            let StartupRestore {
                manifest_path,
                restored,
            } = self;
            if restored == 0 {
                let _ = std::fs::remove_file(&manifest_path);
            }
        }
    }

    fn write_manifest(path: &Path, manifest: &RestartManifest) -> Result<(), String> {
        let bytes = manifest.entries.join("\\n").into_bytes();
        crate::atomic_file::write(path, &bytes, Some(0o600)).map_err(|e| e.to_string())
    }
}
""",
    ),
    FixtureFile(
        SIDECAR_RS,
        walk.CLASS_WALKED,
        """\
use std::collections::HashMap;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub(crate) struct SidecarOwnerLock {
    file: File,
}

impl SidecarOwnerLock {
    fn acquire(lock_path: &Path, _timeout: Duration) -> std::io::Result<Self> {
        if let Some(parent) = lock_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        #[cfg(unix)]
        let file = {
            use std::os::unix::fs::OpenOptionsExt;
            std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .mode(0o600)
                .open(lock_path)?
        };
        #[cfg(not(unix))]
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .open(lock_path)?;
        Ok(Self { file })
    }

    fn try_acquire_existing(lock_path: &Path) -> std::io::Result<Option<Self>> {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(false)
            .open(lock_path)?;
        Ok(Some(Self { file }))
    }
}

fn owner_lock_path(chan_home: &Path) -> PathBuf {
    chan_home.join("devserver").join("sidecar-owner.lock")
}

fn owner_state_path(chan_home: &Path) -> PathBuf {
    chan_home.join("devserver").join("sidecar-owner.json")
}

fn manifest_path_in(chan_home: &Path) -> PathBuf {
    chan_home.join("devserver").join("sidecar-restart.json")
}

fn bump_controller_epoch(state_path: &Path, _lock: &SidecarOwnerLock) -> std::io::Result<u64> {
    write_json_atomic(state_path, &1u64)?;
    Ok(1)
}

fn write_json_atomic<T>(path: &Path, value: &T) -> std::io::Result<()> {
    let _ = value;
    crate::atomic_file::write(path, b"{}", Some(0o600))
}

struct ParkerShared {
    manifest_path: PathBuf,
}

impl ParkerShared {
    fn write_entries_locked(&self, entries: Vec<String>) -> std::io::Result<()> {
        if entries.is_empty() {
            let _ = std::fs::remove_file(&self.manifest_path);
            return Ok(());
        }
        write_json_atomic(&self.manifest_path, &entries)
    }
}

pub(crate) struct SidecarParker {
    shared: ParkerShared,
}

impl SidecarParker {
    pub(crate) async fn install(host: &crate::devserver::WorkspaceHost) -> std::io::Result<Self> {
        let chan_home = host.config_path();
        let lock_path = owner_lock_path(&chan_home);
        let state_path = owner_state_path(&chan_home);
        let manifest_path = manifest_path_in(&chan_home);
        let lock = SidecarOwnerLock::acquire(&lock_path, Duration::from_secs(5))?;
        let _epoch = bump_controller_epoch(&state_path, &lock)?;
        Ok(Self {
            shared: ParkerShared { manifest_path },
        })
    }

    pub(crate) async fn clear_manifest_and_stop(self) {
        let _ = std::fs::remove_file(&self.shared.manifest_path);
    }
}

pub(crate) struct StartupRestore {
    manifest_path: PathBuf,
    restored: usize,
}

impl StartupRestore {
    async fn take(
        manifest_path: PathBuf,
        mut manifest_by_endpoint: HashMap<String, String>,
        endpoints: Vec<String>,
    ) -> Self {
        for endpoint in endpoints {
            let entry = manifest_by_endpoint.remove(&endpoint);
            #[cfg(unix)]
            if entry.is_some() {
                let _ = std::fs::remove_file(&endpoint);
            }
        }
        Self {
            manifest_path,
            restored: 0,
        }
    }

    pub(crate) fn apply(self) {
        if self.restored == 0 {
            let _ = std::fs::remove_file(&self.manifest_path);
        }
    }

    fn attach_and_restore(
        &mut self,
        mut endpoint_by_incarnation: HashMap<String, String>,
        skipped: Vec<String>,
    ) {
        for inc in skipped {
            let _ = endpoint_by_incarnation.remove(&inc);
        }
    }
}

pub async fn sweep_orphaned_sidecars_for_stop(
    chan_home: &Path,
    _runtime_dir_override: Option<&Path>,
) -> std::io::Result<usize> {
    let lock_path = owner_lock_path(chan_home);
    let manifest_path = manifest_path_in(chan_home);
    let _owner_guard = SidecarOwnerLock::try_acquire_existing(&lock_path)?;
    let _ = std::fs::remove_file(&manifest_path);
    Ok(0)
}
""",
    ),
    FixtureFile(
        PTY_SHIM_RS,
        walk.CLASS_WALKED,
        """\
use std::path::PathBuf;

#[cfg(unix)]
struct UnixEndpointGuard(PathBuf);

#[cfg(unix)]
impl Drop for UnixEndpointGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

pub struct SpawnSpec {
    endpoint: String,
}

async fn setup_shim_runtime(spec: SpawnSpec) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let path = PathBuf::from(&spec.endpoint);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
        let _guard = UnixEndpointGuard(path);
    }
    let _ = spec;
    Ok(())
}
""",
    ),
    FixtureFile(
        DEVSERVER_HANDOFF_RS,
        walk.CLASS_WALKED,
        """\
use std::path::PathBuf;

pub struct Request;
pub struct Response;

pub struct ListenerHandle {
    socket_path: PathBuf,
}

#[cfg(any(unix, windows))]
impl Drop for ListenerHandle {
    fn drop(&mut self) {
        #[cfg(unix)]
        let _ = std::fs::remove_file(&self.socket_path);
    }
}

pub fn devserver_socket_path() -> Option<PathBuf> {
    Some(std::env::temp_dir().join("chan-devserver").join("devserver.sock"))
}

#[cfg(unix)]
fn unix_discovery_dir() -> PathBuf {
    std::env::temp_dir().join("chan-devserver")
}

#[cfg(unix)]
fn ensure_unix_discovery_dir() -> std::io::Result<PathBuf> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

    let dir = unix_discovery_dir();
    match std::fs::symlink_metadata(&dir) {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let mut builder = std::fs::DirBuilder::new();
            builder.mode(0o700);
            if let Err(create_err) = builder.create(&dir) {
                return Err(create_err);
            }
        }
        Err(e) => return Err(e),
    }
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
    Ok(dir)
}

#[cfg(unix)]
pub fn start_listener<F>(socket_path: PathBuf, handler: F) -> std::io::Result<ListenerHandle>
where
    F: Fn(Request) -> Response,
{
    start_listener_with_peer_uid(socket_path, handler, |_stream| Ok(0))
}

#[cfg(unix)]
fn start_listener_with_peer_uid<F, U>(socket_path: PathBuf, handler: F, peer_uid: U) -> std::io::Result<ListenerHandle>
where
    F: Fn(Request) -> Response,
    U: Fn(&tokio::net::UnixStream) -> std::io::Result<u32>,
{
    use std::os::unix::fs::PermissionsExt;

    let stable_lock = crate::control_socket::take_stable_lock(&socket_path)?;
    let _ = std::fs::remove_file(&socket_path);
    let _ = std::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(0o600));
    let _ = (stable_lock, handler, peer_uid);
    Ok(ListenerHandle { socket_path })
}
""",
    ),
    FixtureFile(
        HANDOFF_RS,
        walk.CLASS_WALKED,
        """\
use std::path::{Path, PathBuf};

pub struct Request;
pub struct Response;

pub struct EndpointClaim {
    socket_path: PathBuf,
    lock: std::fs::File,
}

pub enum ClaimError {
    Unavailable(std::io::Error),
}

pub struct ListenerHandle {
    socket_path: PathBuf,
}

#[cfg(any(unix, windows))]
impl Drop for ListenerHandle {
    fn drop(&mut self) {
        #[cfg(unix)]
        let _ = std::fs::remove_file(&self.socket_path);
    }
}

fn unix_no_xdg_desktop_dir() -> PathBuf {
    std::env::temp_dir().join("chan-desktop")
}

fn well_known_socket_path() -> Option<PathBuf> {
    Some(unix_no_xdg_desktop_dir().join("desktop.sock"))
}

pub fn ensure_well_known_socket_path() -> Option<PathBuf> {
    #[cfg(unix)]
    ensure_owner_dir_at(&unix_no_xdg_desktop_dir()).ok()?;
    well_known_socket_path()
}

#[cfg(unix)]
fn ensure_owner_dir_at(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

    match std::fs::symlink_metadata(dir) {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let mut builder = std::fs::DirBuilder::new();
            builder.mode(0o700);
            if let Err(create_err) = builder.create(dir) {
                return Err(create_err);
            }
        }
        Err(e) => return Err(e),
    }
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    Ok(())
}

#[cfg(unix)]
pub fn claim_endpoint_at(socket_path: &Path) -> Result<EndpointClaim, ClaimError> {
    match crate::control_socket::take_stable_lock(socket_path) {
        Ok(lock) => Ok(EndpointClaim {
            socket_path: socket_path.to_path_buf(),
            lock,
        }),
        Err(error) => Err(ClaimError::Unavailable(error)),
    }
}

#[cfg(windows)]
pub fn claim_endpoint_at(socket_path: &Path) -> Result<EndpointClaim, ClaimError> {
    let local = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .ok_or_else(|| ClaimError::Unavailable(std::io::Error::other("no LOCALAPPDATA")))?;
    let parent = local.join("chan");
    std::fs::create_dir_all(&parent).map_err(ClaimError::Unavailable)?;
    let _ = socket_path;
    Err(ClaimError::Unavailable(std::io::Error::other("unsupported")))
}

#[cfg(any(unix, windows))]
pub fn start_listener<F>(socket_path: PathBuf, handler: F) -> std::io::Result<ListenerHandle>
where
    F: Fn(Request) -> Response,
{
    let claim = claim_endpoint_at(&socket_path).map_err(|_| std::io::Error::other("claim"))?;
    start_listener_with_peer_uid_and_cancel(claim, handler, |_stream| Ok(0))
}

#[cfg(unix)]
fn start_listener_with_peer_uid_and_cancel<F, U>(
    claim: EndpointClaim,
    handler: F,
    peer_uid: U,
) -> std::io::Result<ListenerHandle>
where
    F: Fn(Request) -> Response,
    U: Fn(&tokio::net::UnixStream) -> std::io::Result<u32>,
{
    use std::os::unix::fs::PermissionsExt;

    let _ = std::fs::remove_file(&claim.socket_path);
    let EndpointClaim {
        socket_path,
        lock: stable_lock,
    } = claim;
    let _ = std::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(0o600));
    let _ = (stable_lock, handler, peer_uid);
    Ok(ListenerHandle { socket_path })
}
""",
    ),
    FixtureFile(
        CONTROL_SOCKET_RS,
        walk.CLASS_WALKED,
        """\
use std::path::{Path, PathBuf};

pub struct ControlSocketCtx;

pub struct ControlHandle {
    socket_path: PathBuf,
    _stable_lock: Option<std::fs::File>,
}

impl Drop for ControlHandle {
    fn drop(&mut self) {
        #[cfg(unix)]
        let _ = std::fs::remove_file(&self.socket_path);
    }
}

pub fn pick_socket_path() -> PathBuf {
    std::env::temp_dir().join("chan-control.sock")
}

pub fn stable_socket_path(identity: &str, prefix: &str) -> PathBuf {
    std::env::temp_dir().join(identity).join(prefix)
}

pub fn start(socket_path: PathBuf, ctx: ControlSocketCtx) -> std::io::Result<ControlHandle> {
    let listener = transport::bind(&socket_path)?;
    let _ = (listener, ctx);
    Ok(ControlHandle {
        socket_path,
        _stable_lock: None,
    })
}

pub fn start_stable(socket_path: PathBuf, ctx: ControlSocketCtx) -> std::io::Result<ControlHandle> {
    #[cfg(unix)]
    {
        let stable_lock = take_stable_lock(&socket_path)?;
        let listener = transport::bind(&socket_path)?;
        let _ = (listener, ctx);
        Ok(ControlHandle {
            socket_path,
            _stable_lock: Some(stable_lock),
        })
    }
    #[cfg(windows)]
    {
        start(socket_path, ctx)
    }
}

#[cfg(unix)]
pub(crate) fn take_stable_lock(socket_path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;

    let mut lock_path = socket_path.as_os_str().to_owned();
    lock_path.push(".lock");
    let lock = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(PathBuf::from(lock_path))?;
    Ok(lock)
}

pub(crate) enum StandaloneOpenTarget {
    Editor(String),
}

pub(crate) fn standalone_open_target(
    fs: &chan_workspace::MiniWorkspace,
    requested: &Path,
    missing: chan_library::MissingPath,
) -> Result<StandaloneOpenTarget, String> {
    let rel = requested.display().to_string();
    let _ = missing;
    fs.create_file(&rel, "")
        .map_err(|e| format!("create {rel}: {e}"))?;
    Ok(StandaloneOpenTarget::Editor(rel))
}

pub(crate) mod transport {
    #[cfg(unix)]
    mod imp {
        use std::os::unix::fs::PermissionsExt;
        use std::path::Path;

        use tokio::net::UnixListener;

        pub struct Listener(UnixListener);

        pub fn bind(path: &Path) -> std::io::Result<Listener> {
            let _ = std::fs::remove_file(path);
            let listener = UnixListener::bind(path)?;
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
            Ok(Listener(listener))
        }
    }

    #[cfg(windows)]
    mod imp {
        use std::path::Path;

        pub struct Listener;

        pub fn bind(path: &Path) -> std::io::Result<Listener> {
            let _ = path;
            Ok(Listener)
        }
    }

    pub use imp::{bind, Listener};
}
""",
    ),
    FixtureFile(
        MCP_BRIDGE_RS,
        walk.CLASS_WALKED,
        """\
use std::path::PathBuf;

use crate::control_socket::transport;

pub struct BridgeHandle {
    socket_path: PathBuf,
}

impl Drop for BridgeHandle {
    fn drop(&mut self) {
        #[cfg(unix)]
        let _ = std::fs::remove_file(&self.socket_path);
    }
}

pub fn start<DF>(socket_path: PathBuf, workspace_for: DF) -> std::io::Result<BridgeHandle> {
    let listener = transport::bind(&socket_path)?;
    let _ = (listener, workspace_for);
    Ok(BridgeHandle { socket_path })
}
""",
    ),
    FixtureFile(
        CONFIG_WATCH_RS,
        walk.CLASS_WALKED,
        """\
use std::sync::Arc;

use notify::{RecursiveMode, Watcher};

pub struct Tenants;
pub struct ServerConfigHook;

fn start(tenants: Arc<Tenants>, hook: Option<ServerConfigHook>) -> notify::Result<notify::RecommendedWatcher> {
    let dir = chan_workspace::paths::config_dir();
    let _ = std::fs::create_dir_all(&dir);
    let _ = (tenants, hook);
    let mut watcher = notify::recommended_watcher(|_event: notify::Result<notify::Event>| {})?;
    watcher.watch(&dir, RecursiveMode::NonRecursive)?;
    Ok(watcher)
}
""",
    ),
    FixtureFile(
        EMBED_SEED_RS,
        walk.CLASS_WALKED,
        """\
#![cfg(feature = "embed-model")]

pub fn seed_models_from_bundle() {
    let target = chan_workspace::index::embeddings::global_models_dir();
    if let Err(e) = std::fs::create_dir_all(&target) {
        eprintln!("seed-models: create {}: {e}", target.display());
    }
}
""",
    ),
    FixtureFile(
        INDEX_RS,
        walk.CLASS_WALKED,
        """\
use chan_workspace::index::embeddings::global_models_dir;

pub struct Response;

pub(crate) async fn api_semantic_download() -> Response {
    let cache_dir = global_models_dir();
    if let Err(response) = create_model_cache(&cache_dir) {
        return *response;
    }
    Response
}

fn create_model_cache(cache_dir: &std::path::Path) -> Result<(), Box<Response>> {
    std::fs::create_dir_all(cache_dir).map_err(|_e| Box::new(Response))
}
""",
    ),
    FixtureFile(
        PREFLIGHT_RS,
        walk.CLASS_WALKED,
        """\
fn run_blocking<T>(label: &str, job: impl FnOnce() -> T) -> T {
    let _ = label;
    job()
}

pub(crate) async fn model_decision(choice: String) -> Result<(), String> {
    run_blocking("preflight decision", move || -> Result<(), String> {
        use chan_workspace::index::embeddings::global_models_dir;
        match choice.as_str() {
            "download" => {
                let cache_dir = global_models_dir();
                if let Err(e) = std::fs::create_dir_all(&cache_dir) {
                    return Err(format!("creating model cache {}: {e}", cache_dir.display()));
                }
                Ok(())
            }
            _ => Ok(()),
        }
    })
}
""",
    ),
    FixtureFile(
        EXTENSIONS_RS,
        walk.CLASS_WALKED,
        """\
use axum::http::{header, HeaderMap};

fn strip_request_headers(headers: &mut HeaderMap) {
    strip_hop_by_hop(headers);
    let private_headers: Vec<String> = headers.keys().map(|name| name.to_string()).collect();
    for name in private_headers {
        headers.remove(name);
    }
}

fn strip_hop_by_hop(headers: &mut HeaderMap) {
    let connection_headers: Vec<String> = Vec::new();
    for name in connection_headers {
        headers.remove(name.as_str());
    }
    for name in ["connection", "keep-alive", "upgrade"] {
        headers.remove(name);
    }
}

fn rewrite_location(headers: &mut HeaderMap, upstream_location: &str) {
    if targets_loopback(upstream_location) {
        headers.remove(header::LOCATION);
    }
}

fn targets_loopback(location: &str) -> bool {
    location.starts_with("http://127.0.0.1")
}

fn apply_extension_response_policy(headers: &mut HeaderMap) {
    strip_hop_by_hop(headers);
    headers.remove(header::SET_COOKIE);
    headers.remove(header::ACCESS_CONTROL_ALLOW_CREDENTIALS);
}
""",
    ),
    FixtureFile(
        SESSIONS_RS,
        walk.CLASS_WALKED,
        """\
use std::path::PathBuf;
use std::sync::Arc;

use crate::state::AppState;

fn standalone_blob_dir(state: &AppState) -> Option<PathBuf> {
    let _ = state;
    None
}

fn ephemeral_map_lock(state: &AppState, app: Option<u8>) -> std::sync::MutexGuard<'_, std::collections::HashMap<String, Vec<u8>>> {
    let _ = app;
    state.ephemeral_sessions.lock().unwrap_or_else(|e| e.into_inner())
}

pub async fn api_put_session(state: Arc<AppState>, key: String, body: Vec<u8>) -> bool {
    if let Some(dir) = standalone_blob_dir(&state) {
        let write = move || match crate::terminal_blob::put(&dir, &key, &body) {
            Ok(()) => true,
            Err(_) => false,
        };
        return write();
    }
    false
}

pub async fn api_delete_session(state: Arc<AppState>, key: String, app: Option<u8>) -> bool {
    if let Some(dir) = standalone_blob_dir(&state) {
        let delete = move || match crate::terminal_blob::delete(&dir, &key) {
            Ok(()) => true,
            Err(_) => false,
        };
        return delete();
    }
    ephemeral_map_lock(&state,app).remove(&key);
    false
}
""",
    ),
    FixtureFile(
        STANDALONE_FS_RS,
        walk.CLASS_WALKED,
        """\
use std::sync::Arc;

use chan_workspace::MiniWorkspace;

use crate::state::{AppState, StandaloneFilesState};

fn standalone_state(state: &AppState) -> Option<Arc<StandaloneFilesState>> {
    state.standalone_files.clone()
}

pub async fn api_standalone_fs_context(state: Arc<AppState>) -> Option<String> {
    let Some(files) = standalone_state(&state) else {
        return None;
    };
    Some(files.fs.root().display().to_string())
}

pub async fn api_standalone_create_file(state: Arc<AppState>, path: String, is_dir: bool) -> bool {
    let Some(files) = standalone_state(&state) else {
        return false;
    };
    let task_files = files.clone();
    let create = move || {
        if is_dir {
            task_files.fs.create_dir(&path)
        } else {
            task_files.fs.create_file(&path, "")
        }
    };
    create().is_ok()
}

fn standalone_read_sync(fs: &MiniWorkspace, path: &str) -> chan_workspace::Result<bool> {
    Ok(fs.ensure_writable(path).is_ok())
}

fn standalone_stream_read_sync<F>(fs: &MiniWorkspace, path: &str, mut emit: F) -> chan_workspace::Result<()>
where
    F: FnMut(bool),
{
    emit(fs.ensure_writable(path).is_ok());
    Ok(())
}

fn standalone_write_sync(
    fs: &MiniWorkspace,
    path: &str,
    loaded_sha256: Option<[u8; 32]>,
    content: &str,
) -> chan_workspace::Result<()> {
    let writable = fs.ensure_writable(path)?;
    let _ = writable;
    if loaded_sha256.is_some() {
        fs.write_text_if_unchanged(path, content)
    } else {
        fs.write_text(path, content)
    }
}

fn standalone_upload_stream_sync(files: &StandaloneFilesState, w: Option<&str>, rel: &str, replace: bool) -> chan_workspace::Result<()> {
    let fs = &files.fs;
    let _ = w;
    if replace {
        fs.write_atomic_stream_judged(rel)
    } else {
        fs.create_atomic_stream(rel)
    }
}

fn attach_once(files: &StandaloneFilesState, w: Option<&str>, rel: &str, bytes: &[u8]) -> chan_workspace::Result<()> {
    let _ = (w, bytes);
    files.fs.create_atomic_stream(rel)
}
""",
    ),
    FixtureFile(
        STANDALONE_DRAFTS_RS,
        walk.CLASS_WALKED,
        """\
use std::sync::Arc;

use crate::state::{StandaloneDrafts, StandaloneFilesState};

pub struct Response;

async fn create_with_retry(
    files: &Arc<StandaloneFilesState>,
    drafts: &Arc<StandaloneDrafts>,
    w: Option<&str>,
    primary_leaf: fn(&str) -> String,
    seed: &'static str,
) -> Response {
    let store = drafts.clone();
    let task_name = String::from("untitled");
    let task_leaf = primary_leaf(&task_name);
    let _ = (files, w);
    let create = move || match store.store.create_draft(&task_name, &task_leaf, seed) {
        Ok(_) => true,
        Err(_) => false,
    };
    let _ = create();
    Response
}

pub async fn api_standalone_promote_draft(
    files: Arc<StandaloneFilesState>,
    drafts: Arc<StandaloneDrafts>,
    target: String,
) -> Response {
    let _ = drafts;
    let (target_rel, target) = match files.fs.resolve_write_target(&target) {
        Ok(resolved) => resolved,
        Err(_) => return Response,
    };
    let _ = (target_rel, target);
    Response
}
""",
    ),
    FixtureFile(
        TRANSFER_RS,
        walk.CLASS_WALKED,
        """\
use std::path::{Path, PathBuf};
use crate::path_gate::FilesystemUpload;

pub struct Response;
pub struct BulkCancel;
pub struct BulkTransferTenant;
pub struct TransferTracking;
pub struct Field;
pub struct Receiver;

pub struct UploadDestination {
    dir: String,
    filename: String,
}

struct TransferRegistry {
    entries: std::sync::Mutex<std::collections::HashMap<u64, u64>>,
}

pub(crate) struct TransferRegistration {
    registry: std::sync::Arc<TransferRegistry>,
    key: u64,
}

impl Drop for TransferRegistration {
    fn drop(&mut self) {
        self.registry.entries.lock().unwrap_or_else(|e|e.into_inner()).remove(&self.key);
    }
}

fn abs_from_terminal_path(dir: &str) -> PathBuf {
    PathBuf::from(dir)
}

fn upload_with<F>(job: F) -> Response
where
    F: Fn(UploadDestination, Field) -> Response,
{
    let _ = job;
    Response
}

pub(crate) async fn filesystem_upload_response(bulk: BulkTransferTenant, limit: u64) -> Response {
    upload_with(|destination, field| {
        stream_terminal_upload(
            &bulk,
            None,
            None,
            abs_from_terminal_path(&destination.dir),
            destination.filename,
            limit,
            field,
        )
    })
}

fn stream_terminal_upload(
    bulk: &BulkTransferTenant,
    events: Option<String>,
    tracking: Option<TransferTracking>,
    abs_dir: PathBuf,
    filename: String,
    limit: u64,
    field: Field,
) -> Response {
    let _ = (bulk, events, tracking, field);
    let run = move |cancel: &BulkCancel, rx: Receiver| terminal_upload_stream_sync(&abs_dir, &filename, rx, limit, cancel);
    let _ = run;
    Response
}

pub(crate) async fn stream_resolved_upload(
    bulk: &BulkTransferTenant,
    events: Option<String>,
    tracking: Option<TransferTracking>,
    upload: FilesystemUpload,
    limit: u64,
    field: Field,
) -> Response {
    let _ = (bulk, events, tracking, field);
    let run = move |cancel: &BulkCancel, rx: Receiver| {
        write_filesystem_upload(upload.requested_dir(), upload.leaf(), Some(upload.resolved_dir()), rx, limit, cancel)
    };
    let _ = run;
    Response
}

fn terminal_upload_stream_sync(
    abs_dir: &Path,
    original_name: &str,
    rx: Receiver,
    limit: u64,
    cancel: &BulkCancel,
) -> std::io::Result<()> {
    let leaf = String::from(original_name);
    write_filesystem_upload(abs_dir, &leaf, None, rx, limit, cancel)
}

fn write_filesystem_upload(
    requested_dir: &Path,
    leaf: &str,
    resolved_dir: Option<&Path>,
    mut rx: Receiver,
    limit: u64,
    cancel: &BulkCancel,
) -> std::io::Result<()> {
    let abs_dir = resolved_dir.unwrap_or(requested_dir);
    let target = requested_dir.join(leaf);
    let publication = abs_dir.join(leaf);
    let mut temp = tempfile::NamedTempFile::new_in(abs_dir)?;
    let _ = (&mut rx, limit, cancel, &mut temp, &target);
    temp.persist_noclobber(&publication).map_err(|error| error.error)?;
    Ok(())
}
""",
    ),
    FixtureFile(
        LIBRARY_RS,
        walk.CLASS_WALKED,
        """\
use std::collections::HashMap;
use std::sync::Mutex;

use chan_library::host::WorkspaceHost;

pub struct Response;

pub struct LibraryCommandState {
    capabilities: Mutex<HashMap<String, String>>,
}

fn resolve_command_capability(state: &LibraryCommandState, host: &WorkspaceHost, token: &str) -> Result<String, &'static str> {
    let mut capabilities = state.capabilities.lock().unwrap_or_else(|error| error.into_inner());
    let Some(window_id) = capabilities.get(token).cloned() else {
        return Err("invalid or expired library command capability");
    };
    if !host.tenant_has_live_window(&window_id) {
        capabilities.remove(token);
        return Err("the invoking window is no longer live");
    }
    Ok(window_id)
}

async fn handle_remove_devserver(host: WorkspaceHost, id: String) -> Response {
    let Some(reg) = host.devserver_registry() else {
        return Response;
    };
    match reg.remove(&id) {
        Ok(_) => Response,
        Err(_msg) => Response,
    }
}

async fn handle_remove_gateway(host: WorkspaceHost, id: String) -> Response {
    let Some(reg) = host.gateway_registry() else {
        return Response;
    };
    match reg.remove(&id) {
        Ok(_) => Response,
        Err(_msg) => Response,
    }
}
""",
    ),
    FixtureFile(
        TUNNEL_RS,
        walk.CLASS_WALKED,
        """\
use chan_revtunnel::server::{ControlAttach, ReadyReport};

pub enum ControlFrame {
    Ready { bound: u16 },
    Failed { message: String },
}

pub struct Socket;

impl Socket {
    async fn recv(&mut self) -> Option<ControlFrame> {
        None
    }
}

async fn serve_tunnel_control(mut socket: Socket, attach: ControlAttach) {
    loop {
        tokio::select! {
            frame = socket.recv() => match frame {
                Some(ControlFrame::Ready { bound }) => {
                    attach.report(ReadyReport::Ready { bound });
                }
                Some(ControlFrame::Failed { message }) => {
                    attach.report(ReadyReport::Failed { message });
                }
                None => return,
            }
        }
    }
}
""",
    ),
    FixtureFile(
        BULK_TRANSFER_RS,
        walk.CLASS_WALKED,
        """\
use std::collections::VecDeque;
use std::sync::{Mutex, MutexGuard};

struct QueuedJob {
    id: u64,
}

struct LaneInner {
    queue: VecDeque<QueuedJob>,
}

struct SharedLane {
    inner: Mutex<LaneInner>,
}

impl SharedLane {
    fn lock(&self) -> MutexGuard<'_, LaneInner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn cancel(&self, id: u64) -> bool {
        let mut inner = self.lock();
        let removed = inner.queue.iter().position(|job| job.id == id).and_then(|pos| inner.queue.remove(pos));
        removed.is_some()
    }

    fn withdraw_queued(&self, id: u64) -> bool {
        let removed = {
            let mut inner = self.lock();
            inner.queue.iter().position(|job| job.id == id).and_then(|pos| inner.queue.remove(pos))
        };
        removed.is_some()
    }
}
""",
    ),
    FixtureFile(
        BUS_RS,
        walk.CLASS_WALKED,
        """\
use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, MutexGuard};

type SubId = u64;

struct Subscriber {
    dirs: HashSet<String>,
}

struct ScopeInner {
    subscribers: HashMap<SubId, Subscriber>,
    scopes: HashMap<String, HashSet<SubId>>,
}

pub struct ScopeRegistry {
    inner: Mutex<ScopeInner>,
}

impl ScopeRegistry {
    fn lock(&self) -> MutexGuard<'_, ScopeInner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn unsubscribe(&self, id: SubId, dir: &str) -> bool {
        let dir = dir.to_string();
        let mut inner = self.lock();
        if let Some(sub) = inner.subscribers.get_mut(&id) {
            sub.dirs.remove(&dir);
        }
        Self::drop_scope_member(&mut inner, &dir, id)
    }

    pub fn unregister(&self, id: SubId) -> bool {
        let mut inner = self.lock();
        let Some(sub) = inner.subscribers.remove(&id) else {
            return false;
        };
        sub.dirs.iter().any(|dir| Self::drop_scope_member(&mut inner, dir, id))
    }

    fn drop_scope_member(inner: &mut ScopeInner, dir: &str, id: SubId) -> bool {
        if let Some(set) = inner.scopes.get_mut(dir) {
            set.remove(&id);
            if set.is_empty() {
                inner.scopes.remove(dir);
                return true;
            }
        }
        false
    }
}
""",
    ),
    FixtureFile(
        CONTROL_CLIENT_SESSIONS_RS,
        walk.CLASS_WALKED,
        """\
use chan_library::client_sessions::{ClientInfo, ClientSessions};

pub struct ControlCtx {
    registry: ClientSessions,
}

fn handle_client_self(ctx: &ControlCtx, selected: String, name: Option<String>) -> Result<ClientInfo, String> {
    let registry = &ctx.registry;
    let changing = name.is_some();
    let result = (|| {
        let client = if changing {
            registry.rename(&selected, name.as_deref())?
        } else {
            registry.info(&selected)?
        };
        Ok(client)
    })();
    result
}
""",
    ),
    FixtureFile(
        PATH_LOCKS_RS,
        walk.CLASS_WALKED,
        """\
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

struct LockEntry {
    users: usize,
}

pub(crate) struct PathLocks {
    inner: Mutex<HashMap<String, LockEntry>>,
}

impl PathLocks {
    fn map(&self) -> MutexGuard<'_, HashMap<String, LockEntry>> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }
}

pub(crate) struct PathGuard {
    locks: Arc<PathLocks>,
    path: String,
    guard: Option<u64>,
}

impl Drop for PathGuard {
    fn drop(&mut self) {
        let mut locks = self.locks.map();
        drop(self.guard.take());
        if let Some(entry) = locks.get_mut(&self.path) {
            entry.users -= 1;
            if entry.users == 0 {
                locks.remove(&self.path);
            }
        }
    }
}
""",
    ),
    FixtureFile(
        ROUND_TRIP_BUS_RS,
        walk.CLASS_WALKED,
        """\
use std::collections::HashMap;
use std::sync::Mutex;

use tokio::sync::oneshot;

pub(crate) struct RoundTripBus<T> {
    pending: Mutex<HashMap<String, oneshot::Sender<T>>>,
}

impl<T> RoundTripBus<T> {
    pub(crate) fn cancel(&self, id: &str) {
        self.pending.lock().expect("round-trip bus poisoned").remove(id);
    }

    pub(crate) fn complete(&self, id: &str, reply: T) -> bool {
        let sender = self.pending.lock().expect("round-trip bus poisoned").remove(id);
        match sender {
            Some(tx) => tx.send(reply).is_ok(),
            None => false,
        }
    }
}
""",
    ),
    FixtureFile(
        STANDALONE_MUTATIONS_RS,
        walk.CLASS_WALKED,
        """\
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, Weak};

struct TicketState {
    in_flight: bool,
}

struct BusInner {
    tickets: HashMap<u64, TicketState>,
}

pub struct MutationTicket {
    id: u64,
    inner: Weak<Mutex<BusInner>>,
}

impl Drop for MutationTicket {
    fn drop(&mut self) {
        if let Some(inner) = self.inner.upgrade() {
            let mut inner = inner.lock().unwrap_or_else(|e| e.into_inner());
            if inner.tickets.get(&self.id).is_some_and(|state| state.in_flight) {
                inner.tickets.remove(&self.id);
            }
        }
    }
}

pub struct StandaloneMutationBus {
    inner: Arc<Mutex<BusInner>>,
}

impl StandaloneMutationBus {
    fn lock(&self) -> MutexGuard<'_, BusInner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn cancel(&self, ticket: MutationTicket) {
        self.lock().tickets.remove(&ticket.id);
    }
}
""",
    ),
    FixtureFile(
        STANDALONE_WATCH_RS,
        walk.CLASS_WALKED,
        """\
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use notify::Watcher;

struct Watch {
    scopes: usize,
    watched: PathBuf,
}

struct ActorState {
    watcher: notify::RecommendedWatcher,
    desired: HashSet<String>,
    pending: HashSet<String>,
    scopes: HashMap<String, PathBuf>,
    watches: HashMap<PathBuf, Watch>,
}

impl ActorState {
    fn try_attach(&mut self, dir: &str, abs: PathBuf, canonical: PathBuf) {
        if let Some(watch) = self.watches.get_mut(&canonical) {
            watch.scopes += 1;
            self.pending.remove(dir);
            self.scopes.insert(dir.to_string(), canonical);
            return;
        }
        match self.watcher.watch(&abs, notify::RecursiveMode::NonRecursive) {
            Ok(()) => {
                self.pending.remove(dir);
                self.watches.insert(canonical.clone(), Watch { scopes: 1, watched: abs });
                self.scopes.insert(dir.to_string(), canonical);
            }
            Err(_error) => {}
        }
    }

    fn release_scope(&mut self, dir: &str) {
        let Some(canonical) = self.scopes.remove(dir) else {
            return;
        };
        let Some(watch) = self.watches.get_mut(&canonical) else {
            return;
        };
        watch.scopes = watch.scopes.saturating_sub(1);
        if watch.scopes == 0 {
            if let Some(watch) = self.watches.remove(&canonical) {
                let _ = self.watcher.unwatch(&watch.watched);
            }
        }
    }

    fn detach(&mut self, dir: &str) {
        self.desired.remove(dir);
        self.pending.remove(dir);
        self.release_scope(dir);
    }
}
""",
    ),
    FixtureFile(
        SURVEY_RS,
        walk.CLASS_WALKED,
        """\
use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;

struct Turn {
    ticket: u64,
}

pub struct SurveyBus {
    queues: Mutex<HashMap<String, VecDeque<Turn>>>,
}

impl SurveyBus {
    fn finish_turn(&self, key: &String, ticket: u64) {
        let mut queues = self.queues.lock().unwrap_or_else(|error| error.into_inner());
        let Some(queue) = queues.get_mut(key) else {
            return;
        };
        let Some(pos) = queue.iter().position(|turn| turn.ticket == ticket) else {
            return;
        };
        queue.remove(pos);
        if queue.is_empty() {
            queues.remove(key);
        }
    }
}
""",
    ),
    FixtureFile(
        UTIL_RS,
        walk.CLASS_WALKED,
        """\
pub(crate) fn slugify_for_filename(input: &str) -> String {
    let mut out: String = input.chars().map(|c| if c.is_alphanumeric() { c } else { '-' }).collect();
    while out.ends_with('-') {
        out.pop();
    }
    while out.starts_with('-') {
        out.remove(0);
    }
    out
}
""",
    ),
    FixtureFile(
        WINDOW_BUS_RS,
        walk.CLASS_WALKED,
        """\
use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard};

pub struct ExportJob;

pub struct WindowBus {
    identifications: Mutex<HashMap<String, u64>>,
    exports: Mutex<HashMap<String, ExportJob>>,
}

impl WindowBus {
    fn lock_identifications(&self) -> MutexGuard<'_, HashMap<String, u64>> {
        self.identifications.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn lock_exports(&self) -> MutexGuard<'_, HashMap<String, ExportJob>> {
        self.exports.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn retire_identification(&self, id: &str) {
        self.lock_identifications().remove(id);
    }

    pub async fn retire_export(&self, id: &str) -> bool {
        let job = self.lock_exports().remove(id);
        job.is_some()
    }

    pub(crate) fn retire_export_now(&self, id: &str) -> bool {
        let job = self.lock_exports().remove(id);
        job.is_some()
    }

    pub(crate) async fn retire_export_if_quiet_elapsed(&self, id: &str) -> bool {
        self.lock_exports().remove(id);
        true
    }

    pub(crate) fn complete(&self, request_id: &str) -> bool {
        self.lock_exports().remove(request_id);
        true
    }
}
""",
    ),
)


SERVER_FILES = (
    FixtureFile(LIB_RS, walk.CLASS_WALKED, crate_root()),
    FixtureFile(
        GATE_MOD_RS,
        walk.CLASS_TRUSTED,
        "mod host;\npub(crate) mod read;\n\npub(crate) use host::GateTicket;\npub(crate) use read::ReadView;\n"
        "pub(crate) struct FilesystemUpload;\n",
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
    FixtureFile(ROUTES_RS, walk.CLASS_WALKED, "\n".join(ROUTE_DECLARATIONS) + "\n\n" + ROUTES_BODY),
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
    let view = state.workspace.read_view(); // gate-probe: read
    let _ = view.map(|v| (v.read_text("a.md").is_ok(), v.list("").is_ok()));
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
    pub(crate) standalone_files: Option<std::sync::Arc<StandaloneFilesState>>,
}

pub(crate) struct StandaloneFilesState {
    pub(crate) fs: chan_workspace::MiniWorkspace,
}

pub(crate) struct StandaloneDrafts {
    pub(crate) store: chan_workspace::DraftStore,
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
)
SERVER_FILES += OUTPUT_FILES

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

    def test_whitespace_only_stderr_on_clean_exit_is_an_oracle_error(self) -> None:
        # Only an exactly empty stderr passes; a lone newline is output too.
        for stderr in ("\n", " ", "\r\n", "\t\n\n"):
            with self.subTest(stderr=stderr):
                self.assertEqual(walk.classify_oracle("a.rs", 0, stderr).status, "error")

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


# One input per fatal lexer code, unterminated as the code names, and where
# rustfmt reports it.
FATAL_LEXER_INPUTS = {
    "E0748": ('fn f() { let s = r#"abc; }\n', 1, 18),
    "E0758": ("fn f() {} /* open\n", 1, 11),
    "E0762": ("fn f() { let c = '\\\n", 1, 18),
    "E0763": ("fn f() { let b = b'ab; }\n", 1, 19),
    "E0765": ('fn f() { let s = "abc; }\n', 1, 18),
    "E0766": ('fn f() { let s = b"abc; }\n', 1, 19),
    "E0767": ('fn f() { let s = c"abc; }\n', 1, 19),
}


class RustfmtFatalLexerTests(unittest.TestCase):
    """The pinned rustfmt exits 101, not 1, after a fatal lexer diagnostic;
    the walk reads it as the input's syntax error at its location."""

    def test_each_fatal_lexer_code_exits_101_located_and_fails(self) -> None:
        self.assertEqual(set(FATAL_LEXER_INPUTS), set(walk.FATAL_LEX_CODES))
        cwd = walk.oracle_cwd(ROOT)
        env = {name: value for name, value in clean_env().items() if name != "RUSTUP_TOOLCHAIN"}
        for code, (text, line, col) in sorted(FATAL_LEXER_INPUTS.items()):
            with self.subTest(code=code):
                completed = subprocess.run(
                    walk.oracle_command("rustfmt"),
                    input=text.encode("utf-8"),
                    stdout=subprocess.DEVNULL,
                    stderr=subprocess.PIPE,
                    cwd=cwd,
                    env=env,
                    timeout=120,
                    check=False,
                )
                stderr = completed.stderr.decode("utf-8", "replace")
                self.assertEqual(completed.returncode, 101, stderr)
                outcome = walk.classify_oracle("a.rs", completed.returncode, stderr)
                self.assertEqual((outcome.status, outcome.line, outcome.col), ("fail", line, col), stderr)
                self.assertTrue(outcome.detail.startswith(f"error[{code}]: "), outcome.detail)
                outcomes, fed = walk.run_oracle({"a.rs": text.encode("utf-8")}, "rustfmt", cwd)
                self.assertEqual(fed, {"a.rs"})
                self.assertEqual([(o.status, o.line, o.col) for o in outcomes], [("fail", line, col)])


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


UNKNOWN_KEY = "zzz_unknown_key"


def spot_of(text: str, needle: str, first_line: int) -> tuple[int, int]:
    """The 1-based line and column where `needle` starts in `text`, a
    snippet whose first line is line `first_line` of its file."""
    index = text.index(needle)
    return first_line + text.count("\n", 0, index), index - (text.rfind("\n", 0, index) + 1) + 1


def column_of(text: str, line: int, needle: str) -> int:
    """The 1-based column of `needle` on line `line` of `text`."""
    return text.splitlines()[line - 1].index(needle) + 1


class SeedCase(FixtureCase):
    """A fixture case whose rustfmt runs reuse each identical file's verdict,
    as the name rule cases do."""

    def setUp(self) -> None:
        super().setUp()
        patcher = mock.patch.object(walk, "run_oracle", cached_run_oracle)
        patcher.start()
        self.addCleanup(patcher.stop)

    def fresh(self) -> FixtureTree:
        tree = FixtureTree()
        self.addCleanup(tree.cleanup)
        return tree

    def assertAt(self, result: walk.WalkResult, expected: set) -> list:
        """Exactly the (rule, file, line, col) findings of `expected`; returns
        the findings."""
        rendered = "\n".join(finding.render() for finding in result.findings) or "(no findings)"
        self.assertEqual(result.oracle_errors, [])
        self.assertEqual({(f.rule, f.file, f.line, f.col) for f in result.findings}, expected, rendered)
        return result.findings


class CfgSpellingTests(SeedCase):
    """Every spelling rustc accepts for a `cfg` attribute, a `cfg_attr` and
    `cfg!` reaches the key check, whether or not a traversal reads the item
    it is on: an unknown key is a finding at the key, and the same spelling
    with a known key stays clean."""

    # `{key}` is the predicate's key; `{tag}` keeps each item's name its own.
    SPELLINGS = {
        "raw cfg": "#[r#cfg({key})]\nfn spelled_{tag}() {{}}\n",
        "cfg inside unsafe": "#[unsafe(cfg({key}))]\nfn spelled_{tag}() {{}}\n",
        "raw cfg yielded by cfg_attr": "#[cfg_attr(unix, r#cfg({key}))]\nfn spelled_{tag}() {{}}\n",
        "raw cfg_attr": "#[r#cfg_attr(unix, cfg({key}))]\nfn spelled_{tag}() {{}}\n",
        "nested cfg_attr that never yields": "#[cfg_attr(windows, cfg_attr(unix, unsafe(r#cfg({key}))))]\nfn spelled_{tag}() {{}}\n",
        "item no traversal reads": "#[cfg(any())]\nmod never_{tag} {{\n    #[cfg_attr(unix, r#cfg({key}))]\n    fn spelled() {{}}\n}}\n",
        "raw key": "#[cfg(r#{key})]\nfn spelled_{tag}() {{}}\n",
        "parenthesized macro": "fn spelled_{tag}() -> bool {{\n    cfg!({key})\n}}\n",
        "brace macro": "fn spelled_{tag}() -> bool {{\n    cfg!{{{key}}}\n}}\n",
        "bracket macro": "fn spelled_{tag}() -> bool {{\n    cfg![{key}]\n}}\n",
        "raw macro": "fn spelled_{tag}() -> bool {{\n    r#cfg!({key})\n}}\n",
        "core macro": "fn spelled_{tag}() -> bool {{\n    core::cfg!({key})\n}}\n",
        "std macro from the root": "fn spelled_{tag}() -> bool {{\n    ::std::cfg!{{{key}}}\n}}\n",
    }

    def plant(self, tree: FixtureTree, key: str) -> dict[str, tuple[int, int]]:
        """Every spelling appended to a walked file with `key`; the line and
        column of each key."""
        spots = {}
        for tag, (label, template) in enumerate(self.SPELLINGS.items()):
            text = template.format(key=key, tag=tag)
            line = tree.append(UPLOAD_TESTS_RS, text)
            spots[label] = spot_of(text, f"r#{key}" if f"r#{key}" in text else key, line)
        return spots

    def test_unknown_key_in_every_spelling_is_a_finding_at_the_key(self) -> None:
        spots = self.plant(self.tree, UNKNOWN_KEY)
        result = self.tree.walk()
        found = {
            (finding.line, finding.col)
            for finding in result.findings
            if (finding.rule, finding.file, finding.message) == ("cfg", UPLOAD_TESTS_RS, f"unknown cfg key `{UNKNOWN_KEY}`")
        }
        for label, spot in spots.items():
            with self.subTest(spelling=label):
                self.assertIn(spot, found)
        self.assertAt(result, {("cfg", UPLOAD_TESTS_RS, line, col) for line, col in spots.values()})

    def test_known_key_in_every_spelling_stays_clean(self) -> None:
        self.plant(self.tree, "unix")
        self.assertClean(self.tree.walk())

    def test_a_path_to_cfg_or_cfg_attr_is_not_the_attribute(self) -> None:
        # rustc reads conditional compilation from the plain names only, and
        # refuses `#[core::cfg(..)]` as an attribute: it names the macro.
        seeds = (
            ("core::cfg", "#[core::cfg(unix)]\nfn qualified_0() {}\n", "#"),
            ("::std::cfg", "#[::std::cfg(unix)]\nfn qualified_1() {}\n", "#"),
            ("core::cfg_attr", "#[core::cfg_attr(unix, allow(dead_code))]\nfn qualified_2() {}\n", "#"),
            ("std::cfg", "#[cfg_attr(unix, std::cfg(unix))]\nfn qualified_3() {}\n", "std::cfg"),
        )
        expected = set()
        for path, text, anchor in seeds:
            line, col = spot_of(text, anchor, self.tree.append(UPLOAD_TESTS_RS, text))
            expected.add((path, line, col))
        result = self.tree.walk()
        self.assertAt(result, {("cfg", UPLOAD_TESTS_RS, line, col) for _path, line, col in expected})
        for path, line, _col in expected:
            with self.subTest(path=path):
                message = next(finding.message for finding in result.findings if finding.line == line)
                self.assertIn(f"`{path}` is not the built-in", message)

    def test_raw_probe_key_still_marks_a_probe_gated_module(self) -> None:
        for declaration in (
            '#[cfg(r#chan_gate_probe = "read")]\nmod extra_probe;\n',
            '#[cfg_attr(all(), r#cfg(r#chan_gate_probe = "read"))]\nmod extra_probe;\n',
        ):
            with self.subTest(declaration=declaration):
                tree = self.fresh()
                line = tree.append(LIB_RS, declaration)
                tree.write(f"{SERVER}/extra_probe.rs", "fn probe() {}\n")
                result = tree.walk()
                self.assertFinding(result, "probe-module", LIB_RS, line + 1)
                self.assertOnly(result, {("probe-module", LIB_RS), ("unreached", f"{SERVER}/extra_probe.rs")})

    def test_cfg_macro_renamed_by_an_import_is_checked(self) -> None:
        # rustc compiles `use std::cfg as when;` and then `when!(..)`; the
        # rename resolves through the name rules, at module and block level.
        self.tree.inject(FILES_RS, "use std::cfg as when;\n")
        body = (
            f"let _ = when!({UNKNOWN_KEY});\nlet _ = when!(unix);\n"
            f"use core::cfg as gated;\nlet _ = gated![{UNKNOWN_KEY}];\nlet _ = gated![unix];\n"
        )
        line = self.tree.inject(FILES_RS, body, fn="api_files")
        text = self.tree.read(FILES_RS)
        findings = self.assertAt(
            self.tree.walk(walk.MODE_FULL),
            {("cfg", FILES_RS, number, column_of(text, number, UNKNOWN_KEY)) for number in (line, line + 3)},
        )
        for finding in findings:
            self.assertIn(f"unknown cfg key `{UNKNOWN_KEY}`", finding.message)


class HiddenSourceTests(SeedCase):
    """Source the module walk cannot follow is a finding in each spelling
    rustc accepts: a `#[path]` outside a module item the walk reads, a `mod`
    keyword a macro can splice into an out-of-line module, a raw
    `r#include!` and an `include!` renamed by an import; a `#[path]` inline
    module the walk follows and macros that only look alike stay clean."""

    # Each seed appended to a walked file, with the text each finding starts
    # at; `#` is the attribute's.
    SEEDS = {
        "path in a macro_rules definition invoked with mod": (
            "macro_rules! sneak {\n    ($kw:ident, $name:ident) => {\n"
            '        #[path = "../../outside.rs"]\n        $kw $name;\n    };\n}\nsneak!(mod, secret);\n',
            ("#[path", "mod, secret"),
        ),
        "path passed to a macro as a fragment": (
            "macro_rules! sneak_attr {\n    ($attr:ident, $kw:ident, $name:ident) => {\n"
            '        #[$attr = "../../outside.rs"]\n        $kw $name;\n    };\n}\nsneak_attr!(path, mod, secret);\n',
            ("mod, secret",),
        ),
        "path in a fn body": ('fn tucked() {\n    #[path = "../../elsewhere"]\n    mod inner {}\n}\n', ("#[path",)),
        "path yielded by cfg_attr in a macro invocation": (
            'tucked_again! {\n    #[cfg_attr(unix, path = "../../outside.rs")]\n    mod secret {}\n}\n',
            ("#[cfg_attr",),
        ),
        "raw include": ('fn pulled() {\n    r#include!("../../outside.rs");\n}\n', ("r#include",)),
    }

    def test_each_hidden_source_spelling_is_a_finding(self) -> None:
        for label, (text, anchors) in self.SEEDS.items():
            with self.subTest(seed=label):
                tree = self.fresh()
                line = tree.append(FILES_RS, text)
                self.assertAt(
                    tree.walk(),
                    {("hidden-module", FILES_RS, *spot_of(text, anchor, line)) for anchor in anchors},
                )

    def test_include_renamed_by_an_import_is_a_finding(self) -> None:
        # rustc compiles each of these and reads the file into the module.
        self.tree.inject(FILES_RS, "use std::include as inc;\n")
        self.tree.inject(STATE_RS, "pub(crate) use std::include as spliced;\n")
        body = (
            'inc!("../../outside1.rs");\nuse core::include as pull;\npull!("../../outside2.rs");\n'
            'crate::state::spliced!("../../outside3.rs");\ncore::include!("../../outside4.rs");\n'
        )
        line = self.tree.inject(FILES_RS, body, fn="api_files")
        text = self.tree.read(FILES_RS)
        spots = {
            (line, "inc!"),
            (line + 2, "pull!"),
            (line + 3, "spliced!"),
            (line + 4, "include!"),
        }
        findings = self.assertAt(
            self.tree.walk(walk.MODE_FULL),
            {("hidden-module", FILES_RS, number, column_of(text, number, needle)) for number, needle in spots},
        )
        for finding in findings:
            self.assertIn("`include!` pulls in source the module walk cannot see", finding.message)

    def test_followed_path_modules_and_lookalike_macros_stay_clean(self) -> None:
        self.tree.append(
            FILES_RS,
            '#[path = "routes"]\nmod inline_routes {}\n\n'
            "macro_rules! forward {\n    ($(#[$meta:meta])* $item:item) => {\n        $(#[$meta])* $item\n    };\n}\n"
            "forward! {\n    #[allow(dead_code)]\n    fn forwarded() {}\n}\n\n"
            "fn holder() {\n    mod inner {\n        pub(super) fn f() {}\n    }\n}\n",
        )
        self.tree.inject(FILES_RS, "use std::concat as glue;\n")
        self.tree.inject(FILES_RS, 'let _ = glue!("a", "b");\nuse std::stringify as named;\nlet _ = named!(x);\n', fn="api_files")
        self.assertClean(self.tree.walk(walk.MODE_FULL))


class StoredBuilderTests(SeedCase):
    """A builder stored in a local is pinned through every local rebound to
    it, as the direct form is, and leaving its option and terminal chains is
    a finding where it escapes. The seeds sit in the fixture's
    `ensure_unix_discovery_dir`, whose `DirBuilder` an output exception pins
    to `&dir`."""

    FN = "fn ensure_unix_discovery_dir"
    OPTION = "            builder.mode(0o700);\n"
    TERMINAL = "            if let Err(create_err) = builder.create(&dir) {\n"

    def seeded(self, old: str, new: str) -> tuple[str, walk.WalkResult]:
        tree = self.fresh()
        tree.replace(DEVSERVER_HANDOFF_RS, old, new)
        return tree.read(DEVSERVER_HANDOFF_RS), tree.walk(walk.MODE_FULL)

    def test_a_rebound_builder_writing_elsewhere_keeps_its_write_denied(self) -> None:
        text, result = self.seeded(
            self.OPTION, self.OPTION + '            let alias = &builder;\n            let _ = alias.create("/evil/pwned");\n'
        )
        builder = line_of(text, "std::fs::DirBuilder::new()")
        findings = self.assertAt(
            result,
            {
                ("denied-path", DEVSERVER_HANDOFF_RS, builder, column_of(text, builder, "new()")),
                ("exception-stale", DEVSERVER_HANDOFF_RS, line_of(text, self.FN), column_of(text, line_of(text, self.FN), self.FN)),
            },
        )
        denied = next(finding for finding in findings if finding.rule == "denied-path")
        self.assertIn('destination `"/evil/pwned";&dir`', denied.message)

    def test_a_builder_reached_through_rebindings_is_pinned_as_the_direct_form(self) -> None:
        _text, result = self.seeded(
            self.TERMINAL,
            "            let moved = builder;\n            let borrowed = &moved;\n"
            "            if let Err(create_err) = borrowed.create(&dir) {\n",
        )
        self.assertClean(result)
        tree = self.fresh()
        tree.inject(
            FILES_RS,
            'let options = std::fs::OpenOptions::new();\nlet held = options;\nlet _ = held.create_new(true).open("p");\n',
            fn="api_files",
        )
        entry = walk.OutputException(FILES_RS, "api_files", "std::fs::OpenOptions::new", '"p"', "a seeded output")
        policy = dataclasses.replace(FIXTURE_POLICY, output_exceptions=[*FIXTURE_POLICY.output_exceptions, entry])
        self.assertClean(tree.walk(walk.MODE_FULL, policy))

    def test_option_statements_through_a_rebinding_stay_clean(self) -> None:
        _text, result = self.seeded(
            self.OPTION,
            self.OPTION + "            let tuned = &mut builder;\n            tuned.recursive(false);\n"
            "            let bits = 0o700 | 0o055;\n            builder.mode(bits);\n",
        )
        self.assertClean(result)

    def test_each_escape_is_a_finding_at_the_escape(self) -> None:
        # Each statement, placed after the option statement, and the name
        # that escapes on its last line.
        escapes = {
            "passed as an argument": ("            consume(&builder);\n", "builder"),
            "returned": ("            return builder;\n", "builder"),
            "captured into a struct": ("            let _ = Holder { builder };\n", "builder"),
            "captured into a closure": ("            let later = move || builder;\n", "builder"),
            "used by a closure that takes the destination": (
                "            let make = |path: &std::path::Path| builder.create(path);\n", "builder"
            ),
            "bound to an option chain's result": ("            let tuned = builder.recursive(true);\n", "builder"),
            "through a rebinding": ("            let alias = &mut builder;\n            consume(alias);\n", "alias"),
        }
        for label, (statement, name) in escapes.items():
            with self.subTest(escape=label):
                text, result = self.seeded(self.OPTION, self.OPTION + statement)
                line = line_of(text, statement.splitlines()[-1].strip())
                findings = self.assertAt(
                    result, {("builder-escape", DEVSERVER_HANDOFF_RS, line, column_of(text, line, name))}
                )
                self.assertIn(f"`{name}` holds the `std::fs::DirBuilder::new` builder", findings[0].message)

    def test_a_stored_builder_in_a_macro_invocation_escapes(self) -> None:
        # A macro may turn its argument tokens into any use of the builder,
        # so even an option chain written there as a statement is an escape.
        statements = {
            "an option statement in parentheses": "            evil_opt!(builder.mode(0o700););\n",
            "an option statement in brackets": "            evil_opt![builder.mode(0o700);];\n",
            "an option statement in braces": "            evil_opt! { builder.mode(0o700); }\n",
            "a macro named by its path": "            crate::evil_opt!(builder.mode(0o700););\n",
            "a nested group in the arguments": "            evil_opt!({ builder.mode(0o700); });\n",
        }
        for label, statement in statements.items():
            with self.subTest(form=label):
                text, result = self.seeded(self.OPTION, statement)
                line = line_of(text, statement.strip())
                findings = self.assertAt(
                    result, {("builder-escape", DEVSERVER_HANDOFF_RS, line, column_of(text, line, "builder"))}
                )
                self.assertIn("`builder` holds the `std::fs::DirBuilder::new` builder", findings[0].message)
        with self.subTest(form="a terminal call in the arguments"):
            statement = "            if let Err(create_err) = evil_create!(builder.create(&dir)) {\n"
            text, result = self.seeded(self.TERMINAL, statement)
            builder = line_of(text, "std::fs::DirBuilder::new()")
            line = line_of(text, statement.strip())
            self.assertAt(
                result,
                {
                    ("builder-escape", DEVSERVER_HANDOFF_RS, line, column_of(text, line, "builder")),
                    ("denied-path", DEVSERVER_HANDOFF_RS, builder, column_of(text, builder, "new()")),
                    ("exception-stale", DEVSERVER_HANDOFF_RS, line_of(text, self.FN), column_of(text, line_of(text, self.FN), self.FN)),
                },
            )

    def test_a_direct_option_statement_beside_a_macro_stays_clean(self) -> None:
        _text, result = self.seeded(
            self.OPTION, self.OPTION + '            tracing::debug!(?dir, "creating the discovery directory");\n'
        )
        self.assertClean(result)


def probe_checker():
    """check-path-gate-probes.py, loaded as its own tests load it, for the
    planted-site reader the probe compiles rely on."""
    path = Path(__file__).resolve().with_name("check-path-gate-probes.py")
    spec = importlib.util.spec_from_file_location("check_path_gate_probes", path)
    assert spec and spec.loader
    module = importlib.util.module_from_spec(spec)
    # dataclasses resolves string annotations through the module's entry.
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    return module


class ProbeFixtureFormatTests(unittest.TestCase):
    def marked(self, probes, text: str, source: str) -> dict[str, tuple[int, int, str]]:
        """Each marked site's line, column and the identifier there."""
        lines = text.split("\n")
        found = {}
        for value, site in probes.planted_sites(text, source).items():
            word = re.match(r"\w*", lines[site.line - 1][site.column - 1 :])
            found[value] = (site.line, site.column, word.group() if word else "")
        return found

    def test_probe_module_keeps_its_seven_sites_through_rustfmt(self) -> None:
        # The checked-in probe module is formatted, so the fixture's must keep
        # every marker on its access's line once the pinned rustfmt formats it.
        rustfmt = shutil.which("rustfmt")
        if rustfmt is None:
            self.fail("rustfmt is not on PATH; the fixture's probe module needs the pinned formatter")
        text = FIXTURE[PROBE_RS]
        env = clean_env()
        env.pop("RUSTUP_TOOLCHAIN", None)
        result = subprocess.run(
            [rustfmt, "--edition", "2021", "--emit", "stdout"],
            input=text.encode("utf-8"),
            capture_output=True,
            cwd=ROOT,
            env=env,
            timeout=120,
            check=False,
        )
        self.assertEqual((result.returncode, result.stderr.decode("utf-8", "replace")), (0, ""))
        formatted = result.stdout.decode("utf-8")
        probes = probe_checker()
        original = self.marked(probes, text, "the fixture's probe module")
        self.assertEqual(
            {value: word for value, (_line, _col, word) in original.items()},
            {probe.value: probe.identifier for probe in probes.PROBES},
        )
        self.assertEqual(sorted(original), sorted(walk.DEFAULT_POLICY.probe_values))
        try:
            kept = self.marked(probes, formatted, "rustfmt's output")
        except probes.CannotRun as error:
            self.fail(f"formatting moved a marked site: {error}")
        self.assertEqual(kept, original)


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
            "content": 60, "sidecar": 10, "settings": 10, "derived": 15, "recovery": 10,
            "handles": 18, "raw-paths": 8, "maintenance": 11, "plans": 11, "reads": 85,
        })
        self.assertEqual(len(walk.DEFAULT_POLICY.inventory), 238)


# The writer inventory's classes, name by class, written out from its
# specification rather than read from the checker. The checker's table must
# equal it whole, and the member seeds take their classes from it, so a name
# moved from one class to another in the checker fails here instead of
# moving its seed along.
WRITTEN_INVENTORY = {
    "content": (
        "stage_atomic_stream", "commit_staged", "commit_staged_create_only", "stage_create_stream",
        "commit_staged_create_new", "commit_staged_judged", "publish_staged_text_judged", "write_atomic_stream",
        "create_atomic_stream", "write_atomic_stream_judged", "write_text", "create_file", "write_text_if_unchanged",
        "write_text_if_unchanged_reported", "write_text_judged_reported", "write_bytes", "create_bytes", "create_dir",
        "create_dir_new", "remove", "remove_if_empty", "trash_restore", "trash_purge", "trash_empty", "import_contacts",
        "import_contacts_with", "rename", "copy", "rename_with_link_rewrite", "rename_with_link_rewrite_checked",
        "rename_with_link_rewrite_with", "promote_draft", "ensure_writable",
        "create_file_in_existing", "create_file_in_existing_reported", "write_text_reported", "make_folder",
        "remove_owned_folder", "feed_stage", "sync_staged_create", "sync_staged_replace", "sync_staged_judged",
        "rename_planned", "stage_copy", "publish_staged_copy", "discard_removal", "remove_planned", "stage_removal",
        "discard_staged", "remove_staged", "recopy_drifted", "remove_verified", "release_leftovers",
        "stage_promotion", "publish_promotion", "settle_promotion", "discard_promotion", "apply_contact",
        "rewrite_candidate", "publish_move",
    ),
    "sidecar": (
        "create_draft", "keep_recovered_draft", "create_draft_dir", "discard_draft", "discard_broken_draft",
        "put_session", "delete_session", "retire_promoted_draft", "publish_recovered_original",
        "reprove_recovered_draft",
    ),
    "settings": (
        "set_semantic_enabled", "set_semantic_model", "clear_semantic_index", "set_reports_enabled",
        "set_excluded_dirs", "set_screensaver_enabled", "set_screensaver_timeout_secs", "set_screensaver_theme",
        "update_screensaver", "set_screensaver_pin_hash",
    ),
    "derived": (
        "reindex", "reindex_with", "reindex_with_aggression", "run_full_rebuild_pass", "index_file",
        "index_file_or_source_error", "forget_file", "forget_subtree", "replay_pending_writes", "reconcile", "boot",
        "refresh_persisted_report_if_owed", "prepare_report", "record_renames", "forget_removed",
    ),
    "recovery": (
        "stop_open_recovery", "set_recovery_driver", "clear_recovery_driver", "request_recovery",
        "request_policy_recovery", "begin_recovery", "finish_recovery", "revalidate_root", "watch",
        "replay_moves",
    ),
    "handles": (
        "draft_files", "pin_draft", "begin_draft_lifecycle", "editor_sessions", "graph", "listed_files", "scope_policy",
        "read_bytes_bounded", "read_bytes_bounded_slice", "read_cold_text", "open_stage_in_existing",
        "open_create_stage_in_existing", "copy_source", "copy_folder", "reserve_removal",
        "try_begin_draft_lifecycle", "move_store", "stage_recovered_original",
    ),
    "raw-paths": (
        "root", "canonical_root", "resolve_physical_path", "resolve_write_target", "resolve_physical_dir", "paths",
        "drafts_dir", "report_jsonl_path",
    ),
    "maintenance": (
        "ensure_root_available", "report", "report_cancelable", "report_if_available", "report_for_prefix",
        "report_for_prefix_cancelable", "report_for_files", "report_for_files_cancelable", "report_for_dir",
        "language_page", "trash_list",
    ),
    "plans": (
        "missing_folders", "plan_rename", "plan_removal", "verify_removal", "rewrite_candidates",
        "plan_promotion", "plan_contacts_import", "verify_promotion_source", "classify_side",
        "preview_rewrite", "plan_move",
    ),
    "reads": (
        "bootstrap", "bootstrap_dir", "classify_workspace_path", "contacts", "contacts_filtered", "dashboard_snapshot",
        "display_name", "draft_id", "draft_preflight", "effective_excluded_dirs", "effective_search_mode",
        "excluded_dirs", "exists", "file_report", "generation", "get_session", "global_excluded_dirs", "indexed_paths",
        "indexed_path_set", "index_reader_generation", "index_stats", "inspect_draft", "is_dir", "is_reindexing",
        "judged_look", "judge_file", "link_targets", "list", "list_drafts", "list_sessions", "list_tree",
        "list_tree_filtered_unified", "list_tree_filtered_unified_cancelable", "list_tree_prefix",
        "list_tree_prefix_filtered_unified", "list_tree_prefix_unified", "list_tree_prefix_unified_cancelable",
        "list_tree_unified", "list_tree_unified_cancelable", "look", "metadata_key", "needs_rebuild",
        "needs_replay_writes", "next_untitled_draft_name", "num_indexed", "parent_lists_name", "pending_writes",
        "physical_path_to_virtual", "preflight_rename", "read", "readiness", "read_link_contents", "read_staged_text",
        "read_text", "read_text_with_stat", "read_text_with_stat_bounded", "read_text_with_stat_bounded_from",
        "read_text_with_stat_chunked", "ready_report", "recovery_is_unowned", "recovery_status", "report_progress",
        "report_ready", "reports_enabled", "resolve_free_name", "resolve_free_name_excluding", "resolve_link",
        "screensaver_enabled", "screensaver_pin_hash", "screensaver_theme", "screensaver_timeout_secs", "search",
        "semantic_enabled", "semantic_model", "semantic_model_note", "sniff_is_text", "staged_folder_is_named", "stat",
        "transfer_max_bytes", "try_exists", "walk_filter", "workspace_search", "workspace_search_cancelable",
        "writable_hint", "writable_target",
    ),
}


def written_inventory() -> dict[str, str]:
    """WRITTEN_INVENTORY as name -> class; a name written twice fails."""
    table: dict[str, str] = {}
    for klass, names in WRITTEN_INVENTORY.items():
        for name in names:
            if name in table:
                raise AssertionError(f"{name} is written under {table[name]} and {klass}")
            table[name] = klass
    return table


def inventory_differences(written: dict, checker: dict) -> list[str]:
    """One line per name whose class differs, naming both classes."""
    return [
        f"{name}: written {written.get(name, 'absent')}, checker {checker.get(name, 'absent')}"
        for name in sorted(set(written) | set(checker))
        if written.get(name) != checker.get(name)
    ]


class WrittenInventoryTests(unittest.TestCase):
    def test_written_inventory_has_the_base_class_sizes(self) -> None:
        self.assertEqual(
            {klass: len(names) for klass, names in WRITTEN_INVENTORY.items()},
            {
                "content": 60, "sidecar": 10, "settings": 10, "derived": 15, "recovery": 10,
                "handles": 18, "raw-paths": 8, "maintenance": 11, "plans": 11, "reads": 85,
            },
        )
        self.assertEqual(len(written_inventory()), 238)

    def test_checker_inventory_equals_the_written_inventory(self) -> None:
        written = written_inventory()
        checker = dict(walk.DEFAULT_POLICY.inventory)
        differences = inventory_differences(written, checker)
        self.assertEqual(checker, written, "inventory classes differ:\n" + "\n".join(differences))

    def test_a_writer_and_a_read_exchanged_are_both_named_with_their_classes(self) -> None:
        exchanged = written_inventory()
        exchanged["write_text_judged_reported"], exchanged["sniff_is_text"] = "reads", "content"
        self.assertEqual(
            inventory_differences(written_inventory(), exchanged),
            [
                "sniff_is_text: written reads, checker content",
                "write_text_judged_reported: written content, checker reads",
            ],
        )


class NestedImplInventoryTests(FixtureCase):
    """An inherent `impl Workspace` block counts wherever it sits, with its
    methods at depth one of their own block."""

    SEARCH_RS = f"{WORKSPACE}/workspace_search.rs"

    def assertExtraUnlisted(self, result: walk.WalkResult) -> None:
        self.assertEqual(len(FIXTURE_INVENTORY), 238)
        self.assertEqual(len(result.inventory), 239)
        line = line_of(self.tree.read(self.SEARCH_RS), "pub fn extra")
        finding = self.assertFinding(result, "inventory-unlisted", self.SEARCH_RS, line)
        self.assertIn("`pub fn extra`", finding.message)
        self.assertOnly(result, {("inventory-unlisted", self.SEARCH_RS)})

    def test_block_at_module_level_is_counted(self) -> None:
        self.tree.append(self.SEARCH_RS, "impl Workspace {\n    pub fn extra(&self) {}\n}\n")
        self.assertExtraUnlisted(self.tree.walk(walk.MODE_INVENTORY))

    def test_block_in_an_anonymous_const_initializer_is_counted(self) -> None:
        self.tree.append(
            self.SEARCH_RS, "const _: () = {\n    impl Workspace {\n        pub fn extra(&self) {}\n    }\n};\n"
        )
        self.assertExtraUnlisted(self.tree.walk(walk.MODE_INVENTORY))

    def test_block_in_a_nested_block_of_a_fn_body_is_counted(self) -> None:
        self.tree.append(
            self.SEARCH_RS,
            "fn helper() {\n    {\n        impl Workspace {\n            pub fn extra(&self) {}\n        }\n    }\n}\n",
        )
        self.assertExtraUnlisted(self.tree.walk(walk.MODE_INVENTORY))

    def test_block_in_a_closure_of_a_static_initializer_is_counted(self) -> None:
        self.tree.append(
            self.SEARCH_RS,
            "static HIDDEN: fn() = || {\n    impl crate::workspace::Workspace {\n        pub fn extra(&self) {}\n"
            "    }\n};\n",
        )
        self.assertExtraUnlisted(self.tree.walk(walk.MODE_INVENTORY))

    def test_block_in_a_counted_method_counts_at_its_own_depth_one(self) -> None:
        self.tree.replace(
            self.SEARCH_RS,
            "    pub fn search(&self) {}\n",
            "    pub fn search(&self) {\n        impl Workspace {\n            pub fn extra(&self) {}\n"
            "            pub(crate) fn narrow(&self) {}\n            fn private(&self) {}\n        }\n    }\n",
        )
        result = self.tree.walk(walk.MODE_INVENTORY)
        self.assertIn("search", {method.name for method in result.inventory})
        self.assertExtraUnlisted(result)

    def test_block_in_a_macro_rules_body_through_the_crate_root_is_counted(self) -> None:
        self.tree.append(
            self.SEARCH_RS,
            "macro_rules! more {\n    () => {\n        impl $crate::workspace::Workspace {\n"
            "            pub fn extra(&self) {}\n        }\n    };\n}\n",
        )
        self.assertExtraUnlisted(self.tree.walk(walk.MODE_INVENTORY))

    def test_nested_trait_impls_and_impl_trait_types_are_not_counted(self) -> None:
        self.tree.append(
            self.SEARCH_RS,
            "const _: () = {\n    impl std::fmt::Debug for Workspace {\n"
            "        fn fmt(&self, _f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {\n            Ok(())\n"
            "        }\n    }\n};\n\n"
            "fn numbers(_into: impl Into<Workspace>) -> impl Iterator<Item = u8> {\n    impl Drop for Workspace {\n"
            "        fn drop(&mut self) {}\n    }\n    std::iter::empty()\n}\n",
        )
        result = self.tree.walk(walk.MODE_INVENTORY)
        self.assertClean(result)
        self.assertEqual(len(result.inventory), 238)

    def test_nested_block_that_cannot_be_read_is_a_finding(self) -> None:
        self.tree.append(
            self.SEARCH_RS,
            "const _: () = {\n    impl Workspace {\n        pub fn extra(&self) {}\n        let hidden = 1;\n    }\n};\n",
        )
        result = self.tree.walk(walk.MODE_INVENTORY)
        finding = self.assertFinding(
            result, "inventory-nested", self.SEARCH_RS, line_of(self.tree.read(self.SEARCH_RS), "let hidden")
        )
        self.assertIn("cannot count its methods", finding.message)
        self.assertOnly(result, {("inventory-nested", self.SEARCH_RS)})

    def test_macro_inside_a_nested_block_is_a_finding(self) -> None:
        self.tree.append(self.SEARCH_RS, "fn helper() {\n    impl Workspace {\n        writers!();\n    }\n}\n")
        result = self.tree.walk(walk.MODE_INVENTORY)
        self.assertFinding(result, "inventory-macro", self.SEARCH_RS, line_of(self.tree.read(self.SEARCH_RS), "writers!"))
        self.assertOnly(result, {("inventory-macro", self.SEARCH_RS)})


class WorkspaceAliasInventoryTests(FixtureCase):
    """A second name for `Workspace` in the workspace crate fails, since an
    `impl` block through it names no `Workspace` for the inventory to see."""

    SEARCH_RS = f"{WORKSPACE}/workspace_search.rs"

    def assertAlias(self, text: str, needle: str) -> None:
        tree = FixtureTree()
        self.addCleanup(tree.cleanup)
        tree.append(self.SEARCH_RS, text)
        result = tree.walk(walk.MODE_INVENTORY)
        line = line_of(tree.read(self.SEARCH_RS), needle)
        finding = self.assertFinding(result, "inventory-alias", self.SEARCH_RS, line)
        self.assertIn("names `Workspace` another way", finding.message)
        self.assertOnly(result, {("inventory-alias", self.SEARCH_RS)})

    def test_type_alias_with_an_impl_through_it_is_a_finding(self) -> None:
        for alias in ("Workspace", "crate::workspace::Workspace", "(Workspace)"):
            with self.subTest(alias=alias):
                self.assertAlias(f"type Ws = {alias};\n\nimpl Ws {{\n    pub fn sneak(&self) {{}}\n}}\n", "type Ws")

    def test_use_rename_is_a_finding(self) -> None:
        for spelling in (
            "use crate::workspace::Workspace as Ws;",
            "use crate::workspace::{Workspace as Ws};",
            "use crate::workspace::Workspace::{self as Ws};",
            "pub(crate) use crate::Workspace as Ws;",
        ):
            with self.subTest(use=spelling):
                self.assertAlias(f"{spelling}\n\nimpl Ws {{\n    pub fn sneak(&self) {{}}\n}}\n", spelling)

    def test_aliases_in_bodies_and_inline_modules_are_findings(self) -> None:
        for text, needle in (
            ("fn hide() {\n    type Ws = crate::workspace::Workspace;\n}\n", "type Ws"),
            ("fn hide() {\n    use crate::workspace::Workspace as Ws;\n}\n", "as Ws"),
            ("const _: () = {\n    type Ws = Workspace;\n};\n", "type Ws"),
            ("mod more {\n    pub(crate) type Ws = super::Workspace;\n}\n", "type Ws"),
            ("mod more {\n    use super::Workspace as Ws;\n}\n", "as Ws"),
            ("macro_rules! more {\n    () => {\n        type Ws = $crate::Workspace;\n    };\n}\n", "type Ws"),
            ("macro_rules! more {\n    () => {\n        use $crate::Workspace as Ws;\n    };\n}\n", "as Ws"),
        ):
            with self.subTest(text=text):
                self.assertAlias(text, needle)

    def test_associated_types_plain_imports_and_wrappers_pass(self) -> None:
        self.tree.append(
            self.SEARCH_RS,
            "use crate::workspace::Workspace as _;\n\npub(crate) type Shared = std::sync::Arc<Workspace>;\n\n"
            "pub(crate) struct Holder(Workspace);\n\nimpl std::ops::Deref for Holder {\n"
            "    type Target = Workspace;\n\n    fn deref(&self) -> &Workspace {\n        &self.0\n    }\n}\n",
        )
        result = self.tree.walk(walk.MODE_INVENTORY)
        self.assertClean(result)
        self.assertEqual(len(result.inventory), 238)


class OpNameFreeFnTests(FixtureCase):
    """`op_*` free fns join the gated-operation and writer disjointness."""

    @staticmethod
    def policy_with(tree: FixtureTree, name: str) -> walk.PolicyConfig:
        """A policy listing `name`, with a matching `pub fn` in the tree's
        `impl Workspace`."""
        tree.replace(
            f"{WORKSPACE}/workspace_search.rs",
            "    pub fn search(&self) {}\n",
            f"    pub fn search(&self) {{}}\n    pub fn {name}(&self) {{}}\n",
        )
        return dataclasses.replace(FIXTURE_POLICY, inventory={**FIXTURE_INVENTORY, name: "content"})

    def test_free_op_fn_in_walked_trusted_and_inline_module_code_is_a_finding(self) -> None:
        for rel, text in (
            (f"{SERVER}/state.rs", "pub(crate) fn op_write_file() {}\n"),
            (HOST_RS, "pub(crate) fn op_write_file() {}\n"),
            (FILES_RS, "mod inner {\n    pub(crate) fn op_write_file() {}\n}\n"),
        ):
            with self.subTest(file=rel):
                tree = FixtureTree()
                self.addCleanup(tree.cleanup)
                policy = self.policy_with(tree, "op_write_file")
                line = tree.append(rel, text) + text.count("\n", 0, text.index("fn op_write_file"))
                result = tree.walk(walk.MODE_INVENTORY, policy)
                self.assertFinding(result, "op-name", rel, line)
                self.assertOnly(result, {("op-name", rel)})

    def test_the_fixtures_own_free_op_fn_is_checked(self) -> None:
        policy = self.policy_with(self.tree, "op_import_contacts")
        result = self.tree.walk(walk.MODE_INVENTORY, policy)
        line = line_of(self.tree.read(f"{SERVER}/state.rs"), "pub(crate) fn op_import_contacts")
        finding = self.assertFinding(result, "op-name", f"{SERVER}/state.rs", line)
        self.assertIn("op_import_contacts", finding.message)
        self.assertOnly(result, {("op-name", f"{SERVER}/state.rs")})

    def test_free_op_fn_in_a_test_only_file_is_not_checked(self) -> None:
        policy = self.policy_with(self.tree, "op_write_file")
        self.tree.append(f"{SERVER}/only_tests.rs", "fn op_write_file() {}\n")
        self.assertClean(self.tree.walk(walk.MODE_INVENTORY, policy))


class ProbeFileItemTests(FixtureCase):
    """The probe-only file imports nothing and declares no module."""

    def assertProbeItem(self, tree: FixtureTree, line: int) -> None:
        result = tree.walk()
        finding = self.assertFinding(result, "probe-item", PROBE_RS, line)
        self.assertIn("probe-only file", finding.message)
        self.assertOnly(result, {("probe-item", PROBE_RS)})

    def test_use_item_at_the_top_of_the_probe_file(self) -> None:
        self.tree.replace(PROBE_RS, "#![allow(dead_code)]\n", "#![allow(dead_code)]\n\nuse crate::state::AppState;\n")
        self.assertProbeItem(self.tree, line_of(self.tree.read(PROBE_RS), "use crate::state::AppState;"))

    def test_use_inside_a_probe_fn(self) -> None:
        self.assertProbeItem(self.tree, self.tree.inject(PROBE_RS, "use crate::path_gate::ReadView as View;\n", fn="pin"))

    def test_inline_and_out_of_line_mod_items(self) -> None:
        for text in ("mod helper {\n    pub(crate) fn f() {}\n}\n", "mod child;\n"):
            with self.subTest(text=text):
                tree = FixtureTree()
                self.addCleanup(tree.cleanup)
                self.assertProbeItem(tree, tree.append(PROBE_RS, text))

    def test_a_precise_capture_bound_is_not_a_use_item(self) -> None:
        self.tree.append(PROBE_RS, "fn capture<'a>(value: &'a u8) -> impl Sized + use<'a> {\n    value\n}\n")
        self.assertClean(self.tree.walk())


class TempfileBuilderSeedTests(unittest.TestCase):
    """tempfile's builder is denied by path, and its directory-bound creates
    by method on any receiver."""

    def setUp(self) -> None:
        patcher = mock.patch.object(walk, "run_oracle", cached_run_oracle)
        patcher.start()
        self.addCleanup(patcher.stop)

    def assertMarked(self, edits: list, rules: dict) -> None:
        """Every marked line fails with each of its rules, and nothing else
        fails. `rules` maps the index of a marked line, counted from the top
        of the file, to its rules."""
        expected, result = run_seed(edits)
        rendered = "\n".join(finding.render() for finding in result.findings) or "(no findings)"
        self.assertEqual(result.oracle_errors, [])
        self.assertEqual(len(expected), len(rules), rendered)
        got = {(finding.file, finding.line, finding.rule) for finding in result.findings}
        want = {(rel, line, rule) for index, (rel, line) in enumerate(sorted(expected)) for rule in rules[index]}
        self.assertEqual(got, want, rendered)

    def test_builder_chains_by_path(self) -> None:
        for statement, rules in (
            ('let _ = tempfile::Builder::new().prefix("x").tempfile_in(dir);', {"denied-path", "denied-method"}),
            ("let _ = tempfile::Builder::new().tempdir_in(dir);", {"denied-path", "denied-method"}),
            ("let _ = tempfile::Builder::new().make_in(dir, |path| std::fs::File::open(path));", {"denied-path", "denied-method"}),
            ("let _ = tempfile::Builder::new().keep(true).tempfile();", {"denied-path"}),
            ("let _ = tempfile::Builder::tempfile_in(&builder, dir);", {"denied-path"}),
        ):
            with self.subTest(statement=statement):
                self.assertMarked([Edit(FILES_RS, f"{statement} {EXPECT}\n", fn="api_files")], {0: rules})

    def test_builder_through_an_import(self) -> None:
        self.assertMarked(
            [
                Edit(FILES_RS, f"use tempfile::Builder; {EXPECT}\n"),
                Edit(FILES_RS, f"let _ = Builder::new().keep(true).tempfile(); {EXPECT}\n", fn="api_files"),
            ],
            {0: {"denied-path"}, 1: {"denied-path"}},
        )

    def test_directory_bound_creates_on_any_receiver(self) -> None:
        for name in ("tempfile_in", "tempdir_in", "make_in"):
            with self.subTest(method=name):
                self.assertMarked(
                    [Edit(FILES_RS, f"let _ = builder.{name}(dir); {EXPECT}\n", fn="api_files")], {0: {"denied-method"}}
                )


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

    def test_cli_exits_two_on_a_malformed_pin_entry(self) -> None:
        site = {"file": FILES_RS, "fn": "f", "receiver": "headers", "name": "remove", "output": "a header"}
        for label, data in {
            "an entry listed twice": {"collision_sites": [site, site]},
            "an empty output": {"output_exceptions": [{"file": FILES_RS, "fn": "f", "call": "std::fs::write", "destination": "p", "output": ""}]},
        }.items():
            with self.subTest(label=label):
                result = self.cli("--check-structure-only", "--policy", self.policy_file(data))
                self.assertEqual(result.returncode, 2, result.stderr)
                self.assertIn("policy field", result.stderr)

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
        rendered = "\n".join(finding.render() for finding in result.findings) or "(no findings)"
        self.assertEqual(len(result.findings), 1, rendered)
        finding = result.findings[0]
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
    collisions = walk.collision_names(policy)
    # The classes come from the written inventory, not the checker's table,
    # so a writer the checker moves to the reads loses no seed.
    for name, klass in sorted(written_inventory().items()):
        if klass != "reads":
            # A collision name leaves the outright denial; its unlisted
            # method call fails as a collision site instead.
            rule = "collision-site" if name in collisions else "denied-name"
            seeds.append((f"inventory {name}", rule, (), [Edit(FILES_RS, f"let _ = state.workspace.{name}(); {EXPECT}\n", fn="api_files")]))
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
        non_reads = sum(1 for klass in written_inventory().values() if klass != "reads")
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
            # The same setter called by path names no method, so only the
            # path entries catch it.
            "std File::set_permissions": ("denied-path", "let _ = std::fs::File::set_permissions(&file, perms);"),
            "tokio File::set_permissions": ("denied-path", "let _ = tokio::fs::File::set_permissions(&file, perms);"),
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
    # Collision names through a type other than the raw workspace.
    "HashMap::remove": [
        Edit(
            FILES_RS,
            "let mut map = std::collections::HashMap::<u8, u8>::new();\n"
            "let _ = std::collections::HashMap::remove(&mut map, &1);\n",
            fn="api_files",
        )
    ],
    "an imported type's collision-named fns": [
        Edit(FILES_RS, "use chan_workspace::WatchEvent;\nuse tokio::sync::watch;\n"),
        Edit(FILES_RS, "let _ = WatchEvent::rename(None, None);\nlet _ = watch::channel(0u8);\nlet _ = tokio::io::copy;\n", fn="api_files"),
    ],
    # `reads` names stay outside the collision rule even when listed.
    "a listed read as a method": [Edit(FILES_RS, 'let _ = view.list("");\n', fn="read_note")],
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
        policy = dataclasses.replace(FIXTURE_POLICY, collision_names=[*FIXTURE_POLICY.collision_names, "trash_list"])
        expected, result = run_seed([Edit(FILES_RS, f"let _ = state.workspace.trash_list(); {EXPECT}\n", fn="api_files")], policy)
        self.assertSeed(expected, result, "collision-site")
        site = walk.CollisionSite(FILES_RS, "api_files", "state.workspace", "trash_list", "a seeded site")
        listed = dataclasses.replace(policy, collision_sites=[*policy.collision_sites, site])
        _expected, result = run_seed([Edit(FILES_RS, "let _ = state.workspace.trash_list();\n", fn="api_files")], listed)
        self.assertPasses(result)

    def test_name_rules_run_only_in_the_full_walk(self) -> None:
        tree = FixtureTree()
        self.addCleanup(tree.cleanup)
        tree.inject(FILES_RS, 'let _ = std::fs::write("a", b"x");\n', fn="api_files")
        for mode in (walk.MODE_STRUCTURE, walk.MODE_INVENTORY):
            with self.subTest(mode=mode):
                self.assertPasses(tree.walk(mode))
        self.assertEqual({finding.rule for finding in tree.walk(walk.MODE_FULL).findings}, {"denied-path"})


# The default name tables, written out by hand. The seeds above take their
# entries from the checker's own tables, so an entry dropped there drops its
# seed too; these copies make the drop fail.
_WRITTEN_FS_CALLS = (
    "write", "rename", "remove_file", "remove_dir", "remove_dir_all", "create_dir", "create_dir_all", "copy",
    "hard_link", "set_permissions",
    # Each spelling of a symlink create, under both roots whether or not the
    # root has it: std::fs has only the deprecated `soft_link`, tokio::fs has
    # `symlink` on unix and `symlink_file` and `symlink_dir` on windows, and
    # std's platform modules have their own (below).
    "soft_link", "symlink", "symlink_file", "symlink_dir",
    "OpenOptions", "DirBuilder",
    # The `File` fns that open for writing without naming `OpenOptions`, and
    # the permissions setter called by path rather than as a method.
    "File::create", "File::create_new", "File::options", "File::set_permissions",
)
WRITTEN_TABLES = {
    # The host's raw workspace getters and the library's workspace openers.
    # `WorkspaceCellHandle::workspace`, `Workspace::open`, `Indexer::spawn`,
    # `PathGate::new` and the registry constructors are denied by their types.
    "denied_names": {"live_workspace", "live_workspace_by_key", "open_workspace", "reset_workspace"},
    "denied_fields": {"workspace_root", "workspace_cell", "unserve", "spine", "reports"},
    "denied_types": {
        "UnserveScope", "StandaloneEditors", "WorkspaceCellHandle", "WorkspaceCell", "WorkspaceCellLock", "GraphView",
        "ListedFiles", "IndexScopePolicy", "BoundedFileReader", "DraftPin", "DraftLifecycle", "DraftFiles", "DraftRef",
        "StagedWrite", "SidecarStore", "Indexer", "DocRegistry", "SceneRegistry", "PathGate", "Lease",
    },
    # The raw workspace type shares its bare name with other crates' types,
    # so it is denied by path: at chan-workspace's root and in its public
    # `workspace` module.
    "denied_type_paths": {"chan_workspace::Workspace", "chan_workspace::workspace::Workspace"},
    "denied_constructors": {"Library::open*"},
    "denied_paths": {f"{root}::{name}" for root in ("std::fs", "tokio::fs") for name in _WRITTEN_FS_CALLS}
    | {
        "std::os::unix::fs::symlink", "std::os::windows::fs::symlink_file", "std::os::windows::fs::symlink_dir",
        # tempfile's creates in a named directory (`tempdir_in` is
        # `TempDir::new_in`) and its persists called by path.
        "tempfile::NamedTempFile::new_in", "tempfile::tempdir_in", "tempfile::TempDir::new_in",
        "tempfile::NamedTempFile::persist", "tempfile::NamedTempFile::persist_noclobber",
        "tempfile::TempPath::persist", "tempfile::TempPath::persist_noclobber",
        # tempfile's builder and every fn under it, `Builder::new` included.
        "tempfile::Builder",
        # chan-workspace's publication helpers.
        "chan_workspace::fs_ops::atomic_write", "chan_workspace::fs_ops::persist_tempfile",
    },
    # tempfile's persists, the file permissions setter and the tempfile
    # builder's directory-bound creates, on any receiver.
    "denied_methods": {"persist", "persist_noclobber", "set_permissions", "tempfile_in", "tempdir_in", "make_in"},
    "denied_globs": {"std::fs", "tokio::fs", "chan_workspace", "crate::path_gate"},
    "gate_types": {"GateTicket", "RowContext", "TicketSlot", "Admit", "Assembly"},
    # std's collection types, and SmallVec, which stores its elements the
    # same way.
    "collection_types": {
        "Vec", "VecDeque", "LinkedList", "HashMap", "HashSet", "BTreeMap", "BTreeSet", "BinaryHeap", "SmallVec",
    },
    # Inventory names that types other than the raw workspace also have:
    # `remove`, `rename`, `copy`, `list`, `watch`, `root` and `paths` on std,
    # http, tokio, notify, chan-library and crate types, `report` on a
    # tunnel's control attach, and the `MiniWorkspace` and `DraftStore`
    # methods the standalone handlers call.
    # `reconcile` and `boot` belong to no other type, so they stay denied
    # outright; `list` is a read, so it is never denied either way.
    "collision_names": {
        "remove", "rename", "copy", "list", "watch", "root", "paths",
        "create_dir", "create_file", "ensure_writable", "write_text", "write_text_if_unchanged",
        "write_atomic_stream_judged", "create_atomic_stream", "resolve_write_target", "create_draft", "report",
    },
}


class DefaultTableTests(unittest.TestCase):
    def test_default_name_tables_match_their_written_copies(self) -> None:
        denied = {field.name for field in dataclasses.fields(walk.PolicyConfig) if field.name.startswith("denied_")}
        self.assertEqual(denied - set(WRITTEN_TABLES), set(), "a deny table with no written copy")
        for name, written in WRITTEN_TABLES.items():
            with self.subTest(table=name):
                listed = set(getattr(walk.DEFAULT_POLICY, name))
                missing, extra = sorted(written - listed), sorted(listed - written)
                self.assertEqual((missing, extra), ([], []), f"{name}: missing {missing}; extra {extra}")


# ---------------------------------------------------------------------------
# Pin tables: collision sites, output exceptions and path-taking wrappers
# ---------------------------------------------------------------------------


def trees_of(text: str) -> list:
    return walk.build_trees(walk.lex(text))


def fn_lines(text: str, fn: str, nth: int = 0) -> tuple[int, int]:
    """The first and last line (1-based) of the `nth` fn whose short name is
    `fn`: from its header to the brace that closes it at the header's
    indentation."""
    lines = text.splitlines()
    pattern = re.compile(rf"\bfn {re.escape(fn.rsplit('::', 1)[-1])}\b")
    start = [number for number, line in enumerate(lines) if pattern.search(line)][nth]
    indent = len(lines[start]) - len(lines[start].lstrip())
    end = next(number for number in range(start, len(lines)) if lines[number] == " " * indent + "}")
    return start + 1, end + 1


def lines_in_fn(rel: str, fn: str, needles: tuple, nth: int = 0) -> list[int]:
    """The lines of fn `fn` in the fixture file `rel` holding the first of
    `needles` that occurs there."""
    text = FIXTURE[rel]
    start, end = fn_lines(text, fn, nth)
    body = list(enumerate(text.splitlines(), 1))[start - 1 : end]
    for needle in needles:
        found = [number for number, line in body if needle in line]
        if found:
            return found
    raise AssertionError(f"none of {needles} in fn {fn} of {rel}")


# The default entries that sit in the second fn of their name in their
# file: the `cfg(windows)` desktop claim.
SECOND_FN = {(HANDOFF_RS, "claim_endpoint_at")}


def nth_of(entry) -> int:
    return 1 if (entry.file, entry.fn) in SECOND_FN and getattr(entry, "call", "") == "std::fs::create_dir_all" else 0


# The default output exceptions on a write with two operands, each with its
# source (the first argument, or a method's receiver) and its destination
# (the output: the second argument, or a method's first) as the fixture and
# the real tree write them. Each entry pins both.
TWO_OPERAND_OUTPUTS = {
    (DEVSERVER_RS, "DevserverStore::load_for_start", "std::fs::rename"): ("&self.path", "&aside"),
    (ATOMIC_FILE_RS, "write_inner_with_byte_producer", "chan_workspace::fs_ops::persist_tempfile"): ("tmp", "path"),
    (TRANSFER_RS, "write_filesystem_upload", ".persist_noclobber"): ("temp", "&publication"),
}
# The last path segment or method name of every write that takes a source
# and a destination.
TWO_OPERAND_NAMES = (
    "rename", "copy", "hard_link", "soft_link", "symlink", "symlink_file", "symlink_dir", "persist_tempfile",
    "persist", "persist_noclobber", "tempfile_in", "tempdir_in", "make_in",
)


def first_operand(entry: walk.OutputException) -> str:
    """The text a default exception's call starts with: its source for a
    two-operand write, else its destination."""
    operands = TWO_OPERAND_OUTPUTS.get((entry.file, entry.fn, entry.call))
    return operands[0] if operands else entry.destination


def exception_lines(entry: walk.OutputException) -> list[int]:
    """Where the occurrences of a default output exception sit in the
    fixture: at the call's last path segment (a builder's `new`) or at the
    method name."""
    if entry.call.startswith("."):
        needle = f"{first_operand(entry)}{entry.call}("
    elif entry.call.endswith(("OpenOptions::new", "DirBuilder::new")):
        needle = entry.call.rsplit("::", 2)[-2] + "::new("
    else:
        needle = f"{entry.call.rsplit('::', 1)[-1]}({first_operand(entry)}"
    return lines_in_fn(entry.file, entry.fn, (needle,), nth_of(entry))


def wrapper_call_lines(entry: walk.WrapperCall) -> list[int]:
    return lines_in_fn(entry.file, entry.fn, (f"{entry.call}({entry.destination}", f"{entry.call}("))


def site_lines(entry: walk.CollisionSite) -> list[int]:
    """The lines of the site's fn holding a call of its name on its
    receiver. A receiver that ends a longer one is not it: `fd_by_name` is
    not the receiver of `ring_fd_by_name.remove(..)`."""
    call = re.compile(rf"(?<![\w.]){re.escape(entry.receiver)}\.{re.escape(entry.name)}\(")
    text = FIXTURE[entry.file]
    start, end = fn_lines(text, entry.fn)
    found = [number for number, line in enumerate(text.splitlines()[start - 1 : end], start) if call.search(line)]
    if not found:
        raise AssertionError(f"no call of {entry.name} on {entry.receiver} in fn {entry.fn} of {entry.file}")
    return found


def def_line(rel: str, fn: str) -> int:
    return fn_lines(FIXTURE[rel], fn)[0]


def short_fn(fn: str) -> str:
    return fn.rsplit("::", 1)[-1]


def without(policy, name: str, entry):
    return dataclasses.replace(policy, **{name: [listed for listed in getattr(policy, name) if listed != entry]})


def adding(policy, name: str, *entries):
    return dataclasses.replace(policy, **{name: [*getattr(policy, name), *entries]})


ELSEWHERE = 'std::path::Path::new("/elsewhere")'


def unlisted_destination_statement(entry: walk.OutputException) -> str:
    """The same call as `entry` on a destination no exception lists; a
    two-operand write keeps its listed source and its arity."""
    operands = TWO_OPERAND_OUTPUTS.get((entry.file, entry.fn, entry.call))
    if entry.call.startswith("."):
        if operands:
            return f"let _ = {operands[0]}{entry.call}({ELSEWHERE});"
        return f"let _ = elsewhere{entry.call}(perms);"
    if entry.call.endswith("OpenOptions::new"):
        return f"let _ = {entry.call}().write(true).open({ELSEWHERE});"
    if entry.call.endswith("DirBuilder::new"):
        return f"let _ = {entry.call}().create({ELSEWHERE});"
    if operands:
        return f"let _ = {entry.call}({operands[0]}, {ELSEWHERE});"
    return f"let _ = {entry.call}({ELSEWHERE});"


def unlisted_destination_edit(entry: walk.OutputException) -> Edit:
    after = None
    if nth_of(entry):
        # The second fn of the name, after the first one's last line.
        after = "Err(error) => Err(ClaimError::Unavailable(error)),"
    return Edit(entry.file, f"{unlisted_destination_statement(entry)} {EXPECT}\n", fn=short_fn(entry.fn), after=after)


# Each wrapper's call as a statement: `{call}` is the callee (the entry's
# call text in a listed caller, the wrapper's path or `recv.name` in an
# unlisted fn) and `{dest}` the argument in the destination parameter.
WRAPPER_ARGUMENTS = {
    ("store.rs", "save_toml"): "{call}({dest}, &0u8)",
    ("config.rs", "ServerConfig::save_to"): "{call}({dest})",
    ("preferences.rs", "EditorPrefs::save_to"): "{call}({dest})",
    ("config.rs", "ServerConfig::store_terminal_background_opacity_warning_once"): "{call}({dest}, 1, &flag)",
    ("config.rs", "ServerConfig::store_terminal_background_opacity"): "{call}({dest}, 1)",
    ("auth.rs", "write_token_atomic"): '{call}({dest}, "t")',
    ("auth.rs", "replace_token_at"): "{call}({dest})",
    ("auth.rs", "load_or_create_token_at"): "{call}({dest})",
    ("auth.rs", "ensure_tokens_dir"): "{call}({dest})",
    ("auth.rs", "load_or_create_token"): "{call}({dest})",
    ("atomic_file.rs", "write_inner_with_byte_producer"): "{call}({dest}, None, |_tmp| Ok(()), |_| Ok(()))",
    ("atomic_file.rs", "write_inner"): '{call}({dest}, b"", None, |_| Ok(()))',
    ("atomic_file.rs", "write"): '{call}({dest}, b"", None)',
    ("terminal_blob.rs", "put"): '{call}({dest}, "k", b"")',
    ("terminal_blob.rs", "delete"): '{call}({dest}, "k")',
    ("devserver/fdstore.rs", "write_manifest"): "{call}({dest}, &manifest)",
    ("devserver/sidecar.rs", "SidecarOwnerLock::acquire"): "{call}({dest}, std::time::Duration::from_secs(1))",
    ("devserver/sidecar.rs", "SidecarOwnerLock::try_acquire_existing"): "{call}({dest})",
    ("devserver/sidecar.rs", "write_json_atomic"): "{call}({dest}, &0u8)",
    ("devserver/sidecar.rs", "bump_controller_epoch"): "{call}({dest}, &lock)",
    ("devserver/sidecar.rs", "sweep_orphaned_sidecars_for_stop"): "{call}({dest}, None)",
    ("devserver_gateway.rs", "PersistedGatewayEnrollment::save"): "{call}({dest})",
    ("devserver_gateway.rs", "write_preshared_key_file"): "{call}({dest}, None)",
    ("control_socket.rs", "bind"): "{call}({dest})",
    ("control_socket.rs", "take_stable_lock"): "{call}({dest})",
    ("control_socket.rs", "start"): "{call}({dest}, ctx)",
    ("control_socket.rs", "start_stable"): "{call}({dest}, ctx)",
    ("mcp_bridge.rs", "start"): "{call}({dest}, || ())",
    ("devserver_handoff.rs", "start_listener_with_peer_uid"): "{call}({dest}, handler, peer_uid)",
    ("devserver_handoff.rs", "start_listener"): "{call}({dest}, handler)",
    ("handoff.rs", "ensure_owner_dir_at"): "{call}({dest})",
    ("handoff.rs", "claim_endpoint_at"): "{call}({dest})",
    ("handoff.rs", "start_listener"): "{call}({dest}, handler)",
    ("devserver.rs", "start_registry_reload_watcher"): "{call}(&host, {dest})",
    ("routes/index.rs", "create_model_cache"): "{call}({dest})",
    ("routes/transfer.rs", "write_filesystem_upload"): '{call}({dest}, "n", None, rx, 1, &cancel)',
    ("routes/transfer.rs", "terminal_upload_stream_sync"): '{call}({dest}, "n", rx, 1, &cancel)',
    ("routes/transfer.rs", "stream_terminal_upload"): "{call}(&bulk, None, None, {dest}, name, 1, field)",
    ("routes/transfer.rs", "stream_resolved_upload"): "{call}(&bulk, None, None, {dest}, 1, field)",
}
# How a fn outside every chain reaches each wrapper.
WRAPPER_CALLEES = {
    ("store.rs", "save_toml"): "crate::store::save_toml",
    ("config.rs", "ServerConfig::save_to"): "config.save_to",
    ("preferences.rs", "EditorPrefs::save_to"): "prefs.save_to",
    ("config.rs", "ServerConfig::store_terminal_background_opacity_warning_once"):
        "crate::config::ServerConfig::store_terminal_background_opacity_warning_once",
    ("config.rs", "ServerConfig::store_terminal_background_opacity"): "crate::config::ServerConfig::store_terminal_background_opacity",
    ("auth.rs", "write_token_atomic"): "crate::auth::write_token_atomic",
    ("auth.rs", "replace_token_at"): "crate::auth::replace_token_at",
    ("auth.rs", "load_or_create_token_at"): "crate::auth::load_or_create_token_at",
    ("auth.rs", "ensure_tokens_dir"): "crate::auth::ensure_tokens_dir",
    ("auth.rs", "load_or_create_token"): "crate::auth::load_or_create_token",
    ("atomic_file.rs", "write_inner_with_byte_producer"): "crate::atomic_file::write_inner_with_byte_producer",
    ("atomic_file.rs", "write_inner"): "crate::atomic_file::write_inner",
    ("atomic_file.rs", "write"): "crate::atomic_file::write",
    ("terminal_blob.rs", "put"): "crate::terminal_blob::put",
    ("terminal_blob.rs", "delete"): "crate::terminal_blob::delete",
    ("devserver/fdstore.rs", "write_manifest"): "crate::devserver::fdstore::linux::write_manifest",
    ("devserver/sidecar.rs", "SidecarOwnerLock::acquire"): "crate::devserver::sidecar::SidecarOwnerLock::acquire",
    ("devserver/sidecar.rs", "SidecarOwnerLock::try_acquire_existing"):
        "crate::devserver::sidecar::SidecarOwnerLock::try_acquire_existing",
    ("devserver/sidecar.rs", "write_json_atomic"): "crate::devserver::sidecar::write_json_atomic",
    ("devserver/sidecar.rs", "bump_controller_epoch"): "crate::devserver::sidecar::bump_controller_epoch",
    ("devserver/sidecar.rs", "sweep_orphaned_sidecars_for_stop"):
        "crate::devserver::sidecar::sweep_orphaned_sidecars_for_stop",
    ("devserver_gateway.rs", "PersistedGatewayEnrollment::save"): "enrollment.save",
    ("devserver_gateway.rs", "write_preshared_key_file"): "crate::devserver_gateway::write_preshared_key_file",
    ("control_socket.rs", "bind"): "crate::control_socket::transport::bind",
    ("control_socket.rs", "take_stable_lock"): "crate::control_socket::take_stable_lock",
    ("control_socket.rs", "start"): "crate::control_socket::start",
    ("control_socket.rs", "start_stable"): "crate::control_socket::start_stable",
    ("mcp_bridge.rs", "start"): "crate::mcp_bridge::start",
    ("devserver_handoff.rs", "start_listener_with_peer_uid"): "crate::devserver_handoff::start_listener_with_peer_uid",
    ("devserver_handoff.rs", "start_listener"): "crate::devserver_handoff::start_listener",
    ("handoff.rs", "ensure_owner_dir_at"): "crate::handoff::ensure_owner_dir_at",
    ("handoff.rs", "claim_endpoint_at"): "crate::handoff::claim_endpoint_at",
    ("handoff.rs", "start_listener"): "crate::handoff::start_listener",
    ("devserver.rs", "start_registry_reload_watcher"): "crate::devserver::start_registry_reload_watcher",
    ("routes/index.rs", "create_model_cache"): "crate::routes::index::create_model_cache",
    ("routes/transfer.rs", "write_filesystem_upload"): "crate::routes::transfer::write_filesystem_upload",
    ("routes/transfer.rs", "terminal_upload_stream_sync"): "crate::routes::transfer::terminal_upload_stream_sync",
    ("routes/transfer.rs", "stream_terminal_upload"): "crate::routes::transfer::stream_terminal_upload",
    ("routes/transfer.rs", "stream_resolved_upload"): "crate::routes::transfer::stream_resolved_upload",
}


def wrapper_key(entry) -> tuple:
    return entry.file[len(SERVER) + 1 :], entry.fn


def callee_of(call: walk.WrapperCall) -> tuple:
    """The wrapper a default wrapper-call entry calls: by its short name,
    and among wrappers sharing it, by the module the call names or else the
    caller's own file (a method name matches any of them)."""
    name = call.call.rsplit("::", 1)[-1].lstrip(".")
    candidates = [wrapper_key(wrapper) for wrapper in walk.DEFAULT_POLICY.wrappers if short_fn(wrapper.fn) == name]
    if len(candidates) > 1:
        named = [
            key
            for key in candidates
            if re.search(rf"(^|::){re.escape(key[0][: -len('.rs')].replace('/', '::'))}::", call.call)
            or (call.call == name and call.file == f"{SERVER}/{key[0]}")
        ]
        candidates = named or candidates
    return candidates[0]


# Removing one of these wrapper-call entries leaves its caller with no other
# pinned write reaching that parameter, so the caller, a listed wrapper, is
# no longer derived.
UNDERIVED_BY_CALL = {
    ("config.rs", "ServerConfig::save_to"): "ServerConfig::save_to",
    ("config.rs", "ServerConfig::store_terminal_background_opacity"): "ServerConfig::store_terminal_background_opacity",
    ("config.rs", "ServerConfig::store_terminal_background_opacity_warning_once"):
        "ServerConfig::store_terminal_background_opacity_warning_once",
    ("preferences.rs", "EditorPrefs::save_to"): "EditorPrefs::save_to",
    ("auth.rs", "load_or_create_token_at"): "load_or_create_token_at",
    ("auth.rs", "replace_token_at"): "replace_token_at",
    ("atomic_file.rs", "write"): "write",
    ("atomic_file.rs", "write_inner"): "write_inner",
    ("devserver/fdstore.rs", "write_manifest"): "write_manifest",
    ("devserver/sidecar.rs", "write_json_atomic"): "write_json_atomic",
    ("devserver/sidecar.rs", "bump_controller_epoch"): "bump_controller_epoch",
    ("devserver_gateway.rs", "PersistedGatewayEnrollment::save"): "PersistedGatewayEnrollment::save",
    ("terminal_blob.rs", "put"): "put",
    ("control_socket.rs", "start"): "start",
    ("mcp_bridge.rs", "start"): "start",
    ("devserver_handoff.rs", "start_listener"): "start_listener",
    ("handoff.rs", "claim_endpoint_at"): "claim_endpoint_at",
    ("handoff.rs", "start_listener"): "start_listener",
    ("routes/transfer.rs", "terminal_upload_stream_sync"): "terminal_upload_stream_sync",
    ("routes/transfer.rs", "stream_terminal_upload"): "stream_terminal_upload",
    ("routes/transfer.rs", "stream_resolved_upload"): "stream_resolved_upload",
}
# Removing one of these output exceptions leaves its fn, a listed wrapper,
# with no other pinned write reaching its parameter.
UNDERIVED_BY_EXCEPTION = {
    ("control_socket.rs", "take_stable_lock"),
    ("devserver.rs", "start_registry_reload_watcher"),
    ("devserver/sidecar.rs", "SidecarOwnerLock::try_acquire_existing"),
    ("routes/index.rs", "create_model_cache"),
    ("terminal_blob.rs", "delete"),
}
# Outputs pinned by their base line, keyed by fn and call; each must have
# its own removal seed.
PINNED_OUTPUTS = {
    ("store.rs", "save_toml", "std::fs::create_dir_all"): "store.rs:32",
    ("store.rs", "save_toml", "chan_workspace::fs_ops::atomic_write"): "store.rs:35",
    ("auth.rs", "write_token_atomic", "chan_workspace::fs_ops::atomic_write"): "auth.rs:100",
    ("atomic_file.rs", "write_inner_with_byte_producer", "chan_workspace::fs_ops::persist_tempfile"): "atomic_file.rs:55",
    ("devserver/fdstore.rs", "ParkerShared::write_entries_locked", "std::fs::remove_file"): "devserver/fdstore.rs:317",
    ("devserver/fdstore.rs", "StartupRestore::apply", "std::fs::remove_file"): "devserver/fdstore.rs:1091",
    ("devserver_gateway.rs", "write_preshared_key_file", "std::fs::remove_file"): "devserver_gateway.rs:63",
    ("auth.rs", "write_token_atomic", "std::fs::set_permissions"): "auth.rs:105",
    ("control_socket.rs", "bind", "std::fs::set_permissions"): "control_socket.rs:1221",
    ("devserver_handoff.rs", "ensure_unix_discovery_dir", "std::fs::set_permissions"): "devserver_handoff.rs:292",
    ("devserver_handoff.rs", "start_listener_with_peer_uid", "std::fs::set_permissions"): "devserver_handoff.rs:465",
    ("handoff.rs", "ensure_owner_dir_at", "std::fs::set_permissions"): "handoff.rs:624",
    ("handoff.rs", "start_listener_with_peer_uid_and_cancel", "std::fs::set_permissions"): "handoff.rs:1333",
    ("atomic_file.rs", "set_unix_mode", ".set_permissions"): "atomic_file.rs:64",
    ("atomic_file.rs", "write_inner_with_byte_producer", "tempfile::NamedTempFile::new_in"): "atomic_file.rs:50",
    ("routes/transfer.rs", "write_filesystem_upload", "tempfile::NamedTempFile::new_in"): "routes/transfer.rs:1286",
    ("devserver_handoff.rs", "ensure_unix_discovery_dir", "std::fs::DirBuilder::new"): "devserver_handoff.rs:270",
    ("handoff.rs", "ensure_owner_dir_at", "std::fs::DirBuilder::new"): "handoff.rs:611",
}
# Caller entries pinned by their base line; each must have its own removal
# seed.
PINNED_CALLERS = {
    ("config.rs", "ServerConfig::save"): "config.rs:200",
    ("config.rs", "ServerConfig::save_to"): "config.rs:204",
    ("config.rs", "ServerConfig::store_terminal_background_opacity"): "config.rs:244",
    ("config.rs", "ServerConfig::store_terminal_background_opacity_warning_once"): "config.rs:267",
    ("preferences.rs", "EditorPrefs::save"): "preferences.rs:441",
    ("preferences.rs", "EditorPrefs::save_to"): "preferences.rs:445",
    ("auth.rs", "load_or_create_token", "ensure_tokens_dir"): "auth.rs:46",
    ("auth.rs", "load_or_create_token", "load_or_create_token_at"): "auth.rs:47",
    ("auth.rs", "load_or_create_token_at"): "auth.rs:60",
    ("auth.rs", "replace_token_at"): "auth.rs:68",
    ("devserver.rs", "DevserverStore::replace_terminal_token"): "devserver.rs:339",
    ("atomic_file.rs", "write"): "atomic_file.rs:7",
    ("atomic_file.rs", "write_inner"): "atomic_file.rs:26",
}


class PinCase(NameRuleCase):
    def assertFindings(self, result: walk.WalkResult, expected: set) -> None:
        """Exactly these (rule, file, line) findings."""
        rendered = "\n".join(finding.render() for finding in result.findings) or "(no findings)"
        self.assertEqual(result.oracle_errors, [])
        self.assertEqual({(finding.rule, finding.file, finding.line) for finding in result.findings}, expected, rendered)

    def assertMarked(self, edits: list, rule: str, policy=FIXTURE_POLICY, also: set = frozenset()) -> walk.WalkResult:
        """`rule` at each marked line of `edits` and nothing else beyond
        `also`."""
        expected, result = run_seed(edits, policy)
        self.assertTrue(expected, "the seed marks no line")
        self.assertFindings(result, {(rule, rel, line) for rel, line in expected} | set(also))
        return result


class PinHelperTests(unittest.TestCase):
    def receiver(self, text: str, method: str) -> str:
        trees = trees_of(text)
        index = next(
            position
            for position, tree in enumerate(trees)
            if isinstance(tree, walk.Token) and tree.text == method and walk._is_punct(trees[position - 1], ".")
        )
        return walk.joined_text(walk.receiver_trees(trees, index - 1))

    def test_receiver_is_the_postfix_chain_before_the_method(self) -> None:
        cases = {
            "headers.remove(name);": "headers",
            "self.lock().tickets.remove(&k);": "self.lock().tickets",
            "let x = a?.b.remove(1);": "a?.b",
            "vec![1].remove(0);": "vec![1]",
            "x.iter::<u8>().remove(0);": "x.iter::<u8>()",
            "&mut map.remove(1);": "map",
            "!set.remove(1);": "set",
            "(a).b.remove(1);": "(a).b",
            "fetch().await.remove(1);": "fetch().await",
            "return items[0].remove(1);": "items[0]",
            "crate::state::MAP.remove(1);": "crate::state::MAP",
            "pair.0.remove(1);": "pair.0",
            "{ block }.remove(1);": "",
        }
        for text, receiver in cases.items():
            with self.subTest(text=text):
                self.assertEqual(self.receiver(text, "remove"), receiver)

    def test_call_arguments_split_on_top_level_commas_only(self) -> None:
        (group,) = [tree for tree in trees_of("f(a, |x, y| x + y, Vec::<u8, u16>::new(), move |p, q| p, || 1, b,)") if isinstance(tree, walk.Group)]
        self.assertEqual(
            [walk.joined_text(arg) for arg in walk.call_arguments(group)],
            ["a", "|x,y|x+y", "Vec::<u8,u16>::new()", "move|p,q|p", "||1", "b"],
        )
        (group,) = [tree for tree in trees_of("f()") if isinstance(tree, walk.Group)]
        self.assertEqual(walk.call_arguments(group), [])

    def test_bindings_of_let_if_let_while_let_let_else_and_match(self) -> None:
        body = trees_of(
            "{ let a = x; let (b, c): (u8, u8) = y; let Some(d) = z else { return; }; "
            "if let Ok(e) = w { } while let Some(g) = v.pop() { } let n = if t { p } else { q }; "
            "let Pair { left, right: r2 } = pair; "
            "match m { Some(h) if h > 0 => 1, Foo { i, j: k } => { 2 } None => match q { _ => 3 }, s @ _ => 4 } }"
        )
        bindings: dict = {}
        walk.collect_bindings(body, bindings)
        sources = {name: sorted(walk.joined_text(source) for source in found) for name, found in bindings.items()}
        self.assertEqual(
            sources,
            {
                "a": ["x"], "b": ["y"], "c": ["y"], "d": ["z"], "e": ["w"], "g": ["v.pop()"],
                "n": ["ift{p}else{q}"], "left": ["pair"], "r2": ["pair"],
                "h": ["m"], "i": ["m"], "k": ["m"], "s": ["m"],
            },
        )

    def test_path_parameter_types(self) -> None:
        generics = walk.path_generics(trees_of("<P: AsRef<Path>, Q, R>"), trees_of("R: AsRef<std::path::Path> + Send"))
        self.assertEqual(generics, frozenset({"P", "R"}))
        for text, expected in {
            "&Path": True, "&std::path::Path": True, "&'a Path": True, "PathBuf": True, "&PathBuf": True,
            "&mut PathBuf": True, "std::path::PathBuf": True, "&WorkspacePaths": True, "impl AsRef<Path>": True,
            "FilesystemUpload": True, "&FilesystemUpload": True,
            "P": True, "&R": True, "Path": False, "WorkspacePaths": False, "Option<&Path>": False, "&str": False,
            "impl AsRef<str>": False, "Q": False, "&[u8]": False,
        }.items():
            with self.subTest(ty=text):
                self.assertEqual(walk.is_path_type(trees_of(text), generics), expected)

    def test_named_params_follow_bindings_transitively(self) -> None:
        body = trees_of('{ let a = dir.join("x"); let b = a.parent(); let c = other; let d = c; }')
        ctx = walk.FnContext("x.rs", "f", "crate", (), False, [("dir", [], True), ("other", [], False)], 1, 1, body)
        self.assertEqual(ctx.named_params(trees_of("&b")), frozenset({"dir"}))
        self.assertEqual(ctx.named_params(trees_of("dir")), frozenset({"dir"}))
        self.assertEqual(ctx.named_params(trees_of("d")), frozenset())
        # A field or method named like the parameter is not the parameter.
        self.assertEqual(ctx.named_params(trees_of("self.dir")), frozenset())
        self.assertEqual(ctx.named_params(trees_of("x.dir()")), frozenset())

    def test_impl_type_names(self) -> None:
        for text, name in {"Foo": "Foo", "Foo<T>": "Foo", "crate::a::Foo<'a>": "Foo", "&mut Foo": "Foo", "dyn Foo": "Foo"}.items():
            with self.subTest(ty=text):
                self.assertEqual(walk.impl_type_name(trees_of(text)), name)

    def test_collision_names_are_listed_non_read_inventory_names(self) -> None:
        names = walk.collision_names(walk.DEFAULT_POLICY)
        self.assertIn("remove", names)
        self.assertIn("ensure_writable", names)
        # A listed read is no collision name, and names no other type has
        # stay denied outright.
        self.assertNotIn("list", names)
        for name in ("reconcile", "boot", "trash_list", "read_bytes_bounded"):
            self.assertNotIn(name, names)
            self.assertIn(name, walk.name_tables(walk.DEFAULT_POLICY).names)
        self.assertEqual(sorted(name for name, _note in walk.COLLISION_METHODS), sorted(walk.DEFAULT_POLICY.collision_names))
        self.assertTrue(all(note for _name, note in walk.COLLISION_METHODS))

    def test_malformed_pin_entries_are_refused(self) -> None:
        site = walk.DEFAULT_POLICY.collision_sites[0]
        exception = walk.DEFAULT_POLICY.output_exceptions[0]
        for name, entries in {
            "collision_sites": [site, site],
            "output_exceptions": [exception, dataclasses.replace(exception, output=" ")],
            "wrappers": [walk.DEFAULT_POLICY.wrappers[0]] * 2,
            "wrapper_calls": [walk.DEFAULT_POLICY.wrapper_calls[0]] * 2,
        }.items():
            with self.subTest(field=name):
                with self.assertRaises(walk.PolicyError):
                    walk.name_tables(dataclasses.replace(walk.DEFAULT_POLICY, **{name: entries}))
        with self.assertRaises(walk.PolicyError):
            walk.name_tables(dataclasses.replace(walk.DEFAULT_POLICY, collision_sites=[dataclasses.replace(site, output="")]))


class PinGreenControlTests(PinCase):
    def test_every_default_entry_matches_its_occurrences_exactly(self) -> None:
        result = run_seed([])[1]
        self.assertPasses(result)
        counts: dict = {}
        for occurrence in result.occurrences:
            self.assertIsNotNone(occurrence.entry, occurrence)
            counts[occurrence.entry] = counts.get(occurrence.entry, 0) + 1
        policy = walk.DEFAULT_POLICY
        tables = (
            (policy.output_exceptions, exception_lines),
            (policy.collision_sites, site_lines),
            (policy.wrapper_calls, wrapper_call_lines),
        )
        for entries, lines in tables:
            for entry in entries:
                with self.subTest(entry=entry):
                    self.assertEqual(counts.get(entry, 0), len(lines(entry)))
        self.assertEqual(
            {(rel, fn, parameter) for rel, fn, parameter in result.wrappers},
            {(entry.file, entry.fn, entry.parameter) for entry in policy.wrappers},
        )

    def test_entry_counts(self) -> None:
        policy = walk.DEFAULT_POLICY
        self.assertEqual(
            (len(policy.collision_sites), len(policy.output_exceptions), len(policy.wrappers), len(policy.wrapper_calls)),
            (61, 49, 39, 49),
        )
        # Every listed wrapper has a way in for the seeds below.
        self.assertEqual({wrapper_key(entry) for entry in policy.wrappers}, set(WRAPPER_ARGUMENTS))
        self.assertEqual(set(WRAPPER_ARGUMENTS), set(WRAPPER_CALLEES))


class CollisionRuleTests(PinCase):
    def test_ensure_writable_on_a_workspace_receiver_in_a_route(self) -> None:
        self.assertMarked([Edit(DRAFTS_RS, f'let _ = state.workspace.ensure_writable("a.md"); {EXPECT}\n', fn="promote")], "collision-site")

    def test_report_on_a_workspace_receiver_in_a_route(self) -> None:
        # `report` is a collision name for the tunnel's control attach; on a
        # workspace receiver no site lists, it still fails.
        self.assertMarked([Edit(DRAFTS_RS, f"let _ = state.workspace.report(); {EXPECT}\n", fn="promote")], "collision-site")

    def test_unlisted_collision_site(self) -> None:
        self.assertMarked(
            [Edit(FILES_RS, f"let mut map = std::collections::HashMap::<u8, u8>::new();\nlet _ = map.remove(&1); {EXPECT}\n", fn="api_files")],
            "collision-site",
        )

    def test_stale_site_entry(self) -> None:
        stale = walk.CollisionSite(FILES_RS, "api_files", "map", "remove", "a map entry")
        _expected, result = run_seed([], adding(FIXTURE_POLICY, "collision_sites", stale))
        self.assertFindings(result, {("collision-stale", FILES_RS, def_line(FILES_RS, "api_files"))})

    def test_a_site_entry_on_another_receiver_is_stale_and_its_call_unlisted(self) -> None:
        stale = walk.CollisionSite(FILES_RS, "api_files", "other", "remove", "a map entry")
        self.assertMarked(
            [Edit(FILES_RS, f"let mut map = std::collections::HashMap::<u8, u8>::new();\nlet _ = map.remove(&1); {EXPECT}\n", fn="api_files")],
            "collision-site",
            adding(FIXTURE_POLICY, "collision_sites", stale),
            {("collision-stale", FILES_RS, def_line(FILES_RS, "api_files"))},
        )

    def test_each_default_site_with_its_entry_removed(self) -> None:
        for entry in walk.DEFAULT_POLICY.collision_sites:
            with self.subTest(site=(entry.file, entry.fn, entry.receiver, entry.name)):
                _expected, result = run_seed([], without(FIXTURE_POLICY, "collision_sites", entry))
                self.assertFindings(result, {("collision-site", entry.file, line) for line in site_lines(entry)})

    def test_a_receiver_bound_from_a_denied_source_fails_even_when_listed(self) -> None:
        cases = {
            "let binding": (
                "let ws = crate::path_gate::host::live_workspace(state); // expect denied-name\nlet _ = ws.remove(\"a\"); // expect\n",
                "ws",
            ),
            "transitive binding": (
                "let ws = crate::path_gate::host::live_workspace(state); // expect denied-name\nlet held = ws.clone();\n"
                "let _ = held.remove(\"a\"); // expect\n",
                "held",
            ),
            "a report on a let binding": (
                "let ws = crate::path_gate::host::live_workspace(state); // expect denied-name\nlet _ = ws.report(); // expect\n",
                "ws",
            ),
            "if let binding": (
                "if let Some(ws) = crate::path_gate::host::live_workspace(state) { // expect denied-name\n"
                "    let _ = ws.root(); // expect\n}\n",
                "ws",
            ),
            "match binding": (
                "match state.workspace_root.clone() { // expect denied-field\n    root => {\n        let _ = root.paths(); // expect\n    }\n}\n",
                "root",
            ),
        }
        for label, (body, receiver) in cases.items():
            with self.subTest(binding=label):
                name = re.search(rf"\b{receiver}\.(\w+)\(", body).group(1)
                site = walk.CollisionSite(FILES_RS, "api_files", receiver, name, "a seeded site")
                expected, result = run_seed([Edit(FILES_RS, body, fn="api_files")], adding(FIXTURE_POLICY, "collision_sites", site))
                marks = {}
                text_lines = insert_text(FIXTURE[FILES_RS], body, fn="api_files")[0].splitlines()
                for number, line in enumerate(text_lines, 1):
                    if EXPECT in line:
                        marks[number] = line.split(EXPECT, 1)[1].strip() or "collision-receiver"
                self.assertFindings(result, {(rule, FILES_RS, number) for number, rule in marks.items()})

    def test_a_parameter_of_a_denied_type_fails_even_when_listed(self) -> None:
        body = (
            "fn hold(ws: &chan_workspace::Workspace) { // expect denied-type\n"
            "    let _ = ws.root(); // expect\n}\n"
        )
        site = walk.CollisionSite(FILES_RS, "hold", "ws", "root", "a seeded site")
        _expected, result = run_seed([Edit(FILES_RS, body, at_end=True)], adding(FIXTURE_POLICY, "collision_sites", site))
        start = line_of(FIXTURE[FILES_RS] + "\n" + body, "fn hold(")
        self.assertFindings(result, {("denied-type", FILES_RS, start), ("collision-receiver", FILES_RS, start + 1)})

    def test_the_raw_workspace_path_form_stays_a_denied_type(self) -> None:
        self.assertMarked([Edit(FILES_RS, f'let _ = chan_workspace::Workspace::remove(ws, "a"); {EXPECT}\n', fn="api_files")], "denied-type")

    def test_the_enclosing_fn_is_the_innermost_named_fn(self) -> None:
        nested = "fn inner(map: &mut std::collections::HashMap<u8, u8>) {\n    let _ = map.remove(&1); // expect\n}\n"
        traits = "trait Sweep {\n    fn sweep(&self, map: &mut std::collections::HashMap<u8, u8>) {\n        let _ = map.remove(&1); // expect\n    }\n}\n"
        impls = (
            "struct Holder(std::collections::HashMap<u8, u8>);\n\nimpl Drop for Holder {\n    fn drop(&mut self) {\n"
            "        let _ = (|| self.0.remove(&1))(); // expect\n    }\n}\n"
        )
        for label, edit, fn, receiver in (
            ("a fn inside a body", Edit(FILES_RS, nested, fn="api_files"), "inner", "map"),
            ("a trait default body", Edit(FILES_RS, traits, at_end=True), "Sweep::sweep", "map"),
            ("a trait impl through a closure", Edit(FILES_RS, impls, at_end=True), "Holder::drop", "self.0"),
        ):
            with self.subTest(label=label):
                listed = adding(FIXTURE_POLICY, "collision_sites", walk.CollisionSite(FILES_RS, fn, receiver, "remove", "x"))
                expected, result = run_seed([edit], listed)
                self.assertPasses(result)
                wrong = adding(FIXTURE_POLICY, "collision_sites", walk.CollisionSite(FILES_RS, "api_files", receiver, "remove", "x"))
                self.assertMarked([edit], "collision-site", wrong, {("collision-stale", FILES_RS, def_line(FILES_RS, "api_files"))})


class OutputExceptionTests(PinCase):
    def test_each_exception_on_an_unlisted_destination_in_its_fn(self) -> None:
        for entry in walk.DEFAULT_POLICY.output_exceptions:
            with self.subTest(exception=(entry.file, entry.fn, entry.call, entry.destination)):
                rule = "denied-method" if entry.call.startswith(".") else "denied-path"
                result = self.assertMarked([unlisted_destination_edit(entry)], rule)
                self.assertIn("no output exception lists", result.findings[0].message)

    def test_each_exception_with_its_entry_removed(self) -> None:
        pinned = set()
        for entry in walk.DEFAULT_POLICY.output_exceptions:
            key = (entry.file[len(SERVER) + 1 :], entry.fn, entry.call)
            with self.subTest(exception=key):
                rule = "denied-method" if entry.call.startswith(".") else "denied-path"
                expected = {(rule, entry.file, line) for line in exception_lines(entry)}
                if key[:2] in UNDERIVED_BY_EXCEPTION:
                    expected.add(("wrapper-not-derived", entry.file, def_line(entry.file, entry.fn)))
                _seed, result = run_seed([], without(FIXTURE_POLICY, "output_exceptions", entry))
                self.assertFindings(result, expected)
                pinned.add(key)
        self.assertTrue(set(PINNED_OUTPUTS) <= pinned, set(PINNED_OUTPUTS) - pinned)

    def test_stale_exception_entry(self) -> None:
        stale = walk.OutputException(FILES_RS, "api_files", "std::fs::write", '"a.md"', "a note")
        _expected, result = run_seed([], adding(FIXTURE_POLICY, "output_exceptions", stale))
        self.assertFindings(result, {("exception-stale", FILES_RS, def_line(FILES_RS, "api_files"))})

    def test_a_listed_write_passes_and_the_same_call_elsewhere_fails(self) -> None:
        entry = walk.OutputException(FILES_RS, "api_files", "std::fs::write", '"a.md"', "a note")
        listed = adding(FIXTURE_POLICY, "output_exceptions", entry)
        _expected, result = run_seed([Edit(FILES_RS, 'let _ = std::fs::write("a.md", b"x");\n', fn="api_files")], listed)
        self.assertPasses(result)
        self.assertMarked([Edit(FILES_RS, f'let _ = std::fs::write("a.md", b"x");\nlet _ = std::fs::write("b.md", b"x"); {EXPECT}\n', fn="api_files")], "denied-path", listed)
        # The same destination in another fn is not the listed write.
        self.assertMarked(
            [Edit(FILES_RS, f'let _ = std::fs::write("a.md", b"x"); {EXPECT}\n', fn="read_note")],
            "denied-path",
            listed,
            {("exception-stale", FILES_RS, def_line(FILES_RS, "api_files"))},
        )

    def test_builder_destinations(self) -> None:
        stored = (
            "let mut options = std::fs::OpenOptions::new();\noptions.write(true);\n"
            'let _ = options.open("a");\nlet _ = options.open("b");\n'
        )
        cases = {
            "a stored builder reaching two terminal calls": (stored, "std::fs::OpenOptions::new", '"a";"b"'),
            "File::options": ('let _ = std::fs::File::options().append(true).open("log");\n', "std::fs::File::options", '"log"'),
            "a tokio builder with await": (
                'let _ = tokio::fs::OpenOptions::new().write(true).open("log").await;\n', "tokio::fs::OpenOptions::new", '"log"'
            ),
            "a DirBuilder chain": ('let _ = std::fs::DirBuilder::new().recursive(true).create("d");\n', "std::fs::DirBuilder::new", '"d"'),
            "an import": ("", "std::fs::write", ""),
        }
        for label, (body, call, destination) in cases.items():
            with self.subTest(label=label):
                edits = [Edit(FILES_RS, body, fn="api_files")] if body else [Edit(FILES_RS, "use std::fs::write;\n")]
                fn = "api_files" if body else ""
                entry = walk.OutputException(FILES_RS, fn, call, destination, "a seeded output")
                _expected, result = run_seed(edits, adding(FIXTURE_POLICY, "output_exceptions", entry))
                self.assertPasses(result)
                other = adding(FIXTURE_POLICY, "output_exceptions", dataclasses.replace(entry, destination=destination + "x"))
                _expected, result = run_seed(edits, other)
                self.assertEqual({finding.rule for finding in result.findings}, {"denied-path", "exception-stale"})


class WrapperTests(PinCase):
    def test_only_the_upload_resolver_calls_stream_resolved_upload(self) -> None:
        body = (
            "use crate::routes::transfer::stream_resolved_upload as stream;\n"
            "fn another_route() {\n"
            "    let _ = stream(&bulk, None, None, upload, limit, field); // expect\n"
            "}\n"
        )
        self.assertMarked([Edit(FILES_RS, body, at_end=True)], "wrapper-call")

    def test_each_wrapper_called_from_an_unlisted_fn(self) -> None:
        for wrapper in walk.DEFAULT_POLICY.wrappers:
            key = wrapper_key(wrapper)
            with self.subTest(wrapper=key):
                call = WRAPPER_ARGUMENTS[key].format(call=WRAPPER_CALLEES[key], dest=ELSEWHERE)
                body = f"fn unlisted_caller() {{\n    let _ = {call}; {EXPECT}\n}}\n"
                self.assertMarked([Edit(FILES_RS, body, at_end=True)], "wrapper-call")

    def test_each_listed_caller_on_another_destination(self) -> None:
        seeded = set()
        for entry in walk.DEFAULT_POLICY.wrapper_calls:
            key = callee_of(entry)
            if entry.call.startswith("."):
                # A method call is a call of every method wrapper with its
                # name and arity.
                seeded |= {wrapper_key(wrapper) for wrapper in walk.DEFAULT_POLICY.wrappers if short_fn(wrapper.fn) == entry.call[1:]}
            with self.subTest(caller=(entry.file, entry.fn, entry.call)):
                call = WRAPPER_ARGUMENTS[key].format(call=("recv" + entry.call) if entry.call.startswith(".") else entry.call, dest=ELSEWHERE)
                self.assertMarked([Edit(entry.file, f"let _ = {call}; {EXPECT}\n", fn=short_fn(entry.fn))], "wrapper-call")
                seeded.add(key)
        # Wrappers with no walked caller have no listed caller to move.
        without_callers = {wrapper_key(wrapper) for wrapper in walk.DEFAULT_POLICY.wrappers} - seeded
        self.assertEqual(
            without_callers,
            {
                ("config.rs", "ServerConfig::store_terminal_background_opacity"),
                ("auth.rs", "load_or_create_token"),
                ("devserver/sidecar.rs", "sweep_orphaned_sidecars_for_stop"),
                ("devserver_gateway.rs", "write_preshared_key_file"),
                ("mcp_bridge.rs", "start"),
                ("handoff.rs", "start_listener"),
                ("routes/transfer.rs", "stream_resolved_upload"),
            },
        )

    def test_each_caller_entry_removed(self) -> None:
        removed = set()
        for entry in walk.DEFAULT_POLICY.wrapper_calls:
            key = (entry.file[len(SERVER) + 1 :], entry.fn)
            with self.subTest(caller=(entry.file, entry.fn, entry.call)):
                expected = {("wrapper-call", entry.file, line) for line in wrapper_call_lines(entry)}
                # Of the two calls in `load_or_create_token` and the three in
                # `start_stable`, each alone derives its fn.
                if key in UNDERIVED_BY_CALL:
                    expected.add(("wrapper-not-derived", entry.file, def_line(entry.file, entry.fn)))
                _seed, result = run_seed([], without(FIXTURE_POLICY, "wrapper_calls", entry))
                self.assertFindings(result, expected)
                removed.add(key)
                removed.add(key + (entry.call,))
        self.assertTrue(set(PINNED_CALLERS) <= removed, set(PINNED_CALLERS) - removed)

    def test_a_new_fn_passing_its_path_parameter_to_save_toml(self) -> None:
        shapes = {
            "directly": "fn save_note(path: &std::path::Path) -> Result<(), String> {\n    crate::store::save_toml(path, &0u8) // expect\n}\n",
            "through a let": (
                "fn save_note(dir: &std::path::Path) -> Result<(), String> {\n"
                '    let path = dir.join("note.toml");\n    crate::store::save_toml(&path, &0u8) // expect\n}\n'
            ),
        }
        for label, body in shapes.items():
            with self.subTest(shape=label):
                # No entry at all: the call is unlisted.
                self.assertMarked([Edit(FILES_RS, body, at_end=True)], "wrapper-call")
                # Its call listed but no wrapper table entry: the fn is a
                # derived wrapper the table lacks.
                destination = "path" if label == "directly" else "&path"
                parameter = "path" if label == "directly" else "dir"
                call = walk.WrapperCall(FILES_RS, "save_note", "crate::store::save_toml", destination)
                listed = adding(FIXTURE_POLICY, "wrapper_calls", call)
                text = FIXTURE[FILES_RS] + "\n" + body
                expected = {("wrapper-unlisted", FILES_RS, line_of(text, "fn save_note("))}
                _seed, result = run_seed([Edit(FILES_RS, body.replace(" // expect", ""), at_end=True)], listed)
                self.assertFindings(result, expected)
                # Both listed, it passes: a wrapper with no walked caller.
                both = adding(listed, "wrappers", walk.Wrapper(FILES_RS, "save_note", parameter))
                _seed, result = run_seed([Edit(FILES_RS, body.replace(" // expect", ""), at_end=True)], both)
                self.assertPasses(result)
                self.assertIn((FILES_RS, "save_note", parameter), result.wrappers)

    def test_a_listed_wrapper_the_walk_does_not_derive(self) -> None:
        for label, wrapper, line in (
            ("a fn whose writes reach no parameter", walk.Wrapper(FILES_RS, "read_note", "view"), def_line(FILES_RS, "read_note")),
            ("a fn that does not exist", walk.Wrapper(FILES_RS, "no_such_fn", "path"), 0),
        ):
            with self.subTest(label=label):
                _seed, result = run_seed([], adding(FIXTURE_POLICY, "wrappers", wrapper))
                self.assertFindings(result, {("wrapper-not-derived", FILES_RS, line)})

    def test_stale_wrapper_call_entry(self) -> None:
        stale = walk.WrapperCall(FILES_RS, "api_files", "crate::store::save_toml", "path")
        _seed, result = run_seed([], adding(FIXTURE_POLICY, "wrapper_calls", stale))
        self.assertFindings(result, {("wrapper-call-stale", FILES_RS, def_line(FILES_RS, "api_files"))})

    def test_generic_and_impl_as_ref_path_parameters_make_wrappers(self) -> None:
        shapes = {
            "impl AsRef<Path>": ("fn save_any(path: impl AsRef<std::path::Path>) {\n", "path.as_ref()", "path"),
            "a bounded generic": ("fn save_any<P: AsRef<std::path::Path>>(path: P) {\n", "path.as_ref()", "path"),
            "a where-bounded generic": ("fn save_any<P>(path: P)\nwhere\n    P: AsRef<std::path::Path>,\n{\n", "path.as_ref()", "path"),
            "&WorkspacePaths": ("fn save_any(paths: &chan_workspace::paths::WorkspacePaths) {\n", "&paths.tokens", "paths"),
            "a match binding": ("fn save_any(path: &std::path::Path) {\n    match path.parent() {\n        Some(parent) => {\n", "parent", "path"),
        }
        for label, (head, destination, parameter) in shapes.items():
            with self.subTest(shape=label):
                closers = "        }\n        None => {}\n    }\n}\n" if "match" in head else "}\n"
                body = head + f"    let _ = std::fs::remove_file({destination});\n" + closers
                exception = walk.OutputException(FILES_RS, "save_any", "std::fs::remove_file", destination, "a seeded output")
                listed = adding(FIXTURE_POLICY, "output_exceptions", exception)
                _seed, result = run_seed([Edit(FILES_RS, body, at_end=True)], listed)
                self.assertFindings(result, {("wrapper-unlisted", FILES_RS, line_of(FIXTURE[FILES_RS] + "\n" + body, "fn save_any"))})
                both = adding(listed, "wrappers", walk.Wrapper(FILES_RS, "save_any", parameter))
                _seed, result = run_seed([Edit(FILES_RS, body, at_end=True)], both)
                self.assertPasses(result)

    def test_a_receiver_field_or_a_constant_destination_derives_nothing(self) -> None:
        body = (
            "struct Store {\n    path: std::path::PathBuf,\n}\n\nimpl Store {\n"
            "    fn clear(&self, other: &std::path::Path) {\n        let _ = other;\n"
            "        let _ = std::fs::remove_file(&self.path);\n        let _ = std::fs::remove_file(\"/fixed\");\n    }\n}\n"
        )
        listed = adding(
            FIXTURE_POLICY,
            "output_exceptions",
            walk.OutputException(FILES_RS, "Store::clear", "std::fs::remove_file", "&self.path", "a seeded output"),
            walk.OutputException(FILES_RS, "Store::clear", "std::fs::remove_file", '"/fixed"', "a seeded output"),
        )
        _seed, result = run_seed([Edit(FILES_RS, body, at_end=True)], listed)
        self.assertPasses(result)
        self.assertNotIn((FILES_RS, "Store::clear", "other"), result.wrappers)

    def test_a_method_wrapper_called_by_path_takes_the_argument_after_the_receiver(self) -> None:
        body = f"fn ufcs(config: &crate::config::ServerConfig) {{\n    let _ = crate::config::ServerConfig::save_to(config, {ELSEWHERE});\n}}\n"
        entry = walk.WrapperCall(FILES_RS, "ufcs", "crate::config::ServerConfig::save_to", ELSEWHERE)
        _seed, result = run_seed([Edit(FILES_RS, body, at_end=True)], adding(FIXTURE_POLICY, "wrapper_calls", entry))
        self.assertPasses(result)
        line = line_of(FIXTURE[FILES_RS] + "\n" + body, "ServerConfig::save_to(config")
        _seed, result = run_seed([Edit(FILES_RS, body, at_end=True)], adding(FIXTURE_POLICY, "wrapper_calls", dataclasses.replace(entry, destination="config")))
        self.assertFindings(result, {("wrapper-call", FILES_RS, line), ("wrapper-call-stale", FILES_RS, line - 1)})

    def test_a_method_wrapper_matches_any_receiver_with_its_name_and_arity(self) -> None:
        body = "fn store_thing(thing: &Thing, cfg: &u8) {\n    let _ = thing.save(cfg); // expect\n    let _ = thing.save(cfg, 1);\n    let _ = thing.save();\n}\n"
        self.assertMarked([Edit(FILES_RS, body, at_end=True)], "wrapper-call")


def _body(text: str) -> Edit:
    return Edit(FILES_RS, text, fn="api_files")


def _top(text: str) -> Edit:
    return Edit(FILES_RS, text)


def _tail(text: str) -> Edit:
    return Edit(FILES_RS, text, at_end=True)


def _platform_note(attribute: str, text: str) -> Edit:
    """Statements at the top of the `platform_note` that follows `attribute`."""
    return Edit(FILES_RS, text, fn="platform_note", after=attribute)


class ConfigurationResolutionTests(NameRuleCase):
    """A path resolves only against the bindings and definitions present in
    a configuration its site is compiled in, shadowing applied within each
    configuration."""

    def assertCases(self, cases: dict) -> None:
        """Each case is (rule, edits): `rule` fires at every marked line and
        nowhere else, or with `rule` None the walk passes."""
        for label, (rule, edits) in cases.items():
            with self.subTest(case=label):
                expected, result = run_seed(edits)
                if rule is None:
                    self.assertEqual(expected, set())
                    self.assertPasses(result)
                else:
                    self.assertSeed(expected, result, rule)

    def test_a_binding_outside_the_sites_configurations_hides_nothing(self) -> None:
        call = f"let _ = std::fs::File::options(); {EXPECT}\n"
        self.assertCases({
            "test-only `use .. as std`": ("denied-path", [_top("#[cfg(test)]\nuse crate::state as std;\n"), _body(call)]),
            "test-only `mod std`": ("denied-path", [_top("#[cfg(test)]\nmod std {\n    pub(crate) mod fs {}\n}\n"), _body(call)]),
            "test-only block `use .. as std`": ("denied-path", [_body("#[cfg(test)]\nuse crate::state as std;\n" + call)]),
            "windows-only `use .. as std` and a unix call": (
                "denied-path",
                [_top("#[cfg(windows)]\nuse crate::state as std;\n"), _platform_note("#[cfg(unix)]", f'let _ = std::fs::write("a", b"x"); {EXPECT}\n')],
            ),
            "embed-model-only `use .. as std` and a call without it": (
                "denied-path",
                [
                    _top('#[cfg(feature = "embed-model")]\nuse crate::state as std;\n'),
                    _tail(f'#[cfg(not(feature = "embed-model"))]\nfn without_model() {{\n    let _ = std::fs::write("a", b"x"); {EXPECT}\n}}\n'),
                ],
            ),
            # A block-level alias honours its cfg too: the module import
            # stays the production meaning.
            "test-only block `type` over a module import": (
                "denied-path",
                [
                    _top("use tempfile::NamedTempFile;\n"),
                    _body(f"#[cfg(test)]\ntype NamedTempFile = crate::state::AppState;\nlet _ = NamedTempFile::new_in(dir); {EXPECT}\n"),
                ],
            ),
            "an active import beside a disjoint test import": (
                "denied-path",
                [
                    _top("#[cfg(not(test))]\nuse std::fs as store;\n#[cfg(test)]\nuse crate::state as store;\n"),
                    _body(f'let _ = store::write("a.md", b"x"); {EXPECT}\n'),
                ],
            ),
        })

    def test_a_type_alias_outside_the_uses_configurations_holds_nothing(self) -> None:
        def pair(test: str, production: str, use: str) -> list:
            return [_tail(f"#[cfg(test)]\n{test}\n#[cfg(not(test))]\n{production}\n\n{use}")]

        field = "pub struct Held {\n    pub pair: Pair,\n}\n"
        local = "fn hold() {\n    let _held: Many<crate::path_gate::GateTicket> = (None,);\n}\n"
        self.assertCases({
            "a test-only alias holding a gate type": (
                None, pair("type Pair = (crate::path_gate::GateTicket, u8);", "type Pair = (u8, u8);", field)
            ),
            "a test-only alias holding a collection": (
                None, pair("type Many<T> = (Vec<T>,);", "type Many<T> = (Option<T>,);", local)
            ),
            "the production alias holding a gate type": (
                "stored-gate-type",
                pair("type Pair = (u8, u8);", "type Pair = (crate::path_gate::GateTicket, u8);", field.replace("Pair,", f"Pair, {EXPECT}")),
            ),
            "the production alias holding a collection": (
                "stored-gate-type",
                pair("type Many<T> = (Option<T>,);", "type Many<T> = (Vec<T>,);", local.replace("(None,);", f"(Vec::new(),); {EXPECT}")),
            ),
        })

    def test_a_denied_binding_outside_the_sites_configurations_adds_no_meaning(self) -> None:
        self.assertCases({
            "test-only fs alias over a production module": (
                None,
                [
                    _top("#[cfg(test)]\nuse std::fs as extras;\n"),
                    _tail("#[cfg(not(test))]\nmod extras {\n    pub(crate) fn write(_path: &str, _bytes: &[u8]) {}\n}\n"),
                    _body('extras::write("a", b"x");\n'),
                ],
            ),
            "test-only fs alias left unused": (None, [_top("#[cfg(test)]\nuse std::fs as extras;\n")]),
            "test-only fs import over a production helper": (
                None,
                [
                    _top("#[cfg(test)]\nuse std::fs::copy;\n"),
                    _tail("#[cfg(not(test))]\nfn copy(_from: &str, _to: &str) {}\n"),
                    _body('copy("a", "b");\n'),
                ],
            ),
            "test-only block import over a module helper": (
                None,
                [_tail("fn copy(_from: &str, _to: &str) {}\n"), _body('#[cfg(test)]\nuse std::fs::copy;\ncopy("a", "b");\n')],
            ),
            "test-only glob beside a production glob": (
                None,
                [
                    Edit(STATE_RS, "pub(crate) fn write(_path: &str, _bytes: &[u8]) {}\n", at_end=True),
                    _top("#[cfg(test)]\nuse std::fs::*;\n#[cfg(not(test))]\nuse crate::state::*;\n"),
                    _body('write("a.md", b"x");\n'),
                ],
            ),
            "test-only block module over a module helper": (
                None,
                [
                    _tail("mod helpers {\n    pub(crate) fn write(_path: &str, _bytes: &[u8]) {}\n}\n"),
                    _body('#[cfg(test)]\nmod helpers {\n    pub(crate) use std::fs::write;\n}\nhelpers::write("a", b"x");\n'),
                ],
            ),
            # The platform fns' edits go first: each fn is found after the
            # first line naming its cfg.
            "disjoint platform imports": (
                "denied-path",
                [
                    _platform_note("#[cfg(unix)]", f'let _ = plat::write("a", b"x"); {EXPECT}\n'),
                    _platform_note("#[cfg(windows)]", 'let _ = plat::write("a", b"x");\n'),
                    _top("#[cfg(unix)]\nuse std::fs as plat;\n#[cfg(windows)]\nuse crate::state as plat;\n"),
                ],
            ),
            "disjoint feature imports": (
                "denied-path",
                [
                    _top('#[cfg(feature = "embeddings")]\nuse std::fs as store;\n#[cfg(not(feature = "embeddings"))]\nuse crate::state as store;\n'),
                    _tail(
                        f'#[cfg(feature = "embeddings")]\nfn with_embeddings() {{\n    let _ = store::write("a", b"x"); {EXPECT}\n}}\n\n'
                        '#[cfg(not(feature = "embeddings"))]\nfn without_embeddings() {\n    let _ = store::write("a", b"x");\n}\n'
                    ),
                ],
            ),
        })

    def test_a_reference_holds_each_meaning_under_its_configurations(self) -> None:
        self.assertTrue(hasattr(walk.NameResolver, "reference"), "the resolver gives no resolved reference")
        prod = walk.configurations(FIXTURE_POLICY, False)
        test = walk.configurations(FIXTURE_POLICY, True)
        source = walk.SourceFile("lib.rs", Path("lib.rs"))
        source.tokens, source.trees, source.inner_attrs, source.items = walk.parse_file_text(
            "#[cfg(not(test))]\nuse std::fs as store;\n#[cfg(test)]\nuse crate::fake as store;\n#[cfg(test)]\nmod fake {}\n"
        )
        source.parsed = True
        source.module_paths = {"crate"}
        source.module_configs = {"crate": set(prod + test)}
        source.prod_configs, source.test_configs = set(prod), set(test)
        resolver = walk.NameResolver([source])
        everywhere = resolver.mask(prod + test)
        reference = resolver.reference(("store", "write"), "lib.rs", 9, 13, "crate", (), everywhere)
        self.assertEqual((reference.written, reference.text, reference.rel, reference.line, reference.col), (("store", "write"), "store::write", "lib.rs", 9, 13))
        self.assertEqual(reference.configs, everywhere)
        meanings = {"::".join(meaning.path): meaning.configs for meaning in reference.meanings}
        self.assertEqual(meanings, {"std::fs::write": resolver.mask(prod), "crate::fake::write": resolver.mask(test)})
        self.assertEqual([link.text for meaning in reference.meanings for link in meaning.chain], ["use std::fs as store", "use crate::fake as store"])
        production = resolver.reference(("store", "write"), "lib.rs", 9, 13, "crate", (), resolver.mask(prod))
        self.assertEqual(production.paths, (("std", "fs", "write"),))


# A block-level module re-exporting each subject's crate or module, and the
# same with a re-exported write, which its `use` line names itself.
INNER_MODULE = (
    "mod inner {\n    pub use chan_workspace as cw;\n    pub use std::fs as sfs;\n    pub use std::os::unix::fs as ufs;\n"
    "    pub use tempfile as tf;\n}\n"
)
INNER_MODULE_WRITE = INNER_MODULE.replace("mod inner {\n", f"mod inner {{\n    pub use std::fs::write as put; {EXPECT}\n")
# Each denied subject reached through one block-level or generic form; a
# `type` alias names a type only, so a free fn (`symlink`, `atomic_write`)
# and a glob have no `type` spelling.
BLOCK_FORMS = {
    "block type": {
        "std::fs File::create": ("denied-path", "type Opener = std::fs::File;\n", 'let _ = Opener::create("a.md");'),
        "File::set_permissions": ("denied-path", "type Opener = std::fs::File;\n", "let _ = Opener::set_permissions(&file, perms);"),
        "NamedTempFile::new_in": ("denied-path", "type Temp = tempfile::NamedTempFile;\n", "let _ = Temp::new_in(dir);"),
        "TempDir::new_in": ("denied-path", "type Dir = tempfile::TempDir;\n", "let _ = Dir::new_in(dir);"),
        "Library::open_at": ("denied-constructor", "type Lib = chan_workspace::Library;\n", "let _ = Lib::open_at(path);"),
        "&Workspace": ("denied-type", f"type Tenant = chan_workspace::Workspace; {EXPECT}\n", "let _held: Option<&Tenant> = None;"),
    },
    "block extern crate": {
        "std::fs write": ("denied-path", "extern crate std as s;\n", 'let _ = s::fs::write("a.md", b"x");'),
        "set_permissions": ("denied-path", "extern crate std as s;\n", 'let _ = s::fs::set_permissions("a.md", perms);'),
        "symlink": ("denied-path", "extern crate std as s;\n", 'let _ = s::os::unix::fs::symlink("a", "b");'),
        "NamedTempFile::new_in": ("denied-path", "extern crate tempfile as tf;\n", "let _ = tf::NamedTempFile::new_in(dir);"),
        "tempdir_in": ("denied-path", "extern crate tempfile as tf;\n", "let _ = tf::tempdir_in(dir);"),
        "fs_ops::atomic_write": ("denied-path", "extern crate chan_workspace as cw;\n", 'let _ = cw::fs_ops::atomic_write(path, b"x");'),
        "Library::open_at": ("denied-constructor", "extern crate chan_workspace as cw;\n", "let _ = cw::Library::open_at(path);"),
        "&Workspace": ("denied-type", "extern crate chan_workspace as cw;\n", "let _held: Option<&cw::Workspace> = None;"),
        "glob": ("denied-glob", "extern crate std as s;\n", "use s::fs::*;"),
    },
    "block mod": {
        "std::fs write": ("denied-path", INNER_MODULE, 'let _ = inner::sfs::write("a.md", b"x");'),
        "set_permissions": ("denied-path", INNER_MODULE, 'let _ = inner::sfs::set_permissions("a.md", perms);'),
        "symlink": ("denied-path", INNER_MODULE, 'let _ = inner::ufs::symlink("a", "b");'),
        "NamedTempFile::new_in": ("denied-path", INNER_MODULE, "let _ = inner::tf::NamedTempFile::new_in(dir);"),
        "tempdir_in": ("denied-path", INNER_MODULE, "let _ = inner::tf::tempdir_in(dir);"),
        "fs_ops::atomic_write": ("denied-path", INNER_MODULE, 'let _ = inner::cw::fs_ops::atomic_write(path, b"x");'),
        "Library::open_at": ("denied-constructor", INNER_MODULE, "let _ = inner::cw::Library::open_at(path);"),
        "&Workspace": ("denied-type", INNER_MODULE, "let _held: Option<&inner::cw::Workspace> = None;"),
        "glob": ("denied-glob", INNER_MODULE, "use inner::sfs::*;"),
        "re-exported fn": ("denied-path", INNER_MODULE_WRITE, 'let _ = inner::put("a.md", b"x");'),
    },
    "generic type": {
        "std::fs File::create": ("denied-path", "type Opener<const N: usize = 0> = std::fs::File;\n", 'let _ = Opener::<0>::create("a.md");'),
        "File::set_permissions": (
            "denied-path", "type Opener<const N: usize = 0> = std::fs::File;\n", "let _ = Opener::<0>::set_permissions(&file, perms);"
        ),
        "NamedTempFile::new_in": ("denied-path", "type Temp<F = std::fs::File> = tempfile::NamedTempFile<F>;\n", "let _ = Temp::new_in(dir);"),
        "TempDir::new_in": ("denied-path", "type Dir<const N: usize = 0> = tempfile::TempDir;\n", "let _ = Dir::<0>::new_in(dir);"),
        "Library::open_at": ("denied-constructor", "type Lib<const N: usize = 0> = chan_workspace::Library;\n", "let _ = Lib::<0>::open_at(path);"),
        "&Workspace": (
            "denied-type", f"type Tenant<const N: usize = 0> = chan_workspace::Workspace; {EXPECT}\n", "let _held: Option<&Tenant<0>> = None;"
        ),
    },
}
def block_form_seeds() -> dict:
    """(form, subject) -> (rule, edits): the generic alias both at module
    level and in a block, every other form in `api_files`' body."""
    seeds = {}
    for form, subjects in BLOCK_FORMS.items():
        for subject, (rule, declaration, usage) in subjects.items():
            statement = f"{usage} {EXPECT}\n"
            if form == "generic type":
                seeds[("module generic type", subject)] = (rule, [_top(declaration), _body(statement)])
                seeds[("block generic type", subject)] = (rule, [_body(declaration + statement)])
            else:
                seeds[(form, subject)] = (rule, [_body(declaration + statement)])
    return seeds


class BlockItemResolutionTests(NameRuleCase):
    """Block-level `type` aliases, `extern crate .. as` renames and inline
    modules bind like module-level ones, and a type alias binds whatever
    generics it or its target carries."""

    def test_every_block_form_reaches_each_denied_subject(self) -> None:
        seeds = block_form_seeds()
        self.assertEqual(len(seeds), sum(len(subjects) for subjects in BLOCK_FORMS.values()) + len(BLOCK_FORMS["generic type"]))
        for (form, subject), (rule, edits) in seeds.items():
            with self.subTest(form=form, subject=subject):
                expected, result = run_seed(edits)
                self.assertSeed(expected, result, rule)

    def test_a_block_module_reads_self_and_super_from_its_own_place(self) -> None:
        # `super` in a block-level module names the module around the block.
        expected, result = run_seed([
            _top("use std::fs as module_fs;\n"),
            _body(
                "mod inner {\n    use std::fs as inner_fs;\n\n    pub(crate) fn stores() {\n"
                f'        let _ = self::inner_fs::write("a.md", b"x"); {EXPECT}\n'
                f'        let _ = super::module_fs::write("a.md", b"x"); {EXPECT}\n'
                "    }\n}\ninner::stores();\n"
            ),
        ])
        self.assertSeed(expected, result, "denied-path")

    def test_associated_and_foreign_types_in_a_body_bind_nothing(self) -> None:
        # Inside an impl its associated type has no bare name, so the module
        # import still names `Output` there; a trait's and an extern block's
        # `type` items are no aliases either.
        expected, result = run_seed([
            _top("use std::fs::File as Output;\n"),
            _body(
                "struct Holder;\n\nimpl std::ops::Not for Holder {\n    type Output = crate::state::AppState;\n\n"
                f'    fn not(self) -> Self::Output {{\n        let _ = Output::create("a.md"); {EXPECT}\n        todo!()\n    }}\n}}\n\n'
                'trait Opener {\n    type File;\n}\n\nextern "C" {\n    type Opaque;\n}\n'
            ),
        ])
        self.assertSeed(expected, result, "denied-path")

    def test_a_parenthesized_alias_binds_the_type_it_holds(self) -> None:
        resolver = resolver_of({"crate": "type F = (std::fs::File);\ntype G = ((std::fs::File));\n"})
        for name in ("F", "G"):
            with self.subTest(alias=name):
                (found,) = resolver.resolve((name, "create"), "crate")
                self.assertEqual("::".join(found.path), "std::fs::File::create")
                self.assertEqual([link.text for link in found.chain], [f"type {name} = std::fs::File"])
        subjects = {
            "File::create": ("denied-path", "type F = (std::fs::File);\n", 'let _ = F::create("a.md");'),
            "File::options": ("denied-path", "type F = (std::fs::File);\n", "let _ = F::options();"),
            "doubly parenthesized File::create_new": ("denied-path", "type F = ((std::fs::File));\n", 'let _ = F::create_new("a.md");'),
            "Library::open_at": ("denied-constructor", "type L = (chan_workspace::Library);\n", "let _ = L::open_at(path);"),
            "NamedTempFile::new_in": ("denied-path", "type Ntf = (tempfile::NamedTempFile);\n", "let _ = Ntf::new_in(dir);"),
        }
        for subject, (rule, declaration, usage) in subjects.items():
            statement = f"{usage} {EXPECT}\n"
            for place, edits in (
                ("module", [_top(declaration), _body(statement)]),
                ("block", [_body(declaration + statement)]),
            ):
                with self.subTest(subject=subject, place=place):
                    expected, result = run_seed(edits)
                    self.assertSeed(expected, result, rule)

    def test_a_tuple_alias_binds_nothing(self) -> None:
        resolver = resolver_of({"crate": "type Pair = (std::fs::File, u8);\ntype One = (std::fs::File,);\ntype Unit = ();\n"})
        for name in ("Pair", "One", "Unit"):
            with self.subTest(alias=name):
                (found,) = resolver.resolve((name, "create"), "crate")
                self.assertEqual("::".join(found.path), f"crate::{name}::create")
                self.assertEqual(found.chain, ())
        expected, result = run_seed([
            _body("type Pair = (std::fs::File, u8);\ntype One = (std::fs::File,);\nlet _ = Pair::default();\nlet _ = One::default();\n")
        ])
        self.assertEqual(expected, set())
        self.assertPasses(result)


# ---------------------------------------------------------------------------
# Storage, qualified paths and path-form collision names, by resolution
# ---------------------------------------------------------------------------

# Each place a gate type is stored, with `{T}` where the type goes; one item
# name per place so every place fits in one file.
STORAGE_PLACES = (
    "struct HeldField {\n    ticket: Option<{T}>, // expect\n}\n",
    "enum HeldVariant {\n    One({T}), // expect\n}\n",
    "union HeldUnion {\n    ticket: std::mem::ManuallyDrop<{T}>, // expect\n}\n",
    "static HELD_STATIC: std::sync::Mutex<Option<{T}>> = std::sync::Mutex::new(None); // expect\n",
    "const HELD_CONST: Option<{T}> = None; // expect\n",
    "fn hold_element() {\n    let _held: Vec<{T}> = Vec::new(); // expect\n}\n",
)
# Spellings of the gate type `GateTicket` other than its own name: the edits
# that bind the spelling, and the spelling.
GATE_TYPE_SPELLINGS = {
    "use .. as": ([_top("use crate::path_gate::GateTicket as Ticket;\n")], "Ticket"),
    "pub use re-export": (
        [Edit(ROUTES_RS, "pub(crate) use crate::path_gate::GateTicket as Ticket;\n"), _top("use super::Ticket;\n")],
        "Ticket",
    ),
    "trusted re-export": ([Edit(GATE_MOD_RS, "pub(crate) use host::GateTicket as Pass;\n")], "crate::path_gate::Pass"),
    "module type alias": ([_top("type Ticket = crate::path_gate::GateTicket;\n")], "Ticket"),
    "generic type alias": ([_top("type Ticket<const N: usize = 0> = crate::path_gate::GateTicket;\n")], "Ticket<0>"),
}
# Spellings of a collection type other than its own name.
COLLECTION_SPELLINGS = {
    "use .. as": ([_top("use std::collections::VecDeque as Queue;\n")], "Queue"),
    "generic type alias": ([_top("type Queue<T> = std::collections::VecDeque<T>;\n")], "Queue"),
    "pub use re-export": (
        [Edit(ROUTES_RS, "pub(crate) use std::collections::VecDeque as Queue;\n"), _top("use super::Queue;\n")],
        "Queue",
    ),
}
# Places a collection makes a gate type stored that are not storage
# themselves: a local's type, a turbofish and a return type.
COLLECTION_PLACES = (
    "fn hold_local() {\n    let _held: {Q}<{T}> = todo!(); // expect\n}\n",
    "fn hold_turbofish() {\n    let _held = {Q}::<{T}>::new(); // expect\n}\n",
    "fn hold_returned() -> {Q}<{T}> { // expect\n    todo!()\n}\n",
)


def _placed(places: tuple, **names: str) -> str:
    text = "\n".join(places)
    for key, value in names.items():
        text = text.replace("{" + key + "}", value)
    return text


class StoredGateTypeResolutionTests(NameRuleCase):
    """A gate type is stored whatever it is called: the storage check
    resolves each type path in its own module or block, the stored type and
    the collection around it alike, while a borrowed parameter stays clean."""

    def test_a_renamed_gate_type_is_found_in_every_storage_place(self) -> None:
        for label, (edits, spelling) in GATE_TYPE_SPELLINGS.items():
            with self.subTest(spelling=label):
                expected, result = run_seed([*edits, _tail(_placed(STORAGE_PLACES, T=spelling))])
                self.assertEqual(len(expected), len(STORAGE_PLACES))
                self.assertSeed(expected, result, "stored-gate-type")

    def test_a_renamed_collection_makes_its_element_stored(self) -> None:
        for label, (edits, collection) in COLLECTION_SPELLINGS.items():
            for gate in ("crate::path_gate::GateTicket", "Ticket"):
                with self.subTest(collection=label, gate=gate):
                    renamed = [_top("use crate::path_gate::GateTicket as Ticket;\n")] if gate == "Ticket" else []
                    expected, result = run_seed([*edits, *renamed, _tail(_placed(COLLECTION_PLACES, Q=collection, T=gate))])
                    self.assertEqual(len(expected), len(COLLECTION_PLACES))
                    self.assertSeed(expected, result, "stored-gate-type")

    def test_block_level_renames_resolve_in_their_block(self) -> None:
        cases = {
            "block type alias in a block struct": "type Ticket = crate::path_gate::GateTicket;\n"
            "struct Held {\n    ticket: Ticket, // expect\n}\n",
            "block use .. as in a block static": "use crate::path_gate::GateTicket as Ticket;\n"
            "static HELD: std::sync::Mutex<Option<Ticket>> = std::sync::Mutex::new(None); // expect\n",
            "block collection rename": "use std::collections::HashMap as Map;\n"
            "let _held: Map<u8, crate::path_gate::GateTicket> = todo!(); // expect\n",
        }
        for label, body in cases.items():
            with self.subTest(case=label):
                expected, result = run_seed([_body(body)])
                self.assertSeed(expected, result, "stored-gate-type")

    def test_an_alias_of_a_type_holding_a_gate_type_is_read_through(self) -> None:
        cases = {
            "an alias of a path with the gate type in its arguments": (
                "type Held = Option<crate::path_gate::GateTicket>;\n\nstruct Stash {\n    held: Held, // expect\n}\n"
            ),
            "an alias of a tuple": (
                "type Pair = (crate::path_gate::GateTicket, u8);\n\n"
                "static HELD: std::sync::Mutex<Option<Pair>> = std::sync::Mutex::new(None); // expect\n"
            ),
            "a generic alias holding a collection": (
                "type Many<T> = Option<Vec<T>>;\n\nfn hold() {\n    let _held: Many<crate::path_gate::GateTicket> = None; // expect\n}\n"
            ),
            "an alias of an alias": (
                "type Inner = crate::path_gate::GateTicket;\ntype Held = Option<Inner>;\n\nconst HELD: Held = None; // expect\n"
            ),
        }
        for label, text in cases.items():
            with self.subTest(case=label):
                expected, result = run_seed([_tail(text)])
                self.assertSeed(expected, result, "stored-gate-type")

    def test_a_borrowed_gate_type_stays_clean_under_any_name(self) -> None:
        borrow = (
            "fn borrow(ticket: &Ticket) -> Option<&Ticket> {\n    let held: Option<&Ticket> = Some(ticket);\n    held\n}\n"
        )
        cases = {
            "use .. as": [_top("use crate::path_gate::GateTicket as Ticket;\n"), _tail(borrow)],
            "type alias": [_top("type Ticket = crate::path_gate::GateTicket;\n"), _tail(borrow)],
            "block use .. as": [_body("use crate::path_gate::GateTicket as Ticket;\n" + borrow)],
            "a renamed collection of something else": [
                _top("use std::collections::VecDeque as Queue;\n"),
                _tail("fn hold(ticket: &crate::path_gate::GateTicket) {\n    let _held: Queue<u8> = Queue::new();\n    let _ = ticket;\n}\n"),
            ],
            "a local generic type that is no collection": [
                _tail(
                    "struct Slot<T>(T);\n\nfn hold(ticket: &crate::path_gate::GateTicket) {\n"
                    "    let _held: Slot<&crate::path_gate::GateTicket> = Slot(ticket);\n}\n"
                ),
            ],
        }
        for label, edits in cases.items():
            with self.subTest(case=label):
                expected, result = run_seed(edits)
                self.assertEqual(expected, set())
                self.assertPasses(result)

    def test_an_inherent_qualified_collection_makes_its_element_stored(self) -> None:
        renamed = _top("use crate::path_gate::GateTicket as Ticket;\n")
        cases = {
            "a path": [_body(f"let _held = <std::vec::Vec<crate::path_gate::GateTicket>>::new(); {EXPECT}\n")],
            "a renamed element": [renamed, _body(f"let _held = <Vec<Ticket>>::with_capacity(4); {EXPECT}\n")],
            "a member named without a call": [renamed, _body(f"let _push = <Vec<Ticket>>::push; {EXPECT}\n")],
            "a deque": [renamed, _body(f"let _held = <std::collections::VecDeque<Ticket>>::new(); {EXPECT}\n")],
            "a renamed collection": [
                renamed,
                _top("use std::collections::VecDeque as Queue;\n"),
                _body(f"let _held = <Queue<Ticket>>::new(); {EXPECT}\n"),
            ],
            "a map value": [renamed, _body(f"let _held = <std::collections::HashMap<u8, Ticket>>::new(); {EXPECT}\n")],
            "a parenthesized self type": [_body(f"let _held = <(Vec<crate::path_gate::GateTicket>)>::new(); {EXPECT}\n")],
        }
        for label, edits in cases.items():
            with self.subTest(case=label):
                expected, result = run_seed(edits)
                self.assertSeed(expected, result, "stored-gate-type")

    def test_a_qualified_generic_self_type_matches_its_turbofish_twin(self) -> None:
        # The same findings, by rule and line, for each spelling; a borrowed
        # gate type outside a collection stays clean in both.
        twins = {
            "an option of the gate type": ("<Option<Ticket>>::None", "Option::<Ticket>::None", False),
            "an option of a borrow": ("<Option<&Ticket>>::Some(ticket)", "Option::<&Ticket>::Some(ticket)", False),
            "a vector of the gate type": ("<std::vec::Vec<Ticket>>::new()", "std::vec::Vec::<Ticket>::new()", True),
            "a vector of a borrow": ("<Vec<&Ticket>>::new()", "Vec::<&Ticket>::new()", True),
        }
        for label, (qualified, turbofish, stored) in twins.items():
            with self.subTest(case=label):
                found = []
                for form in (qualified, turbofish):
                    expected, result = run_seed([
                        _top("use crate::path_gate::GateTicket as Ticket;\n"),
                        _tail(f"fn hold(ticket: &Ticket) {{\n    let _held = {form};\n    let _ = ticket;\n}}\n"),
                    ])
                    self.assertEqual(result.oracle_errors, [])
                    found.append({(finding.rule, finding.line) for finding in result.findings})
                self.assertEqual(found[0], found[1])
                self.assertEqual({rule for rule, _line in found[0]}, {"stored-gate-type"} if stored else set())


# Owner-dependent names in their plain and inherent qualified forms: the
# import that names the owner, the plain call, the qualified call and the
# rule both must give.
QUALIFIED_PAIRS = {
    "File::options": ("use std::fs::File;\n", "File::options()", "<File>::options()", "denied-path"),
    "File::create_new": ("use std::fs::File;\n", 'File::create_new("a.md")', '<File>::create_new("a.md")', "denied-path"),
    "NamedTempFile::new_in": (
        "use tempfile::NamedTempFile;\n", "NamedTempFile::new_in(dir)", "<NamedTempFile>::new_in(dir)", "denied-path"
    ),
    "File::set_permissions": (
        "use std::fs::File;\n", "File::set_permissions(&file, perms)", "<File>::set_permissions(&file, perms)", "denied-path"
    ),
    "Library::open": ("use chan_workspace::Library;\n", "Library::open(path)", "<Library>::open(path)", "denied-constructor"),
    "a path in the brackets": ("", "std::fs::File::options()", "<std::fs::File>::options()", "denied-path"),
    "generic arguments": (
        "",
        "tempfile::NamedTempFile::<std::fs::File>::new_in(dir)",
        "<tempfile::NamedTempFile<std::fs::File>>::new_in(dir)",
        "denied-path",
    ),
    "tokio File::create": ("use tokio::fs::File;\n", 'File::create("a.md")', '<File>::create("a.md")', "denied-path"),
}
# The same members on an owner the walked file defines itself.
UNRELATED_OWNER_CALLS = (
    "Holder::options()",
    'Holder::create_new("a.md")',
    "Holder::new_in(dir)",
    "Holder::set_permissions(&file, perms)",
    "Holder::open(path)",
    'Holder::create("a.md")',
)


class QualifiedPathTests(NameRuleCase):
    """`<T>::m` is the inherent path `T::m`, checked as the plain form is;
    `<T as Trait>::m` dispatches through `Trait::m`; a qualified form the
    checker cannot read is a finding."""

    def test_the_inherent_qualified_form_fails_exactly_as_the_plain_form(self) -> None:
        for label, (top, plain, qualified, rule) in QUALIFIED_PAIRS.items():
            for form, call in (("plain", plain), ("qualified", qualified)):
                with self.subTest(pair=label, form=form):
                    edits = ([_top(top)] if top else []) + [_body(f"let _ = {call}; {EXPECT}\n")]
                    expected, result = run_seed(edits)
                    self.assertSeed(expected, result, rule)

    def test_a_qualified_form_in_a_windows_item(self) -> None:
        expected, result = run_seed([_platform_note("#[cfg(windows)]", f"let _ = <std::fs::File>::options(); {EXPECT}\n")])
        self.assertSeed(expected, result, "denied-path")

    def test_an_unrelated_owner_with_the_same_member_passes_in_both_forms(self) -> None:
        plain = "".join(f"let _ = {call};\n" for call in UNRELATED_OWNER_CALLS)
        qualified = "".join(f"let _ = <{call.split('::', 1)[0]}>::{call.split('::', 1)[1]};\n" for call in UNRELATED_OWNER_CALLS)
        expected, result = run_seed([_tail("struct Holder;\n"), _body(plain + qualified)])
        self.assertEqual(expected, set())
        self.assertPasses(result)

    def test_trait_dispatch_resolves_through_the_trait(self) -> None:
        clean = (
            "let _ = <std::fs::File as Opener>::options();\n"
            "let _ = <chan_workspace::Library as Opener>::open(path);\n"
            "let _ = <std::fs::File as std::io::Write>::flush(&mut file);\n"
        )
        expected, result = run_seed([_body(clean)])
        self.assertEqual(expected, set())
        self.assertPasses(result)
        expected, result = run_seed([
            _top(f"use chan_workspace::Workspace as Tenant; {EXPECT}\n"),
            _body(f"let _ = <Holder as Tenant>::open(path); {EXPECT}\n"),
        ])
        self.assertSeed(expected, result, "denied-type")

    def test_a_qualified_form_it_cannot_read_is_a_finding(self) -> None:
        cases = {
            "nested qualification": f'let _ = <<std::fs::File as Opener>::Inner as Opener>::create("a.md"); {EXPECT}\n',
            "a spaced nested qualification": f"let _ = < <Holder>::Inner>::options(); {EXPECT}\n",
        }
        for label, body in cases.items():
            with self.subTest(case=label):
                expected, result = run_seed([_body(body)])
                self.assertSeed(expected, result, "qualified-path")

    def test_a_path_after_a_closing_angle_is_read_from_its_root(self) -> None:
        # After an `impl` or `for` generic list the path is rooted; after
        # any other `>` it could follow a comparison, so it is a finding and
        # is checked from its root too.
        expected, result = run_seed([_tail(f"fn bounded()\nwhere\n    for<'a> ::std::fs::OpenOptions: Sized, {EXPECT}\n{{\n}}\n")])
        self.assertSeed(expected, result, "denied-path")
        expected, result = run_seed([_body(f'let _ = a < b && c > ::std::fs::write("a", b"x"); {EXPECT}\n')])
        self.assertSeed(expected, result, "qualified-path", frozenset({"denied-path"}))
        self.assertIn("denied-path", {finding.rule for finding in result.findings})
        expected, result = run_seed([_tail("struct Holder<T>(T);\n\nimpl<T> ::std::fmt::Debug for Holder<T> {\n    fn fmt(&self, _: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {\n        Ok(())\n    }\n}\n")])
        self.assertEqual(expected, set())
        self.assertPasses(result)

    def test_a_parenthesized_self_type_is_the_type_it_holds(self) -> None:
        for label, (top, _plain, qualified, rule) in QUALIFIED_PAIRS.items():
            close = qualified.rindex(">::")
            for depth in (1, 2):
                call = "<" + "(" * depth + qualified[1:close] + ")" * depth + qualified[close:]
                with self.subTest(pair=label, depth=depth):
                    edits = ([_top(top)] if top else []) + [_body(f"let _ = {call}; {EXPECT}\n")]
                    expected, result = run_seed(edits)
                    self.assertSeed(expected, result, rule)
        cases = {
            "denied-path": (
                "let _ = <(std::fs::File)>::options();\n"
                'let _ = <(std::fs::File)>::create_new("a.md");\n'
                "let _ = <(std::fs::File)>::set_permissions(&file, perms);\n"
                "let _ = <(tempfile::NamedTempFile)>::new_in(dir);\n"
            ),
            "denied-constructor": "let _ = <(chan_workspace::Library)>::open(path);\n",
        }
        for rule, statements in cases.items():
            with self.subTest(rule=rule):
                marked = "".join(f"{line} {EXPECT}\n" for line in statements.splitlines())
                expected, result = run_seed([_body(marked)])
                self.assertSeed(expected, result, rule)

    def test_a_self_type_that_is_no_path_names_no_owner(self) -> None:
        clean = (
            'let _ = <[u8]>::len(b"x");\n'
            "let _ = <[u8; 4]>::len(&[0; 4]);\n"
            'let _ = <&[u8]>::len(&&b"x"[..]);\n'
            "let _ = <(u8, u8)>::clone(&(1, 2));\n"
            "let _ = <(u8,)>::clone(&(1,));\n"
            "let _ = <()>::default();\n"
            "let _ = <*const u8>::is_null(std::ptr::null());\n"
            "let _ = <fn()>::clone;\n"
            "let _ = <unsafe fn()>::clone;\n"
            'let _ = <extern "C" fn()>::clone;\n'
            "let _ = <for<'a> fn(&'a u8)>::clone;\n"
            "let _ = <dyn std::any::Any>::type_id;\n"
        )
        expected, result = run_seed([_body(clean)])
        self.assertEqual(expected, set())
        self.assertPasses(result)

    def test_a_self_type_of_no_form_it_knows_is_a_finding(self) -> None:
        # `<_>` leaves rustc to infer the type, so the checker cannot tell
        # whose member it is.
        expected, result = run_seed([_body(f"let _: u8 = <_>::default(); {EXPECT}\n")])
        self.assertSeed(expected, result, "qualified-path")


class ParenthesizedPathTypeTests(PinCase):
    """A path parameter's type in parentheses, written so or through a type
    alias, is the type it holds, so its fn is a wrapper as with the bare
    type, as is a generic bounded through a `where` subject in parentheses
    (a tuple subject bounds no generic); and a wrapper called through a
    parenthesized self type is a wrapper call."""

    def test_a_parenthesized_path_parameter_type_makes_a_wrapper(self) -> None:
        # The text before the fn, its signature after its name, and the
        # destination its call passes.
        shapes = {
            "an alias of the parenthesized type": ("type Pb = (std::path::PathBuf);\n\n", "(path: Pb)", "&path"),
            "an alias of the doubly parenthesized type": ("type Pb = ((std::path::PathBuf));\n\n", "(path: Pb)", "&path"),
            "the parenthesized type": ("", "(path: (std::path::PathBuf))", "&path"),
            "a reference to the parenthesized type": ("", "(path: &(std::path::Path))", "path"),
            "the parenthesized reference": ("", "(path: (&std::path::Path))", "path"),
            "an alias of a reference to the parenthesized type": (
                "type Dest = &'static (std::path::Path);\n\n", "(path: Dest)", "path"
            ),
            "a bound on the parenthesized type": ("", "<P: AsRef<(std::path::Path)>>(path: P)", "path.as_ref()"),
            "a parenthesized bound": ("", "<P: (AsRef<std::path::Path>)>(path: P)", "path.as_ref()"),
            "a parenthesized bound after another": ("", "<P: Send + (AsRef<std::path::Path>)>(path: P)", "path.as_ref()"),
            "an impl bound on the parenthesized type": ("", "(path: impl AsRef<(std::path::Path)>)", "path.as_ref()"),
            "a parenthesized impl bound": ("", "(path: impl (AsRef<std::path::Path>))", "path.as_ref()"),
            "the parenthesized impl type": ("", "(path: (impl AsRef<std::path::Path>))", "path.as_ref()"),
        }
        for label, (prelude, signature, destination) in shapes.items():
            with self.subTest(shape=label):
                def body(mark: str, prelude: str = prelude, signature: str = signature, destination: str = destination) -> list:
                    header = f" {EXPECT}" if mark == "header" else ""
                    call = f" {EXPECT}" if mark == "call" else ""
                    return [_tail(
                        f"{prelude}fn save_note{signature} -> Result<(), String> {{{header}\n"
                        f"    crate::store::save_toml({destination}, &0u8){call}\n}}\n"
                    )]

                self.assertMarked(body("call"), "wrapper-call")
                listed = adding(FIXTURE_POLICY, "wrapper_calls", walk.WrapperCall(FILES_RS, "save_note", "crate::store::save_toml", destination))
                self.assertMarked(body("header"), "wrapper-unlisted", listed)
                _seed, result = run_seed(body(""), adding(listed, "wrappers", walk.Wrapper(FILES_RS, "save_note", "path")))
                self.assertPasses(result)
                self.assertIn((FILES_RS, "save_note", "path"), result.wrappers)

    def test_a_path_bound_inside_fn_sugar_makes_no_path_parameter(self) -> None:
        body = "fn run_note<F: Fn(&dyn AsRef<std::path::Path>)>(path: F) {\n    let _ = std::fs::remove_file(path);\n}\n"
        exception = walk.OutputException(FILES_RS, "run_note", "std::fs::remove_file", "path", "a seeded output")
        _seed, result = run_seed([_tail(body)], adding(FIXTURE_POLICY, "output_exceptions", exception))
        self.assertPasses(result)
        self.assertNotIn((FILES_RS, "run_note", "path"), result.wrappers)

    def test_a_parenthesized_where_subject_makes_a_wrapper(self) -> None:
        # rustc warns of the parentheses, so the fn allows them.
        for subject in ("(P)", "((P))"):
            with self.subTest(subject=subject):
                def body(mark: str, subject: str = subject) -> list:
                    header = f" {EXPECT}" if mark == "header" else ""
                    call = f" {EXPECT}" if mark == "call" else ""
                    return [_tail(
                        "#[allow(unused_parens)]\n"
                        f"fn save_note<P>(path: &P) -> Result<(), String> where {subject}: AsRef<std::path::Path> {{{header}\n"
                        f"    crate::store::save_toml(path.as_ref(), &0u8){call}\n}}\n"
                    )]

                self.assertMarked(body("call"), "wrapper-call")
                listed = adding(FIXTURE_POLICY, "wrapper_calls", walk.WrapperCall(FILES_RS, "save_note", "crate::store::save_toml", "path.as_ref()"))
                self.assertMarked(body("header"), "wrapper-unlisted", listed)
                _seed, result = run_seed(body(""), adding(listed, "wrappers", walk.Wrapper(FILES_RS, "save_note", "path")))
                self.assertPasses(result)
                self.assertIn((FILES_RS, "save_note", "path"), result.wrappers)

    def test_a_tuple_where_subject_makes_no_path_parameter(self) -> None:
        # The bound is on the tuple, a type of its own, and no tuple can
        # implement `AsRef<Path>`; the signature after the fn's name and
        # the destination as the walk joins it.
        shapes = {
            "a pair": ("<P, Q>(path: P, other: Q) where (P, Q)", "(path,other)"),
            "a one-tuple": ("<P>(path: P) where (P,)", "(path,)"),
        }
        for label, (signature, destination) in shapes.items():
            with self.subTest(shape=label):
                body = f"fn run_note{signature}: AsRef<std::path::Path> {{\n    let _ = std::fs::remove_file({destination});\n}}\n"
                exception = walk.OutputException(FILES_RS, "run_note", "std::fs::remove_file", destination, "a seeded output")
                _seed, result = run_seed([_tail(body)], adding(FIXTURE_POLICY, "output_exceptions", exception))
                self.assertPasses(result)
                self.assertNotIn((FILES_RS, "run_note", "path"), result.wrappers)
                self.assertNotIn((FILES_RS, "run_note", "other"), result.wrappers)

    def test_a_wrapper_called_through_a_parenthesized_self_type(self) -> None:
        for depth in (1, 2):
            owner = "(" * depth + "crate::config::ServerConfig" + ")" * depth
            body = f"fn ufcs(config: &crate::config::ServerConfig) {{\n    let _ = <{owner}>::save_to(config, {ELSEWHERE}); {EXPECT}\n}}\n"
            with self.subTest(depth=depth, listed=False):
                self.assertMarked([_tail(body)], "wrapper-call")
            with self.subTest(depth=depth, listed=True):
                entry = walk.WrapperCall(FILES_RS, "ufcs", "crate::config::ServerConfig::save_to", ELSEWHERE)
                _seed, result = run_seed([_tail(body)], adding(FIXTURE_POLICY, "wrapper_calls", entry))
                self.assertPasses(result)

    def test_a_subject_under_attributes_or_a_binder_makes_a_wrapper(self) -> None:
        # The signature after the fn's name, up to its body.
        shapes = {
            "a for<..> binder on a where subject": "<P>(path: &P) -> Result<(), String> where for<'a> P: AsRef<std::path::Path>",
            "an outer attribute on an inline parameter": "<#[allow(dead_code)] P: AsRef<std::path::Path>>(path: &P) -> Result<(), String>",
        }
        for label, signature in shapes.items():
            with self.subTest(shape=label):
                def body(mark: str, signature: str = signature) -> list:
                    header = f" {EXPECT}" if mark == "header" else ""
                    call = f" {EXPECT}" if mark == "call" else ""
                    return [_tail(
                        f"fn save_note{signature} {{{header}\n"
                        f"    crate::store::save_toml(path.as_ref(), &0u8){call}\n}}\n"
                    )]

                self.assertMarked(body("call"), "wrapper-call")
                listed = adding(FIXTURE_POLICY, "wrapper_calls", walk.WrapperCall(FILES_RS, "save_note", "crate::store::save_toml", "path.as_ref()"))
                self.assertMarked(body("header"), "wrapper-unlisted", listed)
                _seed, result = run_seed(body(""), adding(listed, "wrappers", walk.Wrapper(FILES_RS, "save_note", "path")))
                self.assertPasses(result)
                self.assertIn((FILES_RS, "save_note", "path"), result.wrappers)


# Path forms of collision names that reach the raw workspace, the facade,
# its read view or the standalone stores without a collision site.
COLLISION_PATH_BYPASSES = {
    "TenantWorkspace::write_text": [_body(f'let _ = crate::state::TenantWorkspace::write_text(&state.workspace, "a.md", "x"); {EXPECT}\n')],
    "ReadView::ensure_writable": [_body(f'let _ = crate::path_gate::ReadView::ensure_writable(view, "a.md"); {EXPECT}\n')],
    "ReadView::root": [_body(f"let _ = crate::path_gate::ReadView::root(view); {EXPECT}\n")],
    "MiniWorkspace::create_file": [_body(f'let _ = chan_workspace::MiniWorkspace::create_file(&fs, "a.md", "x"); {EXPECT}\n')],
    "DraftStore::create_draft": [_body(f'let _ = chan_workspace::DraftStore::create_draft(&store, "a", "b", "c"); {EXPECT}\n')],
    "an imported owner": [
        _top("use chan_workspace::MiniWorkspace;\n"),
        _body(f'let _ = MiniWorkspace::write_text(&fs, "a.md", "x"); {EXPECT}\n'),
    ],
    "a renamed read view": [
        _top("use crate::path_gate::ReadView as WorkspaceReadView;\n"),
        _body(f"let _ = WorkspaceReadView::root(view); {EXPECT}\n"),
    ],
    "a type alias": [_body(f'type View = crate::path_gate::ReadView;\nlet _ = View::ensure_writable(view, "a.md"); {EXPECT}\n')],
    "an inherent qualified path": [_body(f'let _ = <chan_workspace::MiniWorkspace>::create_dir(&fs, "a"); {EXPECT}\n')],
    "trait dispatch": [_body(f'let _ = <chan_workspace::MiniWorkspace as Writer>::create_file(&fs, "a.md", "x"); {EXPECT}\n')],
    "trait dispatch on an allowed owner": [
        _body(f"let _ = <std::collections::HashMap<u8, u8> as Entries>::remove(&mut map, &1); {EXPECT}\n")
    ],
    "trait dispatch through a listed path": [
        _body(f"let _ = <chan_workspace::MiniWorkspace as notify::Watcher>::watch(&mut fs, &dir, mode); {EXPECT}\n")
    ],
    "an owner that is no path": [_body(f"let _ = <[u8]>::copy(&bytes); {EXPECT}\n")],
    "a fn value": [_body(f"let create = chan_workspace::MiniWorkspace::create_file; {EXPECT}\n")],
    "a crate fn": [_body(f"let _ = crate::state::copy(&a, &b); {EXPECT}\n")],
    "a use of a crate fn": [_top(f"use crate::state::remove; {EXPECT}\n")],
    "an imported crate fn called by its name": [
        _top(f"use crate::state::rename as move_note; {EXPECT}\n"),
        _body(f'let _ = move_note("a", "b"); {EXPECT}\n'),
    ],
}
# Path forms of collision names on external owners the walked tree uses.
COLLISION_PATH_CONTROLS = {
    "HashMap::remove": [
        _body("let mut map = std::collections::HashMap::<u8, u8>::new();\nlet _ = std::collections::HashMap::remove(&mut map, &1);\n")
    ],
    "an imported HashMap, plain and qualified": [
        _top("use std::collections::HashMap;\n"),
        _body(
            "let mut map = HashMap::<u8, u8>::new();\nlet _ = HashMap::remove(&mut map, &1);\n"
            "let _ = <HashMap<u8, u8>>::remove(&mut map, &1);\n"
        ),
    ],
    "WatchEvent::rename": [_body("let _ = chan_workspace::WatchEvent::rename(None, None);\n")],
    "tokio::io::copy": [_body("let _ = tokio::io::copy(&mut reader, &mut writer);\n")],
    "std::io::copy": [_body("let _ = std::io::copy(&mut reader, &mut writer);\n")],
    "tokio::sync::watch": [_top("use tokio::sync::watch;\nuse tokio::sync::{self as sync, watch as channel};\n"), _body("let _ = watch::channel(0u8);\n")],
    "notify::Watcher::watch": [_body("let _ = notify::Watcher::watch(&mut watcher, &dir, mode);\n")],
    "a local fn called by its name": [_tail("fn copy() {}\n"), _body("copy();\n")],
}
# The real tree's external owners of path-form collision names, written out.
WRITTEN_COLLISION_PATHS = {
    "std::collections::HashMap::remove",
    "chan_workspace::WatchEvent::rename",
    "notify::Watcher::watch",
    "tokio::io::copy",
    "std::io::copy",
    "tokio::sync::watch",
}
UFCS_READ = "Ok(MiniWorkspace::ensure_writable(fs, path).is_ok())"


class CollisionPathTests(PinCase):
    """A collision name in path form passes only through a listed external
    owner or as a collision site with its first argument as the receiver."""

    def walk_replaced(self, old: str, new: str, policy=FIXTURE_POLICY) -> walk.WalkResult:
        tree = FixtureTree()
        self.addCleanup(tree.cleanup)
        tree.replace(STANDALONE_FS_RS, old, new)
        return tree.walk(walk.MODE_FULL, policy)

    def test_the_allowed_external_paths_match_their_written_copy(self) -> None:
        self.assertEqual(set(getattr(walk.DEFAULT_POLICY, "collision_paths", ())), WRITTEN_COLLISION_PATHS)

    def test_a_path_form_bypass_of_each_owner_fails(self) -> None:
        for label, edits in COLLISION_PATH_BYPASSES.items():
            with self.subTest(bypass=label):
                self.assertMarked(edits, "collision-path")

    def test_allowed_external_owners_pass(self) -> None:
        for label, edits in COLLISION_PATH_CONTROLS.items():
            with self.subTest(control=label):
                expected, result = run_seed(edits)
                self.assertEqual(expected, set())
                self.assertPasses(result)

    def test_a_denied_path_stays_with_its_own_rule(self) -> None:
        self.assertMarked([_body(f'let _ = std::fs::rename("a", "b"); {EXPECT}\n')], "denied-path")
        self.assertMarked([_body(f'let _ = chan_workspace::Workspace::remove(ws, "a"); {EXPECT}\n')], "denied-type")

    def test_a_listed_site_in_path_form_takes_its_first_argument_as_the_receiver(self) -> None:
        for call in (UFCS_READ, "Ok(<MiniWorkspace>::ensure_writable(&fs, path).is_ok())"):
            with self.subTest(call=call):
                self.assertPasses(self.walk_replaced("Ok(fs.ensure_writable(path).is_ok())", call))
        line = line_of(FIXTURE[STANDALONE_FS_RS], "Ok(fs.ensure_writable(path).is_ok())")
        result = self.walk_replaced("Ok(fs.ensure_writable(path).is_ok())", UFCS_READ.replace("(fs,", "(other,"))
        self.assertFindings(result, {
            ("collision-path", STANDALONE_FS_RS, line),
            ("collision-stale", STANDALONE_FS_RS, def_line(STANDALONE_FS_RS, "standalone_read_sync")),
        })
        # A listed receiver and name in a fn whose site lists another name.
        self.assertMarked(
            [Edit(STANDALONE_FS_RS, f"let _ = MiniWorkspace::ensure_writable(&files.fs, rel); {EXPECT}\n", fn="attach_once")],
            "collision-path",
        )

    def test_a_receiver_bound_from_a_denied_source_fails_in_path_form(self) -> None:
        body = (
            "let ws = crate::path_gate::host::live_workspace(state); // expect denied-name\n"
            "let _ = MiniWorkspace::ensure_writable(&ws, path); // expect\n"
        )
        site = walk.CollisionSite(STANDALONE_FS_RS, "standalone_read_sync", "ws", "ensure_writable", "a seeded site")
        _expected, result = run_seed([Edit(STANDALONE_FS_RS, body, fn="standalone_read_sync")], adding(FIXTURE_POLICY, "collision_sites", site))
        marks = {}
        for number, text in enumerate(insert_text(FIXTURE[STANDALONE_FS_RS], body, fn="standalone_read_sync")[0].splitlines(), 1):
            if EXPECT in text:
                marks[number] = text.split(EXPECT, 1)[1].strip() or "collision-receiver"
        self.assertFindings(result, {(rule, STANDALONE_FS_RS, number) for number, rule in marks.items()})


class ExternCrateSelfTests(NameRuleCase):
    """`extern crate self as me;` binds `me` to the crate root, at module
    and block level."""

    def test_a_crate_root_rename_reaches_what_crate_reaches(self) -> None:
        cases = {
            "module-level glob": ("denied-glob", [_top(f"extern crate self as me;\nuse me::path_gate::*; {EXPECT}\n")]),
            "module-level type path": (
                "denied-type",
                [_top("extern crate self as me;\n"), _body(f"let _held: Option<&me::path_gate::host::Workspace> = None; {EXPECT}\n")],
            ),
            "block-level type path": (
                "denied-type",
                [_body(f"extern crate self as me;\nlet _held: Option<&me::path_gate::host::Workspace> = None; {EXPECT}\n")],
            ),
            "block-level re-exported write": (
                "denied-path",
                [
                    Edit(READ_RS, "pub(crate) use std::fs::write as store;\n"),
                    _body(f'extern crate self as me;\nlet _ = me::path_gate::read::store("a", b"x"); {EXPECT}\n'),
                ],
            ),
        }
        for label, (rule, edits) in cases.items():
            with self.subTest(case=label):
                expected, result = run_seed(edits)
                self.assertSeed(expected, result, rule)

    def test_a_crate_root_rename_of_clean_items_and_a_local_named_alike_pass(self) -> None:
        expected, result = run_seed([
            _top("extern crate self as me;\n"),
            _body("let _ = me::state::op_import_contacts;\nlet _held: Option<&me::path_gate::ReadView> = None;\n"),
            Edit(DRAFTS_RS, "let me = 1u8;\nlet _ = me;\n", fn="promote"),
        ])
        self.assertEqual(expected, set())
        self.assertPasses(result)


class ValueNamespaceTests(NameRuleCase):
    """A `fn`, `const` or `static` lives in the value namespace only, so it
    never names the first segment of a longer path; modules and types still
    do."""

    def test_a_value_item_never_hides_a_path_prefix(self) -> None:
        call = f'let _ = std::fs::write("a", b"x"); {EXPECT}\n'
        cases = {
            "module-level fn": [_tail("fn std() {}\n"), _body(call)],
            "module-level const": [_tail("const std: u8 = 0;\n"), _body(call)],
            "module-level static": [_tail("static std: u8 = 0;\n"), _body(call)],
            "extern block fn": [_tail('extern "C" {\n    fn std();\n}\n'), _body(call)],
            "a fn in a block-level module": [
                _body("mod inner {\n    fn std() {}\n\n    pub(crate) fn store() {\n        " + call + "    }\n}\ninner::store();\n")
            ],
            # Block-level fns bind nothing, so this one passes either way.
            "block-level fn": [_body("fn std() {}\n" + call)],
        }
        for label, edits in cases.items():
            with self.subTest(case=label):
                expected, result = run_seed(edits)
                self.assertSeed(expected, result, "denied-path")

    def test_a_value_item_keeps_its_own_name_and_a_module_still_shadows(self) -> None:
        expected, result = run_seed([
            _tail("fn std() -> u8 {\n    0\n}\n\nmod store {\n    pub(crate) mod fs {\n        pub(crate) fn write(_: &str, _: &[u8]) {}\n    }\n}\n"),
            _body('let _ = std();\nlet _ = store::fs::write("a", b"x");\n'),
            Edit(DRAFTS_RS, "mod std {\n    pub(crate) mod fs {\n        pub(crate) fn write(_: &str, _: &[u8]) {}\n    }\n}\n", at_end=True),
            Edit(DRAFTS_RS, 'std::fs::write("a", b"x");\n', fn="promote"),
        ])
        self.assertEqual(expected, set())
        self.assertPasses(result)


# ---------------------------------------------------------------------------
# Two-operand writes, wrapper calls by what they resolve to, and the wrapper
# fixed point
# ---------------------------------------------------------------------------


def _changed(operand: str) -> str:
    """`operand` with its last name renamed: the same shape, another value."""
    return re.sub(r"(\w+)$", r"other_\1", operand)


def two_operand_exception(file: str, fn: str, call: str, source: str, destination: str) -> walk.OutputException:
    """A seeded output exception on a two-operand write, pinning both of its
    operands; a checker whose exceptions name no source reads it as the
    destination alone."""
    if "source" in {entry.name for entry in dataclasses.fields(walk.OutputException)}:
        return walk.OutputException(file, fn, call, destination, "a seeded output", source=source)
    return walk.OutputException(file, fn, call, destination, "a seeded output")


def run_replaced(rel: str, old: str, new: str, policy=FIXTURE_POLICY) -> walk.WalkResult:
    """The full walk over the fixture with `old` replaced by `new`, once, in
    the file `rel`."""
    tree = FixtureTree()
    try:
        tree.replace(rel, old, new)
        return tree.walk(walk.MODE_FULL, policy)
    finally:
        tree.cleanup()


def _written(key: tuple, source: str, destination: str) -> str:
    """A default two-operand exception's call as the fixture writes it."""
    call = key[2]
    if call.startswith("."):
        return f"{source}{call}({destination})"
    return f"{call.rsplit('::', 1)[-1]}({source}, {destination})"


# Each write that takes a source and a destination, unlisted, with `"a"` as
# its source and `"b"` as its destination.
TWO_OPERAND_FORMS = {
    "std::fs::rename": ('let _ = std::fs::rename("a", "b");', "denied-path"),
    "std::fs::copy": ('let _ = std::fs::copy("a", "b");', "denied-path"),
    "std::fs::hard_link": ('let _ = std::fs::hard_link("a", "b");', "denied-path"),
    "std::fs::soft_link": ('let _ = std::fs::soft_link("a", "b");', "denied-path"),
    "tokio::fs::rename": ('let _ = tokio::fs::rename("a", "b").await;', "denied-path"),
    "tokio::fs::symlink": ('let _ = tokio::fs::symlink("a", "b").await;', "denied-path"),
    "std::os::unix::fs::symlink": ('let _ = std::os::unix::fs::symlink("a", "b");', "denied-path"),
    "std::os::windows::fs::symlink_dir": ('let _ = std::os::windows::fs::symlink_dir("a", "b");', "denied-path"),
    "chan_workspace::fs_ops::persist_tempfile": ('let _ = chan_workspace::fs_ops::persist_tempfile("a", "b");', "denied-path"),
    "tempfile::NamedTempFile::persist": ('let _ = tempfile::NamedTempFile::persist("a", "b");', "denied-path"),
    "tempfile::TempPath::persist_noclobber": ('let _ = tempfile::TempPath::persist_noclobber("a", "b");', "denied-path"),
    "tempfile::Builder::tempfile_in": ('let _ = tempfile::Builder::tempfile_in("a", "b");', "denied-path"),
    "tempfile::Builder::tempdir_in": ('let _ = tempfile::Builder::tempdir_in("a", "b");', "denied-path"),
    "tempfile::Builder::make_in": ('let _ = tempfile::Builder::make_in("a", "b", make);', "denied-path"),
    ".persist": ('let _ = "a".persist("b");', "denied-method"),
    ".persist_noclobber": ('let _ = "a".persist_noclobber("b");', "denied-method"),
    ".tempfile_in": ('let _ = "a".tempfile_in("b");', "denied-method"),
}


class TwoOperandOutputTests(PinCase):
    """A write with a source and a destination is pinned on both operands,
    and its destination is its output."""

    def test_the_table_holds_every_default_two_operand_exception(self) -> None:
        found = {
            (entry.file, entry.fn, entry.call)
            for entry in walk.DEFAULT_POLICY.output_exceptions
            if entry.call.rsplit("::", 1)[-1].lstrip(".") in TWO_OPERAND_NAMES
        }
        self.assertEqual(found, set(TWO_OPERAND_OUTPUTS))

    def test_changing_only_one_operand_of_each_listed_two_operand_write(self) -> None:
        for key, (source, destination) in TWO_OPERAND_OUTPUTS.items():
            rel, fn, call = key
            rule = "denied-method" if call.startswith(".") else "denied-path"
            old = _written(key, source, destination)
            expected = {(rule, rel, line_of(FIXTURE[rel], old)), ("exception-stale", rel, def_line(rel, fn))}
            for label, new in (
                ("destination", _written(key, source, _changed(destination))),
                ("source", _written(key, _changed(source), destination)),
            ):
                with self.subTest(exception=key, changed=label):
                    self.assertFindings(run_replaced(rel, old, new), expected)

    def test_each_two_operand_form_names_its_source_and_destination(self) -> None:
        for label, (statement, rule) in TWO_OPERAND_FORMS.items():
            with self.subTest(form=label):
                result = self.assertMarked([_body(f"{statement} {EXPECT}\n")], rule)
                self.assertIn(f'call `{label}`, source `"a"`, destination `"b"`)', result.findings[0].message)
        # A one-operand write names its output alone.
        for statement, rule, output in (
            ('let _ = std::fs::write("b", "a");', "denied-path", '"b"'),
            ('let _ = "b".set_permissions("a");', "denied-method", '"b"'),
        ):
            with self.subTest(form=statement):
                result = self.assertMarked([_body(f"{statement} {EXPECT}\n")], rule)
                self.assertTrue(result.findings[0].message.endswith(f", destination `{output}`)"), result.findings[0].message)

    def test_a_wrapper_derives_from_the_destination_not_the_source(self) -> None:
        for label, call, write in (
            ("a path write", "std::fs::rename", "std::fs::rename({source}, {destination})"),
            ("a method write", ".persist", "{source}.persist({destination})"),
        ):
            with self.subTest(form=label, parameter="destination"):
                body = (
                    "fn publish(dst: &std::path::Path) { // expect\n"
                    f"    let _ = {write.format(source='tmp', destination='dst')};\n}}\n"
                )
                listed = adding(FIXTURE_POLICY, "output_exceptions", two_operand_exception(FILES_RS, "publish", call, "tmp", "dst"))
                self.assertMarked([_tail(body)], "wrapper-unlisted", listed)
                both = adding(listed, "wrappers", walk.Wrapper(FILES_RS, "publish", "dst"))
                _seed, result = run_seed([_tail(body.replace(" // expect", ""))], both)
                self.assertPasses(result)
            with self.subTest(form=label, parameter="source"):
                body = (
                    "fn publish(src: &std::path::Path) {\n"
                    f"    let _ = {write.format(source='src', destination='OUT')};\n}}\n"
                )
                listed = adding(FIXTURE_POLICY, "output_exceptions", two_operand_exception(FILES_RS, "publish", call, "src", "OUT"))
                _seed, result = run_seed([_tail(body)], listed)
                self.assertPasses(result)
                self.assertNotIn((FILES_RS, "publish", "src"), result.wrappers)


# A new fn with a path parameter whose body calls `store::save_toml`, spelled
# another way each time: the edits its names need, a prelude at the top of
# its body, the callee as written in the call and as a wrapper-call entry
# names it.
RESOLVED_WRAPPER_CALLS = {
    "a renamed import": ([_top("use crate::store::save_toml as save_cfg;\n")], "", "save_cfg", "save_cfg"),
    "a renamed block import": ([], "use crate::store::save_toml as save_cfg;\n", "save_cfg", "save_cfg"),
    "a renamed import in a group": (
        [_top("use crate::store::{load_toml, save_toml as save_cfg};\n")], "", "save_cfg", "save_cfg"
    ),
    "a re-export of a re-export": (
        [Edit(LIB_RS, "pub(crate) use crate::store::save_toml;\n"), Edit(ROUTES_RS, "pub(crate) use crate::save_toml as put_toml;\n")],
        "", "super::put_toml", "super::put_toml",
    ),
    "a parenthesized path": ([], "", "(crate::store::save_toml)", "crate::store::save_toml"),
    "a doubly parenthesized rename": (
        [_top("use crate::store::save_toml as save_cfg;\n")], "", "((save_cfg))", "save_cfg"
    ),
}
# A new fn that passes its own path parameter to `store::save_toml`, the
# parameter's type or bound spelled through a name its scope gives: the
# text with `{header}` and `{call}` where a mark may go, the parameter and
# the destination its call passes.
ALIASED_PATH_PARAMETERS = {
    "use .. as": (
        "use std::path::Path as FsPath;\n\nfn save_note(path: &FsPath) -> Result<(), String> {{{header}\n"
        "    crate::store::save_toml(path, &0u8){call}\n}}\n",
        "path",
    ),
    "a type alias of the path": (
        "type FsPath = std::path::Path;\n\nfn save_note(path: &FsPath) -> Result<(), String> {{{header}\n"
        "    crate::store::save_toml(path, &0u8){call}\n}}\n",
        "path",
    ),
    "a type alias of the reference": (
        "type Dest = &'static std::path::Path;\n\nfn save_note(path: Dest) -> Result<(), String> {{{header}\n"
        "    crate::store::save_toml(path, &0u8){call}\n}}\n",
        "path",
    ),
    "an aliased bound": (
        "use std::path::Path as FsPath;\n\nfn save_note<P: AsRef<FsPath>>(path: P) -> Result<(), String> {{{header}\n"
        "    crate::store::save_toml(path.as_ref(), &0u8){call}\n}}\n",
        "path.as_ref()",
    ),
    "an aliased impl bound": (
        "use std::path::Path as FsPath;\n\nfn save_note(path: impl AsRef<FsPath>) -> Result<(), String> {{{header}\n"
        "    crate::store::save_toml(path.as_ref(), &0u8){call}\n}}\n",
        "path.as_ref()",
    ),
    "a block import around a nested fn": (
        "fn outer() {{\n    use std::path::Path as FsPath;\n\n"
        "    fn save_note(path: &FsPath) -> Result<(), String> {{{header}\n"
        "        crate::store::save_toml(path, &0u8){call}\n    }}\n}}\n",
        "path",
    ),
}
# A derived wrapper named without being called: the file, the fn whose body
# gets the statement, other edits, and the statement.
WRAPPER_VALUES = {
    "a fn value": (FILES_RS, "api_files", [], "let f = crate::auth::replace_token_at;"),
    "an argument to map": (
        FILES_RS, "api_files", [], 'let _ = Some(std::path::Path::new("/x")).map(crate::auth::replace_token_at);'
    ),
    "a renamed import": (FILES_RS, "api_files", [_top("use crate::auth::replace_token_at as replace;\n")], "let f = replace;"),
    "a turbofish argument": (FILES_RS, "api_files", [], "let _ = std::thread::spawn(crate::store::save_toml::<u8>);"),
    "a cast to a fn pointer": (
        FILES_RS, "api_files", [], "let _ = crate::store::save_toml::<u8> as fn(&std::path::Path, &u8) -> Result<(), String>;"
    ),
    "a method wrapper by path": (FILES_RS, "api_files", [], "let _ = crate::config::ServerConfig::save_to;"),
    "Self in the wrapper's impl": (CONFIG_RS, "save", [], "let _ = Self::save_to;"),
    "a name in the wrapper's own module": (AUTH_RS, "load_or_create_token", [], "let _ = replace_token_at;"),
}


class WrapperResolutionTests(PinCase):
    """A wrapper call is found by the callable it resolves to, however it is
    spelled, and a wrapper named without a call is a finding."""

    @staticmethod
    def save_note(prelude: str, callee: str, mark: str) -> Edit:
        header = f" {EXPECT}" if mark == "header" else ""
        call = f" {EXPECT}" if mark == "call" else ""
        indented = "".join(f"    {line}\n" for line in prelude.splitlines())
        return _tail(f"fn save_note(path: &std::path::Path) -> Result<(), String> {{{header}\n{indented}    {callee}(path, &0u8){call}\n}}\n")

    def assertListings(self, edits_for, written: str, destination: str) -> None:
        """Unlisted, the call is a finding; with its call listed, its fn is a
        derived wrapper the table lacks; with both listed, it passes."""
        with self.subTest(listed="nothing"):
            self.assertMarked(edits_for("call"), "wrapper-call")
        listed = adding(FIXTURE_POLICY, "wrapper_calls", walk.WrapperCall(FILES_RS, "save_note", written, destination))
        with self.subTest(listed="the call"):
            self.assertMarked(edits_for("header"), "wrapper-unlisted", listed)
        with self.subTest(listed="the call and the wrapper"):
            _seed, result = run_seed(edits_for(""), adding(listed, "wrappers", walk.Wrapper(FILES_RS, "save_note", "path")))
            self.assertPasses(result)
            self.assertIn((FILES_RS, "save_note", "path"), result.wrappers)

    def test_renamed_re_exported_and_parenthesized_wrapper_calls(self) -> None:
        for label, (edits, prelude, callee, written) in RESOLVED_WRAPPER_CALLS.items():
            with self.subTest(form=label):
                self.assertListings(lambda mark: [*edits, self.save_note(prelude, callee, mark)], written, "path")

    def test_path_parameters_typed_through_a_name_their_scope_gives(self) -> None:
        for label, (template, destination) in ALIASED_PATH_PARAMETERS.items():
            with self.subTest(form=label):
                def edits_for(mark: str, template: str = template) -> list:
                    header = f" {EXPECT}" if mark == "header" else ""
                    call = f" {EXPECT}" if mark == "call" else ""
                    return [_tail(template.format(header=header, call=call))]

                self.assertListings(edits_for, "crate::store::save_toml", destination)

    def test_a_wrapper_named_without_a_call(self) -> None:
        for label, (rel, fn, edits, statement) in WRAPPER_VALUES.items():
            with self.subTest(form=label):
                self.assertMarked([*edits, Edit(rel, f"{statement} {EXPECT}\n", fn=fn)], "wrapper-value")
        # No entry lists a value: one spelled like it is stale.
        entry = walk.WrapperCall(FILES_RS, "api_files", "crate::auth::replace_token_at", "")
        self.assertMarked(
            [_body(f"let f = crate::auth::replace_token_at; {EXPECT}\n")],
            "wrapper-value",
            adding(FIXTURE_POLICY, "wrapper_calls", entry),
            {("wrapper-call-stale", FILES_RS, def_line(FILES_RS, "api_files"))},
        )

    def test_locals_labels_and_macros_named_like_a_wrapper_pass(self) -> None:
        body = (
            "let write = 1u8;\nlet _ = write;\nlet _ = |write_inner: u8| write_inner;\n"
            "for write_inner_with_byte_producer in [1u8] {\n    let _ = write_inner_with_byte_producer;\n}\n"
            "let _ = Note { write: 1 };\ntracing::debug!(write = 1);\n"
            'let _ = write!(out, "x");\n'
        )
        _seed, result = run_seed([Edit(ATOMIC_FILE_RS, body, fn="write_inner")])
        self.assertPasses(result)

    def test_the_wrapper_calls_and_values_of_one_route(self) -> None:
        snippet = (
            "use crate::store::save_toml as put_toml;\nuse crate::atomic_file::write as publish_bytes;\n"
            'let p = std::path::Path::new("/elsewhere");\nlet _ = put_toml(p, &0u8);\n'
            'let _ = publish_bytes(p, b"pwned", None);\nlet f = crate::auth::replace_token_at;\nlet _ = f(p);\n'
            "let _ = (crate::store::save_toml)(p, &0u8);\n"
        )
        text, _line = insert_text(FIXTURE[FILES_RS], snippet, fn="api_files")
        _seed, result = run_seed([_body(snippet)])
        self.assertFindings(result, {
            ("wrapper-call", FILES_RS, line_of(text, "put_toml(p")),
            ("wrapper-call", FILES_RS, line_of(text, "publish_bytes(p")),
            ("wrapper-value", FILES_RS, line_of(text, "let f =")),
            ("wrapper-call", FILES_RS, line_of(text, "(crate::store::save_toml)(p")),
        })


def _recursive(name: str, callee: str, write: str = "", mark: bool = False) -> str:
    """A fn passing its path parameter to `callee` while `more` lasts, with
    `write` first."""
    header = f" {EXPECT}" if mark else ""
    return (
        f"fn {name}(path: &std::path::Path, more: u8) {{{header}\n{write}"
        f"    if more > 0 {{\n        {callee}(path, more - 1);\n    }}\n}}\n"
    )


REMOVE = "    let _ = std::fs::remove_file(path);\n"


def _listed(policy, *wrappers: str, calls: tuple = (), writes: tuple = ()):
    """`policy` with the fns of FILES_RS named in `wrappers` listed on
    `path`, the (fn, callee) wrapper calls in `calls` and an output
    exception for the `remove_file` of each fn in `writes`."""
    policy = adding(policy, "wrappers", *(walk.Wrapper(FILES_RS, name, "path") for name in wrappers))
    policy = adding(policy, "wrapper_calls", *(walk.WrapperCall(FILES_RS, fn, callee, "path") for fn, callee in calls))
    return adding(
        policy, "output_exceptions",
        *(walk.OutputException(FILES_RS, fn, "std::fs::remove_file", "path", "a seeded output") for fn in writes),
    )


class AmbiguousHeadBindsNothingTests(PinCase):
    """The block of an `if let`, `while let` or `for` head, or of a
    `match`, is the first block of the head's level, after an operand:
    rustc admits no struct literal there. A head that may put another block
    first (control flow, a loop exit, a closure, a block operand, a `>` that
    may compare) binds nothing, so each use of its pattern's names stays the
    wrapper's; and the parameters of a closure in a head end before the
    first block after them. Each case is a fn body after the wrapper's
    `use`."""

    # A block after the head's statement that names the wrapper and calls
    # it with a destination.
    CALL = '    let _ = f(std::path::Path::new("x"), &0u8);\n'
    SIBLING = f"{{\n    let f = save_toml; {EXPECT}\n" + CALL + "}\n"
    LOOPED = _indent(SIBLING, 4)

    CONTROL_FLOW = {
        "a for head holding an if with a continue": (
            "loop {\n    for save_toml in if false && continue { [0u8; 0] } else { [0u8; 0] } {}\n" + LOOPED + "    break;\n}\n"
        ),
        "a for head holding an if with a labeled break": (
            "'a: loop {\n    for save_toml in if false && break 'a { [0u8; 0] } else { [0u8; 0] } {}\n" + LOOPED + "    break;\n}\n"
        ),
        "a for head holding a match on a continue": (
            "loop {\n    for save_toml in match continue { _ => [0u8; 0] } {}\n" + LOOPED + "    break;\n}\n"
        ),
        "a for head holding a match": (
            f"for save_toml in match false {{ true => [0u8; 0], false => [0u8; 0] }} {{\n    let _ = save_toml; {EXPECT}\n}}\n"
            + SIBLING
        ),
        "a for head holding an if": (
            f"for save_toml in if false {{ [0u8; 0] }} else {{ [0u8; 0] }} {{\n    let _ = save_toml; {EXPECT}\n}}\n" + SIBLING
        ),
        "an if let head holding an if with a continue": (
            f"loop {{\n    if let Some(save_toml) = if false && continue {{ Some(0u8) }} else {{ None }} {{}} {EXPECT}\n"
            + LOOPED + "    break;\n}\n"
        ),
        "a while let head holding an if with a labeled break": (
            f"'a: loop {{\n    while let Some(save_toml) = if false && break 'a {{ Some(0u8) }} else {{ None }} {{}} {EXPECT}\n"
            + LOOPED + "    break;\n}\n"
        ),
        "an if let head holding a match on a continue": (
            f"loop {{\n    if let Some(save_toml) = match continue {{ _ => Some(0u8) }} {{}} {EXPECT}\n" + LOOPED + "    break;\n}\n"
        ),
        "an if let head holding a match": (
            f"if let Some(save_toml) = match false {{ true => Some(0u8), false => None }} {{ {EXPECT}\n"
            f"    let _ = save_toml; {EXPECT}\n}}\n" + SIBLING
        ),
        "a while let head holding an if": (
            f"while let Some(save_toml) = if false {{ Some(0u8) }} else {{ None }} {{ {EXPECT}\n"
            f"    let _ = save_toml; {EXPECT}\n}}\n" + SIBLING
        ),
    }
    # `continue` and `break 'a` end an operand, so the block after one is
    # the head's; one with a value is followed by the head's block too.
    LOOP_EXITS = {
        "a continue": "loop {\n    if let save_toml = continue {}\n" + LOOPED + "    break;\n}\n",
        "a labeled break": "'a: loop {\n    while let save_toml = break 'a {}\n" + LOOPED + "}\n",
        "a return with a value": f"if let save_toml = return 0u8 {{\n    let f = save_toml; {EXPECT}\n}}\n",
        "a break with a value": f"let _ = loop {{\n    if let save_toml = break 0u8 {{\n        let f = save_toml; {EXPECT}\n    }}\n}};\n",
    }
    CLOSURES = {
        "a closure returning never in an if let head": "if let save_toml = || -> ! { loop {} } {}\n" + SIBLING,
        "a closure returning never in a while let head": "while let save_toml = || -> ! { loop {} } {}\n" + SIBLING,
        "a closure with a return type": f"if let save_toml = |x: u8| -> u8 {{ x }} {{\n    let f = save_toml; {EXPECT}\n}}\n",
        "a closure with an expression body": f"if let save_toml = |x: u8| x {{\n    let f = save_toml; {EXPECT}\n}}\n",
    }
    CLOSURE_PARAMETERS = {
        "an expression body": "if let _ = |save_toml: u8| save_toml {}\n" + SIBLING,
        "a body holding a block": f"if let _ = |save_toml: u8| loop {{\n    break save_toml; {EXPECT}\n}} {{}}\n" + SIBLING,
    }
    BLOCK_OPERANDS = {
        "an unsafe block": f"if let Some(save_toml) = unsafe {{ Some(0u8) }} {{ {EXPECT}\n    let _ = save_toml; {EXPECT}\n}}\n",
        "a const block": f"if let Some(save_toml) = const {{ Some(0u8) }} {{ {EXPECT}\n    let _ = save_toml; {EXPECT}\n}}\n",
        "a labeled block": (
            f"if let Some(save_toml) = 'a: {{ break 'a Some(0u8) }} {{ {EXPECT}\n    let _ = save_toml; {EXPECT}\n}}\n"
        ),
        "a block opening the head": f"if let Some(save_toml) = {{ Some(0u8) }} {{ {EXPECT}\n    let _ = save_toml; {EXPECT}\n}}\n",
        "a block after an operator": (
            f"if let Some(save_toml) = *{{ &Some(0u8) }} {{ {EXPECT}\n    let _ = save_toml; {EXPECT}\n}}\n"
        ),
        "an async block": f"match async {{ 0u8 }} {{\n    save_toml => {{ {EXPECT}\n        let _ = save_toml; {EXPECT}\n    }}\n}}\n",
        "a macro's braces": f"for save_toml in vec! {{ 1u8 }} {{\n    let _ = save_toml; {EXPECT}\n}}\n",
    }
    # A `>` that closes no turbofish compares or shifts: the block after it
    # is an operand that sees the wrapper.
    COMPARED_BLOCKS = {
        "a comparison": f"if let save_toml = 1u8 > {{\n    let f = save_toml; {EXPECT}\n" + CALL + "    0u8\n} {}\n",
        "a shift": f"while let save_toml = 1u8 >> {{\n    let f = save_toml; {EXPECT}\n" + CALL + "    0u8\n} {\n    break;\n}\n",
        "a comparison after a turbofish": (
            f"if let save_toml = None::<u8> > {{\n    let f = save_toml; {EXPECT}\n" + CALL + "    None\n} {}\n"
        ),
    }
    FOUND_BLOCKS = {
        "a for head over an array": "for save_toml in [0u8] {\n    let _ = save_toml;\n}\n",
        "an if let head calling a method": "if let Some(save_toml) = [0u8].first().copied() {\n    let _ = save_toml;\n}\n",
        "a match on a local": (
            "let x = Some(0u8);\nmatch x {\n    Some(save_toml) => {\n        let _ = save_toml;\n    }\n    None => {}\n}\n"
        ),
        "a for head ending in a range": "for save_toml in 0u8.. {\n    let _ = save_toml;\n    break;\n}\n",
        "a match on an await": (
            "match std::future::ready(Some(0u8)).await {\n    Some(save_toml) => {\n        let _ = save_toml;\n    }\n"
            "    None => {}\n}\n"
        ),
        "a match on a try": "fn tried() -> Option<u8> {\n    match Some(0u8)? {\n        save_toml => Some(save_toml),\n    }\n}\n",
        "a while let head ending in a turbofish": "while let Some(save_toml) = None::<Vec<u8>> {\n    let _ = save_toml;\n}\n",
        "a match on a cast to a higher-ranked type": (
            "match &(|_: &u8| 0u8) as &dyn for<'a> Fn(&'a u8) -> u8 {\n    save_toml => {\n        let _ = save_toml;\n    }\n}\n"
        ),
    }

    @staticmethod
    def seed(text: str) -> list:
        return [_body(WrapperValueScopeTests.USE + text)]

    def assertWrapperValues(self, cases: dict) -> None:
        for label, text in cases.items():
            with self.subTest(form=label):
                self.assertMarked(self.seed(text), "wrapper-value")

    def test_control_flow_in_a_head_binds_nothing(self) -> None:
        self.assertWrapperValues(self.CONTROL_FLOW)

    def test_a_loop_exit_in_a_head_binds_nothing(self) -> None:
        self.assertWrapperValues(self.LOOP_EXITS)

    def test_a_closure_in_a_head_binds_nothing(self) -> None:
        self.assertWrapperValues(self.CLOSURES)

    def test_a_closure_parameter_in_a_head_ends_before_the_first_block(self) -> None:
        self.assertWrapperValues(self.CLOSURE_PARAMETERS)

    def test_a_block_operand_in_a_head_binds_nothing(self) -> None:
        self.assertWrapperValues(self.BLOCK_OPERANDS)

    def test_a_block_after_a_comparison_or_shift_binds_nothing(self) -> None:
        self.assertWrapperValues(self.COMPARED_BLOCKS)

    def test_a_head_whose_block_follows_an_operand_binds_over_it(self) -> None:
        for label, text in self.FOUND_BLOCKS.items():
            with self.subTest(form=label):
                _seed, result = run_seed(self.seed(text))
                self.assertPasses(result)


class WrapperValueScopeTests(PinCase):
    """A one-segment wrapper name used as a value is a local only where a
    binding of that name is in scope at the use, as rustc scopes it: a
    parameter in the whole body, a `let` from after its statement to the
    end of its block, an `if let`, `while let` or `for` pattern in its block,
    a closure's parameters in its body and a `match` branch's pattern in its
    guard and expression. A block's items hide the bindings around the
    block. Any other binding of the name leaves the use the wrapper's."""

    USE = "use crate::store::save_toml;\n"

    @staticmethod
    def auth(text: str) -> Edit:
        """Statements in a fn of the module that defines `replace_token_at`."""
        return Edit(AUTH_RS, text, fn="load_or_create_token")

    def assertWrapperValues(self, cases: dict) -> None:
        for label, edits in cases.items():
            with self.subTest(form=label):
                self.assertMarked(edits, "wrapper-value")

    def test_a_binding_after_or_beside_the_use(self) -> None:
        self.assertWrapperValues({
            "a later let in the same block": [
                _body(self.USE + f"let f = save_toml; {EXPECT}\nlet save_toml = 0u8;\nlet _ = (f, save_toml);\n")
            ],
            "a let in a later block": [
                _body(self.USE + f"let f = save_toml; {EXPECT}\n{{\n    let save_toml = 0u8;\n    let _ = save_toml;\n}}\n")
            ],
            "a let in a later if block": [
                _body(self.USE + f"let f = save_toml; {EXPECT}\nif false {{\n    let save_toml = 0u8;\n    let _ = save_toml;\n}}\n")
            ],
            "a later for pattern": [
                _body(self.USE + f"let f = save_toml; {EXPECT}\nfor save_toml in [0u8; 0] {{\n    let _ = save_toml;\n}}\n")
            ],
            "a later closure's parameter": [
                self.auth(f"let f = replace_token_at; {EXPECT}\nlet _ = |replace_token_at: u8| replace_token_at;\n")
            ],
            "a let in a later block of the wrapper's module": [
                self.auth(f"let f = replace_token_at; {EXPECT}\n{{\n    let replace_token_at = 1u8;\n    let _ = replace_token_at;\n}}\n")
            ],
            "a renamed import shadowed later": [
                _body(f"use crate::store::save_toml as s;\nlet f = s; {EXPECT}\nlet s = 0u8;\nlet _ = s;\n")
            ],
            "the initializer of its own let": [_body(self.USE + f"let save_toml = save_toml; {EXPECT}\nlet _ = save_toml;\n")],
        })

    def test_a_binding_whose_scope_ended(self) -> None:
        self.assertWrapperValues({
            "a let in an earlier block": [
                _body(self.USE + f"{{\n    let save_toml = 0u8;\n    let _ = save_toml;\n}}\ndrop(save_toml); {EXPECT}\n")
            ],
            "an if let pattern after its block": [
                _body(self.USE + f"if let Some(save_toml) = Some(0u8) {{\n    let _ = save_toml;\n}}\nlet f = save_toml; {EXPECT}\n")
            ],
            "an if let pattern in its else block": [
                _body(
                    self.USE + "if let Some(save_toml) = Some(0u8) {\n    let _ = save_toml;\n} else {\n"
                    f"    let f = save_toml; {EXPECT}\n}}\n"
                )
            ],
            "a while let pattern after its block": [
                _body(self.USE + f"while let Some(save_toml) = None::<u8> {{\n    let _ = save_toml;\n}}\nlet f = save_toml; {EXPECT}\n")
            ],
            "a for pattern after its loop": [
                _body(self.USE + f"for save_toml in [0u8; 0] {{\n    let _ = save_toml;\n}}\nlet f = save_toml; {EXPECT}\n")
            ],
            "a closure parameter after its body": [_body(self.USE + f"let _ = |save_toml: u8| save_toml;\nlet f = save_toml; {EXPECT}\n")],
            "a closure parameter after its block": [
                _body(self.USE + f"let _ = |save_toml: u8| {{\n    save_toml\n}};\nlet f = save_toml; {EXPECT}\n")
            ],
            "a closure parameter in the else block of the let it initializes": [
                _body(self.USE + f"let _f = |save_toml: u8| save_toml else {{\n    let f = save_toml; {EXPECT}\n    return 0;\n}};\n")
            ],
            "a match branch's pattern in the next branch": [
                _body(
                    self.USE + "match Some(0u8) {\n    Some(save_toml) => {\n        let _ = save_toml;\n    }\n"
                    f"    None => {{\n        let f = save_toml; {EXPECT}\n    }}\n}}\n"
                )
            ],
            "a match branch's pattern after the match": [
                _body(
                    self.USE + "match Some(0u8) {\n    Some(save_toml) => drop(save_toml),\n    None => {}\n}\n"
                    f"let f = save_toml; {EXPECT}\n"
                )
            ],
            "a let else pattern in its else block": [
                _body(
                    self.USE + "let Some(save_toml) = Some(0u8) else {\n"
                    f"    let f = save_toml; {EXPECT}\n    return 0;\n}};\nlet _ = save_toml;\n"
                )
            ],
            "a nested fn's let": [
                _body(self.USE + f"fn inner() -> u8 {{\n    let save_toml = 0u8;\n    save_toml\n}}\nlet f = save_toml; {EXPECT}\n")
            ],
            "a block const's let": [
                _body(self.USE + f"const N: u8 = {{\n    let save_toml = 1;\n    save_toml\n}};\nlet f = save_toml; {EXPECT}\n")
            ],
        })

    def test_a_block_item_hides_the_bindings_around_the_block(self) -> None:
        self.assertWrapperValues({
            "a parameter and the body's use": [
                _tail(f"fn keep(save_toml: u8) -> u8 {{\n    use crate::store::save_toml;\n    let f = save_toml; {EXPECT}\n    0\n}}\n")
            ],
            "an enclosing let and an inner block's use": [
                _body(
                    "let save_toml = 0u8;\nlet _ = save_toml;\n{\n    use crate::store::save_toml;\n"
                    f"    let f = save_toml; {EXPECT}\n}}\n"
                )
            ],
            "an enclosing let and an inner block's glob use": [
                _body(f"let save_toml = 0u8;\nlet _ = save_toml;\n{{\n    use crate::store::*;\n    let f = save_toml; {EXPECT}\n}}\n")
            ],
            "a closure parameter and its block's use": [
                _body(f"let _ = |save_toml: u8| {{\n    use crate::store::save_toml;\n    let f = save_toml; {EXPECT}\n    0u8\n}};\n")
            ],
            # A macro invoked as a statement may expand to an item of any
            # name: here a `use` that hides the parameter.
            "a parameter and a statement macro's items": [
                _top("macro_rules! bring {\n    () => {\n        use crate::store::save_toml;\n    };\n}\n" + self.USE),
                _tail(f"fn keep(save_toml: u8) -> u8 {{\n    bring!();\n    let f = save_toml; {EXPECT}\n    0\n}}\n"),
            ],
        })

    def test_bindings_the_checker_cannot_place_bind_nothing(self) -> None:
        # rustc rejects an outer local read inside a body's item (E0434,
        # E0435), and a `let` inside a macro's input is whatever the macro
        # makes of it: each use stays the wrapper's.
        self.assertWrapperValues({
            "a let inside a macro's input": [
                _body(self.USE + f'let _ = format!("{{:?}}", {{\n    let save_toml = 0u8;\n    save_toml {EXPECT}\n}});\n')
            ],
            "an outer let read in a nested fn": [
                _body(self.USE + f"let save_toml = 0u8;\nlet _ = save_toml;\nfn inner() {{\n    let f = save_toml; {EXPECT}\n}}\n")
            ],
            "an outer let read in a block const": [
                _body(self.USE + f"let save_toml = 0u8;\nlet _ = save_toml;\nconst _: () = {{\n    let f = save_toml; {EXPECT}\n}};\n")
            ],
        })

    def test_a_binding_in_scope_at_the_use_is_the_local(self) -> None:
        cases = {
            "a parameter": [_top(self.USE), _tail("fn keep(save_toml: u8) -> u8 {\n    let f = save_toml;\n    f\n}\n")],
            "a nested fn's parameter": [_body(self.USE + "fn inner(save_toml: u8) -> u8 {\n    let f = save_toml;\n    f\n}\n")],
            "an earlier let in the same block": [_body(self.USE + "let save_toml = 0u8;\nlet f = save_toml;\n")],
            "a let before the block's use": [_body("let save_toml = 0u8;\nuse crate::store::save_toml;\nlet f = save_toml;\n")],
            "an enclosing block's let": [
                _body(self.USE + "let save_toml = 0u8;\n{\n    let f = save_toml;\n}\nif true {\n    let _ = save_toml;\n}\n")
            ],
            "a closure parameter in its body": [
                _body(self.USE + "let _ = [0u8].map(|save_toml| save_toml);\nlet _ = |save_toml: u8| -> u8 { save_toml };\n")
            ],
            "a for pattern in its loop": [_body(self.USE + "for (_, save_toml) in [(0u8, 0u8)] {\n    let _ = save_toml;\n}\n")],
            "match branch patterns in their guard and expression": [
                _body(
                    self.USE + "match Some(0u8) {\n    Some(save_toml) if save_toml > 0 => drop(save_toml),\n"
                    "    Some(save_toml) => {\n        let _ = save_toml;\n    }\n    None => {}\n}\n"
                    "let _ = match 0u8 {\n    0 => 0,\n    save_toml => save_toml,\n};\n"
                )
            ],
            "if let and while let patterns in their blocks": [
                _body(
                    self.USE + "if let Some(save_toml) = Some(0u8) {\n    let _ = save_toml;\n}\n"
                    "while let Some(save_toml) = None::<u8> {\n    let _ = save_toml;\n}\n"
                )
            ],
            "a let else pattern after its statement": [
                _body(self.USE + "let Some(save_toml) = Some(0u8) else {\n    return 0;\n};\nlet _ = save_toml;\n")
            ],
            "a tuple let pattern": [_body(self.USE + "let (_, save_toml) = (0u8, 0u8);\nlet _ = save_toml;\n")],
            "a local in a macro's input": [_body(self.USE + 'let save_toml = 0u8;\nlet _ = format!("{:?}", save_toml);\n')],
        }
        for label, edits in cases.items():
            with self.subTest(form=label):
                _seed, result = run_seed(edits)
                self.assertPasses(result)


class PathArgumentsAndConstBlocksBindNothingTests(PinCase):
    """No name inside a pattern's turbofish or qualified path `<..>` binds,
    a type argument or a block in a const argument alike, nor does a `let`
    inside an inline `const { .. }`: the wrapper name read after such a
    pattern stays the wrapper's. A pattern level whose `<` and `>` do not
    pair binds nothing. A name beside a turbofish still binds."""

    USE = WrapperValueScopeTests.USE
    BLOCK = "{ let save_toml = 1usize; save_toml }"
    FULL = "trait Full {\n    const MAX: u8;\n}\n\nimpl Full for [u8; 1] {\n    const MAX: u8 = u8::MAX;\n}\n"
    assertWrapperValues = WrapperValueScopeTests.assertWrapperValues

    def test_a_name_inside_path_arguments_binds_nothing(self) -> None:
        phantom = f"std::marker::PhantomData::<[u8; {self.BLOCK}]>"
        bound = f"<[u8; {self.BLOCK}] as Full>::MAX"
        self.assertWrapperValues({
            "a let pattern's const argument": [
                _body(self.USE + f"let {phantom} = std::marker::PhantomData;\nlet f = save_toml; {EXPECT}\n")
            ],
            "a fn parameter pattern's const argument": [
                _top(self.USE),
                _tail(
                    f"fn keep(\n    {phantom}: std::marker::PhantomData<[u8; 1]>,\n    path: &std::path::Path,\n) {{\n"
                    f"    let f = save_toml; {EXPECT}\n}}\n"
                ),
            ],
            "a closure parameter pattern's const argument": [
                _body(self.USE + f"let g = |{phantom}: std::marker::PhantomData<[u8; 1]>| {{\n    let f = save_toml; {EXPECT}\n}};\n")
            ],
            # The type argument reads as the wrapper's name too: the walk
            # does not tell a lowercase type from a value.
            "a lowercase type argument": [
                _top(self.USE + "#[allow(non_camel_case_types)]\ntype save_toml = u8;\n"),
                _body(
                    f"let std::marker::PhantomData::<save_toml> = std::marker::PhantomData; {EXPECT}\n"
                    f"let f = save_toml; {EXPECT}\n"
                ),
            ],
            "a let range bound's qualified type": [
                _top(self.FULL), _body(self.USE + f"let 0u8..={bound} = 0u8;\nlet f = save_toml; {EXPECT}\n")
            ],
            "an if let range bound's qualified type": [
                _top(self.FULL), _body(self.USE + f"if let 1u8..={bound} = 0u8 {{\n    let f = save_toml; {EXPECT}\n}}\n")
            ],
        })

    def test_a_let_inside_an_inline_const_binds_nothing(self) -> None:
        # rustc rejects an inline const as a pattern, but a `|` after a
        # range pattern may read the tokens up to the next `|` as a
        # closure's parameters, and those may hold an inline const.
        self.assertWrapperValues({
            "an inline const read as a closure's parameters": [
                _body(
                    self.USE + "if let 10.. | 0 = const { let save_toml = 0u8; save_toml } | ({\n"
                    f"    let f = save_toml; {EXPECT}\n    0u8\n}}) {{}}\n"
                )
            ],
        })
        for pattern in ("const { let save_toml = 0u8; save_toml }", "0 | const { let save_toml = 0u8; save_toml }"):
            with self.subTest(pattern=pattern):
                self.assertEqual(walk.pattern_names(trees_of(pattern)), set())

    def test_angles_that_do_not_pair_bind_nothing(self) -> None:
        # A level binds nothing, the groups under it included; a level
        # around it keeps its own names.
        shapes = {
            "a close that comes first": ("(save_toml) > a < b", set()),
            "an open that never closes": ("(save_toml) < a", set()),
            "an unpaired close in a group": ("(save_toml, (a > b))", {"save_toml"}),
        }
        for label, (pattern, names) in shapes.items():
            with self.subTest(shape=label):
                self.assertEqual(walk.pattern_names(trees_of(pattern)), names)

    def test_a_name_beside_path_arguments_still_binds(self) -> None:
        cases = {
            "a tuple struct pattern with a turbofish": [
                _top(self.USE + "struct Wrapper<T>(T);\n"), _body("let Wrapper::<u8>(save_toml) = Wrapper(0u8);\nlet f = save_toml;\n")
            ],
            "an if let pattern with a turbofish": [
                _top(self.USE), _body("if let Some::<u8>(save_toml) = Some(0u8) {\n    let f = save_toml;\n}\n")
            ],
            "a nested generic closed by a shift": [
                _top(self.USE + "struct Wrapper<T>(T);\n"),
                _body("let Wrapper::<Vec<u8>>(save_toml) = Wrapper(Vec::new());\nlet f = save_toml;\n"),
            ],
            "a fn parameter pattern with a turbofish": [
                _top(self.USE + "struct Wrapper<T>(T);\n"),
                _tail("fn keep(Wrapper::<u8>(save_toml): Wrapper<u8>) -> u8 {\n    let f = save_toml;\n    f\n}\n"),
            ],
        }
        for label, edits in cases.items():
            with self.subTest(form=label):
                _seed, result = run_seed(edits)
                self.assertPasses(result)


class UnsureBindingsBindNothingTests(PinCase):
    """A wrapper name is a local only where the source surely binds it. A
    `|` in a `match` branch's pattern opens no closure, nor does one whose
    list would hold a `;` or `=>`. A `let`, `if let`, `while let`, `for`,
    branch, parameter or struct pattern field under a `cfg` or `cfg_attr`
    may not exist and binds nothing; no word inside an attribute and no
    macro's input in a pattern binds either. A name such a form leaves
    unbound reads as the wrapper there too."""

    USE = WrapperValueScopeTests.USE
    DISCARD = "macro_rules! discard {\n    ($x:ident) => {\n        _\n    };\n}\n"
    assertWrapperValues = WrapperValueScopeTests.assertWrapperValues

    def assertLocals(self, cases: dict) -> None:
        for label, edits in cases.items():
            with self.subTest(form=label):
                _seed, result = run_seed(edits)
                self.assertPasses(result)

    def test_a_pipe_in_a_match_branch_pattern_opens_no_closure(self) -> None:
        self.assertWrapperValues({
            "a leading pipe before a branch block that uses the name": [
                _body(self.USE + f"match 0u8 {{\n    | 0 => {{\n        let f = save_toml; {EXPECT}\n    }}\n    | _ => {{}}\n}}\n")
            ],
            "the same with commas": [
                _body(self.USE + f"match 0u8 {{\n    | 0 => {{\n        let f = save_toml; {EXPECT}\n    }},\n    | _ => {{}},\n}}\n")
            ],
            "a leading pipe pattern's name in the next branch's guard": [
                _body(
                    self.USE + "match None::<u8> {\n    | Some(save_toml) => {\n        let _ = save_toml;\n    }\n"
                    f"    | None if {{\n        let f = save_toml; {EXPECT}\n        true\n    }} => {{}}\n    None => {{}}\n}}\n"
                )
            ],
            "the same with commas and a leading pipe or-pattern": [
                _body(
                    self.USE + "match None::<u8> {\n    | Some(save_toml @ 0) => {\n        let _ = save_toml;\n    },\n"
                    f"    | None | Some(_) if {{\n        let f = save_toml; {EXPECT}\n        true\n    }} => {{}},\n    _ => {{}},\n}}\n"
                )
            ],
            "a leading pipe or-pattern before a branch block that uses the name": [
                _body(self.USE + f"match 0u8 {{\n    | 0 | 1 => {{\n        let f = save_toml; {EXPECT}\n    }}\n    | _ => {{}}\n}}\n")
            ],
            "a leading pipe before a guard that holds a pipe": [
                _body(
                    self.USE + f"match 0u8 {{\n    | _ if {{\n        let f = save_toml; {EXPECT}\n        true\n    }} | false => {{}}\n"
                    "    _ => {}\n}\n"
                )
            ],
            "the same in a later branch": [
                _body(
                    self.USE + "match 0u8 {\n    0 => {}\n    1 => {},\n"
                    f"    | _ if {{\n        let f = save_toml; {EXPECT}\n        true\n    }} | false => {{}}\n    _ => {{}}\n}}\n"
                )
            ],
            # The branch before ends with no `,`, so where this one starts
            # is unsure: no `|` from the `=>` before it opens a closure.
            "a pipe in the block-like expression before a branch": [
                _body(
                    self.USE + "match 0u8 {\n    0 => if let 10.. | 0 = {\n        let save_toml = 0u8;\n        save_toml\n"
                    f"    }} {{}} else {{}}\n    | _ if {{\n        let f = save_toml; {EXPECT}\n        true\n    }} | false => {{}}\n"
                    "    _ => {}\n}\n"
                )
            ],
            # A guard with no block: a closure opened there would hold the
            # use up to the `=>`.
            "the same with a guard that holds no block": [
                _body(
                    self.USE + "match 0u8 {\n    0 => if let 10.. | 0 = {\n        let save_toml = 0u8;\n        save_toml\n"
                    f"    }} {{}} else {{}}\n    | _ if [save_toml][0](path, &0u8).is_ok() => {{}} {EXPECT}\n"
                    "    _ => {}\n}\n"
                )
            ],
        })

    def test_a_closure_list_holding_a_semicolon_or_arrow_is_no_closure(self) -> None:
        self.assertWrapperValues({
            "a pipe after a range pattern and a later closure": [
                _body(self.USE + f"if let 10.. | 0 = 0u8 {{}}\nlet f = save_toml; {EXPECT}\nlet _ = |_: u8| ();\n")
            ],
            # A head that holds `continue` leaves the checker unsure which
            # block is the `match` body, so it reads no branch there.
            "a leading pipe in a match body the checker cannot place": [
                _body(
                    self.USE + "loop {\n    match if true && continue {\n        0u8\n    } else {\n        1u8\n    } {\n"
                    f"        | 0 => {{\n            let f = save_toml; {EXPECT}\n        }}\n        | _ => {{}}\n    }}\n    break;\n}}\n"
                )
            ],
        })

    def test_closures_and_or_patterns_in_match_branches_still_bind(self) -> None:
        self.assertLocals({
            "a closure as a branch's expression": [
                _body(self.USE + "let _h: fn(u8) -> u8 = match true {\n    true => |save_toml| save_toml,\n    false => |x| x,\n};\n")
            ],
            "a closure in a branch's block": [
                _body(self.USE + "match 0u8 {\n    0 => {\n        let _g = |save_toml: u8| save_toml;\n    }\n    _ => {}\n}\n")
            ],
            "a closure in a guard": [
                _body(self.USE + "match Some(0u8) {\n    Some(n) if [n].iter().any(|&save_toml| save_toml > 0) => {}\n    _ => {}\n}\n")
            ],
            "an or-pattern's name in its own branch": [
                _body(
                    self.USE + "let r: Result<u8, u8> = Ok(0);\nlet _ = match r {\n    Ok(save_toml) | Err(save_toml) => {\n"
                    "        let f = save_toml;\n        f\n    }\n};\n"
                )
            ],
            "the same after a leading pipe": [
                _body(
                    self.USE + "let r: Result<u8, u8> = Ok(0);\nlet _ = match r {\n    | Ok(save_toml) | Err(save_toml) => {\n"
                    "        let f = save_toml;\n        f\n    }\n};\n"
                )
            ],
        })

    def test_a_binding_under_cfg_or_cfg_attr_binds_nothing(self) -> None:
        self.assertWrapperValues({
            "a let under cfg(any())": [_body(self.USE + f"#[cfg(any())]\nlet save_toml = 0u8;\nlet f = save_toml; {EXPECT}\n")],
            "a let under cfg(test)": [_body(self.USE + f"#[cfg(test)]\nlet save_toml = 0u8;\nlet f = save_toml; {EXPECT}\n")],
            "a let under cfg(windows)": [_body(self.USE + f"#[cfg(windows)]\nlet save_toml = 0u8;\nlet f = save_toml; {EXPECT}\n")],
            "a let under a raw cfg": [_body(self.USE + f"#[r#cfg(any())]\nlet save_toml = 0u8;\nlet f = save_toml; {EXPECT}\n")],
            "a let under a cfg_attr that yields a cfg": [
                _body(self.USE + f"#[cfg_attr(not(test), cfg(any()))]\nlet save_toml = 0u8;\nlet f = save_toml; {EXPECT}\n")
            ],
            "a let under a raw cfg_attr": [
                _body(self.USE + f"#[r#cfg_attr(not(test), cfg(any()))]\nlet save_toml = 0u8;\nlet f = save_toml; {EXPECT}\n")
            ],
            "a let under a cfg_attr, which the checker does not evaluate": [
                _body(self.USE + f"#[cfg_attr(test, allow(unused_variables))]\nlet save_toml = 0u8;\nlet f = save_toml; {EXPECT}\n")
            ],
            "a let under a cfg past another attribute": [
                _body(self.USE + f"#[cfg(any())]\n#[allow(unused_variables)]\nlet save_toml = 0u8;\nlet f = save_toml; {EXPECT}\n")
            ],
            "a for pattern under cfg(test)": [
                _body(self.USE + f"#[cfg(test)]\nfor save_toml in [0u8] {{\n    let f = save_toml; {EXPECT}\n}}\n")
            ],
            "an if let pattern under cfg(any())": [
                _body(self.USE + f"#[cfg(any())]\nif let Some(save_toml) = Some(0u8) {{ {EXPECT}\n    let f = save_toml; {EXPECT}\n}}\n")
            ],
            "a labeled while let pattern under cfg(any())": [
                _body(
                    self.USE + f"#[cfg(any())]\n'outer: while let Some(save_toml) = None::<u8> {{ {EXPECT}\n"
                    f"    let f = save_toml; {EXPECT}\n    break 'outer;\n}}\n"
                )
            ],
            "a match branch under cfg(any())": [
                _body(
                    self.USE + f"match Some(0u8) {{\n    #[cfg(any())]\n    Some(save_toml) => {{ {EXPECT}\n"
                    f"        let f = save_toml; {EXPECT}\n    }}\n    _ => {{}}\n}}\n"
                )
            ],
            "a fn parameter under cfg(any())": [
                _top(self.USE), _tail(f"fn keep(#[cfg(any())] save_toml: u8) -> u8 {{\n    let f = save_toml; {EXPECT}\n    0\n}}\n")
            ],
            "a fn parameter under cfg(test)": [
                _top(self.USE), _tail(f"fn keep(#[cfg(test)] save_toml: u8) -> u8 {{\n    let f = save_toml; {EXPECT}\n    0\n}}\n")
            ],
            "a nested fn's parameter under cfg(any())": [
                _body(self.USE + f"fn inner(#[cfg(any())] save_toml: u8) {{\n    let f = save_toml; {EXPECT}\n}}\n")
            ],
            "a closure parameter under cfg(any())": [
                _body(self.USE + f"let g = |#[cfg(any())] save_toml: u8| {{\n    let f = save_toml; {EXPECT}\n}};\n")
            ],
            "a struct pattern field under cfg(any())": [
                _body(self.USE + f"let Boxed {{ x: _, #[cfg(any())] save_toml }} = Boxed {{ x: 0 }}; {EXPECT}\nlet f = save_toml; {EXPECT}\n")
            ],
        })

    def test_the_words_inside_an_attribute_bind_nothing(self) -> None:
        self.assertWrapperValues({
            "a struct pattern field's attribute": [
                _body(self.USE + f"let Boxed {{ #[allow(save_toml)] x }} = Boxed {{ x: 0 }}; {EXPECT}\nlet f = (save_toml, x); {EXPECT}\n")
            ],
            "a closure parameter's attribute": [
                _body(self.USE + f"let g = |#[allow(save_toml)] x: u8| {{ {EXPECT}\n    let f = (save_toml, x); {EXPECT}\n}};\n")
            ],
        })

    def test_an_attribute_that_removes_nothing_keeps_the_binding(self) -> None:
        self.assertLocals({
            "a let": [_body(self.USE + "#[allow(unused_variables)]\nlet save_toml = 0u8;\nlet f = save_toml;\n")],
            "a fn parameter": [
                _top(self.USE), _tail("fn keep(#[allow(unused_variables)] save_toml: u8) -> u8 {\n    let f = save_toml;\n    f\n}\n")
            ],
            "a closure parameter": [_body(self.USE + "let _g = |#[allow(unused_variables)] save_toml: u8| save_toml;\n")],
            "a struct pattern field": [
                _body(self.USE + "let Boxed { #[allow(unused_variables)] save_toml } = Boxed { save_toml: 0 };\nlet f = save_toml;\n")
            ],
        })

    def test_a_macro_in_a_pattern_binds_nothing(self) -> None:
        self.assertWrapperValues({
            "a let pattern": [
                _top(self.DISCARD), _body(self.USE + f"let discard!(save_toml) = 0u8; {EXPECT}\nlet f = save_toml; {EXPECT}\n")
            ],
            "a for pattern": [
                _top(self.DISCARD),
                _body(self.USE + f"for discard!(save_toml) in [0u8] {{ {EXPECT}\n    let f = save_toml; {EXPECT}\n}}\n"),
            ],
            "a closure parameter": [
                _top(self.DISCARD),
                _body(self.USE + f"let g = |discard!(save_toml): u8| {{ {EXPECT}\n    let f = save_toml; {EXPECT}\n}};\n"),
            ],
            "a fn parameter": [
                _top(self.DISCARD + self.USE),
                _tail(f"fn keep(discard!(save_toml): u8) -> u8 {{ {EXPECT}\n    let f = save_toml; {EXPECT}\n    0\n}}\n"),
            ],
        })


class PatternPipesPairIntoNoClosureTests(PinCase):
    """A `|` in a pattern is an or-pattern's: it never pairs with another
    `|` into a closure whose names cover the code after it. Not in a `match`
    branch's pattern, whose start a `,` inside a turbofish does not move and
    which holds back to the `=>` before it when what follows its start is
    not pattern-like, and not in any `let`'s or `for`'s pattern, placed or
    not. A closure's list holds a pattern before each parameter's `:`, and
    no `;`, `=>`, `>` closing no `<` or `=` outside `<..>`. Real closures
    and or-pattern branches still bind."""

    USE = "use crate::store::save_toml;\n"

    @staticmethod
    def use_in(value: str, marked: bool = False) -> str:
        """A block that names the wrapper as a value, then yields `value`;
        `marked` marks the line it opens on."""
        mark = f" {EXPECT}" if marked else ""
        return f"{{{mark}\n    let f = save_toml; {EXPECT}\n    let _ = f(path, &0u8);\n    {value}\n}}"

    @classmethod
    def guarded(cls, head: str, operand: str) -> str:
        """A `match` on `head` whose second branch has a leading `|` and a
        guard that ors a block naming the wrapper with `operand`."""
        first = "" if head == "{ 0u8 }" else "    0 => 0,\n"
        return f"match {head} {{\n{first}    | 1 if (" + cls.use_in("false") + f") | {operand} => 1,\n    _ => 2,\n}}\n"

    def assertWrapperValues(self, cases: dict) -> None:
        for label, edits in cases.items():
            with self.subTest(form=label):
                self.assertMarked(edits, "wrapper-value")

    def assertLocals(self, cases: dict) -> None:
        for label, edits in cases.items():
            with self.subTest(form=label):
                _seed, result = run_seed(edits)
                self.assertPasses(result)

    @staticmethod
    def match_body(text: str) -> list:
        """The trees of the last `{..}` group in `text`, a `match` body."""
        return [tree for tree in trees_of(text) if walk._is_group(tree, "{")][-1].children

    @staticmethod
    def positions(trees: list, text: str) -> list[int]:
        return [position for position, tree in enumerate(trees) if isinstance(tree, walk.Token) and tree.text == text]

    @staticmethod
    def closure_spans(trees: list) -> list:
        """The spans _closure_spans adds for a list opening at the first
        `|` of `trees`."""
        spans: list = []
        walk._closure_spans(trees, next(position for position, tree in enumerate(trees) if walk._is_punct(tree, "|")), [], spans)
        return spans

    def test_pattern_type_arguments_must_balance(self) -> None:
        self.assertTrue(walk._valid_pattern(trees_of("Some::<Vec<u8>>")))
        self.assertFalse(walk._valid_pattern(trees_of("Some::<u8>>")))
        self.assertFalse(walk._valid_pattern(trees_of("Some::<Vec<u8>")))

    def test_an_or_pattern_pipe_pairs_with_no_guard_or_scrutinee_pipe(self) -> None:
        self.assertWrapperValues({
            "a placed match with a turbofish comma in the guard": [
                _body(self.USE + self.guarded("0u8", "None::<Result<u8, u8>>.is_none()"))
            ],
            "a placed match with a qualified path comma in the guard": [
                _body(self.USE + self.guarded("0u8", "<std::collections::HashMap<u8, u8>>::new().is_empty()"))
            ],
            "a match the checker cannot place": [_body(self.USE + self.guarded("{ 0u8 }", "true"))],
            "an if let half-open range": [_body(self.USE + "if let 10.. | 0 = (" + self.use_in("0u8") + ") | 1u8 {}\n")],
            "a while let half-open range": [
                _body(self.USE + "while let 10.. | 0 = (" + self.use_in("0u8") + ") | 1u8 {\n    break;\n}\n")
            ],
        })

    def test_a_pipe_in_a_let_or_for_pattern_opens_no_closure(self) -> None:
        # The list between two pipes is a whole alternative, a pattern; the
        # closure it would open runs over the scrutinee. Where the checker
        # cannot place the form, its pattern and block bind nothing.
        alternatives = "save_toml @ 10.. | save_toml @ 0 | save_toml @ 1"
        covering = "save_toml @ 128.. | save_toml @ 0..=63 | save_toml @ 64..=127"
        self.assertWrapperValues({
            "an if let": [
                _body(self.USE + f"if let {alternatives} = (" + self.use_in("0u8") + ") | 1u8 {\n    let _ = save_toml;\n}\n")
            ],
            "a while let": [
                _body(
                    self.USE + f"while let {alternatives} = (" + self.use_in("0u8") + ") | 1u8 {\n"
                    "    let _ = save_toml;\n    break;\n}\n"
                )
            ],
            "an if let whose block the checker cannot place": [
                _body(
                    self.USE + f"if let {alternatives} = if [" + self.use_in("true", marked=True) + "][0] {\n    0u8\n} else {\n    1u8\n} {\n"
                    f"    let _ = save_toml; {EXPECT}\n}}\n"
                )
            ],
            "a for": [_body(self.USE + f"for {covering} in [" + self.use_in("0u8") + "] {\n    let _ = save_toml;\n}\n")],
            "a for whose block the checker cannot place": [
                _body(
                    self.USE + f"for {covering} in if [" + self.use_in("true", marked=True) + "][0] {\n    [0u8]\n} else {\n    [1u8]\n} {\n"
                    f"    let _ = save_toml; {EXPECT}\n}}\n"
                )
            ],
        })

    def test_a_turbofish_comma_in_a_guard_ends_no_branch(self) -> None:
        self.assertLocals({
            "a branch's binding before a guard that holds a turbofish": [
                _body(
                    self.USE + "let _ = match Some(0u8) {\n    Some(save_toml) => {\n        let f = save_toml;\n        f\n    }\n"
                    "    _ if None::<Result<u8, u8>>.is_none() => 1,\n    _ => 2,\n};\n"
                )
            ],
        })
        children = self.match_body(self.guarded("0u8", "None::<Result<u8, u8>>.is_none()"))
        arrows, commas = self.positions(children, "=>"), self.positions(children, ",")
        self.assertEqual(
            walk._match_branches(children),
            (arrows, [0, self.positions(children, "|")[0], commas[-2] + 1], [commas[0], commas[-2], len(children)]),
        )
        # A turbofish not closed before the next `=>` leaves both bounds unsure.
        children = self.match_body("match 0u8 {\n    0 => 0,\n    1 if f::<u8 => 1,\n    _ => 2,\n}\n")
        arrows, commas = self.positions(children, "=>"), self.positions(children, ",")
        self.assertEqual(walk._match_branches(children), (arrows, [0, None, commas[-2] + 1], [None, commas[-2], len(children)]))

    def test_a_branch_start_that_is_not_pattern_like_holds_back_to_the_arrow_before(self) -> None:
        # The last `,` before the second `=>` is inside the qualified path's
        # `<..>`, so that branch seems to start at `u8>>::new()`.
        children = self.match_body(self.guarded("0u8", "<std::collections::HashMap<u8, u8>>::new().is_empty()"))
        arrows = self.positions(children, "=>")
        self.assertEqual(walk._branch_patterns(children), frozenset({0, *range(arrows[0] + 1, arrows[1]), arrows[2] - 1}))
        # A branch after a block-like expression and no `,` starts unsure.
        children = self.match_body("match 0u8 {\n    0 => if true { 0 } else { 1 }\n    | _ => 2,\n}\n")
        arrows = self.positions(children, "=>")
        self.assertEqual(walk._branch_patterns(children), frozenset({0, *range(arrows[0] + 1, arrows[1])}))

    def test_a_closure_list_that_is_not_patterns_binds_nothing(self) -> None:
        cases = {
            "an if let or-pattern meeting a scrutinee pipe": trees_of("if let 10.. | 0 = (" + self.use_in("0u8") + ") | 1u8 {}"),
            "a leading pipe meeting a guard pipe": self.match_body(self.guarded("{ 0u8 }", "true")),
            "a typed list meeting a `=`": trees_of("| save_toml: u8 = 0u8 | 1u8"),
            "a typed list meeting a `;`": trees_of("| save_toml: u8; 0u8 | 1u8"),
            "a typed list meeting a `=>`": trees_of("| save_toml: u8 => 0u8 | 1u8"),
            "a typed list meeting a `>` that closes no `<`": trees_of("| save_toml: u8 > 0u8 | 1u8"),
            "a keyword inside a group": trees_of("| (if true { save_toml } else { save_toml }) | 1u8"),
            "a block after no path": trees_of("| { save_toml } | 1u8"),
            "a block as a struct pattern field's pattern": trees_of("| Pair { a: { let save_toml = 0u8; save_toml } } | 1u8"),
        }
        for label, trees in cases.items():
            with self.subTest(form=label):
                self.assertEqual(self.closure_spans(trees), [])
        for text in (
            "|save_toml: Box<dyn Iterator<Item = u8>>| save_toml.count()",
            "|&Pair { a: ref save_toml, .. }: &Pair<u8>| *save_toml",
            "|[save_toml, ..]: [u8; 2], _: u8,| save_toml",
            "|#[deny(unused_mut)] save_toml: u8| save_toml",
        ):
            with self.subTest(closure=text):
                trees = trees_of(text)
                close = self.positions(trees, "|")[1]
                names = frozenset({"save_toml"})
                self.assertEqual(self.closure_spans(trees), [(1, close, names, False), (close + 1, len(trees), names, False)])

    def test_closures_and_or_pattern_branches_still_bind(self) -> None:
        self.assertLocals({
            "struct pattern parameters": [
                _body(
                    self.USE + "let _g = |Pair { a: save_toml, .. }: Pair<u8>| {\n    let f = save_toml;\n    f\n};\n"
                    "let _g = |Pair::<u8> { a: save_toml, b: _ }: Pair<u8>| save_toml;\n"
                    "let _g = |&Pair { a: ref save_toml, .. }: &Pair<u8>| *save_toml;\n"
                )
            ],
            "typed, tuple, slice, reference, mut and attributed parameters": [
                _body(
                    self.USE + "let _g = |save_toml: u8| save_toml;\nlet _g = |save_toml: u8, _: u8,| save_toml;\n"
                    "let _g = |(save_toml, _): (u8, u8)| save_toml;\nlet _g = |[save_toml, ..]: [u8; 2]| save_toml;\n"
                    "let _g = |&save_toml: &u8| save_toml;\nlet _g = |&mut save_toml: &mut u8| save_toml;\n"
                    "let _g = |mut save_toml: u8| {\n    save_toml += 1;\n    save_toml\n};\n"
                    "let _g = |#[deny(unused_mut)] save_toml: u8| save_toml;\n"
                )
            ],
            "parameters typed with an associated type binding or a fn pointer": [
                _body(
                    self.USE + "let _g = |save_toml: Box<dyn Iterator<Item = u8>>| save_toml.count();\n"
                    "let _g = |save_toml: fn(u8) -> u8| save_toml;\n"
                )
            ],
            "closures in a guard, an if let, a while let and a for head and in let initializers": [
                _body(
                    self.USE + "match Some(0u8) {\n    Some(n) if [n].iter().any(|&save_toml| save_toml > 0) => {}\n    _ => {}\n}\n"
                    "if let Some(n) = [0u8].iter().map(|&save_toml| save_toml).next() {\n    let _ = n;\n}\n"
                    "while let Some(n) = [0u8].iter().map(|&save_toml| save_toml).next() {\n    let _ = n;\n    break;\n}\n"
                    "for n in [0u8].iter().map(|&save_toml| save_toml) {\n    let _ = n;\n}\n"
                    "let g = |save_toml: u8| save_toml;\nlet h: fn(u8) -> u8 = |save_toml| save_toml;\nlet _ = (g(0), h(0));\n"
                )
            ],
            "or-pattern branches used in their own branch, with and without a leading pipe": [
                _body(
                    self.USE + "let r: Result<u8, u8> = Ok(0);\n"
                    "let _ = match r {\n    Ok(save_toml) | Err(save_toml) if (save_toml > 0) | false => {\n"
                    "        let f = save_toml;\n        f\n    }\n    _ => 0,\n};\n"
                    "let _ = match r {\n    | Ok(save_toml) | Err(save_toml) if (save_toml > 0) | false => {\n"
                    "        let f = save_toml;\n        f\n    }\n    _ => 0,\n};\n"
                    "let _ = match 0u8 {\n    | save_toml @ 10.. | save_toml @ 0 => {\n        let f = save_toml;\n        f\n    }\n    _ => 0,\n};\n"
                )
            ],
        })


class WrapperFixedPointTests(PinCase):
    """Wrappers are derived from pinned writes alone: being listed, or a
    listed call between listed fns, derives nothing."""

    def test_a_self_recursive_wrapper(self) -> None:
        with self.subTest(case="no call and no write"):
            body = f"fn recur(path: &std::path::Path, more: u8) {{ {EXPECT}\n    let _ = (path, more);\n}}\n"
            self.assertMarked([_tail(body)], "wrapper-not-derived", _listed(FIXTURE_POLICY, "recur"))
        with self.subTest(case="its listed self-call and no write"):
            result = self.assertMarked(
                [_tail(_recursive("recur", "recur", mark=True))], "wrapper-not-derived",
                _listed(FIXTURE_POLICY, "recur", calls=(("recur", "recur"),)),
            )
            self.assertNotIn((FILES_RS, "recur", "path"), result.wrappers)
            self.assertIn("`recur`, which no pinned write reaches either", result.findings[0].message)
        with self.subTest(case="its listed self-call and a write"):
            _seed, result = run_seed(
                [_tail(_recursive("recur", "recur", REMOVE))],
                _listed(FIXTURE_POLICY, "recur", calls=(("recur", "recur"),), writes=("recur",)),
            )
            self.assertPasses(result)
            self.assertIn((FILES_RS, "recur", "path"), result.wrappers)

    def test_two_mutually_recursive_wrappers(self) -> None:
        calls = (("ping", "pong"), ("pong", "ping"))
        with self.subTest(case="no write"):
            result = self.assertMarked(
                [_tail(_recursive("ping", "pong", mark=True)), _tail(_recursive("pong", "ping", mark=True))],
                "wrapper-not-derived",
                _listed(FIXTURE_POLICY, "ping", "pong", calls=calls),
            )
            self.assertEqual({key for key in result.wrappers if key[1] in ("ping", "pong")}, set())
        with self.subTest(case="a write in one"):
            _seed, result = run_seed(
                [_tail(_recursive("ping", "pong")), _tail(_recursive("pong", "ping", REMOVE))],
                _listed(FIXTURE_POLICY, "ping", "pong", calls=calls, writes=("pong",)),
            )
            self.assertPasses(result)
            self.assertTrue({(FILES_RS, "ping", "path"), (FILES_RS, "pong", "path")} <= set(result.wrappers))

    def test_a_listed_caller_of_an_underived_cycle_is_left_to_the_cycle(self) -> None:
        outer = "fn outer(path: &std::path::Path) {\n    ping(path, 1);\n}\n"
        result = self.assertMarked(
            [_tail(outer), _tail(_recursive("ping", "pong", mark=True)), _tail(_recursive("pong", "ping", mark=True))],
            "wrapper-not-derived",
            _listed(FIXTURE_POLICY, "outer", "ping", "pong", calls=(("outer", "ping"), ("ping", "pong"), ("pong", "ping"))),
        )
        self.assertNotIn((FILES_RS, "outer", "path"), result.wrappers)


if __name__ == "__main__":
    unittest.main()
