//! scpm: a fast, package-manager-first workspace tool for Scala.
//!
//! See `internal-docs/design.md` in the repository for the design this crate implements.

// Diagnostics are deliberately rich values; they are only built on error paths.
#![allow(clippy::result_large_err)]

pub mod aot;
pub mod bsp;
pub mod cache;
pub mod cli;
pub mod compile;
pub mod config;
pub mod convert;
pub mod coord;
pub mod credentials;
pub mod daemon;
pub mod diag;
pub mod doctor;
pub mod explain;
pub mod fetch;
pub mod filter;
pub mod foreign;
pub mod graph;
pub mod helpers;
pub mod ide;
pub mod init;
pub mod install;
pub mod journal;
pub mod lockfile;
pub mod machine;
pub mod mcp;
pub mod merge;
pub mod natives;
pub mod platform;
pub mod repo;
pub mod report;
pub mod resolver;
pub mod rpc;
pub mod selector;
pub mod semver;
pub mod system;
pub mod testing;
pub mod version;
pub mod why;
pub mod worker;
pub mod workspace;
pub mod worktree;
pub mod yaml_blocks;

/// Locks a mutex, recovering its guard if a panicking thread poisoned it.
pub(crate) fn lock<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The protocol channel for stdio servers (`scpm bsp`, `scpm mcp`): the real stdout, moved to a
/// private close-on-exec descriptor, with descriptor 1 pointed at stderr so stray output (ours or
/// a child's) cannot corrupt the protocol stream (on Unix).
///
/// On Unix, the fd 1 redirection persists for the lifetime of the process.
pub(crate) fn protocol_stdout() -> Box<dyn std::io::Write + Send> {
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::fd::FromRawFd;
        let _ = std::io::stdout().flush();
        // SAFETY: fcntl/dup2 on this process's standard descriptors; F_DUPFD_CLOEXEC atomically
        // creates a private close-on-exec descriptor owned by the returned File alone.
        unsafe {
            let fd = libc::fcntl(1, libc::F_DUPFD_CLOEXEC, 3);
            if fd >= 0 {
                if libc::dup2(2, 1) >= 0 {
                    return Box::new(std::fs::File::from_raw_fd(fd));
                }
                libc::close(fd);
            }
        }
    }
    Box::new(std::io::stdout())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lock_recovers_after_poison() {
        let m = std::sync::Mutex::new(1);
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut g = m.lock().unwrap();
            *g = 2;
            panic!("poison");
        }));
        assert!(m.is_poisoned());
        assert_eq!(*lock(&m), 2);
    }
}
