//! larpalpatin/LarpCeption lookup.rs (GPL-3.0-or-later), AVX2 only.
//! First matching key wins even if its value is invalid. The next table
//! may still provide a valid match. Never load beyond the declared tail.

/// # Safety
/// Requires AVX2 and count live retail shader parameter entries. The
/// double-indirected tables remain immutable throughout the search.
#[target_feature(enable = "avx2")]
pub unsafe extern "win64" fn shader_param(
    array: *const *const *const u8,
    count: u16,
    key: u32,
) -> u8 {
    unsafe { lookup_shader_param_avx2(array, usize::from(count), key & 0x3fff_ffff) }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn lookup_shader_param_avx2(
    array: *const *const *const u8,
    count: usize,
    needle: u32,
) -> u8 {
    use std::arch::x86_64::{
        __m256i, _mm256_castsi256_ps, _mm256_cmpeq_epi32, _mm256_loadu_si256, _mm256_movemask_ps,
        _mm256_set1_epi32, _mm256_srli_epi32,
    };

    let needle_vec = _mm256_set1_epi32(needle as i32);
    for i in 0..count {
        let obj = unsafe { *(*array.add(i)) };
        let table = unsafe { (obj.add(0xc98) as *const *const u8).read_unaligned().add(8) };
        let n = unsafe { table.add(3).read_unaligned() } as usize;
        if n == 0 {
            continue;
        }
        let off = unsafe { (table.add(0x0e) as *const u16).read_unaligned() } as usize;
        let pairs = unsafe { table.add(off) as *const u32 };

        let mut j = 0usize;
        let mut terminated = false;
        while j + 4 <= n {
            let base = unsafe { pairs.add(j * 2) };
            let v = unsafe { _mm256_loadu_si256(base as *const __m256i) };
            let shifted = _mm256_srli_epi32::<2>(v);
            let m =
                (_mm256_movemask_ps(_mm256_castsi256_ps(_mm256_cmpeq_epi32(shifted, needle_vec)))
                    as u32)
                    & 0x55;
            if m != 0 {
                let lane = m.trailing_zeros() as usize;
                let packed = unsafe { base.add(lane).read_unaligned() };
                if (packed & 3) == 0 && unsafe { base.add(lane + 1).read_unaligned() } != u32::MAX {
                    return 1;
                }
                terminated = true;
                break;
            }
            j += 4;
        }

        if !terminated {
            while j < n {
                let packed = unsafe { pairs.add(j * 2).read_unaligned() };
                if (packed >> 2) == needle {
                    if (packed & 3) == 0
                        && unsafe { pairs.add(j * 2 + 1).read_unaligned() } != u32::MAX
                    {
                        return 1;
                    }
                    break;
                }
                j += 1;
            }
        }
    }
    0
}

#[cfg(test)]
unsafe fn lookup_shader_param_scalar(
    array: *const *const *const u8,
    count: usize,
    needle: u32,
) -> u8 {
    for i in 0..count {
        let obj = unsafe { *(*array.add(i)) };
        let table = unsafe { (obj.add(0xc98) as *const *const u8).read_unaligned().add(8) };
        let n = unsafe { table.add(3).read_unaligned() } as usize;
        if n == 0 {
            continue;
        }
        let off = unsafe { (table.add(0x0e) as *const u16).read_unaligned() } as usize;
        let pairs = unsafe { table.add(off) as *const u32 };
        for j in 0..n {
            let packed = unsafe { pairs.add(j * 2).read_unaligned() };
            if (packed >> 2) == needle {
                if (packed & 3) == 0 && unsafe { pairs.add(j * 2 + 1).read_unaligned() } != u32::MAX
                {
                    return 1;
                }
                break;
            }
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture(pairs: &[(u32, u32)], test: impl FnOnce(*const *const u8)) {
        let mut blob = vec![0u8; 25 + pairs.len() * 8];
        blob[11] = pairs.len() as u8;
        blob[22] = 17; // exercise unaligned loads
        for (p, (key, v)) in blob[25..].chunks_exact_mut(8).zip(pairs) {
            p[..4].copy_from_slice(&key.to_le_bytes());
            p[4..].copy_from_slice(&v.to_le_bytes());
        }
        let mut obj = [0usize; 0xca0 / 8];
        obj[0xc98 / 8] = blob.as_ptr() as usize;
        let slot = obj.as_ptr().cast::<u8>();
        test(&slot);
    }

    #[test]
    fn avx2_parity_all_lengths_flags_duplicates_and_tail() {
        if !is_x86_feature_detected!("avx2") {
            return;
        }
        assert_eq!(unsafe { shader_param(std::ptr::null(), 0, 1) }, 0);
        for n in 0..=255 {
            let mut pairs: Vec<_> = (0..n).map(|i| (i * 4, i)).collect();
            if n > 4 {
                pairs[1] = (9, 42);
                pairs[3].1 = u32::MAX
            }
            fixture(&pairs, |slot| {
                for k in 0..=n {
                    let got = unsafe { shader_param(&slot, 1, k | 0xc0000000) };
                    assert_eq!(got, unsafe { lookup_shader_param_scalar(&slot, 1, k) });
                    assert_eq!(got, u8::from(k < n && !(n > 4 && (1..=3).contains(&k))));
                }
                fixture(&[(8, 77)], |second| {
                    assert_eq!(unsafe { shader_param([slot, second].as_ptr(), 2, 2) }, 1);
                });
            });
        }
    }
    #[test]
    fn six_thread_lookup() {
        if !is_x86_feature_detected!("avx2") {
            return;
        }
        fixture(&[(20, 1); 128], |slot| {
            let p = slot as usize;
            crate::measure("lookup", |on| {
                crate::six(|_| {
                    let slot = p as *const *const u8;
                    for _ in 0..if cfg!(debug_assertions) { 1000 } else { 100000 } {
                        let key = std::hint::black_box(4);
                        let got = unsafe {
                            if on {
                                shader_param(&slot, 1, key)
                            } else {
                                lookup_shader_param_scalar(&slot, 1, key)
                            }
                        };
                        assert_eq!(got, 0);
                    }
                })
            });
        });
    }
}
