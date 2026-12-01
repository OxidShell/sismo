#![allow(unsafe_code)]

use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::ptr;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering};

use libc::{c_int, c_void, siginfo_t};

use super::Plan;

/// The signals that end a process with a fault, and their file names.
const SIGNALS: [(c_int, &str); 5] = [
    (libc::SIGSEGV, "sigsegv"),
    (libc::SIGBUS, "sigbus"),
    (libc::SIGILL, "sigill"),
    (libc::SIGFPE, "sigfpe"),
    (libc::SIGABRT, "sigabrt"),
];

struct Armed {
    plan: Plan,
    dirs: Vec<CString>,
    /// One per entry of [`SIGNALS`].
    files: Vec<CString>,
}

/// The plan of the running session; null when disarmed. Old plans are
/// leaked on purpose: a handler on another thread may still read one.
static ARMED: AtomicPtr<Armed> = AtomicPtr::new(ptr::null_mut());
/// The handlers found at install, one per entry of [`SIGNALS`].
static PREVIOUS: OnceLock<[libc::sigaction; SIGNALS.len()]> = OnceLock::new();

fn c_path(path: &std::path::Path) -> Option<CString> {
    CString::new(path.as_os_str().as_bytes()).ok()
}

pub(super) fn arm(plan: Plan) {
    let dirs = plan.dirs.iter().filter_map(|dir| c_path(dir)).collect();
    let files = SIGNALS
        .iter()
        .filter_map(|(_, name)| c_path(&plan.file(name)))
        .collect::<Vec<_>>();
    if files.len() != SIGNALS.len() {
        return;
    }
    let armed = Box::into_raw(Box::new(Armed { plan, dirs, files }));
    ARMED.store(armed, Ordering::Release);
    PREVIOUS.get_or_init(install);
}

pub(super) fn disarm() {
    ARMED.store(ptr::null_mut(), Ordering::Release);
}

fn install() -> [libc::sigaction; SIGNALS.len()] {
    // SAFETY: `sigaction` is plain old data; all-zero is a valid value
    // that `sigaction(2)` overwrites.
    let mut previous: [libc::sigaction; SIGNALS.len()] = unsafe { std::mem::zeroed() };
    // SAFETY: as above.
    let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
    action.sa_sigaction = on_signal as *const () as usize;
    // On the alternate stack Rust sets up per thread, so a stack overflow
    // still gets here.
    action.sa_flags = libc::SA_SIGINFO | libc::SA_ONSTACK;
    for ((signal, _), old) in SIGNALS.iter().zip(previous.iter_mut()) {
        // SAFETY: `action.sa_mask` and both pointers are valid for the
        // call; the handler is an `extern "C"` function with the
        // `SA_SIGINFO` signature.
        unsafe {
            libc::sigemptyset(&raw mut action.sa_mask);
            libc::sigaction(*signal, &raw const action, old);
        }
    }
    previous
}

extern "C" fn on_signal(signal: c_int, info: *mut siginfo_t, _context: *mut c_void) {
    // Only the first fatal signal writes; another thread crashing
    // meanwhile goes straight to the previous handler.
    static DUMPING: AtomicBool = AtomicBool::new(false);
    let index = SIGNALS.iter().position(|(known, _)| *known == signal);
    if let Some(index) = index
        && !DUMPING.swap(true, Ordering::AcqRel)
    {
        let armed = ARMED.load(Ordering::Acquire);
        // SAFETY: plans are never freed (see `ARMED`).
        if let Some(armed) = unsafe { armed.as_ref() } {
            armed.write(index);
        }
    }
    // Hand the signal to the handler that was there before. A fault
    // repeats when this returns and reaches it; a signal that was sent
    // (`kill`, `raise`, `abort`) is raised again for it.
    // SAFETY: `PREVIOUS` holds the actions `sigaction(2)` returned; `info`
    // is the kernel's `siginfo_t` for this signal.
    unsafe {
        match (PREVIOUS.get(), index) {
            (Some(previous), Some(index)) => {
                libc::sigaction(signal, &raw const previous[index], ptr::null_mut());
            }
            _ => {
                libc::signal(signal, libc::SIG_DFL);
            }
        }
        if info.is_null() || (*info).si_code <= 0 {
            libc::raise(signal);
        }
    }
}

impl Armed {
    /// Async-signal-safe: `mkdir`, `open`, `write`, `close` and memory
    /// prepared beforehand.
    fn write(&self, index: usize) {
        let Some(file) = self.files.get(index) else {
            return;
        };
        // SAFETY: the paths are NUL-terminated strings owned by `self`;
        // `fd` is checked before use and closed once.
        unsafe {
            for dir in &self.dirs {
                libc::mkdir(dir.as_ptr(), 0o700);
            }
            let fd = libc::open(
                file.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC | libc::O_CLOEXEC,
                0o600 as libc::c_uint,
            );
            if fd < 0 {
                return;
            }
            self.plan.emit(|bytes| write_all(fd, bytes));
            libc::close(fd);
        }
    }
}

fn write_all(fd: c_int, mut bytes: &[u8]) {
    while !bytes.is_empty() {
        // SAFETY: `bytes` is valid for its length; `fd` is open.
        let written = unsafe { libc::write(fd, bytes.as_ptr().cast(), bytes.len()) };
        let Ok(written) = usize::try_from(written) else {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return;
        };
        if written == 0 {
            return;
        }
        bytes = bytes.get(written..).unwrap_or_default();
    }
}
