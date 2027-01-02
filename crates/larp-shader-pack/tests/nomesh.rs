//! Headless proof using the actual GFX10 translator and the recorder's GPU
//! commands. Run with LARP_WARP=1 for software, unset for the local adapter.
#![cfg(all(windows, feature = "host"))]

#[path = "fixtures/nomesh.rs"]
mod fixture;
#[path = "../../../native/crates/leek-pc/src/render/mesh_draw.rs"]
mod mesh_draw;

use larp_shader_pack::emit::{self, host::Host};
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::{Common::*, *};
use windows::core::Interface;
use std::mem::ManuallyDrop;

const SIZE: u32 = 8;
const FORMAT: DXGI_FORMAT = DXGI_FORMAT_R32_FLOAT;
const SAMPLE: DXGI_SAMPLE_DESC = DXGI_SAMPLE_DESC { Count: 1, Quality: 0 };

fn signature(d: &ID3D12Device, kinds: &[D3D12_ROOT_PARAMETER_TYPE], words: u32) -> ID3D12RootSignature {
    let params: Vec<_> = kinds.iter().map(|&kind| D3D12_ROOT_PARAMETER {
        ParameterType: kind,
        ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
        Anonymous: if kind == D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS {
            D3D12_ROOT_PARAMETER_0 { Constants: D3D12_ROOT_CONSTANTS {
                ShaderRegister: 251, RegisterSpace: 1, Num32BitValues: words,
            }}
        } else {
            D3D12_ROOT_PARAMETER_0 { Descriptor: D3D12_ROOT_DESCRIPTOR { ShaderRegister: 251, RegisterSpace: 1 } }
        },
    }).collect();
    let desc = D3D12_ROOT_SIGNATURE_DESC {
        pParameters: params.as_ptr(), NumParameters: params.len() as u32, ..Default::default()
    };
    // SAFETY: the parameter array and serialized signature outlive their respective calls.
    unsafe {
        let mut blob = None;
        D3D12SerializeRootSignature(&desc, D3D_ROOT_SIGNATURE_VERSION_1, &mut blob, None).unwrap();
        let blob = blob.unwrap();
        d.CreateRootSignature(0, std::slice::from_raw_parts(blob.GetBufferPointer().cast(), blob.GetBufferSize())).unwrap()
    }
}

fn resource(d: &ID3D12Device, heap: D3D12_HEAP_TYPE, size: u64) -> ID3D12Resource {
    let texture = size == 0;
    let (state, flags) = match heap {
        D3D12_HEAP_TYPE_READBACK => (D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_FLAG_NONE),
        D3D12_HEAP_TYPE_UPLOAD => (D3D12_RESOURCE_STATE_GENERIC_READ, D3D12_RESOURCE_FLAG_NONE),
        _ if texture => (D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET),
        _ => (D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS),
    };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: if texture { D3D12_RESOURCE_DIMENSION_TEXTURE2D } else { D3D12_RESOURCE_DIMENSION_BUFFER },
        Width: if texture { SIZE.into() } else { size },
        Height: if texture { SIZE } else { 1 },
        DepthOrArraySize: 1, MipLevels: 1, SampleDesc: SAMPLE,
        Format: if texture { FORMAT } else { DXGI_FORMAT_UNKNOWN },
        Layout: if texture { D3D12_TEXTURE_LAYOUT_UNKNOWN } else { D3D12_TEXTURE_LAYOUT_ROW_MAJOR },
        Flags: flags, ..Default::default()
    };
    let mut buffer = None;
    // SAFETY: all descriptors live through creation.
    unsafe {
        d.CreateCommittedResource(&D3D12_HEAP_PROPERTIES { Type: heap, ..Default::default() },
            D3D12_HEAP_FLAG_NONE, &desc, state, None, &mut buffer).unwrap();
    }
    buffer.unwrap()
}

fn compile_ps_6_6(hlsl: &str) -> Vec<u8> {
    let dxc = emit::validator::Validator::default_path()
        .and_then(|p| p.parent().map(|d| d.join("dxc.exe")))
        .filter(|p| p.is_file())
        .unwrap_or_else(|| std::path::PathBuf::from(r"C:\Program Files (x86)\Windows Kits\10\bin\10.0.26100.0\x64\dxc.exe"));
    let dir = std::env::temp_dir().join(format!("leek-nomesh-ps-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let src = dir.join("ps.hlsl");
    let dst = dir.join("ps.dxil");
    std::fs::write(&src, hlsl).unwrap();
    let out = std::process::Command::new(&dxc)
        .args(["-T", "ps_6_6", "-E", "main", "-Fo"])
        .arg(&dst)
        .arg(&src)
        .output()
        .expect("run dxc.exe for ps_6_6");
    assert!(out.status.success(), "dxc failed: {}", String::from_utf8_lossy(&out.stderr));
    let bytes = std::fs::read(&dst).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    bytes
}

fn graphics(d: &ID3D12Device, root: &ID3D12RootSignature, vs: &[u8]) -> ID3D12PipelineState {
    // Every non-culled group adds one exactly representable integer to each
    // pixel. A missing earlier group cannot hide behind the last triangle.
    let ps_dxil = compile_ps_6_6(
        "float main(float4 p:SV_Position, nointerpolation uint c:COLOR0) : SV_Target { return float(c); }",
    );
    // SAFETY: shader bytecode and root signature remain alive through PSO creation.
    unsafe {
        let mut desc = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
            pRootSignature: std::mem::transmute_copy(root),
            VS: D3D12_SHADER_BYTECODE { pShaderBytecode: vs.as_ptr().cast(), BytecodeLength: vs.len() },
            PS: D3D12_SHADER_BYTECODE { pShaderBytecode: ps_dxil.as_ptr().cast(), BytecodeLength: ps_dxil.len() },
            RasterizerState: D3D12_RASTERIZER_DESC {
                CullMode: D3D12_CULL_MODE_NONE, FillMode: D3D12_FILL_MODE_SOLID, DepthClipEnable: true.into(),
                ..Default::default()
            },
            SampleMask: u32::MAX, SampleDesc: SAMPLE, NumRenderTargets: 1,
            PrimitiveTopologyType: D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE, ..Default::default()
        };
        desc.RTVFormats[0] = FORMAT;
        desc.BlendState.RenderTarget[0] = D3D12_RENDER_TARGET_BLEND_DESC {
            BlendEnable: true.into(), SrcBlend: D3D12_BLEND_ONE, DestBlend: D3D12_BLEND_ONE, BlendOp: D3D12_BLEND_OP_ADD,
            SrcBlendAlpha: D3D12_BLEND_ONE, DestBlendAlpha: D3D12_BLEND_ONE, BlendOpAlpha: D3D12_BLEND_OP_ADD,
            RenderTargetWriteMask: 15, ..Default::default()
        };
        d.CreateGraphicsPipelineState(&desc).unwrap_or_else(|e| {
            let mut msg = format!("unpack VS and PSG1 consumer: {e:?}");
            if let Ok(q) = d.cast::<ID3D12InfoQueue>() {
                for i in 0..q.GetNumStoredMessages() {
                    let mut len = 0usize;
                    let _ = q.GetMessage(i, None, &mut len);
                    let mut buf = vec![0u64; len.div_ceil(8)];
                    let p = buf.as_mut_ptr().cast::<D3D12_MESSAGE>();
                    if q.GetMessage(i, Some(p), &mut len).is_ok() {
                        let m = &*p;
                        let s = std::slice::from_raw_parts(m.pDescription, m.DescriptionByteLength.saturating_sub(1));
                        msg.push_str("\n  D3D12: ");
                        msg.push_str(&String::from_utf8_lossy(s));
                    }
                }
            }
            panic!("{msg}");
        })
    }
}

fn command(d: &ID3D12Device, kind: D3D12_INDIRECT_ARGUMENT_TYPE, stride: u32) -> ID3D12CommandSignature {
    let arg = D3D12_INDIRECT_ARGUMENT_DESC { Type: kind, ..Default::default() };
    let desc = D3D12_COMMAND_SIGNATURE_DESC { NumArgumentDescs: 1, pArgumentDescs: &arg, ByteStride: stride, NodeMask: 0 };
    let mut sig = None;
    // SAFETY: arg lives for this call.
    unsafe { d.CreateCommandSignature(&desc, None, &mut sig).unwrap() };
    sig.unwrap()
}

#[test]
fn nomesh_direct_and_indirect_pixels() {
    let Ok(host) = Host::new().inspect_err(|e| eprintln!("No SM6.6 device: {e}")) else { return };
    let d = &host.device;
    let (producer, vs, layout) = emit::translate_nomesh(&fixture::mesh()).unwrap();
    let srv = D3D12_ROOT_PARAMETER_TYPE_SRV;
    let uav = D3D12_ROOT_PARAMETER_TYPE_UAV;
    let constants = D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS;
    let root = signature(d, &[uav, constants], 1);
    let prep_root = signature(d, &[srv, uav, constants], 3);
    let draw_root = signature(d, &[srv], 0);
    let cs = host.compute_pipeline_with(&root, &producer.dxil).expect("producer");
    let prep = host.compute_pipeline_with(&prep_root, &emit::nomesh_prep()).expect("prep");
    let ps = graphics(d, &draw_root, &vs);
    let dispatch = command(d, D3D12_INDIRECT_ARGUMENT_TYPE_DISPATCH, 12);
    let draw = command(d, D3D12_INDIRECT_ARGUMENT_TYPE_DRAW, 16);
    let bytes = u64::from(layout.stride) * 2;
    let arena = mesh_draw::Arena {
        scratch: resource(d, D3D12_HEAP_TYPE_DEFAULT, bytes),
        args: resource(d, D3D12_HEAP_TYPE_DEFAULT, 32),
        bytes,
    };
    // SAFETY: the queue is drained before any referenced resources are
    // dropped or CPU-read. All rows use a 256 byte pitch.
    unsafe {
        let factory: IDXGIFactory4 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0)).unwrap();
        let adapter: IDXGIAdapter1 = factory.EnumAdapterByLuid(d.GetAdapterLuid()).unwrap();
        let name = String::from_utf16_lossy(&adapter.GetDesc1().unwrap().Description);
        eprintln!("NoMesh device {}", name.trim_end_matches('\0'));
        let queue: ID3D12CommandQueue = d.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC::default()).unwrap();
        for (indirect, xyz, expected, flag) in [
            (false, [1u32, 1, 1], 1.0, 0u32),
            (false, [5, 1, 1], 325.0, 0),
            (true, [2, 1, 1], 34.0, 0),
            (true, [u32::MAX, 1, 1], 34.0, 1),
            (true, [1, 2, 1], 0.0, 1),
            (true, [0, 1, 1], 0.0, 0),
        ] {
            let alloc: ID3D12CommandAllocator = d.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).unwrap();
            let cmd: ID3D12GraphicsCommandList7 = d.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None).unwrap();
            let image = resource(d, D3D12_HEAP_TYPE_DEFAULT, 0);
            let input = resource(d, D3D12_HEAP_TYPE_UPLOAD, 16);
            let readback = resource(d, D3D12_HEAP_TYPE_READBACK, 4096);
            let heap: ID3D12DescriptorHeap = d.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV, NumDescriptors: 1, ..Default::default()
            }).unwrap();
            let rtv = heap.GetCPUDescriptorHandleForHeapStart();
            d.CreateRenderTargetView(&image, None, rtv);
            cmd.ClearRenderTargetView(rtv, &[0.; 4], None);
            cmd.OMSetRenderTargets(1, Some(&rtv), false, None);
            cmd.RSSetViewports(&[D3D12_VIEWPORT { Width: SIZE as f32, Height: SIZE as f32, MaxDepth: 1., ..Default::default() }]);
            cmd.RSSetScissorRects(&[RECT { right: SIZE as i32, bottom: SIZE as i32, ..Default::default() }]);
            cmd.SetGraphicsRootSignature(&draw_root);
            if indirect {
                let mut mapped = std::ptr::null_mut();
                input.Map(0, None, Some(&mut mapped)).unwrap();
                std::ptr::copy_nonoverlapping(xyz.as_ptr(), mapped.cast::<u32>().add(1), 3);
                input.Unmap(0, None);
                cmd.SetComputeRootSignature(&prep_root);
                cmd.SetPipelineState(&prep);
                arena.prepare(&cmd, input.GetGPUVirtualAddress() + 4, layout.capacity(arena.bytes).unwrap(), layout.max_primitives * 3);
                cmd.CopyBufferRegion(&readback, 2048, &arena.args, 0, 32);
            }
            cmd.SetComputeRootSignature(&root);
            for chunk in layout.chunks(if indirect { 1 } else { xyz[0] }, arena.bytes).unwrap() {
                cmd.SetPipelineState(&cs);
                arena.produce(&cmd, chunk.base, chunk.count, indirect.then_some(&dispatch));
                cmd.SetPipelineState(&ps);
                arena.draw(&cmd, chunk.vertices, indirect.then_some(&draw));
            }
            cmd.ResourceBarrier(&[D3D12_RESOURCE_BARRIER {
                Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
                Anonymous: D3D12_RESOURCE_BARRIER_0 { Transition: ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                    pResource: std::mem::transmute_copy(&image), Subresource: 0,
                    StateBefore: D3D12_RESOURCE_STATE_RENDER_TARGET, StateAfter: D3D12_RESOURCE_STATE_COPY_SOURCE,
                })}, ..Default::default()
            }]);
            let rows = D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                Offset: 0, Footprint: D3D12_SUBRESOURCE_FOOTPRINT { Format: FORMAT, Width: SIZE, Height: SIZE, Depth: 1, RowPitch: 256 }
            };
            let dst = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(&readback), Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: rows },
            };
            let src = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(&image), Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
            };
            cmd.CopyTextureRegion(&dst, 0, 0, 0, &src, None);
            cmd.Close().unwrap();
            queue.ExecuteCommandLists(&[Some(cmd.cast().unwrap())]);
            let fence: ID3D12Fence = d.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
            queue.Signal(&fence, 1).unwrap();
            fence.SetEventOnCompletion(1, Default::default()).unwrap();
            d.GetDeviceRemovedReason().unwrap();
            let mut mapped = std::ptr::null_mut();
            readback.Map(0, None, Some(&mut mapped)).unwrap();
            if indirect {
                let args = std::slice::from_raw_parts(mapped.cast::<u32>().add(512), 8);
                let groups = if xyz[1] == 1 { xyz[0].min(2) } else { 0 };
                assert_eq!(args, [groups, 1, 1, groups * 99, 1, 0, 0, flag]);
            }
            for y in 0..SIZE as usize {
                for x in 0..SIZE as usize {
                    assert_eq!(*mapped.cast::<f32>().add(64*y+x), expected, "{xyz:?} at {x},{y}");
                }
            }
            readback.Unmap(0, Some(&D3D12_RANGE::default()));
            eprintln!("indirect={indirect} {xyz:?} all 64 pixels = {expected}, flag={flag}");
        }
    }
}
