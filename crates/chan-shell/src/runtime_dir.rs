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

/// The marker a test directory holds locked for its process's whole life.
const LOCK_NAME: &str = ".lock";

/// The name a marker is created and locked under before it takes
/// [`LOCK_NAME`], so a `.lock` is never seen unlocked while its process lives.
const LOCK_STAGING_NAME: &str = ".lock.new";

static OVERRIDE: OnceLock<PathBuf> = OnceLock::new();

/// This process's own marker, open and exclusively locked. The kernel drops
/// the lock when the process ends, however it ends. A pid alone cannot say
/// that: a sweep in another PID namespace sharing `/tmp` reads a live pid as
/// dead.
static OWN_LOCK: OnceLock<std::fs::File> = OnceLock::new();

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
/// hex>`, created owner-only with its marker locked for the life of the
/// process, and return the override in effect (an earlier
/// [`set_runtime_dir_override`] keeps its own). Directories that earlier test
/// processes left behind are removed first once their pid is dead and their
/// marker is free. Only test code calls this; it panics when no directory can
/// be made.
#[doc(hidden)]
pub fn isolate_runtime_dir_for_tests() -> &'static Path {
    OVERRIDE.get_or_init(|| {
        let root = Path::new(SHORT_ROOT);
        sweep_at(root, std::process::id(), pid_is_dead);
        let (dir, lock) = create_test_dir_at(root, std::process::id()).unwrap_or_else(|err| {
            panic!(
                "cannot create a private runtime directory for tests under {}: {err}",
                root.display()
            )
        });
        let _ = OWN_LOCK.set(lock);
        dir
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

/// Remove the test directories under `root` that their process left behind:
/// a real directory owned by the effective user, never this process's own,
/// whose pid is dead and whose marker [`remove_if_abandoned`] can lock. A
/// directory that cannot be proven abandoned stays: a leak is harmless, a
/// wrong removal is not.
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
            let _ = remove_if_abandoned(&path);
        }
    }
}

/// Remove `dir` only while holding its marker's lock, which no live process
/// holds, whatever PID namespace it runs in. The directory is opened without
/// following a link, the marker is opened relative to that handle, without
/// following a link or blocking on a FIFO, and must be a regular file owned
/// by the effective user. A missing marker is a directory still being made,
/// or not ours, and stays. The path must still name the directory the checks
/// ran on when it is removed; `remove_dir_all` does not follow links inside.
fn remove_if_abandoned(dir: &Path) -> io::Result<()> {
    use rustix::fs::{FileType, Mode, OFlags};

    let dir_fd = rustix::fs::open(
        dir,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    let dir_stat = rustix::fs::fstat(&dir_fd)?;
    if dir_stat.st_uid != effective_uid() {
        return Ok(());
    }
    let Ok(lock_fd) = rustix::fs::openat(
        &dir_fd,
        LOCK_NAME,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    ) else {
        return Ok(());
    };
    let lock_stat = rustix::fs::fstat(&lock_fd)?;
    if FileType::from_raw_mode(lock_stat.st_mode) != FileType::RegularFile
        || lock_stat.st_uid != effective_uid()
    {
        return Ok(());
    }
    let lock = std::fs::File::from(lock_fd);
    if lock.try_lock().is_err() {
        return Ok(());
    }
    let now = rustix::fs::lstat(dir)?;
    if now.st_dev != dir_stat.st_dev || now.st_ino != dir_stat.st_ino {
        return Ok(());
    }
    std::fs::remove_dir_all(dir)?;
    drop(lock);
    Ok(())
}

/// Create a fresh owner-only directory for `pid` under `root`, with its marker
/// locked by the returned file. A name that already exists is never adopted:
/// another suffix is tried instead.
fn create_test_dir_at(root: &Path, pid: u32) -> io::Result<(PathBuf, std::fs::File)> {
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
        let lock = lock_marker_in(&dir)?;
        return Ok((dir, lock));
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        format!(
            "no free {TEST_DIR_PREFIX}{pid}-* name under {}",
            root.display()
        ),
    ))
}

/// Create `dir`'s marker and lock it before it takes its name, so a sweep finds
/// either no marker (an incomplete directory, which it skips) or a locked one.
fn lock_marker_in(dir: &Path) -> io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;

    let staging = dir.join(LOCK_STAGING_NAME);
    let lock = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&staging)?;
    lock.try_lock().map_err(io::Error::from)?;
    std::fs::rename(&staging, dir.join(LOCK_NAME))?;
    Ok(lock)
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
        let (first, _first_lock) = create_test_dir_at(&scratch.0, 21).unwrap();
        let (second, _second_lock) = create_test_dir_at(&scratch.0, 21).unwrap();
        assert_ne!(first, second);
        for dir in [&first, &second] {
            validate_control_socket_dir(dir).unwrap();
            assert_eq!(test_dir_pid(dir.file_name().unwrap()), Some(21));
            assert!(
                dir.join(LOCK_NAME).is_file(),
                "{} has no marker",
                dir.display()
            );
            assert!(!dir.join(LOCK_STAGING_NAME).exists());
        }
    }

    #[test]
    fn the_sweep_removes_only_dead_owned_test_dirs() {
        // A synthetic own pid, so the case holds whatever pid the test runs as.
        let scratch = Scratch::new("sweep");
        let own = 99;
        let dead = scratch.private_dir("chan-test-11-0000000a");
        free_marker(&dead);
        std::fs::write(dead.join("chan-control-11-00000001.sock"), b"").unwrap();
        let own_dir = scratch.private_dir("chan-test-99-0000000b");
        free_marker(&own_dir);
        let live = scratch.private_dir("chan-test-1-0000000c");
        free_marker(&live);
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

    /// An unlocked marker, as a process that ended leaves it.
    fn free_marker(dir: &Path) {
        use std::os::unix::fs::OpenOptionsExt;

        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(dir.join(LOCK_NAME))
            .unwrap();
    }

    #[test]
    fn a_dead_pid_whose_marker_is_locked_is_kept_until_it_is_free() {
        // A live process in another PID namespace reads as dead here; its
        // lock is what keeps its directory.
        let scratch = Scratch::new("held");
        let (dir, lock) = create_test_dir_at(&scratch.0, 21).unwrap();
        sweep_at(&scratch.0, 99, |_| true);
        assert!(dir.is_dir(), "a locked directory was removed");
        drop(lock);
        // A child another test spawns at this moment holds a copy of the
        // marker's descriptor, and the lock with it, until it execs, so the
        // release can take a moment to show.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        sweep_at(&scratch.0, 99, |_| true);
        while dir.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
            sweep_at(&scratch.0, 99, |_| true);
        }
        assert!(!dir.exists(), "an abandoned directory stays");
    }

    #[test]
    fn a_missing_or_unusable_marker_keeps_the_directory() {
        let scratch = Scratch::new("marker");
        let none = scratch.private_dir("chan-test-21-0000000a");
        let staged = scratch.private_dir("chan-test-22-0000000b");
        std::fs::write(staged.join(LOCK_STAGING_NAME), b"").unwrap();
        let linked = scratch.private_dir("chan-test-23-0000000c");
        let elsewhere = scratch.0.join("free-marker");
        std::fs::write(&elsewhere, b"").unwrap();
        symlink(&elsewhere, linked.join(LOCK_NAME)).unwrap();
        let directory = scratch.private_dir("chan-test-24-0000000d");
        std::fs::create_dir(directory.join(LOCK_NAME)).unwrap();
        let fifo = scratch.private_dir("chan-test-25-0000000e");
        let made = std::process::Command::new("mkfifo")
            .arg(fifo.join(LOCK_NAME))
            .status()
            .unwrap();
        assert!(made.success());

        sweep_at(&scratch.0, 99, |_| true);

        for kept in [&none, &staged, &linked, &directory, &fifo] {
            assert!(kept.is_dir(), "{} was removed", kept.display());
        }
    }

    /// Set in the child of the cross-process case: the root to hold a test
    /// directory under until stdin closes.
    const HOLD_ROOT: &str = "CHAN_SHELL_TEST_HOLD_ROOT";

    /// A child process killed and reaped when the case ends early, so a
    /// failing assertion fails the case instead of leaving the child blocked.
    struct Reaped(std::process::Child);

    impl Drop for Reaped {
        fn drop(&mut self) {
            if let Ok(None) = self.0.try_wait() {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
    }

    #[test]
    fn a_directory_another_process_holds_is_kept_until_it_exits() {
        use std::io::{BufRead, Write};

        if let Some(root) = std::env::var_os(HOLD_ROOT) {
            let (dir, _lock) = create_test_dir_at(Path::new(&root), 31).unwrap();
            let mut out = std::io::stdout().lock();
            // On a line of its own: libtest has already written the case's
            // name without a newline.
            writeln!(out, "\nHELD {}", dir.display()).unwrap();
            out.flush().unwrap();
            drop(out);
            let mut line = String::new();
            let _ = std::io::stdin().read_line(&mut line);
            return;
        }
        let scratch = Scratch::new("cross");
        let mut child = Reaped(
            std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "runtime_dir::tests::a_directory_another_process_holds_is_kept_until_it_exits",
                    "--nocapture",
                    "--test-threads=1",
                ])
                .env(HOLD_ROOT, &scratch.0)
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let stdout = child.0.stdout.take().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        // Read to the end: a closed pipe would fail the child's own report
        // and its exit status.
        std::thread::spawn(move || {
            for line in std::io::BufReader::new(stdout).lines() {
                let Ok(line) = line else { return };
                if let Some(path) = line.strip_prefix("HELD ") {
                    let _ = tx.send(PathBuf::from(path));
                }
            }
        });
        let held = rx
            .recv_timeout(std::time::Duration::from_secs(60))
            .expect("the child named the directory it holds");

        sweep_at(&scratch.0, 99, |_| true);
        assert!(
            held.is_dir(),
            "a directory its live process holds was removed"
        );

        drop(child.0.stdin.take());
        assert!(child.0.wait().unwrap().success());
        sweep_at(&scratch.0, 99, |_| true);
        assert!(
            !held.exists(),
            "the directory stays after its process exited"
        );
    }

    #[test]
    fn the_test_override_is_private_and_wins_everywhere() {
        let dir = isolate_runtime_dir_for_tests();
        assert!(dir.join(LOCK_NAME).is_file());
        // A sweep that reads this pid as dead, as one in another PID namespace
        // does, keeps the directory: its marker is locked. Every other pid
        // reads alive, so no other directory under /tmp is touched.
        let own = std::process::id();
        sweep_at(Path::new(SHORT_ROOT), u32::MAX, |pid| pid == own);
        assert!(dir.is_dir(), "a sweep removed this process's own directory");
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
