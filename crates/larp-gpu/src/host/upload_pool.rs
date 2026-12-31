//! Recording-local staging for small texture footprints (C60, REA 279a9396f).
//! A dedicated upload already occupies a full 64 KiB placement. Share its tail
//! among this list's copies, with no global cache or extra idle allocations.
//! A carrier may change recording threads. The cursor travels with the list,
//! and never rewinds until the last submission has retired and reset detaches
//! all of the uploads. Large uploads keep dedicated buffers. Scratch storage
//! has separate pools and can also reside in GPU upload heaps.

use super::{ALIVE, Deferred, Ordering, Recording};
use windows::Win32::Graphics::Direct3D12::{
    D3D12_DEFAULT_RESOURCE_PLACEMENT_ALIGNMENT, D3D12_TEXTURE_DATA_PLACEMENT_ALIGNMENT,
    ID3D12Resource,
};

const PAGE: u64 = D3D12_DEFAULT_RESOURCE_PLACEMENT_ALIGNMENT as u64;
const ALIGN: u64 = D3D12_TEXTURE_DATA_PLACEMENT_ALIGNMENT as u64;

pub(super) struct Page {
    /// Stable index in Deferred::uploads, even if a dedicated upload follows.
    slot: usize,
    /// The persistent mapping of that resource while Deferred owns it.
    data: usize,
    used: u64,
}

impl Deferred {
    fn take_footprint(&mut self, size: u64) -> Option<(ID3D12Resource, u64, *mut u8)> {
        let page = self.footprint_page.as_mut()?;
        let at = page.used.next_multiple_of(ALIGN);
        let end = at.checked_add(size)?;
        if end > PAGE {
            return None;
        }
        let buffer = self.uploads[page.slot].clone();
        let data = (page.data as *mut u8).wrapping_add(at as usize);
        page.used = end;
        // The first slice paid for the whole allocation in hold_upload.
        // Charge just the additional payload here, leaving upload_held intact.
        self.upload_bytes += size;
        ALIVE[7].fetch_add(size, Ordering::Relaxed);
        Some((buffer, at, data))
    }
}

impl Recording {
    pub(super) fn upload_footprint(
        &self,
        size: u64,
        enabled: bool,
        mut make: impl FnMut(u64) -> Option<(ID3D12Resource, *mut u8)>,
    ) -> Option<(ID3D12Resource, u64, *mut u8)> {
        // A page only helps if it can hold at least two aligned footprints.
        let pool = enabled && (1..=PAGE - ALIGN).contains(&size);
        if pool && let Some(piece) = self.deferred().take_footprint(size) {
            return Some(piece);
        }

        // Never call the driver under a recording lock. Retain the exact-size
        // fallback if a full page cannot be allocated or mapped.
        let mut allocate = |bytes| make(bytes).filter(|(_, p)| !p.is_null());
        let (buffer, data, page) = if pool && let Some((buffer, data)) = allocate(PAGE) {
            (buffer, data, true)
        } else {
            let (buffer, data) = allocate(size)?;
            (buffer, data, false)
        };
        let mut deferred = self.deferred();
        deferred.hold_upload(buffer.clone(), size);
        if page {
            deferred.footprint_page = Some(Page {
                slot: deferred.uploads.len() - 1,
                data: data as usize,
                used: size,
            });
        }
        Some((buffer, 0, data))
    }
}

/// Exercise real upload mappings and texture footprints on the existing isolated
/// software device. Alternate recording-time snapshots with submission-time fills.
#[cfg(all(test, windows))]
pub(super) fn check_warp(host: &super::Host) {
    use super::{Pool, StepFrom, transition};
    use windows::Win32::Graphics::Direct3D12::*;
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC};

    const ROWS: u32 = 8;
    const PITCH: u32 = 256;
    let format = DXGI_FORMAT_R8G8B8A8_UNORM;
    let enabled = crate::cpu_opts::upload_pool_v2();
    let list = host.new_list().unwrap();
    let bytes = u64::from(ROWS * PITCH);
    let readback = host.read_back_buffer(Pool::Diagnostics, bytes).unwrap();
    let mut source = [[0u8; PITCH as usize]; ROWS as usize];
    let mut texture: Option<ID3D12Resource> = None;
    // SAFETY: the locations borrow resources held here or by the list through
    // synchronous execution. Each row spans exactly one 256-byte footprint.
    // The source array lives until all deferred reads have completed.
    unsafe {
        host.device
            .CreateCommittedResource(
                &D3D12_HEAP_PROPERTIES {
                    Type: D3D12_HEAP_TYPE_DEFAULT,
                    ..Default::default()
                },
                D3D12_HEAP_FLAG_NONE,
                &D3D12_RESOURCE_DESC {
                    Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                    Width: 64,
                    Height: ROWS,
                    DepthOrArraySize: 1,
                    MipLevels: 1,
                    Format: format,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    ..Default::default()
                },
                D3D12_RESOURCE_STATE_COPY_DEST,
                None,
                &mut texture,
            )
            .unwrap();
        let texture = texture.unwrap();
        let target = D3D12_TEXTURE_COPY_LOCATION {
            pResource: std::mem::transmute_copy(&texture),
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                SubresourceIndex: 0,
            },
        };
        let placed = |buffer: &ID3D12Resource, offset, rows| D3D12_TEXTURE_COPY_LOCATION {
            pResource: std::mem::transmute_copy(buffer),
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                    Offset: offset,
                    Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                        Format: format,
                        Width: 64,
                        Height: rows,
                        Depth: 1,
                        RowPitch: PITCH,
                    },
                },
            },
        };
        list.note_gpu_work();
        for (row, input) in source.iter_mut().enumerate() {
            let (buffer, at, mapped) = list.upload_footprint(host, u64::from(PITCH)).unwrap();
            assert_eq!(at, if enabled { row as u64 * ALIGN } else { 0 });
            let src = input.as_mut_ptr();
            std::ptr::write_bytes(src, row as u8 + 1, PITCH as usize);
            if row % 2 == 0 {
                list.fill_now(mapped, src, PITCH as usize);
            } else {
                list.defer_fill(mapped, src, PITCH as usize, StepFrom::FillFootprint);
            }
            std::ptr::write_bytes(src, row as u8 + 17, PITCH as usize);
            list.list
                .CopyTextureRegion(&target, 0, row as u32, 0, &placed(&buffer, at, 1), None);
        }
        list.list.ResourceBarrier(&[transition(
            &texture,
            D3D12_RESOURCE_STATE_COPY_DEST,
            D3D12_RESOURCE_STATE_COPY_SOURCE,
        )]);
        list.list
            .CopyTextureRegion(&placed(&readback, 0, ROWS), 0, 0, 0, &target, None);
        list.close();
        host.execute(&[&list]);
        host.device.GetDeviceRemovedReason().unwrap();
        let mut data = std::ptr::null_mut();
        readback.Map(0, None, Some(&mut data)).unwrap();
        let got = std::slice::from_raw_parts(data.cast::<u8>(), bytes as usize);
        for (row, output) in got.chunks_exact(PITCH as usize).enumerate() {
            let expected = row as u8 + if row % 2 == 0 { 1 } else { 17 };
            assert!(
                output.iter().all(|&b| b == expected),
                "row {row}: {}",
                output[0]
            );
        }
        readback.Unmap(0, None);
    }
    list.release();
    assert!(list.deferred().footprint_page.is_none());
    eprintln!(
        "V14 WARP texture uploads: {ROWS} rows, pooled={enabled}, snapshot and deferred fills passed"
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::upload_allocation;
    use crate::mips::test_buffer;

    #[test]
    fn small_uploads_pack_into_the_same_physical_charge_and_reset_after_use() {
        // Same payload as host's release-queue budget test. The inert resource
        // only implements AddRef/Release. No D3D12 device or driver is involved.
        const COUNT: usize = 2_048;
        const BYTES: usize = 4 << 10;
        let mut storage = vec![0u8; COUNT * BYTES];
        for single in [true, false] {
            let record = Recording::new(single);
            for enabled in [true, false, true] {
                let mut next = 0usize;
                for i in 0..COUNT {
                    if i == 7 {
                        // A carrier's next segment still needs every earlier slice.
                        record.deferred().next_recording();
                    }
                    let (_, at, data) = record
                        .upload_footprint(BYTES as u64, enabled, |size| {
                            let data = storage.as_mut_ptr().wrapping_add(next);
                            next += size as usize;
                            assert!(next <= storage.len());
                            Some((test_buffer(), data))
                        })
                        .unwrap();
                    assert_eq!(
                        at,
                        if enabled {
                            (i * BYTES) as u64 % PAGE
                        } else {
                            0
                        }
                    );
                    assert_eq!(data, storage.as_mut_ptr().wrapping_add(i * BYTES));
                }
                assert_eq!(next, storage.len());
                let mut held = record.deferred();
                assert_eq!(held.upload_bytes, 8 << 20);
                let (uploads, charge) = held.clear();
                assert_eq!(uploads.len(), if enabled { 128 } else { 2048 });
                assert_eq!(charge, if enabled { 8 << 20 } else { 128 << 20 });
                assert!(held.footprint_page.is_none() && held.uploads.is_empty());
                assert_eq!((held.upload_bytes, held.upload_held), (0, 0));
            }
        }
    }

    #[test]
    fn mixed_uploads_keep_disjoint_aligned_slices_and_charge_no_more_than_dedicated() {
        let mut seed = 0xa36c_7103u32;
        for single in [true, false] {
            let record = Recording::new(single);
            for _ in 0..128 {
                let mut buffers = Vec::<(Vec<u8>, u64)>::new();
                let (mut payload, mut baseline) = (0, 0);
                for step in 0..96 {
                    seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                    let size = match step {
                        0 => 1,
                        1 => PAGE + 1, // Dedicated. Must preserve the earlier page.
                        2 => PAGE - ALIGN, // Exact remaining tail.
                        3 => PAGE,
                        4 => PAGE - ALIGN + 1,
                        5 => ALIGN,
                        6 => ALIGN + 1,
                        _ => 1 + u64::from(seed >> 20),
                    };
                    let (_, at, data) = record
                        .upload_footprint(size, true, |bytes| {
                            let mut memory = vec![0; bytes as usize];
                            let data = memory.as_mut_ptr();
                            buffers.push((memory, 0));
                            Some((test_buffer(), data))
                        })
                        .unwrap();
                    assert!(at.is_multiple_of(ALIGN));
                    if step == 2 {
                        assert_eq!(at, ALIGN);
                        assert_eq!(buffers.len(), 2);
                    }
                    let (allocation, used) = buffers
                        .iter_mut()
                        .find(|(b, _)| std::ptr::eq(b.as_ptr().wrapping_add(at as usize), data))
                        .unwrap();
                    assert!(*used <= at && at + size <= allocation.len() as u64);
                    *used = at + size;
                    payload += size;
                    baseline += upload_allocation(size);
                    let held = record.deferred();
                    assert!(held.upload_held <= baseline);
                    assert_eq!(held.upload_bytes, payload);
                    assert_eq!(held.uploads.len(), buffers.len());
                }
                let (resources, charged) = record.deferred().clear();
                assert_eq!(resources.len(), buffers.len());
                assert_eq!(
                    charged,
                    buffers
                        .iter()
                        .map(|(b, _)| upload_allocation(b.len() as u64))
                        .sum::<u64>()
                );
            }
        }
    }

    #[test]
    fn refused_page_retries_exact_size_outside_lock_and_never_publishes_a_failed_map() {
        for single in [true, false] {
            let record = Recording::new(single);
            let mut requested = Vec::new();
            let mut data = [0u8; 80];
            let (_, offset, mapped) = record
                .upload_footprint(80, true, |size| {
                    let unlocked = match &record {
                        Recording::Single(r) => r.try_lock().is_ok(),
                        Recording::Split(r) => r.deferred.try_lock().is_ok(),
                    };
                    assert!(unlocked);
                    requested.push(size);
                    let mapping = if size == PAGE {
                        std::ptr::null_mut()
                    } else {
                        data.as_mut_ptr()
                    };
                    Some((test_buffer(), mapping))
                })
                .unwrap();
            assert_eq!((offset, mapped), (0, data.as_mut_ptr()));
            assert_eq!(requested, [PAGE, 80]);
            assert!(record.deferred().footprint_page.is_none());
            for (enabled, size) in [(true, 32), (true, u64::MAX), (true, 0), (false, 80)] {
                requested.clear();
                assert!(
                    record
                        .upload_footprint(size, enabled, |bytes| {
                            requested.push(bytes);
                            None
                        })
                        .is_none()
                );
                if size == 32 {
                    assert_eq!(requested, [PAGE, 32]);
                } else {
                    assert_eq!(requested, [size]);
                }
            }
            let mut held = record.deferred();
            assert_eq!(
                (held.uploads.len(), held.upload_bytes, held.upload_held),
                (1, 80, PAGE)
            );
            assert_eq!(held.take_uploads().1, PAGE);
        }
    }
}
