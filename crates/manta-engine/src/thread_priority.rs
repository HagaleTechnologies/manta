//! MAN-736: scheduling priority for live input threads.
//!
//! Each live input's thread both reads its source (for a network radio, it
//! drives the UDP receive pump) and runs that input's front end. When the
//! host is busy with unrelated work, the thread can lose the CPU for longer
//! than the kernel's socket receive buffer covers, and the kernel drops the
//! radio's packets (measured on an HPSDR protocol 1 radio: 27 s of I/Q lost
//! per hour at load average 22). Raising the thread above ordinary work
//! keeps it reading.
//!
//! - macOS: QoS class user-interactive, which needs no privilege.
//! - Linux: a negative nice value (`-10`) when the process may set one
//!   (`CAP_SYS_NICE` or an `RLIMIT_NICE` allowance); otherwise unchanged.
//!   Real-time classes (`SCHED_FIFO`/`SCHED_RR`) are deliberately not used:
//!   this thread runs DSP, and a busy real-time thread per input can starve
//!   the rest of the system on a small board.
//! - Elsewhere: unchanged.
//!
//! `MANTA_INPUT_PRIORITY=normal` turns the raise off.

use std::fmt;

/// The environment variable that turns the raise off when set to `normal`.
pub const PRIORITY_ENV: &str = "MANTA_INPUT_PRIORITY";

/// The nice value requested on Linux.
#[cfg(target_os = "linux")]
const LINUX_NICE: i32 = -10;

/// What [`raise_live_input_thread`] did to the calling thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Priority {
    /// macOS QoS class user-interactive.
    UserInteractive,
    /// Linux nice value.
    Nice(i32),
    /// Left as it was, with the reason.
    Unchanged(String),
}

impl fmt::Display for Priority {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Priority::UserInteractive => write!(f, "raised to QoS user-interactive"),
            Priority::Nice(n) => write!(f, "raised to nice {n}"),
            Priority::Unchanged(why) => write!(f, "unchanged ({why})"),
        }
    }
}

/// Whether `value` (the [`PRIORITY_ENV`] setting) turns the raise off.
pub fn disabled_by(value: Option<&str>) -> bool {
    value.is_some_and(|v| v.trim().eq_ignore_ascii_case("normal"))
}

/// Raise the calling thread's scheduling priority for live input reading,
/// unless [`PRIORITY_ENV`] is `normal`. Never fails: a refusal is reported
/// as [`Priority::Unchanged`].
pub fn raise_live_input_thread() -> Priority {
    if disabled_by(std::env::var(PRIORITY_ENV).ok().as_deref()) {
        return Priority::Unchanged(format!("{PRIORITY_ENV}=normal"));
    }
    raise_current_thread()
}

#[cfg(target_os = "macos")]
fn raise_current_thread() -> Priority {
    // SAFETY: sets the calling thread's own QoS class; no pointers.
    let rc = unsafe {
        libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_USER_INTERACTIVE, 0)
    };
    if rc == 0 {
        Priority::UserInteractive
    } else {
        Priority::Unchanged(format!("pthread_set_qos_class_self_np returned {rc}"))
    }
}

#[cfg(target_os = "linux")]
fn raise_current_thread() -> Priority {
    // SAFETY: the gettid syscall and setpriority act on the calling thread
    // only. The raw syscall, not `libc::gettid`: the release builds link
    // against a glibc older than 2.30, which has no `gettid` wrapper.
    let rc = unsafe {
        let tid = libc::syscall(libc::SYS_gettid);
        libc::setpriority(libc::PRIO_PROCESS as _, tid as libc::id_t, LINUX_NICE)
    };
    if rc == 0 {
        Priority::Nice(LINUX_NICE)
    } else {
        let err = std::io::Error::last_os_error();
        Priority::Unchanged(format!("nice {LINUX_NICE} refused: {err}"))
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn raise_current_thread() -> Priority {
    Priority::Unchanged("not supported on this platform".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_normal_disables_the_raise() {
        assert!(disabled_by(Some("normal")));
        assert!(disabled_by(Some(" NORMAL ")));
        assert!(!disabled_by(Some("high")));
        assert!(!disabled_by(Some("")));
        assert!(!disabled_by(None));
    }

    /// The raise reports what the kernel actually holds for the thread.
    #[cfg(target_os = "macos")]
    #[test]
    fn macos_raise_sets_user_interactive() {
        let (p, class) = std::thread::spawn(|| {
            let p = raise_current_thread();
            let mut class = libc::qos_class_t::QOS_CLASS_UNSPECIFIED;
            let mut rel = 0;
            // SAFETY: reads the calling thread's own QoS into locals.
            let rc = unsafe {
                libc::pthread_get_qos_class_np(libc::pthread_self(), &mut class, &mut rel)
            };
            assert_eq!(rc, 0);
            (p, class)
        })
        .join()
        .unwrap();
        assert_eq!(p, Priority::UserInteractive);
        assert_eq!(
            class as u32,
            libc::qos_class_t::QOS_CLASS_USER_INTERACTIVE as u32
        );
    }

    /// The raise reports what the kernel actually holds for the thread:
    /// nice -10 when permitted, an unchanged non-negative nice otherwise.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_raise_matches_the_threads_nice() {
        let (p, nice) = std::thread::spawn(|| {
            let p = raise_current_thread();
            // SAFETY: reads the calling thread's own nice value.
            let nice = unsafe {
                libc::getpriority(
                    libc::PRIO_PROCESS as _,
                    libc::syscall(libc::SYS_gettid) as libc::id_t,
                )
            };
            (p, nice)
        })
        .join()
        .unwrap();
        match p {
            Priority::Nice(n) => assert_eq!(n, nice),
            Priority::Unchanged(why) => {
                assert!(why.contains("refused"), "{why}");
                assert!(nice >= 0, "nice {nice} after a refused raise");
            }
            Priority::UserInteractive => panic!("user-interactive is macOS only"),
        }
    }
}
