#![allow(unsafe_code)]

use std::os::windows::ffi::OsStrExt;
use std::ptr;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering};

use windows_sys::Win32::Foundation::{
    CloseHandle, EXCEPTION_ACCESS_VIOLATION, EXCEPTION_ILLEGAL_INSTRUCTION,
    EXCEPTION_INT_DIVIDE_BY_ZERO, EXCEPTION_STACK_OVERFLOW, GENERIC_WRITE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{
    CREATE_ALWAYS, CreateDirectoryW, CreateFileW, FILE_ATTRIBUTE_NORMAL, WriteFile,
};
use windows_sys::Win32::System::Diagnostics::Debug::{
    EXCEPTION_POINTERS, LPTOP_LEVEL_EXCEPTION_FILTER, SetUnhandledExceptionFilter,
};

use super::Plan;

/// Exception codes with a file name of their own; anything else is
/// `exception`.
const EXCEPTIONS: [(i32, &str); 4] = [
    (EXCEPTION_ACCESS_VIOLATION, "access-violation"),
    (EXCEPTION_STACK_OVERFLOW, "stack-overflow"),
    (EXCEPTION_ILLEGAL_INSTRUCTION, "illegal-instruction"),
    (EXCEPTION_INT_DIVIDE_BY_ZERO, "divide-by-zero"),
];
const OTHER: &str = "exception";
/// Let the next filter, then Windows Error Reporting, handle it.
const EXCEPTION_CONTINUE_SEARCH: i32 = 0;

struct Armed {
    plan: Plan,
    /// NUL-terminated UTF-16 paths.
    dirs: Vec<Vec<u16>>,
    /// One per entry of [`EXCEPTIONS`], then [`OTHER`].
    files: Vec<Vec<u16>>,
}

/// The plan of the running session; null when disarmed. Old plans are
/// leaked on purpose: a filter on another thread may still read one.
static ARMED: AtomicPtr<Armed> = AtomicPtr::new(ptr::null_mut());
/// The filter found at install.
static PREVIOUS: OnceLock<LPTOP_LEVEL_EXCEPTION_FILTER> = OnceLock::new();

fn wide(path: &std::path::Path) -> Vec<u16> {
    path.as_os_str().encode_wide().chain(Some(0)).collect()
}

pub(super) fn arm(plan: Plan) {
    let dirs = plan.dirs.iter().map(|dir| wide(dir)).collect();
    let files = EXCEPTIONS
        .iter()
        .map(|(_, name)| *name)
        .chain(Some(OTHER))
        .map(|name| wide(&plan.file(name)))
        .collect();
    let armed = Box::into_raw(Box::new(Armed { plan, dirs, files }));
    ARMED.store(armed, Ordering::Release);
    // SAFETY: `on_exception` has the filter signature and lives forever.
    PREVIOUS.get_or_init(|| unsafe { SetUnhandledExceptionFilter(Some(on_exception)) });
}

pub(super) fn disarm() {
    ARMED.store(ptr::null_mut(), Ordering::Release);
}

unsafe extern "system" fn on_exception(info: *const EXCEPTION_POINTERS) -> i32 {
    static DUMPING: AtomicBool = AtomicBool::new(false);
    if !DUMPING.swap(true, Ordering::AcqRel) {
        // SAFETY: Windows passes valid exception pointers to the filter.
        let code = unsafe { info.as_ref() }
            .and_then(|info| unsafe { info.ExceptionRecord.as_ref() })
            .map_or(0, |record| record.ExceptionCode);
        let index = EXCEPTIONS
            .iter()
            .position(|(known, _)| *known == code)
            .unwrap_or(EXCEPTIONS.len());
        let armed = ARMED.load(Ordering::Acquire);
        // SAFETY: plans are never freed (see `ARMED`).
        if let Some(armed) = unsafe { armed.as_ref() } {
            armed.write(index);
        }
    }
    match PREVIOUS.get().copied().flatten() {
        // SAFETY: the filter that was installed before ours.
        Some(previous) => unsafe { previous(info) },
        None => EXCEPTION_CONTINUE_SEARCH,
    }
}

impl Armed {
    /// Plain Win32 calls on memory prepared beforehand; nothing allocates.
    fn write(&self, index: usize) {
        let Some(file) = self.files.get(index) else {
            return;
        };
        // SAFETY: the paths are NUL-terminated UTF-16 strings owned by
        // `self`; the handle is checked before use and closed once.
        unsafe {
            for dir in &self.dirs {
                CreateDirectoryW(dir.as_ptr(), ptr::null());
            }
            let handle = CreateFileW(
                file.as_ptr(),
                GENERIC_WRITE,
                0,
                ptr::null(),
                CREATE_ALWAYS,
                FILE_ATTRIBUTE_NORMAL,
                ptr::null_mut(),
            );
            if handle == INVALID_HANDLE_VALUE {
                return;
            }
            self.plan.emit(|mut bytes| {
                while !bytes.is_empty() {
                    let mut written = 0;
                    let len = u32::try_from(bytes.len()).unwrap_or(u32::MAX);
                    let ok = WriteFile(
                        handle,
                        bytes.as_ptr(),
                        len,
                        &raw mut written,
                        ptr::null_mut(),
                    );
                    if ok == 0 || written == 0 {
                        return;
                    }
                    bytes = bytes.get(written as usize..).unwrap_or_default();
                }
            });
            CloseHandle(handle);
        }
    }
}
