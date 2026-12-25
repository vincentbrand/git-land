//! SIGINT, SIGTERM and SIGHUP while an `act` run is in flight.
//!
//! `act` runs in its own process group, so a signal to git-land (Ctrl-C,
//! `kill`) does not reach it: without this, git-land would die at once and
//! act would run on with its containers. While a run is in flight
//! ([`watch`]), the three signals only set a process-wide flag; the
//! runner's wait loop sees it, stops act the way the timeout does (TERM
//! to the group, grace, KILL, container cleanup) and the check ends with
//! an error. The flag stays set: callers ask [`interrupted`] to tell an
//! interrupted check from a failed one, clean up and exit with
//! [`exit_code`].
//!
//! Outside a run the signals keep their normal effect, and once a run was
//! interrupted they have it again: a second signal during the cleanup
//! ends the process at once. A second signal while act is being stopped
//! skips the grace period ([`count`]).
//!
//! A process that has its own handlers (the background runner,
//! `daemon::signals`) keeps them: [`watch`] only takes a signal whose
//! disposition is the default, and that process stops its act runs
//! itself. An ignored signal (SIGHUP under `nohup`) stays ignored.

use std::sync::atomic::{AtomicI32, AtomicUsize, Ordering};
use std::sync::Mutex;

static SIGNAL: AtomicI32 = AtomicI32::new(0);
static COUNT: AtomicUsize = AtomicUsize::new(0);

const SIGHUP: i32 = 1;
const SIGINT: i32 = 2;
const SIGTERM: i32 = 15;
const WATCHED: [i32; 3] = [SIGINT, SIGTERM, SIGHUP];

/// Runs in flight, and which of the watched signals this module took.
static WATCHERS: Mutex<(usize, [bool; 3])> = Mutex::new((0, [false; 3]));

#[cfg(unix)]
mod sys {
    pub const SIG_DFL: usize = 0;
    pub const SIG_ERR: usize = usize::MAX;

    /// Only stores into atomics: async-signal-safe.
    pub extern "C" fn on_signal(signal: i32) {
        use std::sync::atomic::Ordering;
        let _ = super::SIGNAL.compare_exchange(0, signal, Ordering::SeqCst, Ordering::SeqCst);
        super::COUNT.fetch_add(1, Ordering::SeqCst);
    }

    // The daemon declares the same function with a function pointer as
    // the handler; here the previous disposition must be read and put
    // back, and `SIG_DFL` / `SIG_IGN` are not function pointers.
    #[allow(clashing_extern_declarations)]
    extern "C" {
        /// `signal(2)` of the C library std already links. BSD semantics
        /// on macOS and glibc: the handler stays installed.
        pub fn signal(signum: i32, handler: usize) -> usize;
    }
}

/// Held while an `act` run is in flight.
#[derive(Debug)]
pub struct Watch(());

/// Route the signals to the flag until the returned guard (and every
/// other one) is dropped.
pub fn watch() -> Watch {
    let mut state = WATCHERS.lock().unwrap_or_else(|poison| poison.into_inner());
    if state.0 == 0 {
        #[cfg(unix)]
        for (index, number) in WATCHED.iter().enumerate() {
            let ours = sys::on_signal as extern "C" fn(i32) as usize;
            // SAFETY: `signal` is the C library function (handler and
            // return value are pointer-sized: a handler address, SIG_DFL
            // or SIG_IGN), and the handler only writes atomics.
            let previous = unsafe { sys::signal(*number, ours) };
            state.1[index] = if previous == sys::SIG_DFL || previous == ours {
                true
            } else {
                // Somebody else's handler, or ignored: not ours to take.
                if previous != sys::SIG_ERR {
                    // SAFETY: as above; `previous` is what was installed.
                    unsafe { sys::signal(*number, previous) };
                }
                false
            };
        }
    }
    state.0 += 1;
    Watch(())
}

impl Drop for Watch {
    fn drop(&mut self) {
        let mut state = WATCHERS.lock().unwrap_or_else(|poison| poison.into_inner());
        state.0 = state.0.saturating_sub(1);
        if state.0 == 0 {
            #[cfg(unix)]
            for (index, number) in WATCHED.iter().enumerate() {
                if std::mem::take(&mut state.1[index]) {
                    // SAFETY: as in `watch`; back to the default.
                    unsafe { sys::signal(*number, sys::SIG_DFL) };
                }
            }
        }
    }
}

/// The first signal that arrived during an `act` run of this process,
/// if any. Never cleared.
pub fn interrupted() -> Option<i32> {
    match SIGNAL.load(Ordering::SeqCst) {
        0 => None,
        signal => Some(signal),
    }
}

/// How many signals arrived during `act` runs so far.
pub fn count() -> usize {
    COUNT.load(Ordering::SeqCst)
}

pub fn name(signal: i32) -> &'static str {
    match signal {
        SIGHUP => "SIGHUP",
        SIGINT => "SIGINT",
        SIGTERM => "SIGTERM",
        _ => "a signal",
    }
}

/// The exit status of a command that was interrupted: 128 plus the signal
/// number, as a shell reports a process ended by that signal (130 for
/// SIGINT, 143 for SIGTERM, 129 for SIGHUP).
pub fn exit_code(signal: i32) -> u8 {
    u8::try_from(128 + signal.clamp(0, 127)).unwrap_or(u8::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_exit_codes() {
        assert_eq!((name(2), exit_code(2)), ("SIGINT", 130));
        assert_eq!((name(15), exit_code(15)), ("SIGTERM", 143));
        assert_eq!((name(1), exit_code(1)), ("SIGHUP", 129));
        assert_eq!(name(9), "a signal");
    }

    #[test]
    fn watching_nests_and_ends() {
        // The test harness has no handlers of its own; no signal is sent.
        let first = watch();
        let second = watch();
        assert_eq!(WATCHERS.lock().unwrap().0, 2);
        drop(first);
        drop(second);
        let state = WATCHERS.lock().unwrap();
        assert_eq!(state.0, 0);
        assert_eq!(state.1, [false; 3]);
        assert_eq!(interrupted(), None);
    }
}
