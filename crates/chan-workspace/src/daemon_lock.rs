//! Single-instance daemon lock + pidfile: the cross-OS supervisor primitive
//! behind the `chan devserver` `--service=chan` backend.
//!
//! A sibling of [`WorkspaceLock`](crate::lock::WorkspaceLock): the SAME fs4
//! advisory flock + [`process_alive`] stale-takeover,
//! but its on-disk record carries the daemon's bound address + start time + a
//! pid-reuse guard instead of the frozen workspace `LockRecord`. The lock anchor
//! (`daemon.lock`) and the record (`daemon.json`) are separate files: the flock
//! establishes contention, while the record lets `--status` / `--stop` read
//! the claimed holder's pid and address without taking the lock.
//!
//! A foreground `--service=chan` invocation calls [`DaemonLock::acquire`]:
//! winning the flock means "I am the daemon" (serve in this process, hold the
//! guard for its life); losing to a LIVE holder yields its [`DaemonRecord`] so
//! the caller re-attaches as a watchdog or reports a bind/port mismatch. A
//! provably-dead holder is stolen, mirroring the writer lock; `--force` (the
//! `force` argument) also breaks an ambiguous or wedged holder.
//!
//! The flock is held through the crate's lock guard, so every release is an
//! explicit unlock, the one after a record that could not be written
//! included: a descriptor a child inherited cannot keep the daemon lock held
//! until it execs. A lock found held with no record to read, which is what
//! [`daemon_lock_held`]'s moment and a daemon between its lock and its
//! pidfile look like, is tried again within the writer lock's bound before
//! it is refused.
//!
//! A lock probe establishes contention, not owner identity. Linux corroboration
//! reads the pid that took the flock from `/proc/locks`, using the kernel's key
//! from a momentary OFD read lock in the prober's own fdinfo. A taker outside
//! the reader's pid namespace has no visible row, so that reading falls back to
//! contention plus process identity. A reader in an ancestor pid namespace sees
//! the taker under its own number, which differs from the recorded one, so such
//! a record reads as not live. In the init namespace a row can retain an exited
//! taker's number through an inherited description, which a reused pid can
//! match. Close-on-exec and explicit unlock limit that inheritance to
//! fork-to-exec. Neither separate reads nor later signalling are atomic.

use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::error::{ChanError, Result};
use crate::lock::{
    is_contended, open_lock_file, pause_for_unrecorded_hold, process_alive, FileLock,
    ProcessLiveness, UNRECORDED_HOLD_BOUND,
};

#[cfg(target_os = "linux")]
mod linux;

/// Identity written into the daemon pidfile by the process that wins the lock.
///
/// Distinct from the frozen workspace `LockRecord`: it carries the bound address
/// (so a reattaching caller can detect a bind/port mismatch) and a pid-reuse
/// `creation_time` guard, and it lives in its own `daemon.json` rather than in
/// the lockfile body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonRecord {
    /// OS pid of the daemon.
    pub pid: u32,
    /// OS process creation time, the pid-reuse guard. Mandatory on Windows (its
    /// liveness probe `OpenProcess`/`GetExitCodeProcess` reads a REUSED pid as
    /// alive); `0` on Unix, where process identity alone checks liveness and
    /// [`corroborate_daemon_record`] also probes the lock.
    pub creation_time: u64,
    /// The address the daemon bound (`ip:port`), as a string for stable JSON.
    pub addr: String,
    /// RFC3339 time the daemon acquired the lock (the `--status` uptime source
    /// and the "running since" diagnostic).
    pub started_at: String,
}

/// Outcome of [`DaemonLock::acquire`].
pub enum DaemonAcquire {
    /// We won the lock: this process IS the daemon. Hold the guard for the
    /// process lifetime; dropping it releases the flock and removes the pidfile.
    Daemon(DaemonLock),
    /// A LIVE daemon already holds the lock; here is its pidfile record. The
    /// caller re-attaches as a watchdog or reports a bind/port mismatch.
    Running(DaemonRecord),
}

/// Held while this process is the `--service=chan` daemon. Drop removes the
/// pidfile and then unlocks the flock (a clean exit), so a later acquire fast-paths
/// instead of stealing a stale record. A `kill -9` skips Drop; the next acquire
/// then steals the dead record.
pub struct DaemonLock {
    /// Holds the flock. It drops after this guard's own drop has removed the
    /// pidfile, and its drop unlocks.
    _lock: FileLock,
    record_path: PathBuf,
}

impl DaemonLock {
    /// Acquire the daemon lock at `lock_path`, stamping `addr` + this pid into
    /// `record_path`.
    ///
    /// Fast path: the flock is free -> take it, (over)write the record, return
    /// [`DaemonAcquire::Daemon`].
    ///
    /// Contended: the flock is held. A holder whose record is alive (and, on
    /// Windows, whose creation time still matches) is returned as
    /// [`DaemonAcquire::Running`] -- the caller watchdogs it or reports a
    /// mismatch. A provably-dead holder is stolen. A held lock with no readable
    /// record (a daemon mid-startup that has not written its pidfile, the
    /// moment of a [`daemon_lock_held`] probe, or a torn write) is tried again
    /// every few milliseconds for at most the writer lock's bound, and one that
    /// outlasts it is refused with [`ChanError::WorkspaceLocked`] rather than
    /// stolen, so a healthy starting daemon is never killed; retry, or pass
    /// `force`. The wait is a thread sleep.
    /// `force` steals from ANY holder (ambiguous, mid-startup, or live) -- the
    /// `--force` take-over.
    pub fn acquire(
        lock_path: &Path,
        record_path: &Path,
        addr: &str,
        force: bool,
    ) -> Result<DaemonAcquire> {
        if let Some(parent) = lock_path.parent() {
            std::fs::create_dir_all(parent).map_err(ChanError::from)?;
        }
        let deadline = Instant::now() + UNRECORDED_HOLD_BOUND;
        loop {
            let file = open_lock_file(lock_path)?;
            match FileLock::try_exclusive(file) {
                Ok(lock) => return Self::publish(lock, record_path, addr),
                Err(e) if is_contended(&e) => {
                    let record = read_daemon_record(record_path);
                    if !force && record.is_none() && Self::wait_out_unrecorded_hold(deadline) {
                        continue;
                    }
                    return Self::contended(lock_path, record_path, addr, force, record);
                }
                Err(e) => return Err(ChanError::from(e)),
            }
        }
    }

    /// Write the record under a lock just taken and hand out the guard. A
    /// write that fails drops the lock's guard, which unlocks.
    fn publish(lock: FileLock, record_path: &Path, addr: &str) -> Result<DaemonAcquire> {
        #[cfg(all(test, unix))]
        crate::lock::capture_lock_duplicate(lock.file());
        write_record(record_path, addr)?;
        Ok(DaemonAcquire::Daemon(DaemonLock {
            _lock: lock,
            record_path: record_path.to_path_buf(),
        }))
    }

    /// One wait for a lock found held with no record to read: `false` once
    /// the acquire's deadline has passed.
    fn wait_out_unrecorded_hold(deadline: Instant) -> bool {
        #[cfg(test)]
        if let Some(hook) = UNRECORDED_HOLD_SEAM.with(|seam| seam.borrow_mut().take()) {
            hook();
        }
        pause_for_unrecorded_hold(deadline)
    }

    /// The flock is held and `record` is what the acquire read beside it.
    /// Decide: hand back a live holder, steal a dead one, refuse an
    /// unreadable one (unless `force`).
    fn contended(
        lock_path: &Path,
        record_path: &Path,
        addr: &str,
        force: bool,
        record: Option<DaemonRecord>,
    ) -> Result<DaemonAcquire> {
        if !force {
            match &record {
                Some(r) if is_record_live(r) => return Ok(DaemonAcquire::Running(r.clone())),
                // A lock still held with no parseable record once the
                // acquire's bound has passed: a daemon wedged before its
                // pidfile, or a torn write. Refuse rather than steal from a
                // possibly-healthy starting daemon.
                None => return Err(ChanError::WorkspaceLocked),
                // A dead/stale record behind a still-held lock (a leaked fd):
                // fall through and steal.
                Some(_) => {}
            }
        }
        // Steal: holder provably dead, or `force` overrides. Unlink to orphan any
        // leaked fd's inode, recreate, relock the fresh inode.
        let _ = std::fs::remove_file(lock_path);
        let file = open_lock_file(lock_path)?;
        match FileLock::try_exclusive(file) {
            Ok(lock) => Self::publish(lock, record_path, addr),
            // Lost the race to break the stale lock: a concurrent contender took
            // it. Report it if it is now a live holder, else surface contention.
            Err(e) if is_contended(&e) => match read_daemon_record(record_path) {
                Some(r) if is_record_live(&r) => Ok(DaemonAcquire::Running(r)),
                _ => Err(ChanError::WorkspaceLocked),
            },
            Err(e) => Err(ChanError::from(e)),
        }
    }
}

// Test-only hook run between `DaemonLock::drop`'s two release steps, where a
// contender in another process could act.
#[cfg(test)]
thread_local! {
    static RELEASE_SEAM: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

// Test-only hook run once where an acquire first waits for the daemon lock
// held with no record to read.
#[cfg(test)]
thread_local! {
    static UNRECORDED_HOLD_SEAM: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

impl Drop for DaemonLock {
    fn drop(&mut self) {
        // Clean exit: drop the pidfile so the next acquire fast-paths, and do
        // it while the lock is still held. Released first, a contender could
        // take the lock and write its own record before this removal, which
        // would then delete the new daemon's record. The lock anchor file is
        // left in place (an empty flock target the next acquire reuses),
        // matching WorkspaceLock leaving its file.
        let _ = std::fs::remove_file(&self.record_path);
        #[cfg(test)]
        if let Some(hook) = RELEASE_SEAM.with(|seam| seam.borrow_mut().take()) {
            hook();
        }
        // The lock's own guard drops after this body and unlocks.
    }
}

/// Read + parse the [`DaemonRecord`] at `record_path`, if present and
/// well-formed. `--status` / `--stop` use this to find the daemon without taking
/// the lock.
pub fn read_daemon_record(record_path: &Path) -> Option<DaemonRecord> {
    let mut buf = String::new();
    File::open(record_path)
        .ok()?
        .read_to_string(&mut buf)
        .ok()?;
    let trimmed = buf.trim();
    if trimmed.is_empty() {
        return None;
    }
    serde_json::from_str(trimmed).ok()
}

/// Whether the daemon lock is contended, without identifying its holder.
///
/// A free lock rejects a stale record; a held lock and a live recorded pid can
/// describe different processes. The probe explicitly unlocks a free lock
/// before closing its file. An open or unexpected lock error reads as not held.
pub fn daemon_lock_held(lock_path: &Path) -> bool {
    matches!(probe_daemon_lock(lock_path), LockProbe::Held(_))
}

enum LockProbe {
    NotHeld,
    Held(Option<File>),
}

fn probe_daemon_lock(lock_path: &Path) -> LockProbe {
    let Ok(file) = crate::lock::regular_file(lock_path, false) else {
        return LockProbe::NotHeld;
    };
    // try_exclusive consumes and closes its file on contention. Keep the same
    // description for the Linux anchor; a failed dup still permits a probe.
    let retained = file.try_clone().ok();
    match FileLock::try_exclusive(file) {
        Ok(_lock) => {
            #[cfg(all(test, unix))]
            crate::lock::capture_lock_duplicate(_lock.file());
            LockProbe::NotHeld
        }
        Err(e) if is_contended(&e) => LockProbe::Held(retained),
        Err(_) => LockProbe::NotHeld,
    }
}

/// The verdict and evidence used to check a daemon record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DaemonRecordCheck {
    /// Whether the observed lock and process identity corroborate the record.
    pub live: bool,
    /// The owner reading, or the reason only the two initial facts are used.
    pub method: DaemonRecordMethod,
}

/// The evidence behind a daemon-record verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DaemonRecordMethod {
    /// An exact kernel lock-file key identifies the pid that took the flock.
    LinuxProcLocks {
        /// The pid printed by the kernel, including when it differs from the record.
        holder_pid: u32,
    },
    /// Only lock contention and process identity are available or needed.
    TwoFacts {
        /// Why owner corroboration is unavailable or the initial check rejects.
        reason: DaemonRecordReason,
    },
}

/// Why a daemon record is checked without a usable Linux flock owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DaemonRecordReason {
    /// The lock is free or its probe failed.
    LockNotHeld,
    /// The recorded process is dead, indeterminate or has another creation time.
    RecordNotLive,
    /// This platform has no Linux proc lock-owner reading.
    UnsupportedPlatform,
    /// The contended description could not be retained for an anchor.
    AnchorDescriptorUnavailable,
    /// The nonblocking OFD lock could not be taken.
    AnchorLockFailed {
        /// The operating system's error number, when supplied.
        errno: Option<i32>,
    },
    /// The prober's own fdinfo could not be read.
    AnchorUnreadable,
    /// The fdinfo contains no OFD lock key.
    AnchorMissing,
    /// An OFD lock row in fdinfo is malformed.
    AnchorMalformed,
    /// The fdinfo contains more than one distinct OFD lock key.
    AnchorAmbiguous,
    /// The complete proc lock table could not be read.
    TableUnreadable,
    /// No granted exclusive flock matches the anchor's entire key.
    NoMatchingFlock,
    /// A matching exclusive flock row is malformed.
    MatchingFlockMalformed,
    /// More than one granted exclusive flock row matches the key.
    MatchingFlockAmbiguous,
}

impl DaemonRecordCheck {
    fn two_facts(live: bool, reason: DaemonRecordReason) -> Self {
        Self {
            live,
            method: DaemonRecordMethod::TwoFacts { reason },
        }
    }
}

/// Check contention and process identity, then corroborate the owner on Linux.
///
/// An unavailable or unmatched proc reading keeps the two-fact verdict and
/// names its reason. A usable owner mismatch rejects the record. The reading
/// does not pin a process through a later signal or eliminate pid reuse after
/// these observations. Other platforms retain the two-fact check.
pub fn corroborate_daemon_record(lock_path: &Path, record: &DaemonRecord) -> DaemonRecordCheck {
    let LockProbe::Held(file) = probe_daemon_lock(lock_path) else {
        return DaemonRecordCheck::two_facts(false, DaemonRecordReason::LockNotHeld);
    };
    if !is_record_live(record) {
        return DaemonRecordCheck::two_facts(false, DaemonRecordReason::RecordNotLive);
    }
    #[cfg(target_os = "linux")]
    {
        let Some(file) = file else {
            return DaemonRecordCheck::two_facts(
                true,
                DaemonRecordReason::AnchorDescriptorUnavailable,
            );
        };
        match linux::holder_pid(&file) {
            Ok(holder_pid) => DaemonRecordCheck {
                live: holder_pid == record.pid,
                method: DaemonRecordMethod::LinuxProcLocks { holder_pid },
            },
            Err(reason) => DaemonRecordCheck::two_facts(true, reason),
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        drop(file);
        DaemonRecordCheck::two_facts(true, DaemonRecordReason::UnsupportedPlatform)
    }
}

/// Whether `pid` (optionally pinned to `creation_time`) is provably gone.
///
/// Conservative: returns `true` only on a definitive `Dead` probe or a
/// confirmed creation-time mismatch (PID reuse). `Alive`, `Indeterminate`,
/// and unreadable creation times return `false` so callers treat unknown
/// liveness as still lingering.
pub fn process_exit_confirmed(pid: u32, creation_time: u64) -> bool {
    match process_alive(pid) {
        ProcessLiveness::Dead => true,
        ProcessLiveness::Indeterminate => false,
        ProcessLiveness::Alive => {
            creation_time != 0
                && process_creation_time(pid).is_some_and(|current| current != creation_time)
        }
    }
}

/// Stable identifier for the current OS boot session, when the platform exposes
/// one that does not shift on NTP or wall-clock adjustments.
///
/// Linux reads `/proc/sys/kernel/random/boot_id`; macOS reads
/// `kern.bootsessionuuid`; Windows and FreeBSD return `None` and rely on
/// per-process identity (`shim_pid` + creation time) plus live handshake checks.
pub fn current_boot_id() -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        let boot_id = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
        let boot_id = boot_id.trim();
        (!boot_id.is_empty()).then(|| boot_id.to_owned())
    }
    #[cfg(target_os = "macos")]
    {
        let mut buf = [0u8; 64];
        let mut len = buf.len();
        // SAFETY: `kern.bootsessionuuid` is a NUL-terminated ASCII string sysctl;
        // `buf` and `len` are valid stack storage for the synchronous call.
        let rc = unsafe {
            libc::sysctlbyname(
                c"kern.bootsessionuuid".as_ptr(),
                buf.as_mut_ptr().cast(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        if rc != 0 || len == 0 || len > buf.len() {
            return None;
        }
        let end = buf[..len].iter().position(|&b| b == 0).unwrap_or(len);
        let text = std::str::from_utf8(&buf[..end]).ok()?.trim();
        (!text.is_empty()).then(|| text.to_owned())
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        None
    }
}

/// Whether the recorded process is alive and any recorded creation time matches.
///
/// A zero creation time checks only liveness. This does not identify a lock's
/// owner; use [`corroborate_daemon_record`] for a daemon live-record decision.
pub fn is_record_live(record: &DaemonRecord) -> bool {
    if process_alive(record.pid) != ProcessLiveness::Alive {
        return false;
    }
    if record.creation_time == 0 {
        return true;
    }
    process_creation_time(record.pid) == Some(record.creation_time)
}

/// Write `record_path` with this process's identity + `addr`. The pidfile is a
/// pretty JSON sibling of the lock anchor; the directory is created if needed.
fn write_record(record_path: &Path, addr: &str) -> Result<()> {
    if let Some(parent) = record_path.parent() {
        std::fs::create_dir_all(parent).map_err(ChanError::from)?;
    }
    let pid = std::process::id();
    let record = DaemonRecord {
        pid,
        creation_time: process_creation_time(pid).unwrap_or(0),
        addr: addr.to_string(),
        started_at: chrono::Utc::now().to_rfc3339(),
    };
    let json = serde_json::to_vec_pretty(&record).map_err(|e| ChanError::Io(e.to_string()))?;
    std::fs::write(record_path, json).map_err(ChanError::from)
}

/// The OS process creation time for `pid` (the pid-reuse guard), or `None` when
/// it cannot be read. Windows reads it via `GetProcessTimes`; every other target
/// returns `None` (Unix records use liveness without a creation time), matching the
/// "Windows-mandatory, Unix best-effort" guard policy.
#[cfg(windows)]
pub fn process_creation_time(pid: u32) -> Option<u64> {
    use windows_sys::Win32::Foundation::{CloseHandle, FILETIME};
    use windows_sys::Win32::System::Threading::{
        GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    // SAFETY: plain Win32 FFI. We open with the minimal query right, never
    // inherit the handle, and CloseHandle before returning.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return None;
        }
        let mut creation: FILETIME = std::mem::zeroed();
        let mut ignored: FILETIME = std::mem::zeroed();
        let ok = GetProcessTimes(
            handle,
            &mut creation,
            &mut ignored,
            &mut ignored,
            &mut ignored,
        );
        CloseHandle(handle);
        (ok != 0)
            .then_some(((creation.dwHighDateTime as u64) << 32) | (creation.dwLowDateTime as u64))
    }
}

/// Non-Windows: no creation time is recorded. Process identity alone reads
/// liveness; daemon corroboration also probes contention and any visible owner.
#[cfg(not(windows))]
pub fn process_creation_time(_pid: u32) -> Option<u64> {
    None
}

/// Best-effort stop of `pid`: `SIGTERM` on Unix (graceful -- the devserver
/// drains its HTTP and releases its writer locks on the signal), and
/// `TerminateProcess` on Windows (a detached daemon has no console for a
/// `CTRL_C_EVENT`, and the writer locks self-heal a hard stop). Returns `true`
/// when the signal was delivered or the process was already gone.
#[cfg(unix)]
pub fn signal_terminate(pid: u32) -> bool {
    use rustix::io::Errno;
    use rustix::process::{Pid, Signal};
    let Some(pid) = i32::try_from(pid).ok().and_then(Pid::from_raw) else {
        return false;
    };
    matches!(
        rustix::process::kill_process(pid, Signal::TERM),
        Ok(()) | Err(Errno::SRCH)
    )
}

/// Windows: `TerminateProcess` via the minimal terminate right. A gone or
/// inaccessible process reads as already-stopped.
#[cfg(windows)]
pub fn signal_terminate(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{OpenProcess, TerminateProcess, PROCESS_TERMINATE};
    // SAFETY: plain Win32 FFI; open with terminate right, close the handle.
    unsafe {
        let handle = OpenProcess(PROCESS_TERMINATE, 0, pid);
        if handle.is_null() {
            return true;
        }
        let ok = TerminateProcess(handle, 0);
        CloseHandle(handle);
        ok != 0
    }
}

/// No process-signalling primitive on this target.
#[cfg(not(any(unix, windows)))]
pub fn signal_terminate(_pid: u32) -> bool {
    false
}

/// Immediate crash-grade stop of `pid`: `SIGKILL` on Unix (bypassing
/// destructive `SIGTERM` session teardown during `--force` warm takeover so
/// detached PTY sidecars survive for the replacement daemon), and
/// `TerminateProcess` on Windows. Returns `true` when delivered or the process
/// was already gone.
#[cfg(unix)]
pub fn signal_kill(pid: u32) -> bool {
    use rustix::io::Errno;
    use rustix::process::{Pid, Signal};
    let Some(pid) = i32::try_from(pid).ok().and_then(Pid::from_raw) else {
        return false;
    };
    matches!(
        rustix::process::kill_process(pid, Signal::KILL),
        Ok(()) | Err(Errno::SRCH)
    )
}

/// Windows crash-grade stop: identical to [`signal_terminate`]
/// (`TerminateProcess`).
#[cfg(windows)]
pub fn signal_kill(pid: u32) -> bool {
    signal_terminate(pid)
}

/// No process-signalling primitive on this target.
#[cfg(not(any(unix, windows)))]
pub fn signal_kill(_pid: u32) -> bool {
    false
}

#[cfg(windows)]
static WINDOWS_SPAWN_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Spawn a detached background child without leaking this process's
/// inherited `stdin`/`stdout`/`stderr` handles into it.
///
/// Rust's `Command::spawn` on Windows passes `bInheritHandles = TRUE`
/// whenever stdio is redirected (for example to `devserver.log`) without a
/// `PROC_THREAD_ATTRIBUTE_HANDLE_LIST`, so any inheritable pipe handle on
/// the caller's own standard streams gets duplicated into the long-lived
/// daemon and leaves callers such as `Command::output()`, PowerShell
/// pipelines, or `ssh` hanging waiting for pipe EOF.
///
/// Temporarily clears `HANDLE_FLAG_INHERIT` on this process's standard
/// handles across `cmd.spawn()` (serialized by a mutex and restored on
/// drop) so only the child's explicitly configured stdio handles are
/// inherited.
#[cfg(windows)]
pub fn spawn_without_inheriting_stdio(
    cmd: &mut std::process::Command,
) -> std::io::Result<std::process::Child> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::{
        GetHandleInformation, SetHandleInformation, HANDLE, HANDLE_FLAG_INHERIT,
        INVALID_HANDLE_VALUE,
    };

    let _lock = WINDOWS_SPAWN_LOCK.lock().unwrap_or_else(|e| e.into_inner());

    struct RestoreGuard {
        handles: Vec<HANDLE>,
    }
    impl Drop for RestoreGuard {
        fn drop(&mut self) {
            for &handle in &self.handles {
                // SAFETY: `handle` is one of this process's own standard
                // handles whose `HANDLE_FLAG_INHERIT` bit we just cleared.
                unsafe {
                    let _ = SetHandleInformation(handle, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT);
                }
            }
        }
    }

    let std_handles: [HANDLE; 3] = [
        std::io::stdin().as_raw_handle() as HANDLE,
        std::io::stdout().as_raw_handle() as HANDLE,
        std::io::stderr().as_raw_handle() as HANDLE,
    ];
    let mut restore = RestoreGuard {
        handles: Vec::with_capacity(3),
    };
    for handle in std_handles {
        if handle.is_null() || handle == INVALID_HANDLE_VALUE || restore.handles.contains(&handle) {
            continue;
        }
        let mut flags: u32 = 0;
        // SAFETY: `handle` is a non-null, non-invalid standard handle of this
        // process and `flags` is writable.
        let ok = unsafe { GetHandleInformation(handle, &mut flags) };
        if ok != 0 && (flags & HANDLE_FLAG_INHERIT) != 0 {
            // SAFETY: clearing `HANDLE_FLAG_INHERIT` on this process's own
            // standard handle while `SPAWN_LOCK` serializes spawns;
            // `RestoreGuard` restores it before returning or unwinding.
            if unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) } != 0 {
                restore.handles.push(handle);
            }
        }
    }
    cmd.spawn()
}

/// Spawn a detached background child; Unix stdio redirection via `Stdio::from`
/// / `Stdio::null` does not leak the caller's redirected descriptors.
#[cfg(not(windows))]
pub fn spawn_without_inheriting_stdio(
    cmd: &mut std::process::Command,
) -> std::io::Result<std::process::Child> {
    cmd.spawn()
}

/// Handle to a detached Windows child spawned with piped `stdin`/`stdout`,
/// `NUL` `stderr`, and an explicit `PROC_THREAD_ATTRIBUTE_HANDLE_LIST` so no
/// other inheritable handle in the parent (such as `mio` / tunnel sockets)
/// can leak into the child.
#[cfg(windows)]
pub struct DetachedPipedChild {
    process: std::os::windows::io::OwnedHandle,
    pub stdin: Option<std::io::PipeWriter>,
    pub stdout: Option<std::io::PipeReader>,
}

#[cfg(windows)]
impl DetachedPipedChild {
    /// Terminate the child process (best-effort) and wait for it to exit.
    pub fn kill_and_wait(&mut self) {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::System::Threading::{
            TerminateProcess, WaitForSingleObject, INFINITE,
        };
        let handle = self.process.as_raw_handle();
        // SAFETY: `self.process` is a valid owned process handle with full
        // access from `CreateProcessW`.
        unsafe {
            let _ = TerminateProcess(handle, 1);
            let _ = WaitForSingleObject(handle, INFINITE);
        }
    }

    /// Wait for the child process to exit.
    pub fn wait(&mut self) {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::System::Threading::{WaitForSingleObject, INFINITE};
        let handle = self.process.as_raw_handle();
        // SAFETY: `self.process` is a valid owned process handle.
        unsafe {
            let _ = WaitForSingleObject(handle, INFINITE);
        }
    }
}

#[cfg(windows)]
fn encode_wide_nul(s: &std::ffi::OsStr) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    s.encode_wide().chain(std::iter::once(0)).collect()
}

#[cfg(windows)]
fn push_windows_quoted_arg(out: &mut Vec<u16>, arg: &std::ffi::OsStr, force_quote: bool) {
    use std::os::windows::ffi::OsStrExt;
    let units: Vec<u16> = arg.encode_wide().collect();
    let needs_quotes = force_quote
        || units.is_empty()
        || units
            .iter()
            .any(|&u| u == b' ' as u16 || u == b'\t' as u16 || u == b'"' as u16);
    if !needs_quotes {
        out.extend_from_slice(&units);
        return;
    }
    out.push(b'"' as u16);
    let mut backslashes = 0usize;
    for u in units {
        if u == b'\\' as u16 {
            backslashes += 1;
        } else if u == b'"' as u16 {
            for _ in 0..(backslashes * 2 + 1) {
                out.push(b'\\' as u16);
            }
            out.push(b'"' as u16);
            backslashes = 0;
        } else {
            for _ in 0..backslashes {
                out.push(b'\\' as u16);
            }
            backslashes = 0;
            out.push(u);
        }
    }
    for _ in 0..(backslashes * 2) {
        out.push(b'\\' as u16);
    }
    out.push(b'"' as u16);
}

#[cfg(windows)]
fn build_windows_env_block(env_remove: &[&str]) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    let mut entries: Vec<(Vec<u16>, Vec<u16>, Vec<u16>)> = std::env::vars_os()
        .filter_map(|(k, v)| {
            let k_lossy = k.to_string_lossy();
            if env_remove.iter().any(|rm| k_lossy.eq_ignore_ascii_case(rm)) {
                return None;
            }
            let k_units: Vec<u16> = k.encode_wide().collect();
            let v_units: Vec<u16> = v.encode_wide().collect();
            if k_units.is_empty()
                || k_units.contains(&0)
                || k_units.contains(&(b'=' as u16))
                || v_units.contains(&0)
            {
                return None;
            }
            let k_upper: Vec<u16> = k_lossy.to_uppercase().encode_utf16().collect();
            Some((k_upper, k_units, v_units))
        })
        .collect();
    entries.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let mut block = Vec::new();
    for (_, k, v) in entries {
        block.extend_from_slice(&k);
        block.push(b'=' as u16);
        block.extend_from_slice(&v);
        block.push(0);
    }
    if block.is_empty() {
        block.push(0);
    }
    block.push(0);
    block
}

/// Spawn a detached Windows process with piped `stdin` and `stdout`, `NUL`
/// `stderr`, scrubbed environment keys, and an explicit
/// `PROC_THREAD_ATTRIBUTE_HANDLE_LIST` restricted strictly to those three
/// stdio handles. No other inheritable handle in the parent process (such as
/// `mio` / outbound tunnel sockets or caller pipes) can leak into the child.
#[cfg(windows)]
pub fn spawn_detached_piped_stdio_only(
    exe: &Path,
    args: &[&std::ffi::OsStr],
    cwd: &Path,
    env_remove: &[&str],
) -> std::io::Result<DetachedPipedChild> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::Foundation::{
        CloseHandle, SetHandleInformation, HANDLE, HANDLE_FLAG_INHERIT,
    };
    use windows_sys::Win32::System::Threading::{
        CreateProcessW, DeleteProcThreadAttributeList, InitializeProcThreadAttributeList,
        UpdateProcThreadAttribute, CREATE_NEW_PROCESS_GROUP, CREATE_UNICODE_ENVIRONMENT,
        DETACHED_PROCESS, EXTENDED_STARTUPINFO_PRESENT, LPPROC_THREAD_ATTRIBUTE_LIST,
        PROCESS_INFORMATION, PROC_THREAD_ATTRIBUTE_HANDLE_LIST, STARTF_USESTDHANDLES,
        STARTUPINFOEXW,
    };

    let (stdin_read, stdin_write) = std::io::pipe()?;
    let (stdout_read, stdout_write) = std::io::pipe()?;
    let stderr_nul = std::fs::OpenOptions::new().write(true).open("NUL")?;

    let app_w = encode_wide_nul(exe.as_os_str());
    let mut cmdline_w = Vec::new();
    push_windows_quoted_arg(&mut cmdline_w, exe.as_os_str(), true);
    for arg in args {
        cmdline_w.push(b' ' as u16);
        push_windows_quoted_arg(&mut cmdline_w, arg, false);
    }
    cmdline_w.push(0);
    let cwd_w = encode_wide_nul(cwd.as_os_str());
    let env_block = build_windows_env_block(env_remove);

    // Serialize with `spawn_without_inheriting_stdio` while the three child
    // stdio handles carry `HANDLE_FLAG_INHERIT` across `CreateProcessW`.
    let _lock = WINDOWS_SPAWN_LOCK.lock().unwrap_or_else(|e| e.into_inner());

    let mut handle_list: [HANDLE; 3] = [
        stdin_read.as_raw_handle() as HANDLE,
        stdout_write.as_raw_handle() as HANDLE,
        stderr_nul.as_raw_handle() as HANDLE,
    ];
    for &h in &handle_list {
        // SAFETY: `h` is a freshly created handle owned by this function.
        if unsafe { SetHandleInformation(h, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
    }

    let mut attr_size: usize = 0;
    // SAFETY: first call with null buffer queries required attribute list size.
    unsafe {
        let _ = InitializeProcThreadAttributeList(std::ptr::null_mut(), 1, 0, &mut attr_size);
    }
    if attr_size == 0 {
        return Err(std::io::Error::last_os_error());
    }
    let words = attr_size.div_ceil(std::mem::size_of::<usize>());
    let mut attr_buf = vec![0usize; words];
    let attr_list = attr_buf.as_mut_ptr() as LPPROC_THREAD_ATTRIBUTE_LIST;
    // SAFETY: `attr_buf` is pointer-aligned and at least `attr_size` bytes.
    if unsafe { InitializeProcThreadAttributeList(attr_list, 1, 0, &mut attr_size) } == 0 {
        return Err(std::io::Error::last_os_error());
    }

    struct AttrListGuard(LPPROC_THREAD_ATTRIBUTE_LIST);
    impl Drop for AttrListGuard {
        fn drop(&mut self) {
            // SAFETY: `self.0` was initialized by `InitializeProcThreadAttributeList`.
            unsafe {
                DeleteProcThreadAttributeList(self.0);
            }
        }
    }
    let _attr_guard = AttrListGuard(attr_list);

    // SAFETY: `handle_list` stays alive on the stack past `CreateProcessW` and
    // `_attr_guard` drop; all three handles are distinct and inheritable.
    if unsafe {
        UpdateProcThreadAttribute(
            attr_list,
            0,
            PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
            handle_list.as_mut_ptr().cast(),
            std::mem::size_of_val(&handle_list),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    } == 0
    {
        return Err(std::io::Error::last_os_error());
    }

    // SAFETY: zero-initialized Win32 structs with `cb` set to `STARTUPINFOEXW`.
    let mut si: STARTUPINFOEXW = unsafe { std::mem::zeroed() };
    si.StartupInfo.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
    si.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    si.StartupInfo.hStdInput = handle_list[0];
    si.StartupInfo.hStdOutput = handle_list[1];
    si.StartupInfo.hStdError = handle_list[2];
    si.lpAttributeList = attr_list;

    // SAFETY: plain output struct for `CreateProcessW`.
    let mut pi: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
    let flags = DETACHED_PROCESS
        | CREATE_NEW_PROCESS_GROUP
        | EXTENDED_STARTUPINFO_PRESENT
        | CREATE_UNICODE_ENVIRONMENT;
    // SAFETY: all pointers remain valid for the duration of `CreateProcessW`,
    // `cmdline_w` is writable NUL-terminated UTF-16, and `si.StartupInfo.cb`
    // matches `STARTUPINFOEXW` with `EXTENDED_STARTUPINFO_PRESENT`.
    let ok = unsafe {
        CreateProcessW(
            app_w.as_ptr(),
            cmdline_w.as_mut_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            1,
            flags,
            env_block.as_ptr().cast(),
            cwd_w.as_ptr(),
            std::ptr::addr_of!(si).cast(),
            &mut pi,
        )
    };
    let create_err = (ok == 0).then(std::io::Error::last_os_error);
    // Delete the attribute list and drop the three inheritable child-side stdio
    // handles before releasing `WINDOWS_SPAWN_LOCK` so no concurrent spawn can
    // see them.
    drop(_attr_guard);
    drop(stdin_read);
    drop(stdout_write);
    drop(stderr_nul);

    if let Some(err) = create_err {
        return Err(err);
    }
    // SAFETY: `CreateProcessW` succeeded and returned valid thread + process
    // handles; we close `hThread` immediately and take ownership of `hProcess`.
    unsafe {
        let _ = CloseHandle(pi.hThread);
    }
    let process = unsafe { OwnedHandle::from_raw_handle(pi.hProcess as _) };
    Ok(DetachedPipedChild {
        process,
        stdin: Some(stdin_write),
        stdout: Some(stdout_read),
    })
}

/// Detach this process's standard input and output descriptors onto `/dev/null`
/// after a one-shot stdin/stdout bootstrap handshake completes, closing the
/// inherited parent pipes immediately so any parent or wrapper waiting on EOF
/// never blocks for the lifetime of the long-lived helper.
#[cfg(unix)]
pub fn redirect_stdio_to_null() {
    use std::os::fd::AsRawFd;
    if let Ok(devnull) = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/null")
    {
        let fd = devnull.as_raw_fd();
        // SAFETY: `fd` is a valid open descriptor on `/dev/null` and 0/1 are
        // the process's stdin/stdout descriptors. `dup2` atomically replaces
        // each descriptor and closes the previous pipe end.
        unsafe {
            let _ = libc::dup2(fd, 0);
            let _ = libc::dup2(fd, 1);
        }
    }
}

/// Non-Unix no-op: parent closes the one-shot stdout pipe immediately after
/// reading the single JSON readiness line.
#[cfg(not(unix))]
pub fn redirect_stdio_to_null() {}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn paths(tmp: &TempDir) -> (PathBuf, PathBuf) {
        (
            tmp.path().join("daemon.lock"),
            tmp.path().join("daemon.json"),
        )
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn corroboration_uses_two_facts_on_other_platforms() {
        let tmp = TempDir::new().unwrap();
        let (lock, path) = paths(&tmp);
        let holder = match DaemonLock::acquire(&lock, &path, "127.0.0.1:8787", false).unwrap() {
            DaemonAcquire::Daemon(holder) => holder,
            DaemonAcquire::Running(_) => panic!("private fixture lock is free"),
        };
        let record = read_daemon_record(&path).unwrap();
        assert_eq!(
            corroborate_daemon_record(&lock, &record),
            DaemonRecordCheck::two_facts(true, DaemonRecordReason::UnsupportedPlatform)
        );
        drop(holder);
        assert_eq!(
            corroborate_daemon_record(&lock, &record),
            DaemonRecordCheck::two_facts(false, DaemonRecordReason::LockNotHeld)
        );
    }

    #[cfg(windows)]
    #[test]
    fn corroboration_preserves_the_windows_creation_time_guard() {
        let tmp = TempDir::new().unwrap();
        let (lock, path) = paths(&tmp);
        let _holder = match DaemonLock::acquire(&lock, &path, "127.0.0.1:8787", false).unwrap() {
            DaemonAcquire::Daemon(holder) => holder,
            DaemonAcquire::Running(_) => panic!("private fixture lock is free"),
        };
        let mut record = read_daemon_record(&path).unwrap();
        assert_ne!(record.creation_time, 0, "Windows records a creation time");
        record.creation_time ^= 1;
        assert_eq!(
            corroborate_daemon_record(&lock, &record),
            DaemonRecordCheck::two_facts(false, DaemonRecordReason::RecordNotLive)
        );
    }

    // A contender that tries the lock while a daemon is releasing it either
    // wins and keeps the record it wrote, or is refused and finds none: the
    // release never deletes a record written by the next daemon.
    #[test]
    fn release_never_deletes_the_next_daemons_record() {
        let tmp = TempDir::new().unwrap();
        let (lock, record) = paths(&tmp);
        let guard = match DaemonLock::acquire(&lock, &record, "127.0.0.1:8787", false).unwrap() {
            DaemonAcquire::Daemon(g) => g,
            DaemonAcquire::Running(_) => panic!("a free lock must be acquired"),
        };
        let contender = std::rc::Rc::new(std::cell::RefCell::new(None));
        {
            let contender = contender.clone();
            let (lock, record) = (lock.clone(), record.clone());
            RELEASE_SEAM.with(|seam| {
                *seam.borrow_mut() = Some(Box::new(move || {
                    *contender.borrow_mut() =
                        Some(DaemonLock::acquire(&lock, &record, "127.0.0.1:9999", false));
                }));
            });
        }

        drop(guard);

        let outcome = contender.borrow_mut().take().expect("the seam ran");
        match outcome {
            Ok(DaemonAcquire::Daemon(next)) => {
                let written = read_daemon_record(&record);
                assert_eq!(
                    written.map(|r| r.addr),
                    Some("127.0.0.1:9999".to_string()),
                    "the old daemon's release deleted the new daemon's record"
                );
                drop(next);
            }
            _ => assert!(read_daemon_record(&record).is_none()),
        }
    }

    #[test]
    fn acquire_writes_record_and_releases() {
        let tmp = TempDir::new().unwrap();
        let (lock, record) = paths(&tmp);

        let guard = match DaemonLock::acquire(&lock, &record, "127.0.0.1:8787", false).unwrap() {
            DaemonAcquire::Daemon(g) => g,
            DaemonAcquire::Running(_) => {
                panic!("a free lock must be acquired, not reported running")
            }
        };
        let r = read_daemon_record(&record).expect("pidfile written");
        assert_eq!(r.pid, std::process::id());
        assert_eq!(r.addr, "127.0.0.1:8787");

        drop(guard);
        // Clean exit removes the pidfile and frees the lock.
        assert!(
            read_daemon_record(&record).is_none(),
            "drop removes the pidfile"
        );
        assert!(matches!(
            DaemonLock::acquire(&lock, &record, "127.0.0.1:8787", false).unwrap(),
            DaemonAcquire::Daemon(_)
        ));
    }

    #[test]
    fn contended_by_live_holder_reports_running() {
        let tmp = TempDir::new().unwrap();
        let (lock, record) = paths(&tmp);

        // Hold the lock, then a second acquire (this process is alive) contends
        // and gets the holder's record back rather than stealing it.
        let _held = match DaemonLock::acquire(&lock, &record, "127.0.0.1:8787", false).unwrap() {
            DaemonAcquire::Daemon(g) => g,
            DaemonAcquire::Running(_) => panic!("first acquire must win"),
        };
        UNRECORDED_HOLD_SEAM.with(|seam| *seam.borrow_mut() = Some(Box::new(|| ())));
        match DaemonLock::acquire(&lock, &record, "0.0.0.0:9999", false).unwrap() {
            DaemonAcquire::Running(r) => {
                assert_eq!(r.pid, std::process::id());
                assert_eq!(
                    r.addr, "127.0.0.1:8787",
                    "report the HOLDER's addr, not ours"
                );
            }
            DaemonAcquire::Daemon(_) => panic!("a live holder must not be stolen without --force"),
        }
        assert!(
            UNRECORDED_HOLD_SEAM.with(|seam| seam.borrow_mut().take().is_some()),
            "a contention with a live daemon's record was taken for a moment's hold"
        );
    }

    #[test]
    fn stale_record_on_free_lock_is_overwritten() {
        let tmp = TempDir::new().unwrap();
        let (lock, record) = paths(&tmp);

        // A leftover pidfile from a crashed daemon, with the lock FREE (the
        // common kill-9 case on Unix). Acquire fast-paths and overwrites it.
        let stale = DaemonRecord {
            pid: 999_999_999,
            creation_time: 0,
            addr: "1.2.3.4:9".into(),
            started_at: "2020-01-01T00:00:00Z".into(),
        };
        std::fs::write(&record, serde_json::to_vec(&stale).unwrap()).unwrap();

        // Hold the guard across the read: dropping it would (correctly) remove
        // the pidfile, so bind it rather than `_`.
        let _guard = match DaemonLock::acquire(&lock, &record, "127.0.0.1:8787", false).unwrap() {
            DaemonAcquire::Daemon(g) => g,
            DaemonAcquire::Running(_) => {
                panic!("a free lock must acquire even with a stale pidfile")
            }
        };
        assert_eq!(read_daemon_record(&record).unwrap().addr, "127.0.0.1:8787");
    }

    #[test]
    fn is_record_live_tracks_pid_liveness() {
        let mine = DaemonRecord {
            pid: std::process::id(),
            creation_time: 0,
            addr: "127.0.0.1:8787".into(),
            started_at: "2020-01-01T00:00:00Z".into(),
        };
        assert!(is_record_live(&mine), "this process is alive");

        let dead = DaemonRecord {
            pid: 999_999_999,
            creation_time: 0,
            addr: "127.0.0.1:8787".into(),
            started_at: "2020-01-01T00:00:00Z".into(),
        };
        assert!(!is_record_live(&dead), "a long-dead pid is not live");
        assert!(
            !process_exit_confirmed(std::process::id(), 0),
            "live current process must not be reported exited"
        );
        assert!(
            process_exit_confirmed(999_999_999, 0),
            "nonexistent pid is confirmed exited"
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn current_boot_id_is_non_empty() {
        let id = current_boot_id().expect("boot session id should resolve");
        assert!(!id.is_empty());
        assert_eq!(id, current_boot_id().unwrap(), "boot id must be stable");
    }

    #[test]
    fn daemon_lock_held_reflects_the_flock() {
        let tmp = TempDir::new().unwrap();
        let (lock, record) = paths(&tmp);
        // Nothing holds it yet.
        assert!(!daemon_lock_held(&lock));
        assert!(!lock.exists());
        let guard = match DaemonLock::acquire(&lock, &record, "127.0.0.1:8787", false).unwrap() {
            DaemonAcquire::Daemon(g) => g,
            DaemonAcquire::Running(_) => panic!("first acquire must win"),
        };
        // Held while a daemon owns the lock -> a stop / takeover may signal.
        assert!(daemon_lock_held(&lock));
        drop(guard);
        // Released on exit -> a leftover pidfile is provably stale (no signal).
        assert!(!daemon_lock_held(&lock));
    }

    #[cfg(unix)]
    #[test]
    fn daemon_probe_releases_a_duplicated_lock() {
        let tmp = TempDir::new().unwrap();
        let (lock, record) = paths(&tmp);
        File::create(&lock).unwrap();
        let (held, duplicate) = crate::lock::with_lock_duplicate(|| daemon_lock_held(&lock));
        assert!(!held);
        let next = DaemonLock::acquire(&lock, &record, "127.0.0.1:8787", false);
        assert!(
            matches!(next, Ok(DaemonAcquire::Daemon(_))),
            "daemon probe left its duplicate locked"
        );
        drop(duplicate);
    }

    // `daemon_lock_held` takes the free daemon lock for a moment and writes
    // no record. An acquire that meets that moment takes the lock once the
    // probe has let go: a held lock with no record names nobody.
    // The stand-in for the probe lets go where the acquire first meets it,
    // so the seam orders the two and no clock decides the answer.
    #[test]
    fn a_daemon_acquire_beside_a_probes_hold_takes_the_lock() {
        let tmp = TempDir::new().unwrap();
        let (lock, record) = paths(&tmp);
        let probe = FileLock::try_exclusive(open_lock_file(&lock).unwrap()).unwrap();
        let met = std::rc::Rc::new(std::cell::Cell::new(false));
        {
            let met = met.clone();
            UNRECORDED_HOLD_SEAM.with(|seam| {
                *seam.borrow_mut() = Some(Box::new(move || {
                    met.set(true);
                    drop(probe);
                }));
            });
        }
        let acquired = DaemonLock::acquire(&lock, &record, "127.0.0.1:8787", false);
        assert!(met.get(), "fixture: the acquire never met the probe's hold");
        assert!(
            matches!(acquired, Ok(DaemonAcquire::Daemon(_))),
            "a daemon acquire beside a probe's hold was refused"
        );
        assert_eq!(
            read_daemon_record(&record).map(|r| r.pid),
            Some(std::process::id()),
            "a daemon acquire beside a probe's hold wrote no record"
        );
    }

    // A daemon acquire whose record cannot be written gives the lock back by
    // an unlock, so a duplicate of its descriptor, which a child forked
    // during the acquire holds until it execs, does not keep the daemon lock
    // held.
    #[cfg(unix)]
    #[test]
    fn failed_daemon_acquire_releases_a_duplicated_lock() {
        let tmp = TempDir::new().unwrap();
        let (lock, record) = paths(&tmp);
        // A directory refuses the record's write even when run as root.
        std::fs::create_dir(&record).unwrap();
        let (result, duplicate) = crate::lock::with_lock_duplicate(|| {
            DaemonLock::acquire(&lock, &record, "127.0.0.1:8787", false)
        });
        assert!(
            matches!(result, Err(ChanError::Io(_))),
            "fixture: the record's write did not fail"
        );
        std::fs::remove_dir(&record).unwrap();
        let next = DaemonLock::acquire(&lock, &record, "127.0.0.1:8787", false);
        assert!(
            matches!(next, Ok(DaemonAcquire::Daemon(_))),
            "a failed daemon acquire left its duplicate locked"
        );
        drop(duplicate);
    }

    // The same after a steal: the lock taken on the fresh file is given back
    // by an unlock when the record cannot be written.
    #[cfg(unix)]
    #[test]
    fn failed_daemon_steal_releases_a_duplicated_lock() {
        let tmp = TempDir::new().unwrap();
        let (lock, record) = paths(&tmp);
        // A daemon that holds the lock under a record of its own.
        let held_record = tmp.path().join("held.json");
        let _held = match DaemonLock::acquire(&lock, &held_record, "127.0.0.1:8787", false).unwrap()
        {
            DaemonAcquire::Daemon(g) => g,
            DaemonAcquire::Running(_) => panic!("first acquire must win"),
        };
        std::fs::create_dir(&record).unwrap();
        let (result, duplicate) = crate::lock::with_lock_duplicate(|| {
            DaemonLock::acquire(&lock, &record, "127.0.0.1:9999", true)
        });
        assert!(
            matches!(result, Err(ChanError::Io(_))),
            "fixture: the steal's record write did not fail"
        );
        std::fs::remove_dir(&record).unwrap();
        let next = DaemonLock::acquire(&lock, &record, "127.0.0.1:9999", false);
        assert!(
            matches!(next, Ok(DaemonAcquire::Daemon(_))),
            "a failed daemon steal left its duplicate locked"
        );
        drop(duplicate);
    }

    #[test]
    fn record_round_trips() {
        let r = DaemonRecord {
            pid: 42,
            creation_time: 123,
            addr: "[::1]:9901".into(),
            started_at: "2026-06-26T00:00:00+00:00".into(),
        };
        let json = serde_json::to_string(&r).unwrap();
        assert_eq!(r, serde_json::from_str::<DaemonRecord>(&json).unwrap());
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "run in a child with piped stdout to verify non-inheritance"]
    fn spawn_without_inheriting_stdio_child() {
        use std::io::Write;
        use std::os::windows::io::AsRawHandle;
        use std::process::{Command, Stdio};
        use std::time::{Duration, Instant};
        use windows_sys::Win32::Foundation::{
            GetHandleInformation, HANDLE, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE,
        };

        let role = std::env::var("CHAN_TEST_STDIO_ROLE").expect("CHAN_TEST_STDIO_ROLE");
        let stop_path =
            std::path::PathBuf::from(std::env::var("CHAN_TEST_STDIO_STOP").expect("stop path"));
        if role == "grandchild" {
            let deadline = Instant::now() + Duration::from_secs(15);
            while !stop_path.exists() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(25));
            }
            return;
        }
        assert_eq!(role, "spawner");

        let log_path =
            std::path::PathBuf::from(std::env::var("CHAN_TEST_STDIO_LOG").expect("log path"));
        let read_inherit = |handle: HANDLE| -> Option<bool> {
            if handle.is_null() || handle == INVALID_HANDLE_VALUE {
                return None;
            }
            let mut flags = 0;
            // SAFETY: querying handle metadata on this process's own stdio handle.
            (unsafe { GetHandleInformation(handle, &mut flags) } != 0)
                .then_some((flags & HANDLE_FLAG_INHERIT) != 0)
        };

        let handles = [
            std::io::stdin().as_raw_handle() as HANDLE,
            std::io::stdout().as_raw_handle() as HANDLE,
            std::io::stderr().as_raw_handle() as HANDLE,
        ];
        let before: Vec<Option<bool>> = handles.iter().map(|&h| read_inherit(h)).collect();
        assert_eq!(
            before[1],
            Some(true),
            "spawner stdout pipe must start inheritable to exercise the clearing path"
        );

        let log_out = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&log_path)
            .expect("open grandchild log");
        let log_err = log_out.try_clone().expect("clone grandchild log");

        let mut cmd = Command::new(std::env::current_exe().expect("current_exe"));
        cmd.args([
            "--ignored",
            "--exact",
            "--nocapture",
            "daemon_lock::tests::spawn_without_inheriting_stdio_child",
        ])
        .env("CHAN_TEST_STDIO_ROLE", "grandchild")
        .env("CHAN_TEST_STDIO_STOP", &stop_path)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log_out))
        .stderr(Stdio::from(log_err));

        // Intentionally leave the grandchild running when this spawner exits;
        // the outer test verifies EOF while it is alive and stops it afterward.
        #[allow(clippy::zombie_processes)]
        let grandchild = spawn_without_inheriting_stdio(&mut cmd).expect("spawn grandchild");
        let after: Vec<Option<bool>> = handles.iter().map(|&h| read_inherit(h)).collect();
        assert_eq!(before, after, "caller stdio inherit flags must be restored");

        println!("GRANDCHILD_PID={}", grandchild.id());
        std::io::stdout().flush().expect("flush stdout");
    }

    #[cfg(windows)]
    #[test]
    fn spawn_without_inheriting_stdio_does_not_leak_caller_pipe_and_restores_flags() {
        use std::io::Read;
        use std::process::{Command, Stdio};
        use std::sync::mpsc;
        use std::time::{Duration, Instant};

        let dir = tempfile::tempdir().expect("tempdir");
        let stop_path = dir.path().join("stop");
        let log_path = dir.path().join("grandchild.log");

        let mut spawner = Command::new(std::env::current_exe().expect("current_exe"))
            .args([
                "--ignored",
                "--exact",
                "--nocapture",
                "daemon_lock::tests::spawn_without_inheriting_stdio_child",
            ])
            .env("CHAN_TEST_STDIO_ROLE", "spawner")
            .env("CHAN_TEST_STDIO_STOP", &stop_path)
            .env("CHAN_TEST_STDIO_LOG", &log_path)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn spawner");

        let mut stdout = spawner.stdout.take().expect("piped stdout");
        let mut stderr = spawner.stderr.take().expect("piped stderr");

        let (out_tx, out_rx) = mpsc::channel();
        let out_thread = std::thread::spawn(move || {
            let mut buf = String::new();
            let res = stdout.read_to_string(&mut buf).map(|_| buf);
            let _ = out_tx.send(res);
        });
        let (err_tx, err_rx) = mpsc::channel();
        let err_thread = std::thread::spawn(move || {
            let mut buf = String::new();
            let res = stderr.read_to_string(&mut buf).map(|_| buf);
            let _ = err_tx.send(res);
        });

        struct GrandchildCleanup {
            stop_path: std::path::PathBuf,
            pid: Option<u32>,
        }
        impl Drop for GrandchildCleanup {
            fn drop(&mut self) {
                let _ = std::fs::write(&self.stop_path, b"stop");
                if let Some(pid) = self.pid {
                    let deadline = Instant::now() + Duration::from_secs(3);
                    while process_alive(pid) == ProcessLiveness::Alive && Instant::now() < deadline
                    {
                        std::thread::sleep(Duration::from_millis(25));
                    }
                    if process_alive(pid) == ProcessLiveness::Alive {
                        let _ = signal_terminate(pid);
                    }
                }
            }
        }
        let mut cleanup = GrandchildCleanup {
            stop_path: stop_path.clone(),
            pid: None,
        };

        let stdout_text = out_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("caller stdout pipe must hit EOF while detached grandchild is alive")
            .expect("read stdout");
        let stderr_text = err_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("caller stderr pipe must hit EOF while detached grandchild is alive")
            .expect("read stderr");
        let _ = out_thread.join();
        let _ = err_thread.join();

        let status = spawner.wait().expect("wait spawner");
        assert!(
            status.success(),
            "spawner failed ({status}):\nstdout: {stdout_text}\nstderr: {stderr_text}"
        );

        let grandchild_pid: u32 = stdout_text
            .lines()
            .find_map(|line| line.trim().strip_prefix("GRANDCHILD_PID="))
            .and_then(|val| val.parse().ok())
            .unwrap_or_else(|| panic!("missing GRANDCHILD_PID in spawner output:\n{stdout_text}"));
        cleanup.pid = Some(grandchild_pid);

        assert_eq!(
            process_alive(grandchild_pid),
            ProcessLiveness::Alive,
            "pipe EOF must arrive while grandchild {grandchild_pid} is still alive"
        );

        std::fs::write(&stop_path, b"stop").expect("write stop file");
        let exit_deadline = Instant::now() + Duration::from_secs(5);
        while process_alive(grandchild_pid) == ProcessLiveness::Alive
            && Instant::now() < exit_deadline
        {
            std::thread::sleep(Duration::from_millis(25));
        }
        assert_ne!(
            process_alive(grandchild_pid),
            ProcessLiveness::Alive,
            "grandchild {grandchild_pid} did not exit after stop signal"
        );
    }

    #[cfg(windows)]
    #[test]
    fn process_exit_confirmed_distinguishes_live_exited_and_reused() {
        let my_pid = std::process::id();
        let my_ct = process_creation_time(my_pid).expect("current Windows process creation time");
        assert_ne!(my_ct, 0);
        assert!(
            !process_exit_confirmed(my_pid, my_ct),
            "current live process must not report exited"
        );
        assert!(
            process_exit_confirmed(my_pid, my_ct.wrapping_add(1)),
            "mismatched creation time must detect PID reuse as exited"
        );

        let mut child = std::process::Command::new("cmd.exe")
            .args(["/C", "exit", "0"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn short-lived cmd");
        let child_pid = child.id();
        let child_ct = process_creation_time(child_pid).unwrap_or(0);
        let status = child.wait().expect("wait short-lived cmd");
        assert!(status.success());
        assert!(
            process_exit_confirmed(child_pid, child_ct),
            "reaped child pid {child_pid} must report exited"
        );
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "invoked as a detached child by spawn_detached_piped_stdio_only_blocks_inheritable_non_stdio_handle"]
    fn spawn_detached_piped_stdio_only_child() {
        use std::io::{Read, Write};
        let mut input = String::new();
        std::io::stdin()
            .read_to_string(&mut input)
            .expect("child read stdin");
        let mut out = std::io::stdout().lock();
        write!(out, "ECHO:{input}").expect("child write stdout");
        out.flush().expect("child flush stdout");
    }

    #[cfg(windows)]
    #[test]
    fn spawn_detached_piped_stdio_only_blocks_inheritable_non_stdio_handle() {
        use std::ffi::OsStr;
        use std::io::{Read, Write};
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::{SetHandleInformation, HANDLE, HANDLE_FLAG_INHERIT};

        // Create an explicitly inheritable non-stdio pipe (standing in for an
        // inheritable `mio` / outbound tunnel socket handle in the parent).
        let (mut leaked_read, leaked_write) = std::io::pipe().expect("create probe pipe");
        // SAFETY: `leaked_write` is owned by this test.
        let ok = unsafe {
            SetHandleInformation(
                leaked_write.as_raw_handle() as HANDLE,
                HANDLE_FLAG_INHERIT,
                HANDLE_FLAG_INHERIT,
            )
        };
        assert_ne!(ok, 0, "failed to mark probe handle inheritable");

        let exe = std::env::current_exe().expect("current test binary");
        let cwd = std::env::temp_dir();
        let mut child = spawn_detached_piped_stdio_only(
            &exe,
            &[
                OsStr::new("--exact"),
                OsStr::new("daemon_lock::tests::spawn_detached_piped_stdio_only_child"),
                OsStr::new("--ignored"),
                OsStr::new("--nocapture"),
            ],
            &cwd,
            &["CHAN_DEVSERVER_TOKEN"],
        )
        .expect("spawn detached child with PROC_THREAD_ATTRIBUTE_HANDLE_LIST");

        // Drop parent's copy of the inheritable probe handle while the child
        // is still alive and blocked reading stdin. If the child had inherited
        // it, reading `leaked_read` would hang instead of observing EOF.
        drop(leaked_write);
        let (eof_tx, eof_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut buf = [0u8; 16];
            let res = leaked_read.read(&mut buf);
            let _ = eof_tx.send(res);
        });
        let eof = eof_rx
            .recv_timeout(std::time::Duration::from_secs(3))
            .expect("inheritable non-stdio handle leaked into detached child");
        assert_eq!(eof.expect("read probe pipe"), 0);

        // Verify the child is still alive and its own stdio pipes work cleanly.
        let mut child_in = child.stdin.take().expect("child stdin");
        let mut child_out = child.stdout.take().expect("child stdout");
        let (out_tx, out_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut output = String::new();
            let res = child_out.read_to_string(&mut output).map(|_| output);
            let _ = out_tx.send(res);
        });
        child_in.write_all(b"HANDLE_LIST_OK").unwrap();
        drop(child_in);
        let output = out_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("timed out reading child stdout")
            .expect("read child stdout");
        child.wait();
        assert!(
            output.contains("ECHO:HANDLE_LIST_OK"),
            "expected child stdio round-trip, got: {output:?}"
        );
    }
}
