//! Two-way L1 adapted from larpalpatin/LarpCeption rage_opt.rs.
//! Cache only nonzero results within one posted frame, with the same
//! table, compilation mode and resolved state. Never borrow TLS over
//! a call into the title (which can recurse).
use super::{BASE, Image, PSO, report, skipped};
use std::cell::RefCell;
use std::sync::atomic::{AtomicU16, AtomicU32, AtomicU64, AtomicUsize, Ordering::Acquire};

static ORIGINAL: AtomicUsize = AtomicUsize::new(0);
static FRAME: AtomicU64 = AtomicU64::new(0);
pub fn begin_frame() {
    FRAME.fetch_add(1, std::sync::atomic::Ordering::Release);
}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
struct Epoch {
    frame: u64,
    table: usize,
    cap: u32,
    secondary: usize,
    secondary_cap: u32,
}

unsafe fn epoch(base: usize) -> Option<Epoch> {
    // Retail reader checks pending/active writers before entering the table.
    // Observe identity only. Never chase a table pointer outside the lock.
    unsafe {
        let frame = FRAME.load(Acquire);
        if frame == 0
            || (&*((base + 0x075d_5b18) as *const AtomicU32)).load(Acquire) & 0x01ff_0000 != 0
        {
            return None;
        }
        let table = (&*((base + 0x075d_5ae0) as *const AtomicUsize)).load(Acquire);
        let cap = (&*((base + 0x075d_5ad8) as *const AtomicU32)).load(Acquire);
        let secondary = (&*((base + 0x075d_5af0) as *const AtomicUsize)).load(Acquire);
        let secondary_cap = (&*((base + 0x075d_5ae8) as *const AtomicU32)).load(Acquire);
        (table != 0 && cap != 0).then_some(Epoch {
            frame,
            table,
            cap,
            secondary,
            secondary_cap,
        })
    }
}
#[derive(Default, Clone, Copy, PartialEq, Eq)]
struct Key {
    program: u64,
    lo: u64,
    hi: u64,
    mode: u8,
    states: [u64; 5],
}
#[derive(Default, Clone, Copy)]
struct Entry {
    key: Key,
    value: usize,
    epoch: Epoch,
}
const SETS: usize = 128;
struct Cache {
    slots: [[Entry; 2]; SETS],
    victim: [usize; SETS],
}
impl Cache {
    fn new() -> Self {
        Self {
            slots: [[Entry::default(); 2]; SETS],
            victim: [0; SETS],
        }
    }
    fn get(&mut self, epoch: Epoch, key: Key) -> Option<usize> {
        let set = pso_set_index(key.program, key.lo, key.hi);
        for (i, e) in self.slots[set].iter().enumerate() {
            if e.value != 0 && e.epoch == epoch && e.key == key {
                self.victim[set] = i ^ 1;
                return Some(e.value);
            }
        }
        None
    }
    fn put(&mut self, epoch: Epoch, key: Key, value: usize) {
        let set = pso_set_index(key.program, key.lo, key.hi);
        let way = self.slots[set]
            .iter()
            .position(|e| e.key == key && e.epoch == epoch)
            .unwrap_or(self.victim[set]);
        self.slots[set][way] = Entry { key, value, epoch };
        self.victim[set] ^= 1;
    }
}
thread_local! {static CACHE:RefCell<Cache>=RefCell::new(Cache::new());}
#[inline(always)]
fn pso_set_index(k0: u64, k1: u64, k2: u64) -> usize {
    let mut h =
        k0 ^ k1.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ k2.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h ^= h >> 32;
    h ^= h >> 16;
    (h as usize) & (SETS - 1)
}

fn normalized(program: u64, mut lo: u64, hi: u64, mode: u8, fallback: u16) -> Key {
    lo &= !(0x80u64 << 40);
    if hi >> 56 == 0 {
        lo = (lo & !0xffff_0000) | (u64::from(fallback) << 16);
    }
    Key {
        program,
        lo,
        hi,
        mode,
        states: [0; 5],
    }
}

// SAFETY: the title supplies the same descriptor and program pointers
// read by the original. Bypass the extra vertex hash path entirely.
unsafe fn make_key(base: usize, desc: *const u8, mode: u8) -> Option<Key> {
    unsafe {
        if desc.is_null() {
            return None;
        }
        let prog = desc.cast::<*const u8>().read_unaligned();
        if prog.is_null() {
            return None;
        }
        if !desc.add(8).cast::<*const u8>().read_unaligned().is_null() {
            let layout = prog.add(8).cast::<*const u8>().read_unaligned();
            if !layout.is_null() && *layout.add(0x56) & 0x10 == 0 {
                return None;
            }
        }
        let program = prog.add(0x68).cast::<u64>().read_unaligned();
        let lo = desc.add(16).cast::<u64>().read_unaligned();
        let hi = desc.add(24).cast::<u64>().read_unaligned();
        let fallback = if hi >> 56 == 0 {
            (&*((base + 0x09dd_6f40) as *const AtomicU16)).load(Acquire)
        } else {
            0
        };
        let mut key = normalized(program, lo, hi, mode, fallback);
        // Match +B5A632..+B5A694. An ID may be rebound without resizing
        // either PSO table. Compare the actual five inputs, not just IDs.
        let state = |table: usize, index: usize| -> Option<u64> {
            let ptr = ((base + table + 16 + index * 8) as *const *const u8).read();
            if ptr.is_null() {
                return None;
            }
            Some(ptr.add(8).cast::<u64>().read_unaligned())
        };
        let direct = |index: usize| ((base + 0x075a_4870 + index * 8) as *const u64).read();
        key.states = [
            state(0x075a_7ed0, key.lo as u16 as usize)?,
            state(0x075a_58c0, (key.lo >> 16) as u16 as usize)?,
            state(0x075a_5070, (key.lo >> 32) as u8 as usize)?,
            direct((key.lo >> 40) as u8 as usize),
            direct((key.lo >> 48) as u8 as usize),
        ];
        Some(key)
    }
}

unsafe extern "win64" fn lookup(desc: *const u8, mode: u8) -> usize {
    let base = BASE.load(Acquire);
    let orig: unsafe extern "win64" fn(*const u8, u8) -> usize =
        unsafe { std::mem::transmute(ORIGINAL.load(Acquire)) };
    let Some(stamp) = (unsafe { epoch(base) }) else {
        return unsafe { orig(desc, mode) };
    };
    let Some(key) = (unsafe { make_key(base, desc, mode) }) else {
        return unsafe { orig(desc, mode) };
    };
    if let Some(value) = CACHE
        .try_with(|c| c.borrow_mut().get(stamp, key))
        .ok()
        .flatten()
        && unsafe { epoch(base) } == Some(stamp)
    {
        return value;
    }
    let value = unsafe { orig(desc, mode) };
    if value != 0 && unsafe { epoch(base) } == Some(stamp) {
        let _ = CACHE.try_with(|c| c.borrow_mut().put(stamp, key, value));
    }
    value
}
pub(super) fn install(image: &Image) -> bool {
    if !image.check(PSO) {
        skipped(PSO.rva);
        return false;
    }
    // SAFETY: pushes and sub rsp only, no RIP-relative operands.
    report(PSO.rva, unsafe {
        larp_loader::detour(
            image.base + PSO.rva,
            PSO.entry,
            &[],
            lookup as *const () as usize,
            &ORIGINAL,
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn resolved_keys_and_extra_layout_follow_retail_inputs() {
        // Only the contiguous state arrays need storage. All fake pointers
        // refer to aligned local objects and the fallback is bypassed.
        let mut arrays = vec![0usize; 0x4000 / 8];
        let base = arrays.as_mut_ptr() as usize - 0x075a_4870;
        let mut program = [0usize; 14];
        let mut layout = [0u8; 0x57];
        program[13] = 99;
        program[1] = layout.as_mut_ptr() as usize;
        let mut desc = [program.as_ptr() as usize, 0, 0, 1usize << 56];
        let state = [0u64, 55];
        for table in [0x075a_7ed0, 0x075a_58c0, 0x075a_5070] {
            arrays[(table + 16 - 0x075a_4870) / 8] = state.as_ptr() as usize;
        }
        let ptr = desc.as_mut_ptr().cast::<u8>();
        let key = unsafe { make_key(base, ptr, 1) }.unwrap();
        assert_eq!(key.states, [55, 55, 55, 0, 0]);
        arrays[0] = 70;
        assert_eq!(
            unsafe { make_key(base, ptr, 1) }.unwrap().states,
            [55, 55, 55, 70, 70]
        );
        desc[1] = 1;
        assert!(unsafe { make_key(base, ptr, 1) }.is_none());
        layout[0x56] = 0x10;
        assert!(unsafe { make_key(base, ptr, 1) }.is_some());
        assert_eq!(std::hint::black_box(desc)[1], 1);
        assert_eq!(std::hint::black_box(layout)[0x56], 0x10);
    }

    #[test]
    fn two_ways_check_all_keys_lru_and_table_lifetime() {
        let mut c = Cache::new();
        let e = Epoch {
            frame: 1,
            cap: 32,
            table: 42,
            ..Epoch::default()
        };
        let a = normalized(7, 0, 0, 0, 88);
        assert_eq!(a.lo, 88 << 16);
        assert_eq!(normalized(7, (0x80 << 40) | (7 << 16), 0, 0, 88).lo, a.lo);
        assert_eq!(normalized(7, 7 << 16, 1 << 56, 0, 88).lo, 7 << 16);
        let b = Key { mode: 1, ..a };
        let d = Key { mode: 2, ..a };
        c.put(e, a, 7);
        c.put(e, b, 8);
        assert_eq!(c.get(e, a), Some(7));
        c.put(e, d, 9);
        assert_eq!(c.get(e, b), None);
        assert_eq!(c.get(e, d), Some(9));
        for other in [
            Epoch { frame: 2, ..e },
            Epoch { cap: 64, ..e },
            Epoch { table: 41, ..e },
            Epoch { secondary: 22, ..e },
        ] {
            assert_eq!(c.get(other, a), None)
        }
        assert_eq!(
            c.get(
                e,
                Key {
                    states: [1; 5],
                    ..a
                }
            ),
            None
        );
        c.put(e, a, 0);
        assert_eq!(c.get(e, a), None);
    }
}
