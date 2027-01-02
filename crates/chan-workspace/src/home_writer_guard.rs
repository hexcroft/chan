//! Cross-process compatibility gate for writes to the chan home.
//!
//! Compatible writers share the outer lock. A format upgrade requires
//! exclusive ownership, including while it publishes the durable minimum
//! writer version. The lock anchor is never replaced or unlinked.

use std::io::{self, Read};
use std::path::{Path, PathBuf};

use crate::lock::{is_contended, regular_file, FileLock};

/// Highest chan-home writer format understood by this binary.
pub const SUPPORTED_WRITER_VERSION: u32 = 1;

const MARKER_LIMIT: u64 = 4096;

/// Why a process cannot safely write the chan home.
#[derive(Debug, thiserror::Error)]
pub enum HomeWriterGuardError {
    /// An exclusive owner prevents shared access.
    #[error("exclusive writer holds {}. Stop the newer devserver or upgrade chan and Chan Desktop", path.display())]
    Contended { path: PathBuf },
    /// The persistent minimum is newer than this binary.
    #[error("{} requires writer format v{required}, this binary supports up to v{supported}. Upgrade chan and Chan Desktop or restore the entire home offline to downgrade", path.display())]
    NewerVersion {
        path: PathBuf,
        required: u32,
        supported: u32,
    },
    /// An existing marker cannot be interpreted safely.
    #[error("cannot read writer version at {}: {detail}. Refusing to write to avoid corrupting the chan home", path.display())]
    MarkerUnreadable { path: PathBuf, detail: String },
    /// The directory or lock anchor could not be used.
    #[error("cannot lock the chan home at {}: {source}", path.display())]
    Io { path: PathBuf, source: io::Error },
}

use HomeWriterGuardError as Error;

fn lock_error(path: PathBuf, source: io::Error) -> Error {
    if is_contended(&source) {
        Error::Contended { path }
    } else {
        Error::Io { path, source }
    }
}

/// Shared permission to write one chan home. Acquire before opening any
/// writable stores and hold until all inner locks and writers are gone.
#[must_use = "dropping the guard releases the shared writer lock"]
pub struct HomeWriterGuard {
    home: PathBuf,
    _lock: FileLock,
}

impl HomeWriterGuard {
    /// Guard the configured chan home.
    pub fn acquire_shared() -> Result<Self, Error> {
        Self::acquire_shared_in(&crate::paths::config_dir())
    }

    /// Guard an explicit home without consulting the process environment.
    /// Only the directory and lock anchor are created, never the marker.
    pub fn acquire_shared_in(chan_home: &Path) -> Result<Self, Error> {
        let dir = chan_home.join("devserver");
        std::fs::create_dir_all(&dir).map_err(|source| Error::Io {
            path: dir.clone(),
            source,
        })?;
        let path = dir.join("instance.lock");
        let lock = regular_file(&path, true)
            .and_then(FileLock::try_shared)
            .map_err(|source| lock_error(path, source))?;
        check_marker(&dir)?;
        Ok(Self {
            home: chan_home.to_owned(),
            _lock: lock,
        })
    }

    /// The directory whose stores this guard protects.
    pub fn chan_home(&self) -> &Path {
        &self.home
    }

    /// Check compatibility without creating any directory or file. The
    /// result is a snapshot, not permission to open a writable store.
    pub fn probe_v1_compatible_readonly_in(chan_home: &Path) -> bool {
        Self::with_compatible_home_in(chan_home, || ()).is_some()
    }

    /// Run best-effort housekeeping for an otherwise read-only command.
    /// Keep any existing anchor locked through the operation so an upgrade
    /// cannot interleave with cleanup. On a legacy home without `instance.lock`,
    /// check `writer-version.json` without creating a lock anchor.
    pub fn with_compatible_home_in<T>(chan_home: &Path, f: impl FnOnce() -> T) -> Option<T> {
        Self::try_with_compatible_home_in(chan_home, f).ok()
    }

    /// Run an operation under an existing shared lock or return the reason
    /// for refusal. Without an anchor the marker check is only a snapshot,
    /// so opening writable stores still requires [`Self::acquire_shared_in`].
    pub fn try_with_compatible_home_in<T>(
        chan_home: &Path,
        f: impl FnOnce() -> T,
    ) -> Result<T, Error> {
        let _guard = Self::try_acquire_shared_existing_in(chan_home)?;
        Ok(f())
    }

    /// Hold an existing shared `devserver/instance.lock` (if present) and
    /// verify `writer-version.json` compatibility WITHOUT creating `devserver/`
    /// or `instance.lock`. Intended for async cleanup paths (such as
    /// read-only/absent-home `devserver stop`) that need to hold the shared
    /// lock across `.await` points without mutating an absent or incompatible
    /// home directory.
    pub fn try_acquire_shared_existing_in(chan_home: &Path) -> Result<ExistingHomeGuard, Error> {
        let dir = chan_home.join("devserver");
        let path = dir.join("instance.lock");
        let lock = match regular_file(&path, false) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            file => Some(
                file.and_then(FileLock::try_shared)
                    .map_err(|source| lock_error(path, source))?,
            ),
        };
        check_marker(&dir)?;
        Ok(ExistingHomeGuard { _lock: lock })
    }
}

/// Non-creating shared guard returned by
/// [`HomeWriterGuard::try_acquire_shared_existing_in`].
pub struct ExistingHomeGuard {
    _lock: Option<FileLock>,
}

fn check_marker(dir: &Path) -> Result<(), Error> {
    let path = dir.join("writer-version.json");
    let unreadable = |detail| Error::MarkerUnreadable {
        path: path.clone(),
        detail,
    };
    let file = match regular_file(&path, false) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(unreadable(e.to_string())),
    };
    let mut bytes = Vec::new();
    file.take(MARKER_LIMIT + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| unreadable(e.to_string()))?;
    if bytes.len() as u64 > MARKER_LIMIT {
        return Err(unreadable(format!("marker exceeds {MARKER_LIMIT} bytes")));
    }

    // A derived struct also accepts a positional JSON array. Require the
    // object form and let serde reject duplicate or mistyped required keys.
    #[derive(serde::Deserialize)]
    struct Marker {
        schema: u32,
        min_writer_version: std::num::NonZeroU32,
    }
    let text = std::str::from_utf8(&bytes).map_err(|e| unreadable(e.to_string()))?;
    if !text.trim_start().starts_with('{') {
        return Err(unreadable("expected a JSON object".into()));
    }
    let marker: Marker = serde_json::from_str(text).map_err(|e| unreadable(e.to_string()))?;
    if marker.schema != 1 {
        return Err(unreadable(format!("unknown schema {}", marker.schema)));
    }
    let required = marker.min_writer_version.get();
    if required > SUPPORTED_WRITER_VERSION {
        return Err(Error::NewerVersion {
            path,
            required,
            supported: SUPPORTED_WRITER_VERSION,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::{BufRead, BufReader, Write};
    use std::process::{Child, Command, Stdio};

    const V1: &str = r#"{"schema":1,"min_writer_version":1,"extra":"ok"}"#;
    const V2: &str = r#"{"schema":1,"min_writer_version":2,"written_by":"0.142.0"}"#;

    fn exclusive(home: &Path) -> io::Result<FileLock> {
        FileLock::try_exclusive(regular_file(&home.join("devserver/instance.lock"), false)?)
    }

    #[test]
    #[ignore = "run in a child with a private chan home and a piped stdin"]
    fn lock_child() {
        let home = crate::paths::config_dir();
        let mode = std::env::var("CHAN_TEST_LOCK_MODE").unwrap();
        let _shared;
        let _exclusive;
        match mode.as_str() {
            "shared" => _shared = HomeWriterGuard::acquire_shared().unwrap(),
            "exclusive" => _exclusive = exclusive(&home).unwrap(),
            "contended" => assert!(exclusive(&home).is_err_and(|e| is_contended(&e))),
            "idle" => {}
            _ => panic!("unexpected mode"),
        }
        println!("\nready");
        io::stdout().flush().unwrap();
        io::stdin().read_exact(&mut [0]).unwrap_err();
    }

    fn child(home: &Path, mode: &str) -> Child {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "--nocapture",
                "home_writer_guard::tests::lock_child",
            ])
            .env("CHAN_HOME", home)
            .env("CHAN_TEST_LOCK_MODE", mode)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut reader = BufReader::new(child.stdout.as_mut().unwrap());
        let mut line = String::new();
        while line.trim() != "ready" {
            line.clear();
            assert_ne!(
                reader.read_line(&mut line).unwrap(),
                0,
                "child failed: {mode}"
            );
        }
        child
    }

    #[test]
    fn shared_locks_coexist_and_exclusive_ownership_blocks() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let dir = home.join("devserver");
        let anchor = dir.join("instance.lock");
        let marker = dir.join("writer-version.json");
        assert!(HomeWriterGuard::probe_v1_compatible_readonly_in(home));
        assert!(!dir.exists());
        for version in [None, Some(V1)] {
            if let Some(body) = version {
                fs::write(&marker, body).unwrap();
            }
            let first = HomeWriterGuard::acquire_shared_in(home).unwrap();
            let second = HomeWriterGuard::acquire_shared_in(home).unwrap();
            assert!(HomeWriterGuard::probe_v1_compatible_readonly_in(home));
            assert!(child(home, "shared").wait().unwrap().success());
            drop(first);
            assert!(child(home, "contended").wait().unwrap().success());
            drop(second);
            assert!(anchor.is_file());
            HomeWriterGuard::try_with_compatible_home_in(home, || {
                assert!(exclusive(home).is_err_and(|e| is_contended(&e)));
            })
            .unwrap();
            let mut owner = child(home, "exclusive");
            assert!(matches!(
                HomeWriterGuard::acquire_shared_in(home),
                Err(Error::Contended { .. })
            ));
            assert!(matches!(
                HomeWriterGuard::try_with_compatible_home_in(home, || panic!("exclusive owner")),
                Err(Error::Contended { .. })
            ));
            assert!(!HomeWriterGuard::probe_v1_compatible_readonly_in(home));
            assert!(anchor.is_file());
            assert!(owner.wait().unwrap().success());
            assert!(exclusive(home).is_ok());
            assert_eq!(marker.exists(), version.is_some());
        }
    }

    #[test]
    fn lock_does_not_survive_exec() {
        let tmp = tempfile::tempdir().unwrap();
        let guard = HomeWriterGuard::acquire_shared_in(tmp.path()).unwrap();
        #[cfg(unix)]
        {
            use rustix::io::{fcntl_getfd, FdFlags};
            assert!(fcntl_getfd(guard._lock.file())
                .unwrap()
                .contains(FdFlags::CLOEXEC));
        }
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle;
            use windows_sys::Win32::Foundation::{GetHandleInformation, HANDLE_FLAG_INHERIT};
            let mut flags = 0;
            // SAFETY: the guard owns this handle and flags is writable.
            let ok =
                unsafe { GetHandleInformation(guard._lock.file().as_raw_handle(), &mut flags) };
            assert_ne!(ok, 0);
            assert_eq!(flags & HANDLE_FLAG_INHERIT, 0);
        }
        let mut idle = child(tmp.path(), "idle");
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;

            // FileLock::drop explicitly unlocks even a copy inherited by
            // the child. Close only the parent's descriptor to test exec.
            let fd = guard._lock.file().as_raw_fd();
            std::mem::forget(guard._lock);
            // SAFETY: the forgotten lock owned fd and cannot close it again.
            unsafe { rustix::io::close(fd) };
        }
        #[cfg(not(unix))]
        drop(guard);
        let acquired = exclusive(tmp.path());
        assert!(idle.try_wait().unwrap().is_none());
        assert!(idle.wait().unwrap().success());
        acquired.expect("idle child kept the writer lock across exec");
    }

    #[test]
    fn marker_is_bounded_strict_and_never_rewritten() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let dir = home.join("devserver");
        fs::create_dir(&dir).unwrap();
        let path = dir.join("writer-version.json");
        fs::write(&path, V2).unwrap();
        assert!(matches!(
            HomeWriterGuard::try_with_compatible_home_in(home, || panic!("future version")),
            Err(Error::NewerVersion { required: 2, .. })
        ));
        assert!(!HomeWriterGuard::probe_v1_compatible_readonly_in(home));
        assert!(!dir.join("instance.lock").exists());
        assert!(matches!(
            HomeWriterGuard::acquire_shared_in(home),
            Err(Error::NewerVersion {
                required: 2,
                supported: 1,
                ..
            })
        ));
        assert_eq!(fs::read_to_string(&path).unwrap(), V2);
        let reject = |bytes: &[u8]| {
            fs::write(&path, bytes).unwrap();
            assert!(
                matches!(
                    HomeWriterGuard::acquire_shared_in(home),
                    Err(Error::MarkerUnreadable { .. })
                ),
                "accepted {bytes:?}"
            );
            assert!(!HomeWriterGuard::probe_v1_compatible_readonly_in(home));
        };
        for invalid in [
            "",
            "{",
            "{}",
            "null",
            "[]",
            "[1,1]",
            "1",
            r#"{"schema":1}"#,
            r#"{"min_writer_version":1}"#,
            &format!("{V1}x"),
            &format!("{V1} {V1}"),
            r#"{"schema":1,"min_writer_version":2,"min_writer_version":1}"#,
        ] {
            reject(invalid.as_bytes());
        }
        for value in [
            "0",
            "-1",
            "1.0",
            "1.5",
            "1e0",
            r#""1""#,
            r#""2""#,
            "true",
            "null",
            "4294967296",
        ] {
            reject(format!(r#"{{"schema":{value},"min_writer_version":1}}"#).as_bytes());
            reject(format!(r#"{{"schema":1,"min_writer_version":{value}}}"#).as_bytes());
        }
        reject(br#"{"schema":2,"min_writer_version":1}"#);
        reject(b"{\"schema\":1,\"min_writer_version\":1,\"x\":\"\xff\"}");
        let full = format!("{V1:4096}");
        fs::write(&path, &full).unwrap();
        assert!(HomeWriterGuard::acquire_shared_in(home).is_ok());
        reject(format!("{full} ").as_bytes());
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn special_files_are_refused_at_both_names() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let dir = home.join("devserver");
        fs::create_dir(&dir).unwrap();
        let target = home.join("target");
        fs::write(&target, V1).unwrap();
        for name in ["instance.lock", "writer-version.json"] {
            let path = dir.join(name);
            let check = || {
                let error = HomeWriterGuard::acquire_shared_in(home)
                    .err()
                    .expect("special file accepted");
                if name == "instance.lock" {
                    assert!(matches!(error, Error::Io { .. }));
                } else {
                    assert!(matches!(error, Error::MarkerUnreadable { .. }));
                }
                assert!(!HomeWriterGuard::probe_v1_compatible_readonly_in(home));
            };
            fs::create_dir(&path).unwrap();
            check();
            fs::remove_dir(&path).unwrap();
            for dest in [&target, &dir.join("absent")] {
                #[cfg(unix)]
                std::os::unix::fs::symlink(dest, &path).unwrap();
                #[cfg(windows)]
                std::os::windows::fs::symlink_file(dest, &path)
                    .expect("the Windows test account needs file-symlink creation permission");
                assert!(fs::symlink_metadata(&path).unwrap().is_symlink());
                check();
                fs::remove_file(&path).unwrap();
            }
            #[cfg(unix)]
            {
                let status = std::process::Command::new("mkfifo")
                    .args(["-m", "600"])
                    .arg(&path)
                    .status()
                    .expect("mkfifo");
                assert!(status.success(), "mkfifo {}: {status}", path.display());
                check();
                fs::remove_file(&path).unwrap();
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_marker_fails_closed() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("devserver");
        fs::create_dir(&dir).unwrap();
        let path = dir.join("writer-version.json");
        fs::write(&path, V1).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
        // Privileged processes can still read a mode-zero file.
        if fs::File::open(&path).is_err() {
            assert!(matches!(
                HomeWriterGuard::acquire_shared_in(tmp.path()),
                Err(Error::MarkerUnreadable { .. })
            ));
            assert!(!HomeWriterGuard::probe_v1_compatible_readonly_in(
                tmp.path()
            ));
        }
    }

    #[test]
    fn try_acquire_shared_existing_in_never_creates_state_on_absent_or_incompatible_home() {
        let tmp = tempfile::tempdir().unwrap();

        // Absent home directory: succeeds without creating `devserver/` or `instance.lock`.
        let absent = tmp.path().join("absent-home");
        let guard = HomeWriterGuard::try_acquire_shared_existing_in(&absent)
            .expect("absent home should succeed without creating writer state");
        assert!(!absent.exists());
        assert!(!absent.join("devserver").exists());
        assert!(!absent.join("devserver/instance.lock").exists());
        drop(guard);

        // Incompatible marker without an existing lock file: fails closed and
        // creates no `instance.lock`.
        let newer = tmp.path().join("newer-home");
        fs::create_dir_all(newer.join("devserver")).unwrap();
        fs::write(
            newer.join("devserver/writer-version.json"),
            r#"{"schema":1,"min_writer_version":99}"#,
        )
        .unwrap();
        let err = HomeWriterGuard::try_acquire_shared_existing_in(&newer)
            .err()
            .expect("newer marker must be refused");
        assert!(matches!(err, Error::NewerVersion { required: 99, .. }));
        assert!(
            !newer.join("devserver/instance.lock").exists(),
            "non-creating shared guard must not create instance.lock on incompatible home"
        );

        // Existing compatible home: holds the existing shared lock.
        let compat = tmp.path().join("compat-home");
        let initial = HomeWriterGuard::acquire_shared_in(&compat).unwrap();
        drop(initial);
        assert!(compat.join("devserver/instance.lock").exists());
        let shared = HomeWriterGuard::try_acquire_shared_existing_in(&compat)
            .expect("compatible home with existing lock should acquire shared");
        let lock_file = regular_file(&compat.join("devserver/instance.lock"), false).unwrap();
        assert!(
            FileLock::try_exclusive(lock_file).is_err(),
            "shared existing guard must block exclusive writer lock"
        );
        drop(shared);
    }
}
