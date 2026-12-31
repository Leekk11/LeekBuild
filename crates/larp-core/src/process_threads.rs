//! Process-local thread enumeration. Keep the actual handles through use so
//! thread-ID reuse cannot redirect stack inspection or scheduling changes.
//! NtGetNextThread loop adapted from recompdev/tequila Classic, busythreads.rs
//! (GPL-3.0-or-later), with runtime resolution and a checked Toolhelp fallback.

use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr::null_mut;
use std::sync::OnceLock;
use windows_sys::Win32::Foundation::{HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleA, GetProcAddress};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentProcessId, GetProcessIdOfThread, GetThreadId, OpenThread,
    THREAD_QUERY_LIMITED_INFORMATION,
};

type Next = unsafe extern "system" fn(HANDLE, HANDLE, u32, u32, u32, *mut HANDLE) -> i32;
const NO_MORE_ENTRIES: i32 = 0x8000_001a_u32 as i32;

fn resolve() -> Option<Next> {
    // SAFETY: ntdll remains loaded for the process lifetime. The system ABI
    // and signature are those of NtGetNextThread in the NT headers.
    unsafe {
        let dll = GetModuleHandleA(c"ntdll.dll".as_ptr().cast());
        if dll.is_null() {
            return None;
        }
        let proc = GetProcAddress(dll, c"NtGetNextThread".as_ptr().cast())?;
        Some(std::mem::transmute::<
            unsafe extern "system" fn() -> isize,
            Next,
        >(proc))
    }
}

/// Threads of this process accessible with the requested rights, including
/// the caller. All handles also permit limited queries for identity checks.
pub fn current(access: u32) -> Vec<(u32, OwnedHandle)> {
    static NEXT: OnceLock<Option<Next>> = OnceLock::new();
    enumerate(
        *NEXT.get_or_init(resolve),
        access | THREAD_QUERY_LIMITED_INFORMATION,
    )
}

fn enumerate(next: Option<Next>, access: u32) -> Vec<(u32, OwnedHandle)> {
    next.and_then(|f| native(f, access))
        .unwrap_or_else(|| toolhelp(access))
}

fn native(next: Next, access: u32) -> Option<Vec<(u32, OwnedHandle)>> {
    let mut threads = Vec::new();
    let mut previous = null_mut();
    loop {
        let mut handle = null_mut();
        // SAFETY: previous is null or owned by threads, and the kernel
        // writes the next handle into a local variable only on success.
        let status = unsafe { next(GetCurrentProcess(), previous, access, 0, 0, &mut handle) };
        if status == NO_MORE_ENTRIES {
            return Some(threads);
        }
        if status != 0 || handle.is_null() || handle == INVALID_HANDLE_VALUE {
            return None; // drop any partial result before retrying, never visit twice
        }
        // SAFETY: this call transferred a fresh thread handle with query access.
        let (id, owned) = unsafe { (GetThreadId(handle), OwnedHandle::from_raw_handle(handle)) };
        if id == 0 {
            return None;
        }
        threads.push((id, owned));
        previous = handle;
    }
}

fn toolhelp(access: u32) -> Vec<(u32, OwnedHandle)> {
    let mut threads = Vec::new();
    // SAFETY: the snapshot and each successfully opened handle have one
    // owner. Check PID again after OpenThread in case the snapshot is stale.
    unsafe {
        let process = GetCurrentProcessId();
        let raw = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
        if raw == INVALID_HANDLE_VALUE || raw.is_null() {
            return threads;
        }
        let snapshot = OwnedHandle::from_raw_handle(raw);
        let mut entry = THREADENTRY32 {
            dwSize: size_of::<THREADENTRY32>() as u32,
            ..Default::default()
        };
        let mut more = Thread32First(snapshot.as_raw_handle(), &mut entry);
        while more != 0 {
            let id = entry.th32ThreadID;
            if entry.th32OwnerProcessID == process && id != 0 {
                let thread = OpenThread(access, 0, id);
                if !thread.is_null() {
                    let owned = OwnedHandle::from_raw_handle(thread);
                    if GetProcessIdOfThread(thread) == process {
                        threads.push((id, owned));
                    }
                }
            }
            entry.dwSize = size_of::<THREADENTRY32>() as u32;
            more = Thread32Next(snapshot.as_raw_handle(), &mut entry);
        }
    }
    threads
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::System::Threading::GetCurrentThreadId;

    fn check(threads: Vec<(u32, OwnedHandle)>) {
        // SAFETY: plain queries on handles held throughout the test.
        unsafe {
            let me = GetCurrentThreadId();
            assert_eq!(threads.iter().filter(|(id, _)| *id == me).count(), 1);
            for (id, thread) in threads {
                assert_eq!(GetThreadId(thread.as_raw_handle()), id);
                assert_eq!(
                    GetProcessIdOfThread(thread.as_raw_handle()),
                    GetCurrentProcessId()
                );
            }
        }
    }

    #[test]
    fn native_walk_owns_the_threads_in_this_process() {
        if let Some(next) = resolve() {
            check(native(next, THREAD_QUERY_LIMITED_INFORMATION).unwrap());
        }
        check(current(0));
    }

    #[test]
    fn unavailable_and_failed_exports_fall_back_to_checked_handles() {
        unsafe extern "system" fn unavailable(
            _: HANDLE,
            _: HANDLE,
            _: u32,
            _: u32,
            _: u32,
            _: *mut HANDLE,
        ) -> i32 {
            0xc000_0002_u32 as i32
        }
        check(enumerate(None, THREAD_QUERY_LIMITED_INFORMATION));
        check(enumerate(
            Some(unavailable),
            THREAD_QUERY_LIMITED_INFORMATION,
        ));
    }
}
