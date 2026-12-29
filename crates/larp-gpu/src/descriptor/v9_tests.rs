use super::*;
use std::sync::{Arc, Barrier};

fn isolated(name: &str) -> bool {
    stage::tests::run_isolated_with(name, |cmd| {
        cmd.env("LARP_OPT_VIEW_L1", "1");
    })
}

fn clear_caches() {
    VIEW_L1.with_borrow_mut(|cache| cache.fill(None));
    VIEW_CACHE_512.with_borrow_mut(|cache| cache.sets.clear());
    VIEW_INTERN.with_borrow_mut(|cache| cache.sets.clear());
    VIEW_REGISTRY_READS.set(0);
    VIEW_REGISTRY_WRITES.set(0);
}

#[test]
fn v9_cache_operation_counts() {
    if isolated("descriptor::v9_tests::v9_cache_operation_counts") { return; }
    // A working set that fits the requested cache, but thrashes 32 direct
    // slots. Exercise production lookups, including full generation checks.
    let keys: Vec<_> = (1..=256).map(|r| {
        let view = View::Shader(0x100000 + r, None);
        (registry_words_with(view.clone(), false), view)
    }).collect();
    let mut reads = [0; 2];
    for wide in [false, true] {
        clear_caches();
        let start = std::time::Instant::now();
        for _ in 0..128 {
            for (key, view) in &keys {
                assert_eq!(registry_view_with(key[0], key[1], true, wide, true).as_ref(), Some(view));
            }
        }
        reads[usize::from(wide)] = VIEW_REGISTRY_READS.get();
        eprintln!("V9 cache wide={wide}: calls=32768 registry_reads={} wall_us={}",
            VIEW_REGISTRY_READS.get(), start.elapsed().as_micros());
    }
    assert_eq!(reads, [32768, 256]);
    // A single uncontended debug lookup is not a contention benchmark.
    // Also measure the actual target topology, with six independent TLS
    // caches walking the same registry and an identical start barrier.
    let keys = Arc::new(keys);
    let mut reads = [0; 2];
    for wide in [false, true] {
        let start = Arc::new(Barrier::new(7));
        let threads: Vec<_> = (0..6).map(|_| {
            let (keys, start) = (keys.clone(), start.clone());
            std::thread::spawn(move || {
                clear_caches();
                start.wait();
                for _ in 0..128 {
                    for (key, view) in keys.iter() {
                        assert_eq!(registry_view_with(key[0], key[1], true, wide, true).as_ref(), Some(view));
                    }
                }
                VIEW_REGISTRY_READS.get()
            })
        }).collect();
        let clock = std::time::Instant::now();
        start.wait();
        reads[usize::from(wide)] = threads.into_iter().map(|t| t.join().unwrap()).sum::<u64>();
        eprintln!("V9 six-reader cache wide={wide}: calls=196608 registry_reads={} wall_us={}",
            reads[usize::from(wide)], clock.elapsed().as_micros());
    }
    assert_eq!(reads, [196_608, 1536]);
}

#[test]
fn v9_intern_operation_counts_with_six_writers() {
    if isolated("descriptor::v9_tests::v9_intern_operation_counts_with_six_writers") { return; }
    let views: Arc<Vec<_>> = Arc::new((1..=64).map(|r| View::Unordered(0x200000 + r, 0, None)).collect());
    let expected: Arc<Vec<_>> = Arc::new(views.iter().cloned().map(|v| registry_words_with(v, false)).collect());
    let mut writes = [0; 2];
    for cache in [false, true] {
        let start = Arc::new(Barrier::new(7));
        let threads: Vec<_> = (0..6).map(|_| {
            let (views, expected, start) = (views.clone(), expected.clone(), start.clone());
            std::thread::spawn(move || {
                clear_caches();
                start.wait();
                for i in 0..16_384 {
                    let n = i % views.len();
                    assert_eq!(registry_words_with(views[n].clone(), cache), expected[n]);
                }
                VIEW_REGISTRY_WRITES.get()
            })
        }).collect();
        let clock = std::time::Instant::now();
        start.wait();
        writes[usize::from(cache)] = threads.into_iter().map(|t| t.join().unwrap()).sum::<u64>();
        eprintln!("V9 intern cache={cache}: calls=98304 registry_writes={} wall_us={}",
            writes[usize::from(cache)], clock.elapsed().as_micros());
    }
    assert_eq!(writes[0], 98_304);
    assert!(writes[1] <= writes[0] / 4, "working set must cut global writes by at least 75%: {writes:?}");
}

#[test]
fn v9_shared_misses_allow_six_simultaneous_readers() {
    if isolated("descriptor::v9_tests::v9_shared_misses_allow_six_simultaneous_readers") { return; }
    let [i, generation] = registry_words_with(View::Shader(0x300001, None), false);
    let before = read_views(false);
    assert!(VIEWS.try_read().is_err());
    assert!(VIEWS.try_write().is_err());
    drop(before);
    let guard = read_views(true);
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let release = Arc::new(Barrier::new(7));
    let threads: Vec<_> = (0..6).map(|_| {
        let (ready_tx, release) = (ready_tx.clone(), release.clone());
        std::thread::spawn(move || {
            let guard = read_views(true);
            assert_eq!(guard.list[i as usize].1, generation);
            ready_tx.send(()).unwrap();
            release.wait();
        })
    }).collect();
    // A bounded receive fails instead of deadlocking if reads serialize.
    for _ in 0..6 { ready_rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap(); }
    assert!(VIEWS.try_write().is_err());
    release.wait();
    for t in threads { t.join().unwrap(); }
    drop(guard);
    assert!(VIEWS.try_write().is_ok());
    eprintln!("V9 shared registry: concurrent readers baseline=1 candidate=6 (writer excluded)");
}

#[test]
fn v9_six_caches_reject_release_reuse_and_counter_release() {
    if isolated("descriptor::v9_tests::v9_six_caches_reject_release_reuse_and_counter_release") { return; }
    for shared in [false, true] {
        for wide in [false, true] {
            let view = View::Unordered(0x400001, 0x400002, Some([7; 10]));
            let key = registry_words_with(view.clone(), false);
            let sync = Arc::new(Barrier::new(7));
            let workers: Vec<_> = (0..6).map(|_| {
                let (sync, view) = (sync.clone(), view.clone());
                std::thread::spawn(move || {
                    clear_caches();
                    assert_eq!(registry_words_with(view.clone(), true), key);
                    assert_eq!(registry_view_with(key[0], key[1], true, wide, shared), Some(view.clone()));
                    sync.wait();
                    sync.wait();
                    assert_eq!(registry_view_with(key[0], key[1], true, wide, shared), None);
                    // The same full View can be interned again, under its new
                    // generation; an old producer cache must never restore key.
                    let fresh = registry_words_with(view.clone(), true);
                    assert_ne!(fresh, key);
                    assert_eq!(registry_view_with(fresh[0], fresh[1], true, wide, shared), Some(view));
                })
            }).collect();
            sync.wait();
            forget(0x400002);
            let reused = registry_words_with(View::Shader(0x400003, None), false);
            assert_eq!(reused[0], key[0]);
            assert_ne!(reused[1], key[1]);
            sync.wait();
            for worker in workers { worker.join().unwrap(); }
            forget(0x400001);
            forget(0x400003);
        }
    }
}

#[test]
fn v9_cache_keys_eviction_ownerless_and_generation_wrap() {
    if isolated("descriptor::v9_tests::v9_cache_keys_eviction_ownerless_and_generation_wrap") { return; }
    let mut by_set: Vec<Vec<_>> = (0..256).map(|_| Vec::new()).collect();
    for r in 1..=1024 {
        let view = View::Shader(0x500000 + r, Some([r as u32; 10]));
        let key = registry_words_with(view.clone(), false);
        by_set[ViewCache512::set(key[0])].push((key, view));
    }
    let keys = by_set.iter().find(|keys| keys.len() >= 3).unwrap();
    let mut cache = ViewCache512::default();
    for (key, view) in &keys[..2] { cache.insert(key[0], key[1], view.clone()); }
    assert_eq!(cache.get(keys[0].0[0], keys[0].0[1]), Some(keys[0].1.clone()));
    cache.insert(keys[2].0[0], keys[2].0[1], keys[2].1.clone());
    assert!(cache.get(keys[1].0[0], keys[1].0[1]).is_none());
    assert!(cache.get(keys[0].0[0], keys[0].0[1] + 1).is_none());
    let (key, view) = &keys[0];
    VIEWS.write().unwrap().revoke(key[0], GENERATIONS);
    VIEWS.write().unwrap().mark_live(key[0], key[1]);
    assert!(cache.get(key[0], key[1]).is_none(), "wrapped generations stay uncached");
    let mut intern = ViewIntern::default();
    let set = ViewIntern::set(view);
    intern.insert(set, view.clone(), *key);
    assert!(intern.get(set, view).is_none());

    // Ownerless cap eviction also revokes the fast generation mirror.
    let old_view = View::Constant(u64::MAX - 1, 17);
    let mut views = VIEWS.write().unwrap();
    let old = views.entry_kept(old_view.clone(), 1);
    intern.insert(ViewIntern::set(&old_view), old_view.clone(), old);
    views.entry_kept(View::Constant(u64::MAX - 2, 18), 1);
    drop(views);
    assert!(intern.get(ViewIntern::set(&old_view), &old_view).is_none());
}

#[test]
fn v9_runtime_switches_select_the_actual_paths() {
    if isolated("descriptor::v9_tests::v9_runtime_switches_select_the_actual_paths") { return; }
    let views: Vec<_> = (1..=128).map(|r| View::Shader(0x600000 + r, None)).collect();
    let keys: Vec<_> = views.iter().cloned().map(words_for).collect();
    clear_caches();
    for _ in 0..8 {
        for (view, key) in views.iter().zip(&keys) {
            assert_eq!(words_for(view.clone()), *key);
            assert_eq!(view_at(key[0], key[1]), Some(view.clone()));
        }
    }
    let writes = VIEW_REGISTRY_WRITES.get();
    if view_intern_enabled() { assert!(writes < 1024); } else { assert_eq!(writes, 1024); }
    let reads = VIEW_REGISTRY_READS.get();
    if view_cache_512() { assert_eq!(reads, 128); } else { assert_eq!(reads, 1024); }
    let guard = read_views(view_read_shared());
    assert_eq!(VIEWS.try_read().is_ok(), view_read_shared());
    drop(guard);
}

#[test]
fn v9_destroyed_tls_caches_fall_back_during_thread_teardown() {
    if isolated("descriptor::v9_tests::v9_destroyed_tls_caches_fall_back_during_thread_teardown") { return; }
    struct Last {
        key: [u32; 2],
        view: View,
        done: std::sync::mpsc::Sender<()>,
    }
    impl Drop for Last {
        fn drop(&mut self) {
            assert!(VIEW_INTERN.try_with(|_| ()).is_err());
            assert!(VIEW_CACHE_512.try_with(|_| ()).is_err());
            assert_eq!(registry_words_with(self.view.clone(), true), self.key);
            assert_eq!(registry_view_with(self.key[0], self.key[1], true, true, true), Some(self.view.clone()));
            self.done.send(()).unwrap();
        }
    }
    thread_local! {
        static LAST: std::cell::RefCell<Option<Last>> = const { std::cell::RefCell::new(None) };
    }
    let (done, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let view = View::Shader(0x700001, None);
        let key = registry_words_with(view.clone(), false);
        // Reverse destruction order: LAST runs after both caches.
        LAST.with_borrow_mut(|last| *last = Some(Last { key, view: view.clone(), done }));
        assert_eq!(registry_words_with(view.clone(), true), key);
        assert_eq!(registry_view_with(key[0], key[1], true, true, true), Some(view));
    }).join().unwrap();
    rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
}

// Called only after the existing isolated WARP fixture installed its device.
// Exercise the public write/copy paths, lazy host replay and native sampler
// consumption. GPU readback distinguishes wrap from clamp after an overwrite.
pub(crate) fn check_warp_descriptors(host: &crate::host::Host) {
    use windows::Win32::Graphics::Direct3D12::*;
    use windows::Win32::Graphics::Dxgi::Common::*;
    use windows::core::{Interface, s};
    let device = &host.device;
    let mut slots = [[0u32; 4]; 64];
    let base = slots.as_mut_ptr() as u64;
    let mut a = test_sampler_heap(base);
    let mut b = test_sampler_heap(base + 32 * 16);
    a.desc.count = 32;
    b.desc.count = 32;
    for heap in [&a, &b] {
        let at = std::ptr::from_ref(&**heap) as usize;
        SHADER_HEAPS.change(|ranges| ranges.push((heap.start, heap.end(), at)));
    }
    // SAFETY: native descriptions, live mapped upload storage, fresh native
    // resources, and a command list owned solely by this fixture. All native
    // objects and title heaps remain alive until its queue fence completes.
    unsafe {
        let sampler_words = |i: usize, flip: bool| {
            let wrap = (i % 2 == 0) ^ flip;
            let desc = D3D12_SAMPLER_DESC {
                Filter: D3D12_FILTER_MIN_MAG_MIP_POINT,
                AddressU: if wrap { D3D12_TEXTURE_ADDRESS_MODE_WRAP } else { D3D12_TEXTURE_ADDRESS_MODE_CLAMP },
                AddressV: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
                AddressW: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
                MaxAnisotropy: 1,
                ComparisonFunc: D3D12_COMPARISON_FUNC_ALWAYS,
                BorderColor: [i as f32 / 32.; 4],
                MaxLOD: 32.,
                ..Default::default()
            };
            std::mem::transmute::<D3D12_SAMPLER_DESC, [u32; 13]>(desc)
        };
        for i in 0..32 { create_sampler(std::ptr::null(), &sampler_words(i, false), base + i as u64 * 16); }
        // Force lazy replay, then overwrite existing materialized slots and
        // copy their records to another heap. Repeated calls hit producer TLS.
        let ah = a.host().unwrap();
        for _ in 0..4 {
            for i in 0..32 {
                let words = sampler_words(i, true);
                create_sampler(std::ptr::null(), &words, base + i as u64 * 16);
                assert_eq!(view(base + i as u64 * 16), Some(View::Sampler(words)));
            }
        }
        copy_simple(std::ptr::null(), 32, b.start, a.start, SAMPLERS);
        let bh = b.host().unwrap();
        for i in 0..32 { assert_eq!(view(a.start + i * 16), view(b.start + i * 16)); }

        let make = |desc: &D3D12_RESOURCE_DESC, state| {
            let mut resource: Option<ID3D12Resource> = None;
            device.CreateCommittedResource(
                &D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
                D3D12_HEAP_FLAG_NONE, desc, state, None, &mut resource,
            ).unwrap();
            resource.unwrap()
        };
        let texture = make(&D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D, Width: 2, Height: 1,
            DepthOrArraySize: 1, MipLevels: 1, Format: DXGI_FORMAT_R32_FLOAT,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 }, ..Default::default()
        }, D3D12_RESOURCE_STATE_COPY_DEST);
        let output = make(&D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER, Width: 256, Height: 1,
            DepthOrArraySize: 1, MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR, Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            ..Default::default()
        }, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
        let (upload, data) = host.upload_buffer(crate::hostmem::Pool::Diagnostics, 256).unwrap();
        data.cast::<f32>().write(0.25);
        data.cast::<f32>().add(1).write(0.75);
        let readback = host.read_back_buffer(crate::hostmem::Pool::Diagnostics, 256).unwrap();
        let srv: ID3D12DescriptorHeap = device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
            Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV, NumDescriptors: 1,
            Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE, ..Default::default()
        }).unwrap();
        device.CreateShaderResourceView(&texture, Some(&D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: DXGI_FORMAT_R32_FLOAT, ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 { Texture2D: D3D12_TEX2D_SRV { MipLevels: 1, ..Default::default() } },
        }), srv.GetCPUDescriptorHandleForHeapStart());
        let ranges = [D3D12_DESCRIPTOR_RANGE {
            RangeType: D3D12_DESCRIPTOR_RANGE_TYPE_SRV, NumDescriptors: 1, ..Default::default()
        }, D3D12_DESCRIPTOR_RANGE {
            RangeType: D3D12_DESCRIPTOR_RANGE_TYPE_SAMPLER, NumDescriptors: 1, ..Default::default()
        }];
        let table = |i: usize| D3D12_ROOT_PARAMETER {
            ParameterType: D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
            Anonymous: D3D12_ROOT_PARAMETER_0 { DescriptorTable: D3D12_ROOT_DESCRIPTOR_TABLE {
                NumDescriptorRanges: 1, pDescriptorRanges: &ranges[i],
            } }, ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
        };
        let root = crate::host::root_signature_from_params(device, &[
            table(0), table(1), crate::host::root_param_constants(0, 1),
            crate::host::root_param_descriptor(D3D12_ROOT_PARAMETER_TYPE_UAV, 0),
        ]).unwrap();
        let code = crate::host::compile(
            "Texture2D<float> t:register(t0); SamplerState s:register(s0); RWByteAddressBuffer o:register(u0); cbuffer C:register(b0){uint index;} [numthreads(1,1,1)] void main(){o.Store(index*4,asuint(t.SampleLevel(s,float2(1.25,0.5),0)));}",
            s!("main"), s!("cs_5_1"),
        ).unwrap();
        let pso: ID3D12PipelineState = device.CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
            pRootSignature: std::mem::transmute_copy(&root),
            CS: D3D12_SHADER_BYTECODE { pShaderBytecode: code.as_ptr().cast(), BytecodeLength: code.len() },
            ..Default::default()
        }).unwrap();
        let allocator: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).unwrap();
        let list: ID3D12GraphicsCommandList = device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, &pso).unwrap();
        list.CopyTextureRegion(&D3D12_TEXTURE_COPY_LOCATION {
            pResource: std::mem::transmute_copy(&texture), Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
        }, 0, 0, 0, &D3D12_TEXTURE_COPY_LOCATION {
            pResource: std::mem::transmute_copy(&upload), Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                Offset: 0, Footprint: D3D12_SUBRESOURCE_FOOTPRINT { Format: DXGI_FORMAT_R32_FLOAT, Width: 2, Height: 1, Depth: 1, RowPitch: 256 },
            } },
        }, None);
        let transition = |resource: &ID3D12Resource, before, after| D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
            Anonymous: D3D12_RESOURCE_BARRIER_0 { Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                pResource: std::mem::transmute_copy(resource), Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                StateBefore: before, StateAfter: after,
            }) }, ..Default::default()
        };
        list.ResourceBarrier(&[transition(&texture, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE)]);
        list.SetComputeRootSignature(&root);
        list.SetComputeRootUnorderedAccessView(3, output.GetGPUVirtualAddress());
        let step = u64::from(device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER));
        for (h, heap) in [ah, bh].into_iter().enumerate() {
            list.SetDescriptorHeaps(&[Some(srv.clone()), Some(heap.heap.clone())]);
            list.SetComputeRootDescriptorTable(0, srv.GetGPUDescriptorHandleForHeapStart());
            for i in 0..32u32 {
                list.SetComputeRootDescriptorTable(1, D3D12_GPU_DESCRIPTOR_HANDLE { ptr: heap.heap.GetGPUDescriptorHandleForHeapStart().ptr + u64::from(i) * step });
                list.SetComputeRoot32BitConstant(2, h as u32 * 32 + i, 0);
                list.Dispatch(1, 1, 1);
            }
        }
        list.ResourceBarrier(&[transition(&output, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
        list.CopyBufferRegion(&readback, 0, &output, 0, 256);
        list.Close().unwrap();
        let queue: ID3D12CommandQueue = device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC::default()).unwrap();
        let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
        queue.ExecuteCommandLists(&[Some(list.cast().unwrap())]);
        queue.Signal(&fence, 1).unwrap();
        fence.SetEventOnCompletion(1, windows::Win32::Foundation::HANDLE::default()).unwrap();
        device.GetDeviceRemovedReason().unwrap();
        let mut mapped = std::ptr::null_mut();
        readback.Map(0, None, Some(&mut mapped)).unwrap();
        let actual = std::slice::from_raw_parts(mapped.cast::<f32>(), 64).to_vec();
        readback.Unmap(0, None);
        for (i, value) in actual.into_iter().enumerate() {
            assert_eq!(value, if i % 2 == 0 { 0.75 } else { 0.25 }, "sampler {i}");
        }
        eprintln!("V9 WARP descriptor write/replay/overwrite/copy/sampling: 64 exact readback values passed");
    }
}
