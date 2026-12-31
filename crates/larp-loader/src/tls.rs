//! Static TLS of an executable mapped as a DLL.
//!
//! An exe always gets TLS index 0, so title code reaches its thread-local
//! block as `mov r64, gs:[0x58]` (the thread's TLS array) followed by
//! `[r64]`, without reading `_tls_index`. Mapped as a DLL, the image gets
//! another index. By default each load calls a thunk returning the address
//! of that slot and the CRT's `_tls_index` becomes 0. On the verified retail
//! build, instructions covered by the guard plan can directly load the
//! original OS slot instead. Both paths use the same static block.

mod elide;
mod flow;
mod plan;
#[cfg(test)]
mod tests;

use std::ffi::c_void;

use anyhow::{Result, bail};
use windows_sys::Win32::System::Diagnostics::Debug::FlushInstructionCache;
use windows_sys::Win32::System::Memory::{
    MEM_COMMIT, MEM_RESERVE, PAGE_EXECUTE_READ, PAGE_EXECUTE_READWRITE, PAGE_READWRITE,
    VirtualAlloc, VirtualProtect,
};
use windows_sys::Win32::System::Threading::GetCurrentProcess;

const SCN_MEM_EXECUTE: u32 = 0x2000_0000;
const TLS64_ADDRESS_OF_INDEX: usize = 16;
/// `mov r64, gs:[0x58]` is `65 REX 8B ModRM 25 58 00 00 00`.
const LOAD_LEN: usize = 9;
const THUNK_SIZE: usize = 32;

/// The TLS index the OS gave the title's image (`u32::MAX`: none yet).
static TITLE_INDEX: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(u32::MAX);

/// The slot of the thread's TLS array that holds the title's static TLS
/// block (`gs:[0x58]` then `[index]`): what the title's `[gs:58h][0]`
/// reads once its loads are redirected. `None` before the image is mapped,
/// or if it has no static TLS.
pub fn title_tls_index() -> Option<u32> {
    let index = TITLE_INDEX.load(std::sync::atomic::Ordering::Relaxed);
    (index != u32::MAX).then_some(index)
}

/// Address of the exact RAX thunk emitted by redirect, for checking a
/// relocated instruction without following an untrusted relative call.
static RAX_THUNK: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Expected RAX load after relocation. Never inspect a candidate CALL target.
pub fn title_rax_load(at: usize) -> Option<[u8; LOAD_LEN]> {
    rax_load(
        at,
        title_tls_index()?,
        RAX_THUNK.load(std::sync::atomic::Ordering::Acquire),
    )
}

fn rax_load(at: usize, index: u32, thunk: usize) -> Option<[u8; LOAD_LEN]> {
    if index == 0 {
        return Some([0x65, 0x48, 0x8b, 4, 0x25, 0x58, 0, 0, 0]);
    }
    if thunk == 0 {
        return None;
    }
    let rel = i32::try_from(thunk as i128 - (at as i128 + 5)).ok()?;
    let mut bytes = [0xe8, 0, 0, 0, 0, 0x0f, 0x1f, 0x40, 0];
    bytes[1..5].copy_from_slice(&rel.to_le_bytes());
    Some(bytes)
}

#[cfg(test)]
mod signature_tests {
    use super::*;

    #[test]
    fn rax_signature_matches_the_real_redirect_only() {
        let at = 0x14000_4b52;
        let original = [0x65, 0x48, 0x8b, 4, 0x25, 0x58, 0, 0, 0];
        assert_eq!(rax_load(at, 0, 0), Some(original));
        assert_eq!(rax_load(at, 3, 0), None);
        assert_eq!(rax_load(at, 3, usize::MAX), None);
        for thunk in [at - 0x12345, at + 0x67890] {
            let mut mapped = original;
            let plan = plan::Plan {
                loads: vec![(0, 0)],
                ..Default::default()
            };
            assert_eq!(plan.apply(&mut mapped, 0, at, thunk).unwrap(), 1);
            let expected = rax_load(at, 3, thunk).unwrap();
            assert_eq!(mapped, expected);
            assert_ne!(rax_load(at, 3, thunk + THUNK_SIZE), Some(mapped));
            for i in 0..LOAD_LEN {
                let mut bad = mapped;
                bad[i] ^= 1;
                assert_ne!(bad, expected);
            }
        }
    }
}

#[derive(Debug, Default)]
struct Stats {
    functions: usize,
    calls: usize,
    candidate_loads: usize,
    guards_skipped: usize,
    native_guards: usize,
    slide_inlined: usize,
    cmp_je_nopped: usize,
    decoder_errors: usize,
    data_ranges: usize,
}

fn enabled(value: Option<&str>) -> bool {
    value.is_none_or(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "yes" | "on" | "true"
        )
    })
}

/// # Safety
/// The executable's static TLS slot is live on this thread. Its verified
/// first CRT callback sets the byte at offset eight before invoking any of
/// the dynamic initializers. Check it before entering the title.
pub(crate) unsafe fn check_initialized(slot: u32) -> Result<()> {
    let array: *const *const u8;
    // SAFETY: the OS initializes TEB.ThreadLocalStoragePointer and installs
    // the executable's slot before invoking a thread's TLS callbacks.
    unsafe {
        std::arch::asm!("mov {}, gs:[0x58]", out(reg) array, options(nostack, readonly, preserves_flags))
    };
    if array.is_null() {
        bail!("missing static TLS array");
    }
    // SAFETY: caller supplied the original index, before _tls_index became 0.
    let block = unsafe { array.add(slot as usize).read() };
    if block.is_null() || unsafe { block.add(8).read() } != 1 {
        bail!("dynamic TLS callback did not initialize the title slot");
    }
    Ok(())
}

/// # Safety
/// `base` is the prepared image, mapped and not yet running.
pub(crate) unsafe fn redirect(base: usize, prepared: &crate::PreparedImage) -> Result<Option<u32>> {
    let info = &prepared.info;
    let Some(tls) = &info.tls else {
        return Ok(None);
    };
    // SAFETY: as in the original loader, the OS has relocated this pointer.
    let index_at = unsafe {
        ((base + tls.directory_rva as usize + TLS64_ADDRESS_OF_INDEX) as *const usize).read()
    } as *mut u32;
    let index_rva = (index_at as usize).wrapping_sub(base);
    if index_rva > (info.size_of_image as usize).saturating_sub(4) || !index_rva.is_multiple_of(4) {
        bail!("bad static TLS index address");
    }
    // SAFETY: checked aligned image slot, already assigned by the OS.
    let index = unsafe { index_at.read() };
    TITLE_INDEX.store(index, std::sync::atomic::Ordering::Relaxed);
    if index == 0 {
        return Ok(None);
    }
    if index > (i32::MAX as u32) / 8 {
        bail!("TLS index outside disp32");
    }
    let thunks = thunks(near(base, info.size_of_image as usize)?, index)?;
    RAX_THUNK.store(thunks, std::sync::atomic::Ordering::Release);
    let on = enabled(std::env::var("LARP_TLS_ELIDE").ok().as_deref());
    let mut eager = None;
    for section in info
        .sections
        .iter()
        .filter(|s| s.characteristics & SCN_MEM_EXECUTE != 0)
    {
        let start = base + section.rva as usize;
        let len = section.virtual_size as usize;
        if len == 0 {
            continue;
        }
        if section
            .rva
            .checked_add(section.virtual_size)
            .is_none_or(|end| end > info.size_of_image)
        {
            bail!("code outside TLS image");
        }
        // SAFETY: bounded mapped executable code, before any title thread.
        let original = unsafe { std::slice::from_raw_parts(start as *const u8, len) };
        let plan = plan::Plan::build(prepared, section.rva, original, index_rva as u32, index, on)?;
        let mut old = 0;
        // SAFETY: the section is part of the mapped image.
        if unsafe { VirtualProtect(start as _, len, PAGE_EXECUTE_READWRITE, &mut old) } == 0 {
            bail!(
                "VirtualProtect(code) failed: {}",
                std::io::Error::last_os_error()
            );
        }
        // SAFETY: writable now, and no title code runs yet.
        let code = unsafe { std::slice::from_raw_parts_mut(start as *mut u8, len) };
        let result = plan.apply(code, section.rva, start, thunks);
        // SAFETY: restore protection even if validating a rel32 failed.
        if unsafe { VirtualProtect(start as _, len, old, &mut old) } == 0 {
            bail!(
                "restoring TLS code protection: {}",
                std::io::Error::last_os_error()
            );
        }
        // SAFETY: this is our process's newly written code range.
        if unsafe { FlushInstructionCache(GetCurrentProcess(), start as _, len) } == 0 {
            bail!("flushing TLS code: {}", std::io::Error::last_os_error());
        }
        let remaining = result?;
        if plan.eager {
            eager = Some(index);
        }
        let s = &plan.stats;
        let elided = plan.loads.len() - remaining;
        tracing::info!(
            enabled = on,
            index,
            functions = s.functions,
            init_calls = s.calls,
            elided,
            remaining,
            guards_skipped = s.guards_skipped,
            native_guards = s.native_guards,
            slide_inlined = s.slide_inlined,
            cmp_je_nopped = s.cmp_je_nopped,
            skipped = s.candidate_loads.saturating_sub(elided),
            data_ranges = s.data_ranges,
            decoder_errors = s.decoder_errors,
            "static TLS (LARP_TLS_ELIDE)"
        );
    }
    // SAFETY: all remaining scaled loads consume an adjusted array pointer.
    unsafe { index_at.write(0) };
    Ok(eager)
}

/// Fills `block` with one thunk per register: `mov r, gs:[0x58];
/// lea r, [r + index * 8]; ret` (flags untouched, like the load it replaces).
fn thunks(block: *mut u8, index: u32) -> Result<usize> {
    let disp = (index * 8).to_le_bytes();
    for reg in 0..16u8 {
        let (r, low) = (reg >> 3, reg & 7);
        let mut code = vec![0x65, 0x48 | r << 2, 0x8B, low << 3 | 4, 0x25, 0x58, 0, 0, 0];
        code.extend([0x48 | r << 2 | r, 0x8D, 0x80 | low << 3 | low]);
        if low == 4 {
            code.push(0x24); // SIB: [r12 + disp32]
        }
        code.extend(disp);
        code.push(0xC3);
        // SAFETY: `block` holds 16 thunks and is still writable.
        unsafe {
            std::ptr::copy_nonoverlapping(
                code.as_ptr(),
                block.add(usize::from(reg) * THUNK_SIZE),
                code.len(),
            )
        };
    }
    let mut old = 0;
    // SAFETY: `block` is our allocation of one page.
    if unsafe { VirtualProtect(block as _, 4096, PAGE_EXECUTE_READ, &mut old) } == 0 {
        bail!(
            "VirtualProtect(TLS thunks) failed: {}",
            std::io::Error::last_os_error()
        );
    }
    Ok(block as usize)
}

/// One writable page within `rel32` reach of `[base, base + size)`. Leaked:
/// title code calls into it for the life of the process (these thunks, and
/// the blocks of `crate::detour`).
pub(crate) fn near(base: usize, size: usize) -> Result<*mut u8> {
    near_block(base, size, 4096)
}

/// `len` writable, zeroed bytes within `rel32` reach of `[base, base +
/// size)`, leaked like [`near`]'s page.
pub(crate) fn near_block(base: usize, size: usize, len: usize) -> Result<*mut u8> {
    const GRANULE: usize = 0x1_0000;
    // The search spans 1 GiB each side, so every call site stays in reach.
    if size >= 1 << 30 {
        bail!("image too large for a page of ours within rel32 reach");
    }
    let above = (base + size).next_multiple_of(GRANULE);
    for k in 0..(1usize << 14) {
        for hint in [
            base.checked_sub(len.next_multiple_of(GRANULE) + k * GRANULE),
            Some(above + k * GRANULE),
        ] {
            let Some(hint) = hint else { continue };
            // SAFETY: a fresh allocation at a free address, or null.
            let p = unsafe {
                VirtualAlloc(
                    hint as *const c_void,
                    len,
                    MEM_COMMIT | MEM_RESERVE,
                    PAGE_READWRITE,
                )
            };
            if !p.is_null() {
                return Ok(p.cast());
            }
        }
    }
    bail!("no free page near the image")
}
