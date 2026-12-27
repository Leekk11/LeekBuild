//! The allocator must survive Windows giving its first thread's id to a new
//! thread (#4589). An overlay or another injected thread can run before
//! `main`. mimalloc then takes that thread for the main one. Its heap is torn
//! down when the thread ends, and a later thread at the same TEB address got
//! that heap back and read through a null pointer.
//!
//! The test starts itself suspended and calls `CreateRemoteThread` on that
//! copy, because a thread has to run before `main`. Security software may flag
//! this. It touches no other process.
#![cfg(windows)]

use std::ffi::c_void;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};
use std::ptr::{null, null_mut};

use windows_sys::Wdk::System::Threading::{NtQueryInformationThread, ThreadBasicInformation};
use windows_sys::Win32::Foundation::{HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
};
use windows_sys::Win32::System::Threading::{
    CREATE_SUSPENDED, CreateRemoteThread, OpenThread, ResumeThread, Sleep, THREAD_SUSPEND_RESUME,
    WaitForSingleObject,
};

// The same allocator as `leek_build.exe` (`src/main.rs` `HEAP`).
#[global_allocator]
static HEAP: mimalloc::MiMalloc = mimalloc::MiMalloc;

const CHILD: &str = "LEEK_BUILD_TEST_ALLOCATOR_CHILD";
const TEST: &str = "new_thread_can_reuse_the_first_threads_id";

#[test]
fn new_thread_can_reuse_the_first_threads_id() {
    if std::env::var_os(CHILD).is_some() {
        return start_threads();
    }
    let mut child = Command::new(std::env::current_exe().unwrap())
        // One test thread keeps libtest on the main thread, so every other
        // thread of the child is one `start_threads` made and reported.
        .args(["--exact", TEST, "--nocapture", "--test-threads=1"])
        .env(CHILD, "1")
        .creation_flags(CREATE_SUSPENDED)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let main = only_thread(child.id());
    let Some(first) = run_first_thread(child.as_raw_handle()) else {
        let _ = child.kill();
        panic!("could not run a thread ahead of the child's main thread");
    };
    // SAFETY: the child's initial thread, suspended by `CREATE_SUSPENDED`.
    assert_ne!(unsafe { ResumeThread(main.as_raw_handle()) }, u32::MAX);

    let output = child.wait_with_output().unwrap();
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{}\n{text}", output.status);
    let reused = format!("teb {first:#x}");
    assert!(
        text.lines().any(|line| line == reused),
        "Windows never reused {first:#x}\n{text}"
    );
}

/// Allocates on many short threads and prints each one's TEB address.
fn start_threads() {
    println!();
    for _ in 0..40 {
        let batch: Vec<_> = (0..8)
            .map(|_| std::thread::spawn(|| Box::new(teb())))
            .collect();
        for thread in batch {
            println!("teb {:#x}", *thread.join().unwrap());
        }
    }
}

fn teb() -> usize {
    let teb;
    // SAFETY: reads the calling thread's own TEB address (`NT_TIB.Self`).
    unsafe { std::arch::asm!("mov {}, gs:[0x30]", out(reg) teb, options(nostack, readonly)) };
    teb
}

/// `THREAD_BASIC_INFORMATION` (ntddk).
#[repr(C)]
struct BasicInfo {
    exit_status: i32,
    teb: usize,
    client_id: [usize; 2],
    affinity: usize,
    priority: i32,
    base_priority: i32,
}

/// Runs a thread to its end in a process whose main thread has not started,
/// and returns its TEB address.
fn run_first_thread(process: HANDLE) -> Option<usize> {
    // SAFETY: `Sleep` takes one integer, as a thread's start routine does, and
    // kernel32 is mapped at the same address in every process.
    unsafe {
        let start: unsafe extern "system" fn(*mut c_void) -> u32 =
            std::mem::transmute(Sleep as unsafe extern "system" fn(u32));
        // Suspended first: a thread that has ended no longer has a TEB address.
        let flags = CREATE_SUSPENDED;
        let raw = CreateRemoteThread(process, null(), 0, Some(start), null(), flags, null_mut());
        if raw.is_null() {
            return None;
        }
        let thread = OwnedHandle::from_raw_handle(raw);
        let mut info: BasicInfo = std::mem::zeroed();
        let size = size_of_val(&info) as u32;
        let status = NtQueryInformationThread(
            thread.as_raw_handle(),
            ThreadBasicInformation,
            (&raw mut info).cast(),
            size,
            null_mut(),
        );
        let ran = ResumeThread(thread.as_raw_handle()) != u32::MAX
            && WaitForSingleObject(thread.as_raw_handle(), 30_000) == WAIT_OBJECT_0;
        (status == 0 && info.teb != 0 && ran).then_some(info.teb)
    }
}

/// The one thread of a process created suspended.
fn only_thread(process: u32) -> OwnedHandle {
    // SAFETY: a snapshot handle owned here, and an entry with its size set.
    unsafe {
        let raw = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
        assert_ne!(raw, INVALID_HANDLE_VALUE);
        let threads = OwnedHandle::from_raw_handle(raw);
        let mut entry: THREADENTRY32 = std::mem::zeroed();
        entry.dwSize = size_of::<THREADENTRY32>() as u32;
        let mut more = Thread32First(threads.as_raw_handle(), &mut entry);
        while more != 0 && entry.th32OwnerProcessID != process {
            more = Thread32Next(threads.as_raw_handle(), &mut entry);
        }
        assert_ne!(more, 0, "the child has no thread");
        let thread = OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID);
        assert!(!thread.is_null());
        OwnedHandle::from_raw_handle(thread)
    }
}
