//! The runtime directory chan places its local sockets in, resolved one way
//! for every server and client in a process.
//!
//! A process override wins over everything. Without one, servers bind control
//! and MCP sockets in a validated `$XDG_RUNTIME_DIR`, else in the private
//! `/tmp/chan-control-<uid>`, and clients search exactly the directory their
//! own servers would bind in. The desktop handoff endpoint and devserver
//! discovery start from [`runtime_dir`] and keep their own no-XDG
//! directories.
//!
//! Tests set the override to a private directory of their own
//! ([`isolate_runtime_dir_for_tests`]), so a test run never binds beside, or
//! probes, the developer's running chan.

use std::ffi::{OsStr, OsString};
use std::hash::{BuildHasher, Hasher};
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use crate::control_dir::{
    control_socket_fallback_dir_at, effective_uid, ensure_control_socket_dir,
    validate_control_socket_dir,
};

/// The parent of the per-user fallback and of test directories. A literal
/// `/tmp`, not `TMPDIR`: macOS points `TMPDIR` under `/var/folders/`, too long
/// for a socket path under it to fit `sun_path` (104 bytes there).
const SHORT_ROOT: &str = "/tmp";

const TEST_DIR_PREFIX: &str = "chan-test-";

static OVERRIDE: OnceLock<PathBuf> = OnceLock::new();

/// The runtime directory socket placement starts from: the process override,
/// else a non-empty `$XDG_RUNTIME_DIR` as given, unvalidated. `None` means the
/// process has none (macOS by default), and each caller uses its own fallback.
pub fn runtime_dir() -> Option<PathBuf> {
    match OVERRIDE.get() {
        Some(dir) => Some(dir.clone()),
        None => xdg_runtime_dir(),
    }
}

fn xdg_runtime_dir() -> Option<PathBuf> {
    xdg_from(std::env::var_os("XDG_RUNTIME_DIR"))
}

/// An empty `$XDG_RUNTIME_DIR` is the same as an unset one.
fn xdg_from(value: Option<OsString>) -> Option<PathBuf> {
    value.filter(|dir| !dir.is_empty()).map(PathBuf::from)
}

/// Where control and MCP sockets bind: the override as given (the bind
/// validates it), else `$XDG_RUNTIME_DIR` when it validates, else
/// `/tmp/chan-control-<uid>`, created owner-only. Each rejected directory goes
/// to `report`; the fallback is returned even when it is unsafe, so the bind
/// refuses it with its own diagnostic.
pub fn control_socket_dir(report: impl FnMut(&io::Error)) -> PathBuf {
    if let Some(dir) = OVERRIDE.get() {
        return dir.clone();
    }
    control_socket_dir_at(xdg_runtime_dir().as_deref(), Path::new(SHORT_ROOT), report)
}

/// [`control_socket_dir`] without the override, for a given `$XDG_RUNTIME_DIR`
/// and fallback parent.
pub fn control_socket_dir_at(
    xdg: Option<&Path>,
    fallback_root: &Path,
    mut report: impl FnMut(&io::Error),
) -> PathBuf {
    let fallback = control_socket_fallback_dir_at(fallback_root);
    if let Some(dir) = xdg {
        match validate_control_socket_dir(dir) {
            Ok(()) => return dir.to_path_buf(),
            Err(err) => report(&io::Error::new(
                err.kind(),
                format!("{err}; using {}", fallback.display()),
            )),
        }
    }
    if let Err(err) = ensure_control_socket_dir(&fallback) {
        report(&err);
    }
    fallback
}

/// Where a client looks for its servers' control and MCP sockets: the
/// override; else `$XDG_RUNTIME_DIR` alone when it validates; else the
/// fallback when it exists and validates. The fallback is never searched
/// beside a valid runtime directory, because a server of this process's
/// environment would not have bound there. A missing fallback is silent; any
/// other rejection goes to `report`.
pub fn control_socket_search_dirs(report: impl FnMut(&io::Error)) -> Vec<PathBuf> {
    if let Some(dir) = OVERRIDE.get() {
        return vec![dir.clone()];
    }
    control_socket_search_dirs_at(xdg_runtime_dir().as_deref(), Path::new(SHORT_ROOT), report)
}

/// [`control_socket_search_dirs`] without the override, for a given
/// `$XDG_RUNTIME_DIR` and fallback parent.
pub fn control_socket_search_dirs_at(
    xdg: Option<&Path>,
    fallback_root: &Path,
    mut report: impl FnMut(&io::Error),
) -> Vec<PathBuf> {
    if let Some(dir) = xdg {
        match validate_control_socket_dir(dir) {
            Ok(()) => return vec![dir.to_path_buf()],
            Err(err) => report(&err),
        }
    }
    let fallback = control_socket_fallback_dir_at(fallback_root);
    match validate_control_socket_dir(&fallback) {
        Ok(()) => vec![fallback],
        Err(err) if err.kind() == io::ErrorKind::NotFound => Vec::new(),
        Err(err) => {
            report(&err);
            Vec::new()
        }
    }
}

/// Set this process's runtime directory override, used as given: callers
/// that need a particular directory, valid or not, set it before anything in
/// the process resolves one. The first value wins; a later call returns its
/// own value back as the error.
#[doc(hidden)]
pub fn set_runtime_dir_override(dir: PathBuf) -> Result<(), PathBuf> {
    OVERRIDE.set(dir)
}

/// Give this process a private runtime directory, `/tmp/chan-test-<pid>-<8
/// hex>`, created owner-only, and return the override in effect (an earlier
/// [`set_runtime_dir_override`] keeps its own). Directories that earlier test
/// processes left behind are removed first once their pid is dead. Only test
/// code calls this; it panics when no directory can be made.
#[doc(hidden)]
pub fn isolate_runtime_dir_for_tests() -> &'static Path {
    OVERRIDE.get_or_init(|| {
        let root = Path::new(SHORT_ROOT);
        sweep_at(root, std::process::id(), pid_is_dead);
        create_test_dir_at(root).unwrap_or_else(|err| {
            panic!(
                "cannot create a private runtime directory for tests under {}: {err}",
                root.display()
            )
        })
    })
}

fn test_dir_name(pid: u32, suffix: u32) -> String {
    format!("{TEST_DIR_PREFIX}{pid}-{suffix:08x}")
}

/// The pid in a test directory's name, for exactly `chan-test-<digits>-<8
/// lowercase hex>`; anything else is not ours.
fn test_dir_pid(name: &OsStr) -> Option<u32> {
    let rest = name.to_str()?.strip_prefix(TEST_DIR_PREFIX)?;
    let (pid, suffix) = rest.split_once('-')?;
    let digits = !pid.is_empty() && pid.bytes().all(|b| b.is_ascii_digit());
    let hex = suffix.len() == 8
        && suffix
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    if !digits || !hex {
        return None;
    }
    pid.parse().ok().filter(|&pid| pid != 0)
}

/// Only `ESRCH` proves a pid dead. `EPERM` is another user's live process, and
/// a pid that does not fit the platform's pid type is not ours to judge.
fn pid_is_dead(pid: u32) -> bool {
    let Some(pid) = i32::try_from(pid)
        .ok()
        .and_then(rustix::process::Pid::from_raw)
    else {
        return false;
    };
    matches!(
        rustix::process::test_kill_process(pid),
        Err(err) if err == rustix::io::Errno::SRCH
    )
}

/// Remove the test directories under `root` whose pid is dead. Only a real
/// directory owned by the effective user goes, and never this process's own;
/// `remove_dir_all` does not follow symbolic links. A directory that cannot
/// be removed stays: a leak is harmless, a wrong removal is not.
fn sweep_at(root: &Path, own_pid: u32, is_dead: impl Fn(u32) -> bool) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let Some(pid) = test_dir_pid(&entry.file_name()) else {
            continue;
        };
        if pid == own_pid {
            continue;
        }
        let path = entry.path();
        let Ok(metadata) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if !metadata.file_type().is_dir() || metadata.uid() != effective_uid() {
            continue;
        }
        if is_dead(pid) {
            let _ = std::fs::remove_dir_all(&path);
        }
    }
}

/// Create a fresh owner-only directory under `root`. A name that already
/// exists is never adopted: another suffix is tried instead.
fn create_test_dir_at(root: &Path) -> io::Result<PathBuf> {
    let pid = std::process::id();
    for _ in 0..16 {
        let dir = root.join(test_dir_name(pid, random_u32()));
        match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(io::Error::new(
                    err.kind(),
                    format!("creating {}: {err}", dir.display()),
                ))
            }
        }
        // The creation mode is masked by the umask; the directory must be
        // exactly 0700 to validate.
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
        validate_control_socket_dir(&dir)?;
        return Ok(dir);
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        format!(
            "no free {TEST_DIR_PREFIX}{pid}-* name under {}",
            root.display()
        ),
    ))
}

/// A per-process random value from the standard library's randomly keyed
/// hasher; exclusivity comes from the directory creation, not from this.
fn random_u32() -> u32 {
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or_default();
    hasher.write_u128(nanos);
    hasher.finish() as u32
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    /// A private directory under the system temp dir, removed on drop.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "chan-shell-rt-{}-{tag}-{:08x}",
                std::process::id(),
                random_u32()
            ));
            std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
            Self(dir)
        }

        fn private_dir(&self, name: &str) -> PathBuf {
            let dir = self.0.join(name);
            std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
            dir
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_valid_runtime_dir_is_where_sockets_bind() {
        let scratch = Scratch::new("bind-xdg");
        let xdg = scratch.private_dir("run");
        let mut seen = Vec::new();
        let dir = control_socket_dir_at(Some(&xdg), &scratch.0, |err| seen.push(err.to_string()));
        assert_eq!(dir, xdg);
        assert!(seen.is_empty(), "{seen:?}");
        assert!(!control_socket_fallback_dir_at(&scratch.0).exists());
    }

    #[test]
    fn an_unsafe_runtime_dir_binds_in_the_created_fallback() {
        let scratch = Scratch::new("bind-unsafe");
        let xdg = scratch.private_dir("run");
        std::fs::set_permissions(&xdg, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut seen = Vec::new();
        let dir = control_socket_dir_at(Some(&xdg), &scratch.0, |err| seen.push(err.to_string()));
        let fallback = control_socket_fallback_dir_at(&scratch.0);
        assert_eq!(dir, fallback);
        assert_eq!(seen.len(), 1, "{seen:?}");
        assert!(seen[0].contains("expected 0700"), "{seen:?}");
        assert!(
            seen[0].contains(&fallback.display().to_string()),
            "{seen:?}"
        );
        validate_control_socket_dir(&fallback).unwrap();
    }

    #[test]
    fn no_runtime_dir_binds_in_the_created_fallback() {
        let scratch = Scratch::new("bind-none");
        let mut seen = Vec::new();
        let dir = control_socket_dir_at(None, &scratch.0, |err| seen.push(err.to_string()));
        assert!(seen.is_empty(), "{seen:?}");
        assert_eq!(dir, control_socket_fallback_dir_at(&scratch.0));
        validate_control_socket_dir(&dir).unwrap();
    }

    #[test]
    fn an_unsafe_fallback_is_reported_and_still_returned() {
        let scratch = Scratch::new("bind-bad-fallback");
        let fallback = control_socket_fallback_dir_at(&scratch.0);
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&fallback)
            .unwrap();
        std::fs::set_permissions(&fallback, std::fs::Permissions::from_mode(0o777)).unwrap();
        let mut seen = Vec::new();
        let dir = control_socket_dir_at(None, &scratch.0, |err| seen.push(err.to_string()));
        assert_eq!(dir, fallback);
        assert_eq!(seen.len(), 1, "{seen:?}");
    }

    #[test]
    fn a_valid_runtime_dir_is_searched_alone() {
        let scratch = Scratch::new("search-xdg");
        let xdg = scratch.private_dir("run");
        let fallback = control_socket_fallback_dir_at(&scratch.0);
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&fallback)
            .unwrap();
        std::fs::set_permissions(&fallback, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut seen = Vec::new();
        let dirs =
            control_socket_search_dirs_at(Some(&xdg), &scratch.0, |err| seen.push(err.to_string()));
        assert_eq!(dirs, vec![xdg]);
        assert!(seen.is_empty(), "{seen:?}");
    }

    #[test]
    fn an_unsafe_runtime_dir_is_reported_and_the_fallback_searched() {
        let scratch = Scratch::new("search-unsafe");
        let xdg = scratch.private_dir("run");
        std::fs::set_permissions(&xdg, std::fs::Permissions::from_mode(0o777)).unwrap();
        let fallback = scratch.private_dir(&format!("chan-control-{}", effective_uid()));
        let mut seen = Vec::new();
        let dirs =
            control_socket_search_dirs_at(Some(&xdg), &scratch.0, |err| seen.push(err.to_string()));
        assert_eq!(dirs, vec![fallback]);
        assert_eq!(seen.len(), 1, "{seen:?}");
    }

    #[test]
    fn a_missing_fallback_is_skipped_silently_and_never_created() {
        let scratch = Scratch::new("search-missing");
        let mut seen = Vec::new();
        let dirs =
            control_socket_search_dirs_at(None, &scratch.0, |err| seen.push(err.to_string()));
        assert!(dirs.is_empty());
        assert!(seen.is_empty(), "{seen:?}");
        assert!(!control_socket_fallback_dir_at(&scratch.0).exists());
    }

    #[test]
    fn an_empty_runtime_dir_is_unset() {
        assert_eq!(xdg_from(None), None);
        assert_eq!(xdg_from(Some(OsString::new())), None);
        assert_eq!(
            xdg_from(Some(OsString::from("/run/user/1000"))),
            Some(PathBuf::from("/run/user/1000"))
        );
    }

    #[test]
    fn test_dir_names_parse_strictly() {
        assert_eq!(
            test_dir_pid(OsStr::new("chan-test-4242-0a1b2c3d")),
            Some(4242)
        );
        assert_eq!(
            test_dir_pid(OsStr::new(&test_dir_name(u32::MAX, u32::MAX))),
            Some(u32::MAX)
        );
        for name in [
            "chan-test-4242-0A1B2C3D",
            "chan-test-4242-0a1b2c3",
            "chan-test-4242-0a1b2c3d4",
            "chan-test-4242-0a1b2c3g",
            "chan-test--0a1b2c3d",
            "chan-test-0-0a1b2c3d",
            "chan-test-+42-0a1b2c3d",
            "chan-test-99999999999-0a1b2c3d",
            "chan-test-mcp.sock",
            "chan-test.sock",
            "chan-test-4242",
            "chan-control-4242-0a1b2c3d",
        ] {
            assert_eq!(test_dir_pid(OsStr::new(name)), None, "{name}");
        }
    }

    #[test]
    fn the_longest_socket_path_in_a_test_dir_fits_sun_path() {
        // macOS caps sun_path at 104 bytes including the terminating NUL;
        // Linux allows 108. The names are the longest chan binds in a runtime
        // directory, at the widest pid and suffix.
        let dir = Path::new(SHORT_ROOT).join(test_dir_name(u32::MAX, u32::MAX));
        for name in [
            format!("chan-control-{}-ffffffff.sock", u32::MAX),
            format!("chan-mcp-{}-ffffffff.sock", u32::MAX),
            format!("chan-control-s{:016x}.sock", u64::MAX),
            format!("chan-devserver/{:016x}.sock", u64::MAX),
            "chan-desktop.sock".to_owned(),
        ] {
            let path = dir.join(&name);
            let bytes = path.as_os_str().len() + 1;
            assert!(bytes <= 104, "{} is {bytes} bytes", path.display());
        }
    }

    #[test]
    fn a_created_test_dir_is_private_and_never_adopted() {
        let scratch = Scratch::new("create");
        let first = create_test_dir_at(&scratch.0).unwrap();
        let second = create_test_dir_at(&scratch.0).unwrap();
        assert_ne!(first, second);
        for dir in [&first, &second] {
            validate_control_socket_dir(dir).unwrap();
            assert_eq!(
                test_dir_pid(dir.file_name().unwrap()),
                Some(std::process::id())
            );
        }
    }

    #[test]
    fn the_sweep_removes_only_dead_owned_test_dirs() {
        let scratch = Scratch::new("sweep");
        let own = std::process::id();
        let dead = scratch.private_dir("chan-test-11-0000000a");
        std::fs::write(dead.join("chan-control-11-00000001.sock"), b"").unwrap();
        let own_dir = scratch.private_dir(&format!("chan-test-{own}-0000000b"));
        let live = scratch.private_dir("chan-test-1-0000000c");
        let target = scratch.private_dir("target");
        let link = scratch.0.join("chan-test-12-0000000d");
        symlink(&target, &link).unwrap();
        let file = scratch.0.join("chan-test-13-0000000e");
        std::fs::write(&file, b"").unwrap();
        let foreign = scratch.private_dir("chan-test-14-notours");

        sweep_at(&scratch.0, own, |pid| pid != 1);

        assert!(!dead.exists(), "a dead pid's directory stays");
        for kept in [&own_dir, &live, &target, &foreign] {
            assert!(kept.is_dir(), "{} was removed", kept.display());
        }
        assert!(std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        assert!(file.is_file());
    }

    #[test]
    fn the_test_override_is_private_and_wins_everywhere() {
        let dir = isolate_runtime_dir_for_tests();
        assert_eq!(dir.parent(), Some(Path::new(SHORT_ROOT)));
        assert_eq!(
            test_dir_pid(dir.file_name().unwrap()),
            Some(std::process::id())
        );
        validate_control_socket_dir(dir).unwrap();
        assert_eq!(
            isolate_runtime_dir_for_tests(),
            dir,
            "one directory per process"
        );
        assert_eq!(runtime_dir().as_deref(), Some(dir));
        assert_eq!(control_socket_dir(|err| panic!("{err}")), dir);
        assert_eq!(
            control_socket_search_dirs(|err| panic!("{err}")),
            vec![dir.to_path_buf()]
        );
        let later = PathBuf::from("/nonexistent");
        assert_eq!(set_runtime_dir_override(later.clone()), Err(later));
    }

    #[test]
    fn only_esrch_counts_as_dead() {
        assert!(!pid_is_dead(std::process::id()));
        assert!(!pid_is_dead(1), "init is alive (EPERM or success)");
        assert!(
            !pid_is_dead(u32::MAX),
            "a pid that does not fit is not judged"
        );
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let pid = child.id();
        child.wait().unwrap();
        assert!(pid_is_dead(pid), "a reaped child's pid {pid} reads alive");
    }
}
