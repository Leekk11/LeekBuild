//! Commands shared with the translator's DXIL readback test. Only the direct
//! queue uses these buffers. Each invocation orders its accesses against the
//! previous invocation, including across command lists in one Execute call.
use windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST;
use windows::Win32::Graphics::Direct3D12::*;

pub(super) struct Arena {
    pub scratch: ID3D12Resource,
    pub args: ID3D12Resource,
    pub bytes: u64,
}

fn wait(cmd: &ID3D12GraphicsCommandList7, before: (D3D12_BARRIER_SYNC, D3D12_BARRIER_ACCESS), after: (D3D12_BARRIER_SYNC, D3D12_BARRIER_ACCESS)) {
    let barrier = D3D12_GLOBAL_BARRIER {
        SyncBefore: before.0, AccessBefore: before.1, SyncAfter: after.0, AccessAfter: after.1,
    };
    // SAFETY: the barrier lives until the call returns.
    unsafe {
        cmd.Barrier(&[D3D12_BARRIER_GROUP {
            Type: D3D12_BARRIER_TYPE_GLOBAL,
            NumBarriers: 1,
            Anonymous: D3D12_BARRIER_GROUP_0 { pGlobalBarriers: &barrier },
        }]);
    }
}

const WRITE: (D3D12_BARRIER_SYNC, D3D12_BARRIER_ACCESS) =
    (D3D12_BARRIER_SYNC_COMPUTE_SHADING, D3D12_BARRIER_ACCESS_UNORDERED_ACCESS);
const READ: (D3D12_BARRIER_SYNC, D3D12_BARRIER_ACCESS) =
    (D3D12_BARRIER_SYNC_VERTEX_SHADING, D3D12_BARRIER_ACCESS_SHADER_RESOURCE);

impl Arena {
    /// The caller has bound prep's root and PSO, checked a dword-aligned
    /// source with 12 readable bytes, and ordered all preceding title writes.
    pub(super) unsafe fn prepare(&self, cmd: &ID3D12GraphicsCommandList7, source: u64, capacity: u32, per_group: u32) {
        let constants = [capacity, per_group, (source & 15) as u32];
        unsafe {
            cmd.SetComputeRootShaderResourceView(0, source & !15);
            cmd.SetComputeRootUnorderedAccessView(1, self.args.GetGPUVirtualAddress());
            cmd.SetComputeRoot32BitConstants(2, 3, constants.as_ptr().cast(), 0);
            cmd.Dispatch(1, 1, 1);
            wait(cmd, WRITE, (
                D3D12_BARRIER_SYNC_EXECUTE_INDIRECT | D3D12_BARRIER_SYNC_COPY,
                D3D12_BARRIER_ACCESS_INDIRECT_ARGUMENT | D3D12_BARRIER_ACCESS_COPY_SOURCE,
            ));
        }
    }

    /// The two root namespaces stay independently bound across PSO switches.
    /// The first dispatch follows a full recorder wait. A previous draw in
    /// this chunk loop always ends with a read-to-write barrier.
    pub(super) unsafe fn produce(&self, cmd: &ID3D12GraphicsCommandList7, base: u32, count: u32, indirect: Option<&ID3D12CommandSignature>) {
        unsafe {
            cmd.SetComputeRootUnorderedAccessView(0, self.scratch.GetGPUVirtualAddress());
            cmd.SetComputeRoot32BitConstant(1, base, 0);
            if let Some(signature) = indirect {
                cmd.ExecuteIndirect(signature, 1, &self.args, 0, None, 0);
            } else {
                cmd.Dispatch(count, 1, 1);
            }
            wait(cmd, WRITE, READ);
        }
    }

    /// The graphics root, PSO, RTVs, viewport and scissor are in place.
    pub(super) unsafe fn draw(&self, cmd: &ID3D12GraphicsCommandList7, vertices: u32, indirect: Option<&ID3D12CommandSignature>) {
        unsafe {
            cmd.SetGraphicsRootShaderResourceView(0, self.scratch.GetGPUVirtualAddress());
            cmd.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            if let Some(signature) = indirect {
                cmd.ExecuteIndirect(signature, 1, &self.args, 12, None, 0);
            } else {
                cmd.DrawInstanced(vertices, 1, 0, 0);
            }
            wait(cmd, READ, WRITE);
        }
    }
}
