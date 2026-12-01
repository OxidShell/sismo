//! Fatal signals (Unix) and unhandled exceptions (Windows): the flight
//! recorder goes to the dump directory before the process dies, then the
//! handler that was there before runs (the OS default with its core dump
//! or crash dialog, Rust's stack overflow guard).
//!
//! A crash handler can do little safely: no allocation, no blocking lock.
//! Everything it needs is prepared when sismo is installed (the file
//! names, the directories to create, the file header), the ring is only
//! try-locked, and its snapshot of definitions is kept fresh by the
//! collector. Events still buffered on their threads (at most a seal
//! interval) are lost.

#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, TryLockError};

use sismo_format::FileWriter;

use crate::sink::RingBuffer;

/// What a crash handler needs, built at install.
struct Plan {
    /// Directories to create, outermost first: the ones missing at install.
    dirs: Vec<PathBuf>,
    /// `<dir>/<stem>-`: the handler's file names continue with the
    /// signal or exception name and [`crate::crash::CRASH_SUFFIX`].
    prefix: PathBuf,
    /// The `.sismo` file header.
    header: Vec<u8>,
    ring: Arc<Mutex<RingBuffer>>,
}

impl Plan {
    fn new(dir: &Path, stem: &str, ring: Arc<Mutex<RingBuffer>>) -> Option<Self> {
        let mut dirs: Vec<PathBuf> = dir
            .ancestors()
            .take_while(|ancestor| !ancestor.as_os_str().is_empty() && !ancestor.exists())
            .map(Path::to_path_buf)
            .collect();
        dirs.reverse();
        let header = FileWriter::new(Vec::new()).ok()?.into_inner();
        Some(Self {
            dirs,
            prefix: dir.join(format!("{stem}-")),
            header,
            ring,
        })
    }

    /// The path of the dump for `what` (`sigsegv`, `access-violation`).
    fn file(&self, what: &str) -> PathBuf {
        let mut name = self.prefix.clone().into_os_string();
        name.push(what);
        name.push(crate::crash::CRASH_SUFFIX);
        PathBuf::from(name)
    }

    /// Every byte of the dump, in order, through `write`; the history only
    /// when the ring is free (the crash may have hit while it was held).
    fn emit(&self, mut write: impl FnMut(&[u8])) {
        write(&self.header);
        let ring = match self.ring.try_lock() {
            Ok(ring) => ring,
            Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
            Err(TryLockError::WouldBlock) => return,
        };
        ring.raw_chunks().for_each(write);
    }
}

/// Arms the handlers for this session's ring; the first call installs
/// them, later ones (a new session after a shutdown) only swap the plan.
pub(crate) fn arm(dir: &Path, stem: &str, ring: Arc<Mutex<RingBuffer>>) {
    let Some(plan) = Plan::new(dir, stem, ring) else {
        return;
    };
    #[cfg(unix)]
    unix::arm(plan);
    #[cfg(windows)]
    windows::arm(plan);
}

/// The session ended: a later crash writes nothing.
pub(crate) fn disarm() {
    #[cfg(unix)]
    unix::disarm();
    #[cfg(windows)]
    windows::disarm();
}
