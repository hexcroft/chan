//! Lock waits bounded by a deadline.
//!
//! Work that may give up, such as dropping a removed path's rows from the
//! graph and the search index right after the delete, must not queue behind
//! a reindex that holds a writer for minutes. These helpers try the lock,
//! sleep a short pace while another thread holds it, and give up once the
//! deadline has passed. A poisoned lock is taken as the crate's other
//! poisoned-lock sites take it: the data behind it is still the best there
//! is.

use std::sync::{Mutex, MutexGuard, RwLock, RwLockWriteGuard, TryLockError};
use std::time::{Duration, Instant};

/// The longest sleep between two tries.
const PACE: Duration = Duration::from_millis(10);

/// Lock `m`, trying every 10 ms (less when the deadline is nearer) while
/// another thread holds it: `None` once `deadline` has passed with the lock
/// still held. A lock free at the first try is taken whatever the deadline.
pub(crate) fn mutex_until<T>(m: &Mutex<T>, deadline: Instant) -> Option<MutexGuard<'_, T>> {
    paced(deadline, || match m.try_lock() {
        Ok(guard) => Some(guard),
        Err(TryLockError::Poisoned(poisoned)) => Some(poisoned.into_inner()),
        Err(TryLockError::WouldBlock) => None,
    })
}

/// [`mutex_until`] for the write side of `l`: held means another thread
/// holds it for reading or writing.
pub(crate) fn write_until<T>(l: &RwLock<T>, deadline: Instant) -> Option<RwLockWriteGuard<'_, T>> {
    paced(deadline, || match l.try_write() {
        Ok(guard) => Some(guard),
        Err(TryLockError::Poisoned(poisoned)) => Some(poisoned.into_inner()),
        Err(TryLockError::WouldBlock) => None,
    })
}

/// Call `attempt` until it answers a guard, sleeping `PACE` (or what is left
/// before `deadline`, if less) between calls, and answer `None` once a call
/// fails at or after `deadline`.
fn paced<G>(deadline: Instant, mut attempt: impl FnMut() -> Option<G>) -> Option<G> {
    loop {
        if let Some(guard) = attempt() {
            return Some(guard);
        }
        let now = Instant::now();
        if now >= deadline {
            return None;
        }
        std::thread::sleep(PACE.min(deadline - now));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    /// How far past its deadline a wait that gives up may answer: wide, so a
    /// loaded host's late wakeups pass, and still well short of
    /// [`HOLD_CAP`], so a wait that ignores its deadline and blocks until the
    /// holder lets go answers too late.
    const SLACK: Duration = Duration::from_secs(3);

    /// The longest [`while_held`]'s holder keeps the lock.
    const HOLD_CAP: Duration = Duration::from_secs(5);

    /// Run `check` while another thread holds the guard `take` gives it,
    /// the holder keeping it until `check` returns, or for [`HOLD_CAP`] at
    /// most, so a wait that ignores its deadline fails the test instead of
    /// hanging it.
    fn while_held<G>(take: impl FnOnce() -> G + Send, check: impl FnOnce()) {
        let (held_tx, held) = mpsc::channel();
        let (release, release_rx) = mpsc::channel::<()>();
        std::thread::scope(|scope| {
            scope.spawn(move || {
                let guard = take();
                held_tx.send(()).unwrap();
                let _ = release_rx.recv_timeout(HOLD_CAP);
                drop(guard);
            });
            held.recv().unwrap();
            check();
            release.send(()).unwrap();
        });
    }

    /// Run `check` while another thread holds the guard `take` gives it for
    /// `hold`, then drops it on its own.
    fn held_for<G>(hold: Duration, take: impl FnOnce() -> G + Send, check: impl FnOnce()) {
        let (held_tx, held) = mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(move || {
                let guard = take();
                held_tx.send(()).unwrap();
                std::thread::sleep(hold);
                drop(guard);
            });
            held.recv().unwrap();
            check();
        });
    }

    /// Whether a wait for `deadline` that just gave up did so at the
    /// deadline, not before it and not long after it.
    fn gave_up_at(deadline: Instant) {
        let now = Instant::now();
        assert!(now >= deadline, "gave up before its deadline");
        assert!(
            now <= deadline + SLACK,
            "gave up {:?} past its deadline",
            now - deadline
        );
    }

    #[test]
    fn a_mutex_held_past_the_deadline_answers_none_just_after_it() {
        let lock = Mutex::new(1);
        while_held(
            || lock.lock().unwrap(),
            || {
                let deadline = Instant::now() + Duration::from_millis(200);
                assert!(mutex_until(&lock, deadline).is_none());
                gave_up_at(deadline);
            },
        );
        assert_eq!(*mutex_until(&lock, Instant::now()).unwrap(), 1);
    }

    #[test]
    fn a_mutex_released_before_the_deadline_is_taken() {
        let lock = Mutex::new(1);
        held_for(
            Duration::from_millis(100),
            || lock.lock().unwrap(),
            || {
                let deadline = Instant::now() + Duration::from_secs(5);
                let mut guard = mutex_until(&lock, deadline).expect("taken once released");
                *guard += 1;
                assert!(Instant::now() < deadline);
            },
        );
        assert_eq!(*lock.lock().unwrap(), 2);
    }

    #[test]
    fn a_write_lock_held_past_the_deadline_answers_none_just_after_it() {
        let lock = RwLock::new(1);
        let check = || {
            let deadline = Instant::now() + Duration::from_millis(200);
            assert!(write_until(&lock, deadline).is_none());
            gave_up_at(deadline);
        };
        while_held(|| lock.write().unwrap(), check);
        // Readers hold the write side off as a writer does.
        while_held(|| lock.read().unwrap(), check);
        assert_eq!(*write_until(&lock, Instant::now()).unwrap(), 1);
    }

    #[test]
    fn a_write_lock_released_before_the_deadline_is_taken() {
        let lock = RwLock::new(1);
        held_for(
            Duration::from_millis(100),
            || lock.write().unwrap(),
            || {
                let deadline = Instant::now() + Duration::from_secs(5);
                let mut guard = write_until(&lock, deadline).expect("taken once released");
                *guard += 1;
                assert!(Instant::now() < deadline);
            },
        );
        assert_eq!(*lock.read().unwrap(), 2);
    }

    #[test]
    fn a_poisoned_lock_is_taken() {
        let mutex = Mutex::new(1);
        let rwlock = RwLock::new(1);
        std::thread::scope(|scope| {
            let poisoner = scope.spawn(|| {
                let _mutex = mutex.lock().unwrap();
                let _rwlock = rwlock.write().unwrap();
                panic!("poison both locks");
            });
            assert!(poisoner.join().is_err());
        });
        assert!(mutex.is_poisoned() && rwlock.is_poisoned());
        let deadline = Instant::now() + Duration::from_secs(1);
        assert_eq!(mutex_until(&mutex, deadline).map(|g| *g), Some(1));
        assert_eq!(write_until(&rwlock, deadline).map(|g| *g), Some(1));
    }
}
