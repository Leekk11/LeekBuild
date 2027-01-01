//! Faults of the engine's that are put right as they happen, by the handler of crashes (`larp_loader`): nothing of its code is changed for them.
//! Each is on unless its variable turns it off, as in Leek Build (`apps/larp/src/run.rs`).

fn off(name: &str) -> bool {
    is_off(std::env::var(name).ok().as_deref())
}

fn is_off(value: Option<&str>) -> bool {
    value.is_some_and(|v| v.trim() == "0")
}

pub(super) fn install(base: usize) {
    let build = crate::title::BUILD;
    // A mission's script that reads past what a parachute has.
    // (It takes one call of one mission, by its program, its place in it and its arguments.)
    if off("LARP_PARACHUTE_GUARD") {
        tracing::info!("the parachute mission's guard: off (LARP_PARACHUTE_GUARD=0)");
    } else {
        let on = larp_loader::enable_parachute_guard(build, base);
        tracing::info!("the parachute mission's guard: {}", if on { "on" } else { "not for this program" });
    }
    // A script that asks a field of no object. (A call on one: `larp_loader::answer_gone_objects`, from `start.rs`.)
    if off("LARP_SCRIPT_GUARD") {
        tracing::info!("a script's field of no object: left to crash (LARP_SCRIPT_GUARD=0)");
    } else {
        let on = larp_loader::enable_script_guard(build, base);
        tracing::info!("a script's field of no object: {}", if on { "reads as zero" } else { "left to crash, not for this program" });
    }
    // A query that resolves the player handle and reads `[rax+0x2b8]` without checking for NULL
    // (can fire before the world spawns when a host runs script hooks on the first tick).
    if build == crate::title::BUILD && !off("LARP_PED_FIELD_GUARD") {
        // SAFETY: by contract, before the title starts; `change` verifies all 23 original bytes first.
        match unsafe { super::change(base, PED_FIELD_AT, &PED_FIELD_HAS, &PED_FIELD_GETS, "a null-checked entity field read") } {
            Ok(()) => tracing::info!("the engine: entity field guard at +{PED_FIELD_AT:#x} in place"),
            Err(error) => tracing::warn!(%error, "the engine: skipping entity field guard"),
        }
    }
    // Pool entry lookup (`+0x08dc480`) and its refill wrapper (`+0x186a7b0`) read `[rcx+8]`
    // without checking that it is a valid user-mode pointer. When a mod (e.g. GTA6Bridge continuous
    // cheats) passes a recycled/non-pool object whose `+0x8` holds a small integer like `0x101` or `0x3`,
    // `+0x186a7dc` and `+0xd5dd63` fault with `0xc0000005`. Guard both sites so invalid objects exit
    // cleanly without entering the loop or tail call. Off with `LARP_POOL_ENTRY_GUARD=0`.
    if off("LARP_POOL_ENTRY_GUARD") {
        tracing::info!("the engine: pool entry pointer guard: off (LARP_POOL_ENTRY_GUARD=0)");
    } else if build == crate::title::BUILD {
        // SAFETY: by contract, before the title starts; `call_stub` verifies all original bytes first.
        let lookup = unsafe { larp_loader::call_stub(base + POOL_ENTRY_AT, &POOL_ENTRY_OLD, &POOL_ENTRY_STUB) };
        let refill = unsafe { larp_loader::call_stub(base + POOL_REFILL_AT, &POOL_REFILL_OLD, &POOL_REFILL_STUB) };
        match (lookup, refill) {
            (Ok(()), Ok(())) => tracing::info!(
                "the engine: pool entry pointer guards at +{POOL_ENTRY_AT:#x} and +{POOL_REFILL_AT:#x} in place (LARP_POOL_ENTRY_GUARD=0 turns them off)"
            ),
            (a, b) => tracing::warn!(lookup = ?a, refill = ?b, "the engine: pool entry pointer guard not fully installed"),
        }
    }
}

const POOL_REFILL_AT: usize = 0x0186_A7B0;
const POOL_REFILL_OLD: [u8; 5] = [
    0x41, 0x56, // push r14
    0x56, // push rsi
    0x57, // push rdi
    0x53, // push rbx
];
/// Called at entry to `+0x186a7b0` (`[rsp]` = `+0x186a7b5`, `[rsp+8]` = caller return address).
/// If `rcx` is not a valid user-mode pointer, or `count ([rcx+4]) != 0` while `data ([rcx+8])` is
/// not a valid user-mode pointer (`0x10000..0x0000_8000_0000_0000`), aborts `+0x186a7b0` cleanly
/// before the `+0x08dc480` lookup, `+0x0d5dd60` loop, and `+0x08dc4a0` tail call.
const POOL_REFILL_STUB: [u8; 48] = [
    0x48, 0x89, 0xC8, // 0:  mov rax, rcx
    0x48, 0xC1, 0xE8, 0x10, // 3:  shr rax, 16 (ZF=1 iff rcx < 0x10000)
    0x74, 0x23, // 7:  jz bad (+35 -> 44)
    0x48, 0xC1, 0xE8, 0x1F, // 9:  shr rax, 31 (ZF=0 iff rcx >= 0x0000_8000_0000_0000)
    0x75, 0x1D, // 13: jnz bad (+29 -> 44); fallthrough guarantees rax == 0
    0x0B, 0x41, 0x04, // 15: or eax, dword ptr [rcx+4] (ZF=1 iff count == 0, since eax == 0)
    0x74, 0x10, // 18: je ok (+16 -> 36)
    0x48, 0x8B, 0x41, 0x08, // 20: mov rax, qword ptr [rcx+8]
    0x48, 0xC1, 0xE8, 0x10, // 24: shr rax, 16
    0x74, 0x0E, // 28: jz bad (+14 -> 44)
    0x48, 0xC1, 0xE8, 0x1F, // 30: shr rax, 31
    0x75, 0x08, // 34: jnz bad (+8 -> 44)
    // ok (36):
    0x58, // 36: pop rax (+0x186a7b5)
    0x41, 0x56, // 37: push r14
    0x56, // 39: push rsi
    0x57, // 40: push rdi
    0x53, // 41: push rbx
    0xFF, 0xE0, // 42: jmp rax
    // bad (44):
    0x58, // 44: pop rax (discard +0x186a7b5)
    0x31, 0xC0, // 45: xor eax, eax
    0xC3, // 47: ret
];

const POOL_ENTRY_AT: usize = 0x008D_C494;
const POOL_ENTRY_OLD: [u8; 8] = [
    0x48, 0x8D, 0x04, 0x82, // lea rax, [rdx+rax*4]
    0x48, 0x03, 0x41, 0x08, // add rax, qword ptr [rcx+8]
];
/// Validates `[rcx+8]` is a canonical user-mode pointer (`0x10000..0x0000_8000_0000_0000`)
/// using only `rax` and `rdx` (both already clobbered by `+0x08dc480`), returning NULL otherwise.
const POOL_ENTRY_STUB: [u8; 37] = [
    0x8D, 0x14, 0x82, // lea edx, [rdx+rax*4]
    0x48, 0x8B, 0x41, 0x08, // mov rax, qword ptr [rcx+8]
    0x48, 0x3D, 0x00, 0x00, 0x01, 0x00, // cmp rax, 0x10000
    0x72, 0x13, // jb bad (+19 -> offset 34)
    0x48, 0xC1, 0xC8, 0x2F, // ror rax, 47
    0xA9, 0xFF, 0xFF, 0x01, 0x00, // test eax, 0x1FFFF
    0x75, 0x08, // jnz bad (+8 -> offset 34)
    0x48, 0xC1, 0xC0, 0x2F, // rol rax, 47
    0x48, 0x01, 0xD0, // add rax, rdx
    0xC3, // ret
    0x31, 0xC0, // bad: xor eax, eax
    0xC3, // ret
];

const PED_FIELD_AT: usize = 0x020F_36D9;
const PED_FIELD_HAS: [u8; 23] = [
    0x8B, 0x80, 0xB8, 0x02, 0x00, 0x00, // mov eax, [rax+2b8h]
    0x48, 0x83, 0xC4, 0x30, // add rsp, 30h
    0x5E, // pop rsi
    0xC3, // ret
    0xCC, 0xCC, 0xCC, 0xCC, 0xCC, 0xCC, 0xCC, 0xCC, 0xCC, 0xCC, 0xCC, // padding
];
const PED_FIELD_GETS: [u8; 23] = [
    0x48, 0x85, 0xC0, // test rax, rax
    0x74, 0x06, // jz done (returns 0)
    0x8B, 0x80, 0xB8, 0x02, 0x00, 0x00, // mov eax, [rax+2b8h]
    0x48, 0x83, 0xC4, 0x30, // done: add rsp, 30h
    0x5E, // pop rsi
    0xC3, // ret
    0xCC, 0xCC, 0xCC, 0xCC, 0xCC, 0xCC, // padding
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ped_field_patch_returns_zero_on_null_and_field_otherwise() {
        use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_EXECUTE_READWRITE, VirtualAlloc, VirtualFree};
        let mut code = vec![0x56, 0x48, 0x83, 0xEC, 0x30, 0x48, 0x89, 0xC8]; // push rsi; sub rsp, 30h; mov rax, rcx
        code.extend(PED_FIELD_GETS);
        let mut obj = vec![0u8; 0x2C0];
        obj[0x2B8..0x2BC].copy_from_slice(&0x1234_5678u32.to_le_bytes());
        unsafe {
            let page = VirtualAlloc(std::ptr::null(), code.len(), MEM_COMMIT | MEM_RESERVE, PAGE_EXECUTE_READWRITE);
            assert!(!page.is_null());
            page.cast::<u8>().copy_from_nonoverlapping(code.as_ptr(), code.len());
            let f: extern "system" fn(*const u8) -> u32 = std::mem::transmute(page);
            assert_eq!(f(std::ptr::null()), 0);
            assert_eq!(f(obj.as_ptr()), 0x1234_5678);
            VirtualFree(page, 0, MEM_RELEASE);
        }
    }

    #[test]
    fn pool_entry_stub_guards_invalid_pointers_and_preserves_valid_lookups() {
        use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_EXECUTE_READWRITE, VirtualAlloc, VirtualFree};
        // Full 0x08dc480 body with the tail calling POOL_ENTRY_STUB inline:
        //   mov edx, [rcx+4]; test edx, edx; je zero;
        //   movzx eax, byte ptr [rcx+44h]; cmp edx, eax; jbe zero;
        //   mov edx, eax; shl edx, 6;
        //   <POOL_ENTRY_STUB>
        // zero: xor eax, eax; ret
        let mut code = vec![
            0x8B, 0x51, 0x04, // mov edx, [rcx+4]
            0x85, 0xD2, // test edx, edx
            0x74, (13 + POOL_ENTRY_STUB.len()) as u8, // je zero
            0x0F, 0xB6, 0x41, 0x44, // movzx eax, byte ptr [rcx+44h]
            0x39, 0xC2, // cmp edx, eax
            0x76, (5 + POOL_ENTRY_STUB.len()) as u8, // jbe zero
            0x89, 0xC2, // mov edx, eax
            0xC1, 0xE2, 0x06, // shl edx, 6
        ];
        code.extend(POOL_ENTRY_STUB);
        code.extend([0x31, 0xC0, 0xC3]); // zero: xor eax, eax; ret

        #[repr(C)]
        struct FakePool {
            _pad0: u32,
            count: u32,
            data: usize,
            _pad1: [u8; 0x34],
            index: u8,
        }
        assert_eq!(std::mem::offset_of!(FakePool, count), 4);
        assert_eq!(std::mem::offset_of!(FakePool, data), 8);
        assert_eq!(std::mem::offset_of!(FakePool, index), 0x44);

        unsafe {
            let page = VirtualAlloc(std::ptr::null(), code.len(), MEM_COMMIT | MEM_RESERVE, PAGE_EXECUTE_READWRITE);
            assert!(!page.is_null());
            page.cast::<u8>().copy_from_nonoverlapping(code.as_ptr(), code.len());
            let f: extern "system" fn(*const FakePool) -> usize = std::mem::transmute(page);

            let valid_base: usize = 0x0000_0270_5E3C_4000;
            for (count, data, index, expected) in [
                (200, valid_base, 0, valid_base),
                (200, valid_base, 3, valid_base + 3 * 0x44),
                (200, valid_base, 186, valid_base + 186 * 0x44),
                (0, valid_base, 0, 0),
                (5, valid_base, 5, 0),
                // Exact crash case from GTA6Bridge (`[rcx+8] = 0x101`, `index = 186`)
                (0x200, 0x101, 186, 0),
                (200, 0, 1, 0),
                (200, 0xFFFF, 1, 0),
                (200, 0x0000_8000_0000_0000, 1, 0),
                (200, 0x4472_60be_c482_5c02, 1, 0),
                (200, 0xFFFF_8000_0000_1000, 1, 0),
            ] {
                let pool = FakePool {
                    _pad0: 0,
                    count,
                    data,
                    _pad1: [0; 0x34],
                    index,
                };
                assert_eq!(f(&pool), expected, "count={count} data={data:#x} index={index}");
            }
            VirtualFree(page, 0, MEM_RELEASE);
        }
    }

    #[test]
    fn pool_refill_entry_guard_aborts_invalid_objects_and_runs_valid_ones() {
        use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_EXECUTE_READWRITE, VirtualAlloc, VirtualFree};
        // Lay out a real function with `POOL_REFILL_OLD` at +0 and patch it through
        // `larp_loader::call_stub` so the 64-byte slot limit and byte verification are tested live.
        let mut page_bytes = vec![0xCCu8; 0x100];
        page_bytes[0..POOL_REFILL_OLD.len()].copy_from_slice(&POOL_REFILL_OLD);
        let body = [
            0xB8, 0x37, 0x13, 0x00, 0x00, // mov eax, 0x1337
            0x5B, // pop rbx
            0x5F, // pop rdi
            0x5E, // pop rsi
            0x41, 0x5E, // pop r14
            0xC3, // ret
        ];
        page_bytes[POOL_REFILL_OLD.len()..POOL_REFILL_OLD.len() + body.len()].copy_from_slice(&body);

        #[repr(C)]
        struct FakePool {
            _pad0: u32,
            count: u32,
            data: usize,
        }

        unsafe {
            let page = VirtualAlloc(std::ptr::null(), page_bytes.len(), MEM_COMMIT | MEM_RESERVE, PAGE_EXECUTE_READWRITE);
            assert!(!page.is_null());
            page.cast::<u8>().copy_from_nonoverlapping(page_bytes.as_ptr(), page_bytes.len());
            larp_loader::call_stub(page as usize, &POOL_REFILL_OLD, &POOL_REFILL_STUB)
                .expect("POOL_REFILL_STUB must fit in call_stub slot and patch cleanly");
            let f: extern "system" fn(usize) -> u32 = std::mem::transmute(page);

            // Invalid rcx itself
            for bad_rcx in [0usize, 0x101, 0xFFFF, 0x0000_8000_0000_0000, 0xFFFF_8000_0000_1000] {
                assert_eq!(f(bad_rcx), 0, "bad rcx {bad_rcx:#x}");
            }
            // Valid rcx, non-zero count, invalid data pointer (exact 21:53 and 22:37 crash cases!)
            for (count, data) in [(3, 0x3), (0x200, 0x101), (1, 0), (1, 0xFFFF), (1, 0x0000_8000_0000_0000), (1, 0x4472_60be_c482_5c02)] {
                let pool = FakePool { _pad0: 0, count, data };
                assert_eq!(f((&raw const pool) as usize), 0, "count={count} data={data:#x}");
            }
            // Valid cases must enter body and return 0x1337 cleanly
            let empty = FakePool { _pad0: 0, count: 0, data: 0x3 };
            assert_eq!(f((&raw const empty) as usize), 0x1337);
            let valid = FakePool { _pad0: 0, count: 4, data: 0x0000_0270_5E3C_4000 };
            assert_eq!(f((&raw const valid) as usize), 0x1337);

            VirtualFree(page, 0, MEM_RELEASE);
        }
    }

    #[test]
    fn a_guard_is_on_unless_its_variable_is_nought() {
        assert!(is_off(Some("0")) && is_off(Some(" 0 ")));
        assert!([None, Some(""), Some("1"), Some("00")].iter().all(|&v| !is_off(v)));
    }

    /// The two places of scripts players' missions ended at: the load through an address as the console game begins, and the search for an entity whose
    /// model is not there, with its own way out. (`larp_loader`'s own tests have the faults.)
    #[test]
    #[ignore = "needs the game's program (LEEK_TEST_PROGRAM)"]
    fn the_places_of_the_script_guard_are_in_the_program() {
        let laid = super::super::program_tests::lay_out();
        assert!(larp_loader::enable_script_guard(crate::title::BUILD, laid.base));
        for (rva, code) in [
            (0x3DE_5030, &[0x8B, 0x12, 0xE9][..]),
            (0x4AA_D563, &[0x49, 0x8B, 0x4E, 0x08, 0xE8, 0x14, 0x8D, 0x30, 0x00]),
            (0x4AA_D5E9, &[0x31, 0xED, 0x89, 0xE8, 0x48, 0x83, 0xC4, 0x78, 0x5B, 0x5D, 0x5F, 0x5E, 0x41, 0x5C, 0x41, 0x5D, 0x41, 0x5E, 0x41, 0x5F, 0xC3]),
        ] {
            // SAFETY: in the program just laid out.
            assert_eq!(unsafe { std::slice::from_raw_parts((laid.base + rva) as *const u8, code.len()) }, code, "+{rva:#x}");
        }
        assert!(!larp_loader::enable_script_guard("another build", laid.base));
    }
}
